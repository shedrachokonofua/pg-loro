//! Value-level SQL API: every function takes and returns plain values, so it composes
//! with any table, RLS policy, trigger, view or extension.
use crate::doc::{Doc, cheap_version, decode_frontiers, decode_vv, limit, to_frontiers};
use crate::envelope::{
    Envelope, FLAG_SHALLOW, Header, S_FRONTIERS, S_VERSION, head_ids, head_section, is_envelope,
};
use crate::error::{Code, OrFail, fail};
use crate::guc;
use crate::metrics::{M, Timer, add};
use crate::paths::{self, OnStale};
use crate::projection::RawJsonb;
use loro::{ExportMode, Frontiers, LoroDoc, ToJson, VersionVector};
use pgrx::prelude::*;
use pgrx::{JsonB, Uuid};
use serde_json::{Value, json};

fn uuid(b: [u8; 16]) -> Uuid {
    Uuid::from_bytes(b)
}

fn version_json(vv: &VersionVector) -> Value {
    let mut m = serde_json::Map::new();
    let mut entries: Vec<_> = vv.iter().collect();
    entries.sort();
    for (p, c) in entries {
        m.insert(p.to_string(), json!(c));
    }
    Value::Object(m)
}

fn frontiers_json(f: &Frontiers) -> Value {
    Value::Array(f.iter().map(|id| Value::String(id.to_string())).collect())
}

// ---------------------------------------------------------------- construction

#[pg_extern(volatile)]
fn loro_new(doc_id: Option<Uuid>) -> Vec<u8> {
    let mut d = Doc::empty();
    if let Some(id) = doc_id {
        d.env.doc_id = *id.as_bytes();
    }
    d.save()
}

/// Wrap raw Loro snapshot or updates (from any Loro client) into a document.
#[pg_extern(volatile)]
fn loro_from_loro(blob: &[u8], doc_id: Option<Uuid>) -> Vec<u8> {
    if is_envelope(blob) {
        fail(Code::Invalid, "value is already a pg_loro document");
    }
    let mut d = Doc::open(blob);
    if let Some(id) = doc_id {
        d.env.doc_id = *id.as_bytes();
    }
    d.save()
}

/// Build a document from a JSON value: objects become maps, arrays lists, strings
/// under `text_paths` become collaborative text.
#[pg_extern(volatile)]
fn loro_from_json(value: JsonB, actor: default!(&str, "'postgres'")) -> Vec<u8> {
    let o = value.0.as_object().or_fail(
        Code::Invalid,
        "from_json needs a JSON object (root containers)",
    );
    let mut ops = Vec::new();
    for (root, v) in o {
        match v {
            Value::Object(fields) => {
                for (k, fv) in fields {
                    ops.push(json!({"op": "set", "path": format!("{root}/{k}"), "value": fv}));
                }
            }
            Value::Array(items) => {
                for it in items {
                    ops.push(json!({"op": "push", "path": root, "value": it}));
                }
            }
            Value::String(s) => {
                ops.push(json!({"op": "text_insert", "path": root, "index": 0, "text": s}))
            }
            _ => fail(
                Code::Invalid,
                &format!("root '{root}' must be an object, array or string"),
            ),
        }
    }
    let mut d = Doc::empty();
    crate::patch::run(&mut d, &Value::Array(ops), actor, Some("from_json"));
    d.save()
}

// ---------------------------------------------------------------- writes

fn parse_read(d: &Doc, read: Option<&[u8]>) -> Option<VersionVector> {
    read.map(|r| {
        if let Ok(f) = Frontiers::decode(r)
            && let Some(vv) = d.doc.frontiers_to_vv(&f)
        {
            return vv;
        }
        decode_vv(r)
    })
}

