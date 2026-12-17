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
use crate::metrics::{self, M, Timer, add};
use loro::{Container, ContainerID, Index, LoroDoc, LoroValue, ValueOrContainer};

use crate::pg::Column;
pub use crate::pg::{RawJsonb, text_to_jsonb};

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

/// The previous projection updated for `changed` containers, or `None` to rebuild.
pub fn incremental(d: &Doc, old: &Column<'_>, changed: &[ContainerID]) -> Option<RawJsonb> {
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

    old.splice(edits)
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
    // Sorted paths sharing a prefix are contiguous. Only the last retained
    // path can cover this one, including an exact duplicate.
    let mut kept: Vec<(ContainerID, Vec<String>)> = Vec::new();
    for e in out {
        if !kept.last().is_some_and(|k| e.1.starts_with(&k.1)) {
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
