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
use loro::{ExportMode, VersionVector};
use pgrx::JsonB;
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
    let mut new = new.into_owned();
    let new_doc: Option<Vec<u8>> = new
        .get_by_name::<&[u8]>(&doc_col)
        .map_err(|e| TrgError::Msg(format!("column {doc_col}: {e}")))?
        .map(<[u8]>::to_vec);
    let old_doc: Option<Vec<u8>> = match trigger.old() {
        Some(o) => o
            .get_by_name::<&[u8]>(&doc_col)
            .map_err(|e| TrgError::Msg(format!("column {doc_col}: {e}")))?
            .map(<[u8]>::to_vec),
        None => None,
    };

    let Some(raw) = new_doc else {
        if let Some(p) = &proj_col {
            new.set_by_name::<Option<JsonB>>(p, None)
                .map_err(|e| TrgError::Msg(e.to_string()))?;
        }
        if let Some(v) = &ver_col {
            new.set_by_name::<Option<Vec<u8>>>(v, None)
                .map_err(|e| TrgError::Msg(e.to_string()))?;
        }
        return Ok(Some(new));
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
    let projection_missing = match &proj_col {
        Some(p) => new
            .get_by_name::<JsonB>(p)
            .map_err(|e| TrgError::Msg(format!("projection column {p}: {e}")))?
            .is_none(),
        None => false,
    };
    if is_envelope(&raw) && !projection_missing {
        if let Some(old) = old_doc.as_deref().filter(|o| is_envelope(o)) {
            let (a, b) = (Header::parse(old), Header::parse(&raw));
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
    }

    let d = Doc::open(&raw);
    let normalized = !is_envelope(&raw);
    if normalized {
        add(M::DocumentsCreated, 1);
    }

    let (old_id, old_vv, old_folded) = match old_doc.as_deref().filter(|o| is_envelope(o)) {
        Some(o) => {
            let h = Header::parse(o);
            (Some(h.doc_id), decode_vv(h.version()), h.folded_seq)
        }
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

    if let Some(p) = &proj_col {
        new.set_by_name(p, JsonB(d.projection()))
            .map_err(|e| TrgError::Msg(format!("projection column {p}: {e}")))?;
    }
    if let Some(v) = &ver_col {
        new.set_by_name(v, crate::doc::encode_vv(&to))
            .map_err(|e| TrgError::Msg(format!("version column {v}: {e}")))?;
    }

    let folding = d.env.folded_seq > old_folded && old_id == Some(d.env.doc_id);
    if folding {
        crate::journal::mark_folded(d.env.doc_id, d.env.folded_seq);
    } else if journal && !from.includes_vv(&to) {
        let update = d
            .doc
            .export(ExportMode::updates(&from))
            .or_fail(Code::Internal, "cannot export committed delta");
        let changed: Vec<String> = paths::changed_paths(&d.doc, &from, &to)
            .into_iter()
            .collect();
        let relid = trigger.relid().ok();
        crate::journal::insert(
            d.env.doc_id,
            relid,
            "commit",
            &update,
            &crate::doc::encode_vv(&from),
            &crate::doc::encode_vv(&to),
            crate::journal::actor_setting(),
            writers(&d.env, &from, &to),
            changed,
            notify,
        );
    }

    if normalized {
        let env = d.save();
        new.set_by_name(&doc_col, env)
            .map_err(|e| TrgError::Msg(format!("column {doc_col}: {e}")))?;
    }
    t.done(Phase::Trigger, raw.len());
    Ok(Some(new))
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