/// Apply a Loro update (or snapshot) from a client. Duplicate and out-of-order
/// delivery are safe: unmet dependencies are kept in the envelope until they arrive.
#[pg_extern(volatile)]
fn loro_apply(
    doc: Option<&[u8]>,
    update: &[u8],
    read_version: Option<&[u8]>,
    on_stale: default!(Option<&str>, "'merge'"),
) -> Vec<u8> {
    let d = match doc {
        Some(b) => Doc::open(b),
        None => Doc::empty(),
    };
    let before = d.version();
    let read = read_version_or_skip(&d, read_version);
    let st = d.import_update(update);
    if st.pending.is_some() {
        add(M::PendingSaved, 1);
    }
    if let Some(read) = read {
        paths::enforce(&d, &read, &before, &OnStale::parse(on_stale));
    }
    d.save()
}

fn read_version_or_skip(d: &Doc, r: Option<&[u8]>) -> Option<VersionVector> {
    parse_read(d, r)
}

#[pg_extern(volatile)]
fn loro_apply_batch(doc: Option<&[u8]>, updates: pgrx::datum::Array<&[u8]>) -> Vec<u8> {
    let d = match doc {
        Some(b) => Doc::open(b),
        None => Doc::empty(),
    };
    let blobs: Vec<Vec<u8>> = updates
        .iter()
        .flatten()
        .map(|u| {
            limit(u.len(), guc::max_update_bytes(), "update");
            u.to_vec()
        })
        .collect();
    let t = Timer::start();
    d.doc
        .import_batch(&blobs)
        .or_fail(Code::Corrupt, "Loro batch import failed");
    crate::metrics::record_merge(blobs.iter().map(Vec::len).sum(), t);
    d.save()
}

/// Edit with JSON ops as `actor` (see patch.rs for the op language).
#[pg_extern(volatile)]
fn loro_patch(
    doc: Option<&[u8]>,
    ops: JsonB,
    actor: default!(&str, "'postgres'"),
    message: default!(Option<&str>, "NULL"),
    read_version: default!(Option<&[u8]>, "NULL"),
    on_stale: default!(Option<&str>, "'error'"),
) -> Vec<u8> {
    patch_inner(doc, &ops.0, actor, message, read_version, on_stale)
        .0
        .save()
}

fn patch_inner(
    doc: Option<&[u8]>,
    ops: &Value,
    actor: &str,
    message: Option<&str>,
    read_version: Option<&[u8]>,
    on_stale: Option<&str>,
) -> (Doc, serde_json::Map<String, Value>, VersionVector) {
    let mut d = match doc {
        Some(b) => Doc::open(b),
        None => Doc::empty(),
    };
    let before = d.version();
    let read = parse_read(&d, read_version);
    let created = crate::patch::run(&mut d, ops, actor, message);
    if let Some(read) = read {
        paths::enforce(&d, &read, &before, &OnStale::parse(on_stale));
    }
    // Only patch_ex needs a serialized delta. A bound write exports
    // its journal update separately against the actual OLD row.
    (d, created, before)
}

/// Like patch, but also returns the Loro update to broadcast and created node ids.
#[pg_extern(volatile)]
fn loro_patch_ex(
    doc: Option<&[u8]>,
    ops: JsonB,
    actor: default!(&str, "'postgres'"),
    message: default!(Option<&str>, "NULL"),
    read_version: default!(Option<&[u8]>, "NULL"),
    on_stale: default!(Option<&str>, "'error'"),
) -> TableIterator<
    'static,
    (
        name!(doc, Vec<u8>),
        name!(update, Vec<u8>),
        name!(created, JsonB),
        name!(version, Vec<u8>),
    ),
> {
    let (d, created, before) = patch_inner(doc, &ops.0, actor, message, read_version, on_stale);
    let update = d
        .doc
        .export(ExportMode::updates(&before))
        .or_fail(Code::Internal, "cannot export patch");
    let out = d.save();
    let v = Header::parse(&out).version().to_vec();
    TableIterator::once((out, update, JsonB(Value::Object(created)), v))
}

