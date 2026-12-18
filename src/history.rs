use loro::{
    ContainerID, ContainerTrait, ID, Index, JsonMapOp, JsonOpContent, JsonTreeOp, LoroDoc,
    VersionVector,
};
use std::collections::{BTreeSet, HashMap};
pub fn render(doc: &LoroDoc, cid: &ContainerID) -> String {
    match doc.get_path_to_container(cid) {
        Some(p) if !p.is_empty() => p
            .iter()
            .map(|(_, idx)| match idx {
                // Same id format as loro.tree() and Loro JS (counter@peer).
                Index::Node(t) => t.to_string(),
                Index::Key(k) => k.to_string(),
                Index::Seq(n) => n.to_string(),
            })
            .collect::<Vec<_>>()
            .join("/"),
        _ => match cid {
            ContainerID::Root { name, .. } => name.to_string(),
            other => other.to_string(),
        },
    }
}

/// Containers written by ops in (from, to].
pub fn changed_containers(
    doc: &LoroDoc,
    from: &VersionVector,
    to: &VersionVector,
) -> Vec<ContainerID> {
    let shallow = doc.shallow_since_vv();
    let mut out: Vec<ContainerID> = Vec::new();
    for (peer, end) in to.iter() {
        let mut start = from.get(peer).copied().unwrap_or(0);
        // History before a shallow root is gone; only report what is still known.
        if let Some(s) = shallow.get(peer) {
            start = start.max(*s);
        }
        if *end > start
            && let Ok(set) =
                doc.try_get_changed_containers_in(ID::new(*peer, start), (*end - start) as usize)
        {
            for c in set {
                if !out.contains(&c) {
                    out.push(c);
                }
            }
        }
    }
    out
}

pub fn changed_paths(doc: &LoroDoc, from: &VersionVector, to: &VersionVector) -> BTreeSet<String> {
    changed_containers(doc, from, to)
        .iter()
        .map(|c| render(doc, c))
        .collect()
}

/// What a span of history wrote, at conflict granularity: per container, the map keys or
/// tree nodes written, or `None` when the whole container counts (text, lists, counters).
type Written = HashMap<ContainerID, Option<BTreeSet<String>>>;

/// Containers, and within maps and trees the keys and nodes, written by ops in (from, to].
/// Falls back to whole containers if the span cannot be exported as JSON ops.
fn written(doc: &LoroDoc, from: &VersionVector, to: &VersionVector) -> Written {
    // History before a shallow root is gone; start the span at the root.
    let mut start = from.clone();
    for (peer, c) in doc.shallow_since_vv().iter() {
        if start.get(peer).copied().unwrap_or(0) < *c {
            start.insert(*peer, *c);
        }
    }
    let mut out = Written::new();
    let Ok(json) = doc.export_json_updates_without_peer_compression(&start, to) else {
        for c in changed_containers(doc, from, to) {
            out.insert(c, None);
        }
        return out;
    };
    for op in json.changes.iter().flat_map(|c| c.ops.iter()) {
        let unit = match &op.content {
            JsonOpContent::Map(JsonMapOp::Insert { key, .. } | JsonMapOp::Delete { key }) => {
                Some(key.clone())
            }
            JsonOpContent::Tree(
                JsonTreeOp::Create { target, .. }
                | JsonTreeOp::Move { target, .. }
                | JsonTreeOp::Delete { target },
            ) => Some(target.to_string()),
            _ => None,
        };
        let slot = out
            .entry(op.container.clone())
            .or_insert_with(|| Some(BTreeSet::new()));
        match (slot.as_mut(), unit) {
            (Some(set), Some(u)) => {
                set.insert(u);
            }
            (_, None) => *slot = None,
            (None, Some(_)) => {}
        }
    }
    out
}

/// Paths both written by the caller's change (before → after) and by others since `read`.
/// Maps conflict per key and trees per node (`path/key`, `path/<counter@peer>`); other
/// containers conflict as a whole. Writing into a container deleted since `read` conflicts.
pub fn stale_paths(
    doc: &LoroDoc,
    read: &VersionVector,
    before: &VersionVector,
    after: &VersionVector,
) -> BTreeSet<String> {
    if read.includes_vv(before) {
        return BTreeSet::new();
    }
    let theirs = written(doc, read, before);
    let ours = written(doc, before, after);
    let mut out = BTreeSet::new();
    for (c, our_units) in &ours {
        let deleted = !doc.has_container(c)
            || matches!(doc.get_container(c.clone()), Some(h) if h.is_deleted());
        if deleted {
            out.insert(render(doc, c));
            continue;
        }
        match (our_units, theirs.get(c)) {
            (_, None) => {}
            (None, Some(_)) | (Some(_), Some(None)) => {
                out.insert(render(doc, c));
            }
            (Some(a), Some(Some(b))) => {
                let base = render(doc, c);
                for k in crate::decision::overlap(a.iter(), b.iter()) {
                    out.insert(format!("{base}/{k}"));
                }
            }
        }
    }
    out
}

/// Read tokens are version vectors with exclusive counters. The same bytes
/// can decode as inclusive frontier IDs once the next operation arrives.
/// Decoding must never depend on the current document's history.
pub fn decode_version(bytes: &[u8]) -> loro::LoroResult<VersionVector> {
    if bytes.is_empty() {
        return Ok(VersionVector::default());
    }
    VersionVector::decode(bytes)
}

/// Canonical version vector bytes: Loro encodes in hash-map order, so equal versions can
/// differ byte-wise. Rebuilding from sorted entries makes `=` on versions meaningful.
pub fn encode_vv(vv: &VersionVector) -> Vec<u8> {
    let mut e: Vec<(u64, i32)> = vv.iter().map(|(p, c)| (*p, *c)).collect();
    e.sort_unstable();
    let mut canon = VersionVector::default();
    for (p, c) in e {
        canon.insert(p, c);
    }
    canon.encode()
}

/// Used both for journal acknowledgement and retained-history checks.
pub fn covers(version: &VersionVector, required: &VersionVector) -> bool {
    version.includes_vv(required)
}

pub fn retained(doc: &LoroDoc, read: &VersionVector) -> bool {
    !doc.is_shallow() || covers(read, &doc.shallow_since_vv().to_vv())
}

/// Checkpoint both integrated and dependency-blocked operations together.
pub fn checkpoint(
    doc: &LoroDoc,
    env: &mut crate::envelope::Envelope,
) -> Result<(), loro::LoroEncodeError> {
    doc.commit();
    env.snapshot = doc.export(loro::ExportMode::Snapshot)?;
    env.pending = doc.export_pending_updates()?.unwrap_or_default();
    env.version = encode_vv(&doc.oplog_vv());
    env.frontiers = doc.oplog_frontiers().encode();
    env.flags = if doc.is_shallow() {
        crate::envelope::FLAG_SHALLOW
    } else {
        0
    };
    Ok(())
}
