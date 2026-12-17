//! Binding trigger installed by `loro.attach()`.
//!
//! BEFORE INSERT OR UPDATE, per row. In one pass over the new document it:
//! normalizes raw Loro blobs into envelopes, enforces size and root allow-lists,
//! maintains an ordinary JSONB projection and version column (so pg_lattice, RLS,
//! pg_cedar, indexes and CDC see a plain column), and journals the committed delta.
//!
//! The trigger is named `_a_loro_<column>` so it fires before pg_lattice's `_lat_tg*`
//! triggers, which read the projection we write.
//!
//! Arguments: doc column, projection column ('' = none), version column ('' = none),
//! journal ('t'/'f'), notify ('t'/'f'), allowed roots (comma list, '' = any),
//! max document bytes (0 = GUC).
use crate::api::roots_changed;
use crate::doc::{Doc, decode_vv};
use crate::envelope::{Header, is_envelope};
use crate::error::{Code, OrFail, fail, fail_detail};
use crate::metrics::{M, Phase, Timer, add};
use crate::paths;
use crate::projection::{self, RawJsonb};
use loro::{ExportMode, VersionVector};
use pgrx::prelude::*;

#[derive(thiserror::Error, Debug)]
pub enum TrgError {
    #[error("{0}")]
    Msg(String),
}

fn flag(v: Option<&String>) -> bool {
    matches!(v.map(String::as_str), Some("t" | "true" | "1"))
}