/// Merge two replicas of the same document (e.g. a fork back into its parent).
#[pg_extern(volatile)]
fn loro_merge(target: &[u8], source: &[u8]) -> Vec<u8> {
    let t = Doc::open(target);
    let s = Doc::open(source);
    let upd = s
        .doc
        .export(ExportMode::updates(&t.version()))
        .or_fail(Code::Internal, "cannot export source changes");
    if !upd.is_empty() {
        t.doc.import(&upd).or_fail(Code::Corrupt, "merge failed");
    }
    if !s.env.pending.is_empty() {
        t.doc
            .import(&s.env.pending)
            .or_fail(Code::Corrupt, "merge failed");
    }
    add(M::BranchMerges, 1);
    t.save()
}

/// Undo back to a version by appending inverse ops (history is preserved).
#[pg_extern(volatile)]
fn loro_revert(doc: &[u8], to_version: &[u8], actor: default!(&str, "'postgres'")) -> Vec<u8> {
    let mut d = Doc::open(doc);
    let f = to_frontiers(&d.doc, to_version);
    d.bind_actor(actor);
    d.doc
        .revert_to(&f)
        .or_fail(Code::State, "cannot revert to that version");
    add(M::Reverts, 1);
    d.doc
        .set_next_commit_message(&json!({"actor": actor, "message": "revert"}).to_string());
    d.save()
}

// ---------------------------------------------------------------- branching

#[pg_extern(volatile)]
fn loro_fork(doc: &[u8], at_version: default!(Option<&[u8]>, "NULL")) -> Vec<u8> {
    let d = Doc::open(doc);
    let (forked, base) = match at_version {
        None => (d.doc.fork(), d.doc.oplog_frontiers()),
        Some(v) => {
            let f = to_frontiers(&d.doc, v);
            (
                d.doc
                    .fork_at(&f)
                    .or_fail(Code::State, "cannot fork at that version"),
                f,
            )
        }
    };
    let env = Envelope {
        doc_id: crate::doc::new_doc_id(),
        parent_id: d.env.doc_id,
        fork_base: base.encode(),
        ..Default::default()
    };
    add(M::Forks, 1);
    // Actors are deliberately not inherited: each branch gets fresh peers, so the
    // same actor writing on parent and branch never reuses a peer concurrently.
    Doc { doc: forked, env }.save()
}

/// Changes on `branch` that `base` does not have, as a Loro update (a merge proposal).
#[pg_extern]
fn loro_branch_diff(base: &[u8], branch: &[u8]) -> Vec<u8> {
    let b = Doc::open(branch);
    let v = decode_vv(&cheap_version(base));
    b.doc
        .export(ExportMode::updates(&v))
        .or_fail(Code::Internal, "cannot export branch changes")
}

// ---------------------------------------------------------------- versions

// Header reads take a prefix of the value (`substring(doc FROM 1 FOR n)` in the SQL
// wrappers, a TOAST slice) and return NULL when it is too short; the wrappers then
// fall back to the `_full` variants. Raw Loro blobs always take the full path.

#[pg_extern(immutable, parallel_safe)]
fn loro_version_head(prefix: &[u8]) -> Option<Vec<u8>> {
    head_section(prefix, S_VERSION).map(<[u8]>::to_vec)
}

#[pg_extern(immutable, parallel_safe)]
fn loro_version_full(doc: &[u8]) -> Vec<u8> {
    cheap_version(doc)
}

#[pg_extern(immutable, parallel_safe)]
fn loro_frontiers_head(prefix: &[u8]) -> Option<Vec<u8>> {
    head_section(prefix, S_FRONTIERS).map(<[u8]>::to_vec)
}

#[pg_extern(immutable, parallel_safe)]
fn loro_frontiers_full(doc: &[u8]) -> Vec<u8> {
    if is_envelope(doc) {
        Header::parse(doc).frontiers().to_vec()
    } else {
        Doc::open(doc).doc.oplog_frontiers().encode()
    }
}

