//! PostgreSQL tuple and JSONB operations. Validate types before interpreting
//! raw datums, and keep borrowed columns tied to their trigger call.
use crate::envelope::{Header, is_envelope};
use crate::error::{Code, OrFail, fail};
use crate::metrics::{M, Phase, Timer, add};
use pgrx::prelude::*;

pub enum Set<'a> {
    Bytes(&'a Column<'a>, Option<Vec<u8>>),
    Json(&'a Column<'a>, Option<RawJsonb>),
}

pub struct Column<'a> {
    trigger: &'a pgrx::PgTrigger<'a>,
    index: usize,
    old: Option<pg_sys::Datum>,
    new: Option<pg_sys::Datum>,
    typ: pg_sys::Oid,
}

impl<'a> Column<'a> {
    pub fn bytes(trigger: &'a pgrx::PgTrigger<'a>, col: &str) -> Self {
        Self::read(trigger, col, pg_sys::BYTEAOID)
    }
    pub fn jsonb(trigger: &'a pgrx::PgTrigger<'a>, col: &str) -> Self {
        Self::read(trigger, col, pg_sys::JSONBOID)
    }
    pub fn missing(&self) -> bool {
        self.new.is_none()
    }
    fn read(trigger: &'a pgrx::PgTrigger<'a>, col: &str, typ: pg_sys::Oid) -> Self {
        let td = trigger.trigger_data();
        let (old, new) = if td.tg_newtuple.is_null() {
            (std::ptr::null_mut(), td.tg_trigtuple)
        } else {
            (td.tg_trigtuple, td.tg_newtuple)
        };
        let name = std::ffi::CString::new(col).unwrap_or_default();
        // SAFETY: in a row-level trigger call, tg_relation and tg_trigtuple (and tg_newtuple
        // on UPDATE) are valid for the whole call; SPI_fnumber only reads the tuple descriptor,
        // and heap_getattr_raw reads attribute `attno` of a non-null tuple. The datums point
        // into those tuples and are used only within this call.
        unsafe {
            let desc = (*td.tg_relation).rd_att;
            let n = pg_sys::SPI_fnumber(desc, name.as_ptr());
            if n <= 0 || n > (*desc).natts || pg_sys::SPI_gettypeid(desc, n) != typ {
                fail(
                    Code::State,
                    &format!("binding column {col} is missing or changed type"),
                );
            }
            let attno = std::num::NonZeroUsize::new(n as usize).unwrap();
            let get = |t: *mut pg_sys::HeapTupleData| {
                if t.is_null() {
                    None
                } else {
                    pgrx::heap_getattr_raw(t, attno, desc)
                }
            };
            Self {
                old: get(old),
                new: get(new),
                typ,
                trigger,
                index: attno.get() - 1,
            }
        }
    }

    /// True if column `col` holds the identical datum in OLD and NEW. An UPDATE that does not
    /// assign a column carries its datum over byte for byte (TOAST pointer included), so this
    /// is a cheap test for "the writer did not touch this column". It never reports a changed
    /// value as unchanged; a false "changed" only costs a recompute.
    pub fn unchanged(&self) -> bool {
        match (self.old, self.new) {
            (None, None) => true,
            // SAFETY: both values came from the same checked bytea or jsonb column
            // and remain live for the trigger call. Both types are variable length.
            (Some(a), Some(b)) => unsafe { pg_sys::datumIsEqual(a, b, false, -1) },
            _ => false,
        }
    }
    /// Enough leading bytes of an OLD document for `Header::parse_prefix`: a TOAST slice when
    /// that holds every section but the snapshot, else the whole value.
    pub fn old_head(&self) -> Option<Vec<u8>> {
        assert_eq!(self.typ, pg_sys::BYTEAOID);
        let d = self.old?;

        // SAFETY: d is a non-null bytea datum of the OLD tuple, valid for this trigger call.
        // pg_detoast_datum_slice / pg_detoast_datum return a palloc'd, untoasted copy (or d
        // itself when it is already plain), which is copied out before the call returns.
        let bytes = |prefix: Option<i32>| unsafe {
            let p = d.cast_mut_ptr::<pg_sys::varlena>();
            let v = if let Some(n) = prefix {
                pg_sys::pg_detoast_datum_slice(p, 0, n)
            } else {
                pg_sys::pg_detoast_datum(p)
            };
            pgrx::varlena_to_byte_slice(v).to_vec()
        };
        // Most headers fit in 4 KiB. Keep a larger slice for long actor
        // lists or pending updates before falling back to the whole value.
        for n in [4096, 65536] {
            let head = bytes(Some(n));
            if head.len() < n as usize
                || !is_envelope(&head)
                || Header::parse_prefix(&head).is_some()
            {
                return Some(head);
            }
        }
        Some(bytes(None))
    }