#[pg_trigger]
fn loro_binding_trigger<'a>(
    trigger: &'a pgrx::PgTrigger<'a>,
) -> Result<Option<PgHeapTuple<'a, impl WhoAllocated>>, TrgError> {
    let t = Timer::start();
    let args = trigger
        .extra_args()
        .map_err(|e| TrgError::Msg(e.to_string()))?;
    let doc_col = args.first().cloned().unwrap_or_else(|| "doc".into());
    let proj_col = args.get(1).filter(|s| !s.is_empty()).cloned();
    let ver_col = args.get(2).filter(|s| !s.is_empty()).cloned();
    let journal = flag(args.get(3));
    let notify = flag(args.get(4));
    let allowed: Vec<String> = args
        .get(5)
        .map(|s| {
            s.split(',')
                .filter(|x| !x.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let max_bytes: usize = args.get(6).and_then(|s| s.parse().ok()).unwrap_or(0);

    let new = trigger
        .new()
        .or_fail(Code::Internal, "pg_loro binding trigger needs a NEW row");
    // Column replacements, applied in one heap_modify_tuple at the end: each pgrx
    // set_by_name would copy the whole tuple, multi-megabyte document included.
    let mut sets: Vec<(&str, pg_sys::Oid, Option<pg_sys::Datum>)> = Vec::new();
    let new_doc: Option<Vec<u8>> = new
        .get_by_name::<&[u8]>(&doc_col)
        .map_err(|e| TrgError::Msg(format!("column {doc_col}: {e}")))?
        .map(<[u8]>::to_vec);
    // Only the OLD document's header is needed: read a prefix, not the whole value.
    let old_doc: Option<Vec<u8>> = raw_old_new(trigger, &doc_col)
        .and_then(|(o, _)| o)
        .map(old_head);

    let Some(raw) = new_doc else {
        if let Some(p) = &proj_col {
            sets.push((p, pg_sys::JSONBOID, None));
        }
        if let Some(v) = &ver_col {
            sets.push((v, pg_sys::BYTEAOID, None));
        }
        return Ok(Some(modified(trigger, new, &sets)));
    };

    if max_bytes > 0 && raw.len() > max_bytes {
        fail(
            Code::Limit,
            &format!(
                "document is {} bytes, over this binding's {max_bytes} byte limit",
                raw.len()
            ),
        );
    }

    // Unchanged state (same version, same pending) and projection present: nothing to do.
    // A NULL test on the raw datum: converting the jsonb would cost O(projection).
    let projection_missing = match &proj_col {
        Some(p) => raw_old_new(trigger, p).is_none_or(|(_, n)| n.is_none()),
        None => false,
    };
    // A direct write to the projection or version column must not survive: the binding
    // owns them (spec 2.8.4), so any change to them forces a recompute.
    let derived_untouched = trigger.old().is_some()
        && [&proj_col, &ver_col]
            .into_iter()
            .flatten()
            .all(|c| same_datum(trigger, c));
    if is_envelope(&raw)
        && !projection_missing
        && derived_untouched
        && let Some(a) = old_doc.as_deref().and_then(Header::parse_prefix)
    {
        let b = Header::parse(&raw);
        if a.doc_id == b.doc_id
            && a.version() == b.version()
            && a.pending() == b.pending()
            && a.folded_seq == b.folded_seq
        {
            add(M::TriggerSkips, 1);
            t.done(Phase::Trigger, raw.len());
            return Ok(Some(new));
        }
    }

    let d = Doc::open(&raw);
    let normalized = !is_envelope(&raw);
    if normalized {
        add(M::DocumentsCreated, 1);
    }

    let (old_id, old_vv, old_folded) = match old_doc.as_deref().and_then(Header::parse_prefix) {
        Some(h) => (Some(h.doc_id), decode_vv(h.version()), h.folded_seq),
        None => (None, VersionVector::default(), 0),
    };
    let from = if old_id == Some(d.env.doc_id) {
        old_vv
    } else {
        VersionVector::default()
    };
    let to = d.version();

    if !allowed.is_empty() {
        let roots = roots_changed(&d.doc, &from, &to);
        let bad: Vec<&String> = roots.iter().filter(|r| !allowed.contains(r)).collect();
        if !bad.is_empty() {
            add(M::ForbiddenRejections, 1);
            fail_detail(
                Code::Forbidden,
                "update writes root containers this binding does not allow",
                &format!(
                    "roots: {}; allowed: {}",
                    bad.iter()
                        .map(|s| s.as_str())
                        .collect::<Vec<_>>()
                        .join(", "),
                    allowed.join(", ")
                ),
            );
        }
    }

    // Containers this write changed: drives the incremental projection and the journal.
    let same_doc = old_id == Some(d.env.doc_id);
    let changed = if same_doc && !from.includes_vv(&to) {
        paths::changed_containers(&d.doc, &from, &to)
    } else {
        Vec::new()
    };
    if let Some(p) = &proj_col {
        // In place only when the old projection is the binding's own for the old version:
        // same document, projection present and not written by the caller, and no history
        // between the old version and a shallow root that the delta could not account for.
        let shallow_ok = !d.doc.is_shallow() || shallow_covered(&d.doc, &from);
        let old_proj = if crate::guc::INCREMENTAL_PROJECTION.get()
            && same_doc
            && derived_untouched
            && !projection_missing
            && shallow_ok
        {
            raw_old_new(trigger, p).and_then(|(o, _)| o).map(RawJsonb)
        } else {
            None
        };
        if old_proj.is_none() {
            debug1!(
                "pg_loro: full projection (same_doc={same_doc} untouched={derived_untouched} missing={projection_missing} shallow_ok={shallow_ok})"
            );
        }
        let proj = old_proj
            .and_then(|o| projection::incremental(&d, &o, &changed))
            .unwrap_or_else(|| projection::full(&d));
        sets.push((p, pg_sys::JSONBOID, proj.into_datum()));
    }
    if let Some(v) = &ver_col {
        sets.push((v, pg_sys::BYTEAOID, crate::doc::encode_vv(&to).into_datum()));
    }

    let folding = d.env.folded_seq > old_folded && old_id == Some(d.env.doc_id);
    if folding {
        crate::journal::mark_folded(d.env.doc_id, d.env.folded_seq);
    } else if journal && !from.includes_vv(&to) {
        let tj = Timer::start();
        let update = d
            .doc
            .export(ExportMode::updates(&from))
            .or_fail(Code::Internal, "cannot export committed delta");
        let containers = if same_doc {
            changed
        } else {
            paths::changed_containers(&d.doc, &from, &to)
        };
        let mut rendered: Vec<String> = containers
            .iter()
            .map(|c| paths::render(&d.doc, c))
            .collect();
        rendered.sort_unstable();
        rendered.dedup();
        let relid = trigger.relid().ok();
        crate::journal::insert(crate::journal::Entry {
            doc_id: d.env.doc_id,
            relation: relid,
            kind: "commit",
            update: &update,
            from_version: &crate::doc::encode_vv(&from),
            to_version: &crate::doc::encode_vv(&to),
            actor: crate::journal::actor_setting(),
            writers: writers(&d.env, &from, &to),
            paths: rendered,
            notify,
        });
        tj.done(Phase::Journal, update.len());
    }

    let n = raw.len();
    if normalized {
        let env = d.save();
        sets.push((&doc_col, pg_sys::BYTEAOID, env.into_datum()));
    } else {
        // The next write to this row in this backend starts from these bytes.
        d.keep(raw);
    }
    t.done(Phase::Trigger, n);
    Ok(Some(modified(trigger, new, &sets)))
}

/// NEW with the given columns replaced, in one heap_modify_tuple. Each column must exist
/// and have the given type (attach checks this; a later ALTER could break it).
fn modified<'a>(
    trigger: &'a pgrx::PgTrigger<'a>,
    new: PgHeapTuple<'a, pgrx::AllocatedByPostgres>,
    sets: &[(&str, pg_sys::Oid, Option<pg_sys::Datum>)],
) -> PgHeapTuple<'a, pgrx::AllocatedByPostgres> {
    if sets.is_empty() {
        return new;
    }
    let td = trigger.trigger_data();
    // SAFETY: in a row-level INSERT/UPDATE trigger call, tg_relation and the NEW tuple
    // (tg_newtuple on UPDATE, tg_trigtuple on INSERT) are valid. Each replaced attribute
    // number comes from SPI_fnumber on that descriptor and is checked to be a live
    // user column of the expected type, so the datums (palloc'd in the current context)
    // match the descriptor heap_modify_tuple builds the new tuple from.
    unsafe {
        let desc = (*td.tg_relation).rd_att;
        let tuple = if td.tg_newtuple.is_null() {
            td.tg_trigtuple
        } else {
            td.tg_newtuple
        };
        let n = usize::try_from((*desc).natts).unwrap_or(0);
        let mut values = vec![pg_sys::Datum::from(0); n];
        let mut nulls = vec![false; n];
        let mut replace = vec![false; n];
        for (col, typ, v) in sets {
            let name = std::ffi::CString::new(*col).unwrap_or_default();
            let attno = pg_sys::SPI_fnumber(desc, name.as_ptr());
            let i = usize::try_from(attno - 1).unwrap_or(usize::MAX);
            if i >= n || pg_sys::SPI_gettypeid(desc, attno) != *typ {
                fail(
                    Code::State,
                    &format!("binding column {col} is missing or changed type"),
                );
            }
            values[i] = v.unwrap_or(pg_sys::Datum::from(0));
            nulls[i] = v.is_none();
            replace[i] = true;
        }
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

/// Loro-level writers of the delta `from..to`: actor names for server-side peers (from the
/// envelope's actor map), the peer id for client peers. Sorted, without duplicates.
fn writers(
    env: &crate::envelope::Envelope,
    from: &VersionVector,
    to: &VersionVector,
) -> Vec<String> {
    let mut w: Vec<String> = to
        .iter()
        .filter(|(p, c)| from.get(p).copied().unwrap_or(0) < **c)
        .map(|(p, _)| {
            env.actor_of(*p)
                .map_or_else(|| p.to_string(), str::to_string)
        })
        .collect();
    w.sort_unstable();
    w.dedup();
    w
}

/// Enough leading bytes of an OLD document for `Header::parse_prefix`: a TOAST slice when
/// that holds every section but the snapshot, else the whole value.
fn old_head(d: pg_sys::Datum) -> Vec<u8> {
    const PREFIX: i32 = 64 * 1024;
    // SAFETY: d is a non-null bytea datum of the OLD tuple, valid for this trigger call.
    // pg_detoast_datum_slice / pg_detoast_datum return a palloc'd, untoasted copy (or d
    // itself when it is already plain), which is copied out before the call returns.
    let bytes = |full: bool| unsafe {
        let p = d.cast_mut_ptr::<pg_sys::varlena>();
        let v = if full {
            pg_sys::pg_detoast_datum(p)
        } else {
            pg_sys::pg_detoast_datum_slice(p, 0, PREFIX)
        };
        pgrx::varlena_to_byte_slice(v).to_vec()
    };
    let head = bytes(false);
    if !is_envelope(&head) || Header::parse_prefix(&head).is_some() {
        head
    } else {
        bytes(true)
    }
}

/// Raw datums of column `col` in the trigger's OLD and NEW tuples, exactly as PostgreSQL
/// passed them in (OLD is `None` on INSERT). `None` if the column does not exist.
fn raw_old_new(
    trigger: &pgrx::PgTrigger<'_>,
    col: &str,
) -> Option<(Option<pg_sys::Datum>, Option<pg_sys::Datum>)> {
    let td = trigger.trigger_data();
    let (old, new) = if td.tg_newtuple.is_null() {
        (std::ptr::null_mut(), td.tg_trigtuple)
    } else {
        (td.tg_trigtuple, td.tg_newtuple)
    };
    let name = std::ffi::CString::new(col).ok()?;
    // SAFETY: in a row-level trigger call, tg_relation and tg_trigtuple (and tg_newtuple
    // on UPDATE) are valid for the whole call; SPI_fnumber only reads the tuple descriptor,
    // and heap_getattr_raw reads attribute `attno` of a non-null tuple. The datums point
    // into those tuples and are used only within this call.
    unsafe {
        let desc = (*td.tg_relation).rd_att;
        let attno = usize::try_from(pg_sys::SPI_fnumber(desc, name.as_ptr())).ok()?;
        let attno = std::num::NonZeroUsize::new(attno)?;
        let get = |t: *mut pg_sys::HeapTupleData| {
            if t.is_null() {
                None
            } else {
                pgrx::heap_getattr_raw(t, attno, desc)
            }
        };
        Some((get(old), get(new)))
    }
}

/// True if column `col` holds the identical datum in OLD and NEW. An UPDATE that does not
/// assign a column carries its datum over byte for byte (TOAST pointer included), so this
/// is a cheap test for "the writer did not touch this column". It never reports a changed
/// value as unchanged; a false "changed" only costs a recompute.
fn same_datum(trigger: &pgrx::PgTrigger<'_>, col: &str) -> bool {
    if trigger.old().is_none() {
        return false;
    }
    match raw_old_new(trigger, col) {
        Some((None, None)) => true,
        // SAFETY: both are non-null datums of the same varlena column (jsonb or bytea) in
        // this call's OLD and NEW tuples; datumIsEqual compares their raw bytes.
        Some((Some(a), Some(b))) => unsafe { pg_sys::datumIsEqual(a, b, false, -1) },
        _ => false,
    }
}

/// Does `from` include the document's shallow root, so that every op after `from` is still
/// in the oplog (and therefore in the computed delta)?
fn shallow_covered(doc: &loro::LoroDoc, from: &VersionVector) -> bool {
    doc.shallow_since_vv()
        .iter()
        .all(|(p, c)| from.get(p).copied().unwrap_or(0) >= *c)
}