/// NULL for raw Loro blobs (no identity until stored through a binding or loro.from_loro).
#[pg_extern(immutable, parallel_safe)]
fn loro_doc_id_head(prefix: &[u8]) -> Option<Uuid> {
    head_ids(prefix).map(|(id, _)| uuid(id))
}

#[pg_extern(immutable, parallel_safe)]
fn loro_parent_id_head(prefix: &[u8]) -> Option<Uuid> {
    head_ids(prefix).and_then(|(_, p)| (p != [0; 16]).then(|| uuid(p)))
}

#[pg_extern(immutable, parallel_safe)]
fn loro_version_json(version: &[u8]) -> JsonB {
    JsonB(version_json(&decode_vv(version)))
}

#[pg_extern(immutable, parallel_safe)]
fn loro_frontiers_json(frontiers: &[u8]) -> JsonB {
    JsonB(frontiers_json(&decode_frontiers(frontiers)))
}

/// -1 a < b, 0 equal, 1 a > b, NULL concurrent.
#[pg_extern(immutable, parallel_safe)]
fn loro_version_cmp(a: &[u8], b: &[u8]) -> Option<i32> {
    let (a, b) = (decode_vv(a), decode_vv(b));
    a.partial_cmp(&b).map(|o| o as i32)
}

#[pg_extern(immutable, parallel_safe)]
fn loro_includes(doc: &[u8], version: &[u8]) -> bool {
    decode_vv(&cheap_version(doc)).includes_vv(&decode_vv(version))
}

// ---------------------------------------------------------------- reads

#[pg_extern(immutable, parallel_safe)]
fn loro_to_jsonb(doc: &[u8]) -> RawJsonb {
    Doc::read(doc, Doc::projection)
}

#[pg_extern(immutable, parallel_safe)]
fn loro_to_jsonb_at(doc: &[u8], version: &[u8]) -> RawJsonb {
    let d = Doc::open(doc);
    let f = to_frontiers(&d.doc, version);
    d.doc
        .checkout(&f)
        .or_fail(Code::State, "version is not in this document's history");
    d.projection()
}

/// Value at a path: `root/key`, `list/0`, `tree/<node-id>/field`.
#[pg_extern(immutable, parallel_safe)]
fn loro_get(doc: &[u8], path: &str) -> Option<JsonB> {
    Doc::read(doc, |d| get_path(&d.doc, path).map(JsonB))
}

fn get_path(d: &LoroDoc, path: &str) -> Option<Value> {
    use loro::ValueOrContainer;
    let _ = std::marker::PhantomData::<ValueOrContainer>;
    Some(d.get_by_str_path(path)?.get_deep_value().to_json_value())
}

/// JSONPath over the live document (RFC 9535 subset supported by Loro).
#[pg_extern(immutable, parallel_safe)]
fn loro_query(doc: &[u8], jsonpath: &str) -> SetOfIterator<'static, JsonB> {
    let d = Doc::open(doc);
    let rows: Vec<JsonB> = d
        .doc
        .jsonpath(jsonpath)
        .or_fail(Code::Invalid, "invalid JSONPath")
        .into_iter()
        .map(|v| JsonB(v.get_deep_value().to_json_value()))
        .collect();
    SetOfIterator::new(rows)
}

#[pg_extern(immutable, parallel_safe)]
fn loro_text(doc: &[u8], path: &str) -> Option<String> {
    let d = Doc::open(doc);
    match d.doc.get_by_str_path(path) {
        Some(loro::ValueOrContainer::Container(loro::Container::Text(t))) => Some(t.to_string()),
        None if !path.contains('/') => Some(d.doc.get_text(path).to_string()),
        _ => None,
    }
}

