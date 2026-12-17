//! The binding's jsonb projection: built in full, or updated in place from the previous
//! row's projection.
//!
//! A full projection decodes the whole document into JSON (O(document)). After a write,
//! only the containers in the committed delta changed. For each one, its nearest
//! ancestor-or-self reachable from a root through map keys only is the smallest
//! subtree whose JSON is known to have changed: recompute just those subtrees and splice
//! them into the old projection with PostgreSQL's `jsonb_set` / `jsonb_delete_path`.
//! Anything the plan cannot prove safe (unknown roots, a missing parent in the old JSON)
//! falls back to the full projection.
use crate::doc::{Doc, limit};
use crate::error::{Code, OrFail};
use crate::guc;
use crate::metrics::{self, M, Phase, Timer, add};
use loro::{Container, ContainerID, Index, LoroDoc, LoroValue, ValueOrContainer};
use pgrx::IntoDatum;
use pgrx::prelude::*;

/// A jsonb datum passed through as is, without converting to and from serde values.
pub struct RawJsonb(pub pg_sys::Datum);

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

/// Full projection as a jsonb datum (the binding trigger's fallback).
pub fn full(d: &Doc) -> RawJsonb {
    add(M::ProjectionsFull, 1);
    d.projection()
}

/// A Loro value as JSON text, in one pass (`LoroValue` serializes exactly as its
/// `to_json_value`, without building the intermediate tree).
pub fn json_text(v: &LoroValue) -> String {
    serde_json::to_string(v).or_fail(Code::Internal, "cannot serialize projection")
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

/// The previous projection updated for `changed` containers, or `None` to rebuild.
pub fn incremental(d: &Doc, old: &RawJsonb, changed: &[ContainerID]) -> Option<RawJsonb> {
    let t = Timer::start();
    let plan = plan(&d.doc, changed)?;
    // Visible roots exactly as the full projection sees them (preferred root per name,
    // empty and deleted roots hidden): the doc's shallow value, which decodes nothing.
    let LoroValue::Map(top) = d.doc.get_value() else {
        return None;
    };
    let mut edits: Vec<(Vec<String>, Option<String>)> = Vec::with_capacity(plan.len());
    let mut bytes = 0usize;
    for (root_id, path) in plan {
        let visible = match top.get(&path[0]) {
            Some(LoroValue::Container(id)) if !root_is_empty(&d.doc, id) => Some(id),
            _ => None,
        };
        let value = match visible {
            // The root is hidden now (emptied or deleted): drop its key.
            None => None,
            // Same name, different container than the one that changed: let a full
            // projection sort out which root is preferred.
            Some(id) if *id != root_id => return None,
            Some(id) => lookup(&d.doc, id, &path[1..]),
        };
        let json = value.map(|v| json_text(&v));
        bytes += json.as_ref().map_or(0, String::len);
        edits.push((path, json));
    }
    limit(bytes, guc::max_projection_bytes(), "JSON projection");
    metrics::record_projection(bytes, t);

    let t = Timer::start();
    // Detoast the old projection once, not in every jsonb function call below.
    // SAFETY: old.0 is a non-null jsonb datum of the OLD tuple, valid for this call;
    // pg_detoast_datum returns it or a palloc'd plain copy in the current context.
    let mut cur = pg_sys::Datum::from(unsafe { pg_sys::pg_detoast_datum(old.0.cast_mut_ptr()) });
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

/// For each changed container, (root container, JSON path of its nearest ancestor-or-self
/// reached through map keys only), keeping only the shallowest of nested paths. Containers
/// with no path are not visible (deleted or detached) and need no projection change: the
/// op that hid them, if new, is in an ancestor that is itself in `changed`.
fn plan(doc: &LoroDoc, changed: &[ContainerID]) -> Option<Vec<(ContainerID, Vec<String>)>> {
    let mut out: Vec<(ContainerID, Vec<String>)> = Vec::new();
    for c in changed {
        let Some(path) = doc.get_path_to_container(c) else {
            continue;
        };
        let root = path.first()?.0.clone();
        let mut segs = Vec::new();
        for (_, idx) in &path {
            match idx {
                Index::Key(k) => segs.push(k.to_string()),
                _ => break,
            }
        }
        if segs.is_empty() || !matches!(root, ContainerID::Root { .. }) {
            return None;
        }
        out.push((root, segs));
    }
    out.sort_by(|a, b| a.1.cmp(&b.1));
    out.dedup_by(|a, b| a.1 == b.1);
    let mut kept: Vec<(ContainerID, Vec<String>)> = Vec::new();
    for e in out {
        if !kept.iter().any(|k| e.1.starts_with(&k.1)) {
            kept.push(e);
        }
    }
    Some(kept)
}

/// Empty roots are hidden from the projection (`set_hide_empty_root_containers`), with
/// the same rule as Loro's: an empty map, list or text, or a tree with no nodes.
fn root_is_empty(doc: &LoroDoc, id: &ContainerID) -> bool {
    match doc.get_container(id.clone()) {
        Some(Container::Map(m)) => m.is_empty(),
        Some(Container::List(l)) => l.is_empty(),
        Some(Container::MovableList(l)) => l.is_empty(),
        Some(Container::Text(t)) => t.is_empty(),
        Some(Container::Tree(t)) => t.roots().is_empty(),
        _ => false,
    }
}

/// Deep value at `keys` below container `id`, following map keys; `None` if absent.
fn lookup(doc: &LoroDoc, id: &ContainerID, keys: &[String]) -> Option<LoroValue> {
    let mut cur = ValueOrContainer::Container(doc.get_container(id.clone())?);
    for k in keys {
        let ValueOrContainer::Container(Container::Map(m)) = cur else {
            return None;
        };
        cur = m.get(k)?;
    }
    Some(match cur {
        // ValueOrContainer::get_deep_value gives a tree's shallow value (node metadata as
        // container references); the document's deep value resolves it, so do the same.
        ValueOrContainer::Container(Container::Tree(t)) => t.get_value_with_meta(),
        other => other.get_deep_value(),
    })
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