    pub fn splice(&self, edits: Vec<(Vec<String>, Option<String>)>) -> Option<RawJsonb> {
        assert_eq!(self.typ, pg_sys::JSONBOID);
        let old = self.old?;
        let t = Timer::start();
        // Detoast the old projection once, not in every jsonb function call below.
        // SAFETY: old is a non-null jsonb datum of the OLD tuple, valid for this call;
        // pg_detoast_datum returns it or a palloc'd plain copy in the current context.
        let mut cur = pg_sys::Datum::from(unsafe { pg_sys::pg_detoast_datum(old.cast_mut_ptr()) });
        for (path, json) in edits {
            if path.len() > 1 && !has_path(cur, &path[..path.len() - 1]) {
                // jsonb_set does not create missing parents: rebuild instead of guessing.
                return None;
            }
            let p = path.into_datum();
            cur = match json {
                Some(j) => {
                    let v = text_to_jsonb(j).into_datum();
                    // SAFETY: jsonb_set(jsonb, text[], jsonb, bool) called with non-null
                    // arguments of exactly those types; the result is palloc'd in the current
                    // (trigger) memory context, which outlives the returned tuple's use.
                    unsafe {
                        pgrx::direct_function_call_as_datum(
                            pg_sys::jsonb_set,
                            &[Some(cur), p, v, true.into_datum()],
                        )
                    }
                }
                // SAFETY: as above, jsonb_delete_path(jsonb, text[]).
                None => unsafe {
                    pgrx::direct_function_call_as_datum(pg_sys::jsonb_delete_path, &[Some(cur), p])
                },
            }
            .or_fail(Code::Internal, "jsonb splice returned NULL");
        }
        t.done(Phase::Jsonb, 0);
        add(M::ProjectionsIncremental, 1);
        Some(RawJsonb(cur))
    }
}
/// NEW with the given columns replaced, in one heap_modify_tuple. Each column must exist
/// and have the given type (attach checks this; a later ALTER could break it).
pub fn modified<'a>(
    trigger: &'a pgrx::PgTrigger<'a>,
    new: PgHeapTuple<'a, pgrx::AllocatedByPostgres>,
    sets: Vec<Set<'_>>,
) -> PgHeapTuple<'a, pgrx::AllocatedByPostgres> {
    if sets.is_empty() {
        return new;
    }
    let td = trigger.trigger_data();
    let n = new.len();
    let mut values = vec![pg_sys::Datum::from(0); n];
    let mut nulls = vec![false; n];
    let mut replace = vec![false; n];
    for change in sets {
        let (col, typ, v) = match change {
            Set::Bytes(col, bytes) => (col, pg_sys::BYTEAOID, bytes.into_datum()),
            Set::Json(col, json) => (col, pg_sys::JSONBOID, json.into_datum()),
        };
        assert!(std::ptr::eq(col.trigger, trigger));
        assert_eq!(col.typ, typ);
        values[col.index] = v.unwrap_or(pg_sys::Datum::from(0));
        nulls[col.index] = v.is_none();
        replace[col.index] = true;
    }
    let tuple = if td.tg_newtuple.is_null() {
        td.tg_trigtuple
    } else {
        td.tg_newtuple
    };
    // SAFETY: NEW is live for this trigger. All three arrays have natts entries,
    // and every replacement uses a checked column from this same trigger with
    // the matching type. PostgreSQL owns the returned tuple and its descriptor.
    unsafe {
        let desc = (*td.tg_relation).rd_att;
        assert_eq!(n, (*desc).natts as usize);
        let out = pg_sys::heap_modify_tuple(
            tuple,
            desc,
            values.as_mut_ptr(),
            nulls.as_mut_ptr(),
            replace.as_mut_ptr(),
        );
        PgHeapTuple::from_heap_tuple(pgrx::PgTupleDesc::from_pg_unchecked(desc), out)
    }
}

/// A jsonb datum passed through as is, without converting to and from serde values.
pub struct RawJsonb(pg_sys::Datum);

impl IntoDatum for RawJsonb {
    fn into_datum(self) -> Option<pg_sys::Datum> {
        Some(self.0)
    }
    fn type_oid() -> pg_sys::Oid {
        pg_sys::JSONBOID
    }
}

pgrx::pgrx_sql_entity_graph::impl_sql_translatable!(RawJsonb, "jsonb");

// SAFETY: the wrapped datum is a non-null jsonb value palloc'd in the function's memory
// context (from jsonb_in / jsonb_set), which is what a jsonb-returning function returns.
unsafe impl pgrx::callconv::BoxRet for RawJsonb {
    unsafe fn box_into<'fcx>(
        self,
        fcinfo: &mut pgrx::callconv::FcInfo<'fcx>,
    ) -> pgrx::datum::Datum<'fcx> {
        // SAFETY: as above; the caller returns this datum to PostgreSQL.
        unsafe { fcinfo.return_raw_datum(self.0) }
    }
}

/// JSON text to a jsonb datum: PostgreSQL's own parser, one copy.
pub fn text_to_jsonb(mut text: String) -> RawJsonb {
    let t = Timer::start();
    text.push('\0');
    // SAFETY: jsonb_in(cstring) receives a NUL-terminated buffer that lives until the call
    // returns; the JSON text came from serde_json, so it holds no interior NUL. The result
    // is palloc'd in the current memory context.
    let d = unsafe {
        pgrx::direct_function_call_as_datum(
            pg_sys::jsonb_in,
            &[Some(pg_sys::Datum::from(text.as_ptr()))],
        )
    }
    .or_fail(Code::Internal, "jsonb_in returned NULL");
    t.done(Phase::Jsonb, text.len());
    RawJsonb(d)
}

/// Does `path` exist (as an object) in the jsonb datum?
fn has_path(j: pg_sys::Datum, path: &[String]) -> bool {
    let p = path.to_vec().into_datum();
    // SAFETY: jsonb_extract_path(jsonb, VARIADIC text[]) (jsonb #> text[]) and
    // jsonb_typeof(jsonb) are called with non-null arguments of exactly those types; the
    // second only when the first returned a (non-null) jsonb.
    let kind = unsafe {
        pgrx::direct_function_call_as_datum(pg_sys::jsonb_extract_path, &[Some(j), p])
            .and_then(|v| pgrx::direct_function_call::<String>(pg_sys::jsonb_typeof, &[Some(v)]))
    };
    kind.as_deref() == Some("object")
}