/// Rich text as a Quill-style delta: [{"insert": "...", "attributes": {...}}].
#[pg_extern(immutable, parallel_safe)]
fn loro_richtext(doc: &[u8], path: &str) -> Option<JsonB> {
    let d = Doc::open(doc);
    let t = match d.doc.get_by_str_path(path) {
        Some(loro::ValueOrContainer::Container(loro::Container::Text(t))) => t,
        None if !path.contains('/') => d.doc.get_text(path),
        _ => return None,
    };
    Some(JsonB(t.get_richtext_value().to_json_value()))
}

/// Size, history and memory facts about a document.
#[pg_extern(immutable, parallel_safe)]
fn loro_info(doc: &[u8]) -> JsonB {
    let d = Doc::open(doc);
    let m = d.doc.memory_stats();
    let roots: Vec<Value> = match d.doc.get_value() {
        loro::LoroValue::Map(m) => m.keys().map(|k| Value::String(k.to_string())).collect(),
        _ => vec![],
    };
    JsonB(json!({
        "doc_id": uuid(d.env.doc_id).to_string(),
        "parent_id": (d.env.parent_id != [0;16]).then(|| uuid(d.env.parent_id).to_string()),
        "bytes": doc.len(),
        "snapshot_bytes": d.env.snapshot.len(),
        "pending_bytes": d.env.pending.len(),
        "shallow": d.env.flags & FLAG_SHALLOW != 0,
        "changes": d.doc.len_changes(),
        "ops": d.doc.len_ops(),
        "peers": d.version().len(),
        "actors": d.env.actors.iter().map(|(a, p)| json!({"actor": a, "peer": p.to_string()})).collect::<Vec<_>>(),
        "version": version_json(&d.version()),
        "frontiers": frontiers_json(&d.doc.oplog_frontiers()),
        "fork_base": (!d.env.fork_base.is_empty()).then(|| frontiers_json(&decode_frontiers(&d.env.fork_base))),
        "folded_seq": d.env.folded_seq,
        "roots": roots,
        "memory": format!("{m:?}"),
    }))
}

// ---------------------------------------------------------------- sync & history

/// Everything integrated that a peer at `since` lacks (NULL/empty = full history).
#[pg_extern(immutable, parallel_safe)]
fn loro_diff(doc: &[u8], since: default!(Option<&[u8]>, "NULL")) -> Vec<u8> {
    let d = Doc::open(doc);
    let v = since.map(decode_vv).unwrap_or_default();
    if !d.env.fork_base.is_empty() || d.doc.is_shallow() {
        let sv = d.doc.shallow_since_vv().to_vv();
        if d.doc.is_shallow() && !v.includes_vv(&sv) {
            fail(
                Code::State,
                "peer is older than the compacted history: send it a snapshot (loro.export_snapshot)",
            );
        }
    }
    let out = d
        .doc
        .export(ExportMode::updates(&v))
        .or_fail(Code::Internal, "cannot export changes");
    add(M::SyncBytes, out.len() as u64);
    out
}

/// One round of sync: what the client lacks, and the server version so the client
/// can send what the server lacks.
#[pg_extern(immutable, parallel_safe)]
fn loro_sync(
    doc: &[u8],
    client_version: Option<&[u8]>,
) -> TableIterator<
    'static,
    (
        name!(update, Vec<u8>),
        name!(server_version, Vec<u8>),
        name!(snapshot_required, bool),
    ),
> {
    let t = Timer::start();
    let d = Doc::open(doc);
    let v = client_version.map(decode_vv).unwrap_or_default();
    let shallow_ok = !d.doc.is_shallow() || v.includes_vv(&d.doc.shallow_since_vv().to_vv());
    let update = if shallow_ok {
        d.doc.export(ExportMode::updates(&v))
    } else {
        d.doc.export(ExportMode::Snapshot)
    }
    .or_fail(Code::Internal, "cannot export changes");
    add(M::SyncBytes, update.len() as u64);
    t.done(crate::metrics::Phase::Sync, update.len());
    TableIterator::once((update, crate::doc::encode_vv(&d.version()), !shallow_ok))
}

