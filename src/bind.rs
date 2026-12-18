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
use crate::pg::{Column, Set, modified};
use crate::projection;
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
    let mut sets = Vec::with_capacity(3);
    let doc = Column::bytes(trigger, &doc_col);
    let projection = proj_col.as_deref().map(|c| Column::jsonb(trigger, c));
    let version = ver_col.as_deref().map(|c| Column::bytes(trigger, c));
    let new_doc = new
        .get_by_name::<&[u8]>(&doc_col)
        .map_err(|e| TrgError::Msg(format!("column {doc_col}: {e}")))?;

    let Some(raw) = new_doc else {
        if let Some(p) = &projection {
            sets.push(Set::Json(p, None));
        }
        if let Some(v) = &version {
            sets.push(Set::Bytes(v, None));
        }
        return Ok(Some(modified(trigger, new, sets)));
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
    let projection_missing = projection.as_ref().is_some_and(Column::missing);
    let derived_untouched = trigger.old().is_some()
        && projection.as_ref().is_none_or(Column::unchanged)
        && version.as_ref().is_none_or(Column::unchanged);
    // Identical stored values (including identical TOAST references) need
    // only one header check. Keep the size and envelope validation above/below.
    if derived_untouched && !projection_missing && doc.unchanged() && is_envelope(raw) {
        Header::parse(raw);
        add(M::TriggerSkips, 1);
        t.done(Phase::Trigger, raw.len());
        return Ok(Some(new));
    }
    let old_doc = doc.old_head();
    let old_header = old_doc.as_deref().and_then(Header::parse_prefix);
    if is_envelope(raw) && raw[5] & crate::envelope::FLAG_SHALLOW != 0 {
        let h = Header::parse(raw);
        if old_header
            .as_ref()
            .is_none_or(|a| a.folded_seq == h.folded_seq)
        {
            crate::journal::guard_compaction(h.doc_id);
        }
    }
    if is_envelope(raw)
        && allowed.is_empty()
        && !projection_missing
        && derived_untouched
        && let Some(a) = &old_header
    {
        let b = Header::parse(raw);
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

    let opened = Doc::open_with_key(raw);
    let d = opened.value();
    let normalized = !is_envelope(raw);
    if normalized {
        add(M::DocumentsCreated, 1);
    }

    let (old_id, old_vv, old_folded) = match old_header {
        Some(h) => (Some(h.doc_id), decode_vv(h.version()), h.folded_seq),
        None => (None, VersionVector::default(), 0),
    };
    let from = if old_id == Some(d.env.doc_id) {
        old_vv
    } else {
        VersionVector::default()
    };
    let to = d.version();

    check_roots(d, &from, &allowed);

    // Containers this write changed: drives the incremental projection and the journal.
    let same_doc = old_id == Some(d.env.doc_id);
    let changed = if same_doc && !from.includes_vv(&to) {
        paths::changed_containers(&d.doc, &from, &to)
    } else {
        Vec::new()
    };
    if let Some(p) = &projection {
        // In place only when the old projection is the binding's own for the old version:
        // same document, projection present and not written by the caller, and no history
        // between the old version and a shallow root that the delta could not account for.
        let shallow_ok = !d.doc.is_shallow() || shallow_covered(&d.doc, &from);
        let old_proj = if crate::guc::INCREMENTAL_PROJECTION.get()
            && same_doc
            // An older or divergent snapshot can remove paths absent from the forward delta.
            && to.includes_vv(&from)
            && derived_untouched
            && !projection_missing
            && shallow_ok
        {
            Some(p)
        } else {
            None
        };
        if old_proj.is_none() {
            debug1!(
                "pg_loro: full projection (same_doc={same_doc} untouched={derived_untouched} missing={projection_missing} shallow_ok={shallow_ok})"
            );
        }
        let proj = old_proj
            .and_then(|o| projection::incremental(d, o, &changed))
            .unwrap_or_else(|| projection::full(d));
        sets.push(Set::Json(p, Some(proj)));
    }
    if let Some(v) = &version {
        sets.push(Set::Bytes(v, Some(crate::doc::encode_vv(&to))));
    }

    let folding = d.env.folded_seq > old_folded && old_id == Some(d.env.doc_id);
    if folding {
        crate::journal::mark_folded(d.env.doc_id, &to);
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
        let env = opened.into_doc().save();
        if max_bytes > 0 {
            crate::doc::limit(env.len(), max_bytes, "normalized document");
        }
        sets.push(Set::Bytes(&doc, Some(env)));
    } else {
        // The next write to this row in this backend starts from these bytes.
        opened.restore();
    }
    t.done(Phase::Trigger, n);
    Ok(Some(modified(trigger, new, sets)))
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

/// Does `from` include the document's shallow root, so that every op after `from` is still
/// in the oplog (and therefore in the computed delta)?
fn shallow_covered(doc: &loro::LoroDoc, from: &VersionVector) -> bool {
    doc.shallow_since_vv()
        .iter()
        .all(|(p, c)| from.get(p).copied().unwrap_or(0) >= *c)
}

pub fn check_roots(d: &Doc, from: &VersionVector, allowed: &[String]) {
    if !allowed.is_empty() {
        if d.doc
            .export_pending_updates()
            .or_fail(Code::Internal, "cannot inspect pending updates")
            .is_some()
        {
            fail(
                Code::Forbidden,
                "pending updates cannot be checked against allowed_roots",
            );
        }
        let to = d.version();
        let mut roots = roots_changed(&d.doc, from, &to);
        // A shallow snapshot may have no exportable delta. Inspect actual root
        // names too, without splitting client-controlled names on slashes.
        if let loro::LoroValue::Map(map) = d.doc.get_deep_value() {
            roots.extend(map.keys().map(|k| k.to_string()));
        }
        roots.sort_unstable();
        roots.dedup();
        let bad: Vec<&String> = roots
            .iter()
            .filter(|r| !crate::decision::permitted(allowed, r))
            .collect();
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
}