#[pg_extern(immutable, parallel_safe)]
fn loro_export_snapshot(doc: &[u8]) -> Vec<u8> {
    if is_envelope(doc) {
        let h = Header::parse(doc);
        if h.pending().is_empty() {
            return h.snapshot().to_vec();
        }
    }
    Doc::open(doc)
        .doc
        .export(ExportMode::Snapshot)
        .or_fail(Code::Internal, "cannot export snapshot")
}

#[pg_extern(immutable, parallel_safe)]
fn loro_pending(doc: &[u8]) -> Option<Vec<u8>> {
    let h = Header::parse(doc);
    (!h.pending().is_empty()).then(|| h.pending().to_vec())
}

/// Change log: one row per Loro change, newest last, with the paths it wrote.
#[pg_extern(immutable, parallel_safe)]
fn loro_changes(
    doc: &[u8],
    since: default!(Option<&[u8]>, "NULL"),
) -> TableIterator<
    'static,
    (
        name!(peer, String),
        name!(actor, Option<String>),
        name!(counter, i32),
        name!(lamport, i64),
        name!(ts, i64),
        name!(message, Option<String>),
        name!(ops, i32),
        name!(deps, JsonB),
        name!(paths, Vec<String>),
    ),
> {
    let d = Doc::open(doc);
    let from = since.map(decode_vv).unwrap_or_default();
    let to = d.version();
    let shallow = d.doc.shallow_since_vv();
    let mut ids = Vec::new();
    for (peer, end) in to.iter() {
        let mut c = from.get(peer).copied().unwrap_or(0);
        if let Some(s) = shallow.get(peer) {
            c = c.max(*s);
        }
        while c < *end {
            match d.doc.get_change(loro::ID::new(*peer, c)) {
                Some(ch) => {
                    let next = ch.id.counter + ch.len as i32;
                    ids.push(ch);
                    c = next.max(c + 1);
                }
                None => break,
            }
        }
    }
    ids.sort_by_key(|c| (c.lamport, c.id.peer));
    let rows: Vec<_> = ids
        .into_iter()
        .map(|ch| {
            let start = ch
                .id
                .counter
                .max(from.get(&ch.id.peer).copied().unwrap_or(0));
            let paths: Vec<String> = d
                .doc
                .try_get_changed_containers_in(
                    loro::ID::new(ch.id.peer, start),
                    (ch.id.counter + ch.len as i32 - start) as usize,
                )
                .map(|s| {
                    let mut v: Vec<String> = s.iter().map(|c| paths::render(&d.doc, c)).collect();
                    v.sort();
                    v
                })
                .unwrap_or_default();
            let (actor, message) = parse_message(ch.message.as_deref(), &d.env, ch.id.peer);
            (
                ch.id.peer.to_string(),
                actor,
                ch.id.counter,
                ch.lamport as i64,
                ch.timestamp,
                message,
                ch.len as i32,
                JsonB(frontiers_json(&ch.deps)),
                paths,
            )
        })
        .collect();
    TableIterator::new(rows)
}

fn parse_message(msg: Option<&str>, env: &Envelope, peer: u64) -> (Option<String>, Option<String>) {
    let actor_from_map = env.actor_of(peer).map(str::to_string);
    match msg {
        Some(m) => match serde_json::from_str::<Value>(m) {
            Ok(Value::Object(o)) if o.contains_key("actor") => (
                o.get("actor")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or(actor_from_map),
                o.get("message").and_then(Value::as_str).map(str::to_string),
            ),
            _ => (actor_from_map, Some(m.to_string())),
        },
        None => (actor_from_map, None),
    }
}

/// Paths written after `since`, optionally only by changes not in `since`.
#[pg_extern(immutable, parallel_safe)]
fn loro_changed_paths(doc: &[u8], since: &[u8]) -> SetOfIterator<'static, String> {
    let d = Doc::open(doc);
    let from = parse_read(&d, Some(since)).unwrap();
    SetOfIterator::new(
        paths::changed_paths(&d.doc, &from, &d.version())
            .into_iter()
            .collect::<Vec<_>>(),
    )
}

/// Preview: paths an update would write that changed after `read_version` (stale).
#[pg_extern(immutable, parallel_safe)]
fn loro_stale_paths(
    doc: &[u8],
    read_version: &[u8],
    update: &[u8],
) -> SetOfIterator<'static, String> {
    let d = Doc::open(doc);
    let read = read_version_or_skip(&d, Some(read_version)).unwrap();
    let before = d.version();
    d.import_update(update);
    SetOfIterator::new(
        paths::stale_paths(&d.doc, &read, &before, &d.version())
            .into_iter()
            .collect::<Vec<_>>(),
    )
}

// ---------------------------------------------------------------- trees

/// Movable tree as rows, depth-first in sibling order (blocks, canvas frames, outlines).
#[pg_extern(immutable, parallel_safe)]
fn loro_tree(
    doc: &[u8],
    tree: &str,
) -> TableIterator<
    'static,
    (
        name!(id, String),
        name!(parent, Option<String>),
        name!(depth, i32),
        name!(ordinal, i32),
        name!(fractional_index, Option<String>),
        name!(meta, JsonB),
    ),
> {
    let d = Doc::open(doc);
    let t = d.doc.get_tree(tree);
    let mut rows = Vec::new();
    fn walk(
        t: &loro::LoroTree,
        parent: loro::TreeParentId,
        depth: i32,
        rows: &mut Vec<(String, Option<String>, i32, i32, Option<String>, JsonB)>,
    ) {
        let kids = t.children(parent).unwrap_or_default();
        for (i, n) in kids.into_iter().enumerate() {
            let meta = t
                .get_meta(n)
                .map(|m| m.get_deep_value().to_json_value())
                .unwrap_or(Value::Null);
            rows.push((
                n.to_string(),
                match parent {
                    loro::TreeParentId::Node(p) => Some(p.to_string()),
                    _ => None,
                },
                depth,
                i as i32,
                t.fractional_index(n),
                JsonB(meta),
            ));
            walk(t, loro::TreeParentId::Node(n), depth + 1, rows);
        }
    }
    walk(&t, loro::TreeParentId::Root, 0, &mut rows);
    TableIterator::new(rows)
}

// ---------------------------------------------------------------- compaction

/// Drop history before `keep_from` (default: now), keeping state and later history.
/// Peers older than the new shallow root must resync from a snapshot.
#[pg_extern(volatile)]
fn loro_compact(doc: &[u8], keep_from: default!(Option<&[u8]>, "NULL")) -> Vec<u8> {
    let d = Doc::open(doc);
    let f = match keep_from {
        Some(v) => to_frontiers(&d.doc, v),
        None => d.doc.oplog_frontiers(),
    };
    compact_doc(d, &f, doc.len())
}

/// Rebuild the change store: same history, state, version and identity, packed blocks.
#[pg_extern(volatile, parallel_safe)]
fn loro_repack(doc: &[u8]) -> Vec<u8> {
    let t = Timer::start();
    let out = Doc::open(doc).repacked().save();
    add(
        M::CompactionSaved,
        doc.len().saturating_sub(out.len()) as u64,
    );
    t.done(crate::metrics::Phase::Compact, out.len());
    out
}

/// Keep only history newer than `keep` (e.g. interval '7 days').
#[pg_extern(volatile)]
fn loro_compact_older_than(doc: &[u8], cutoff_epoch: i64) -> Vec<u8> {
    let d = Doc::open(doc);
    let f = frontiers_before(&d.doc, cutoff_epoch);
    if f.is_empty() {
        return doc.to_vec();
    }
    compact_doc(d, &f, doc.len())
}

pub fn frontiers_before(d: &LoroDoc, cutoff: i64) -> Frontiers {
    // Per peer, the prefix of changes older than the cutoff. History in the causal
    // past of the resulting frontiers is dropped; anything concurrent is kept.
    let vv = d.oplog_vv();
    let shallow = d.shallow_since_vv();
    let mut keep = VersionVector::default();
    for (peer, end) in vv.iter() {
        let mut c = shallow.get(peer).copied().unwrap_or(0);
        while c < *end {
            match d.get_change(loro::ID::new(*peer, c)) {
                Some(ch) if ch.timestamp < cutoff => c = ch.id.counter + ch.len as i32,
                _ => break,
            }
        }
        if c > shallow.get(peer).copied().unwrap_or(0) {
            keep.insert(*peer, c);
        }
    }
    if keep.is_empty() {
        return Frontiers::default();
    }
    d.vv_to_frontiers(&keep)
}

pub fn compact_doc(d: Doc, f: &Frontiers, before_len: usize) -> Vec<u8> {
    let t = Timer::start();
    let shallow = d
        .doc
        .export(ExportMode::ShallowSnapshot(std::borrow::Cow::Borrowed(f)))
        .or_fail(Code::State, "cannot compact at that version");
    let nd = crate::doc::Doc {
        doc: {
            let x = LoroDoc::new();
            x.import(&shallow)
                .or_fail(Code::Internal, "cannot reload compacted document");
            if !d.env.pending.is_empty() {
                let _ = x.import(&d.env.pending);
            }
            x
        },
        env: d.env.clone(),
    };
    let out = nd.save();
    add(
        M::CompactionSaved,
        before_len.saturating_sub(out.len()) as u64,
    );
    t.done(crate::metrics::Phase::Compact, out.len());
    out
}

/// Raw Loro shallow snapshot for clients (state + history since `keep_from`).
#[pg_extern(immutable, parallel_safe)]
fn loro_export_shallow(doc: &[u8], keep_from: default!(Option<&[u8]>, "NULL")) -> Vec<u8> {
    let d = Doc::open(doc);
    let f = match keep_from {
        Some(v) => to_frontiers(&d.doc, v),
        None => d.doc.oplog_frontiers(),
    };
    d.doc
        .export(ExportMode::ShallowSnapshot(std::borrow::Cow::Borrowed(&f)))
        .or_fail(Code::State, "cannot export shallow snapshot")
}

// ---------------------------------------------------------------- validation

/// Root containers written after `since` (for allow-lists in bindings and policies).
#[pg_extern(immutable, parallel_safe)]
fn loro_changed_roots(doc: &[u8], since: &[u8]) -> Vec<String> {
    let d = Doc::open(doc);
    let from = decode_vv(since);
    roots_changed(&d.doc, &from, &d.version())
}

pub fn roots_changed(d: &LoroDoc, from: &VersionVector, to: &VersionVector) -> Vec<String> {
    let mut out: Vec<String> = paths::changed_containers(d, from, to)
        .iter()
        .map(|c| {
            let p = paths::render(d, c);
            p.split('/').next().unwrap_or("").to_string()
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

#[pg_extern(immutable, parallel_safe)]
fn loro_is_document(value: &[u8]) -> bool {
    is_envelope(value)
}

#[pg_extern(immutable, parallel_safe)]
fn loro_status() -> JsonB {
    JsonB(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "loro": "1.21.1",
        "preloaded": crate::metrics::shared(),
        "max_document_bytes": guc::max_doc_bytes(),
        "max_update_bytes": guc::max_update_bytes(),
        "max_pending_bytes": guc::max_pending_bytes(),
        "max_projection_bytes": guc::max_projection_bytes(),
        "memory_budget_bytes": guc::memory_budget(),
        "decode_cache_bytes": guc::decode_cache_bytes(),
        "incremental_projection": guc::INCREMENTAL_PROJECTION.get(),
        "worker_enabled": guc::WORKER_ENABLED.get(),
    }))
}
