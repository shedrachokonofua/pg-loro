//! Container paths, changed-path queries and stale-read detection.
//!
//! A path is the container's location rendered as `root/key/3/<tree-node>/key`.
//! Staleness is container granular: an edit is stale when a container it writes
//! was also written by someone else after the writer's read version, or no longer
//! exists. Different keys of one map, or different blocks of a tree each holding
//! their own text, are independent; two edits to one text container are not.
use crate::doc::Doc;
use crate::error::{Code, fail_detail};
use crate::metrics::{M, add};
use loro::{ContainerID, ContainerTrait, ID, Index, LoroDoc, VersionVector};
use std::collections::BTreeSet;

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
        if *end > start {
            if let Ok(set) =
                doc.try_get_changed_containers_in(ID::new(*peer, start), (*end - start) as usize)
            {
                for c in set {
                    if !out.contains(&c) {
                        out.push(c);
                    }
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

/// Paths both written by the caller's change (before → after) and by others since `read`.
pub fn stale_paths(
    doc: &LoroDoc,
    read: &VersionVector,
    before: &VersionVector,
    after: &VersionVector,
) -> BTreeSet<String> {
    add(M::StaleChecks, 1);
    if read.includes_vv(before) {
        return BTreeSet::new();
    }
    let theirs = changed_containers(doc, read, before);
    let ours = changed_containers(doc, before, after);
    let mut out = BTreeSet::new();
    for c in &ours {
        let deleted = !doc.has_container(c)
            || matches!(doc.get_container(c.clone()), Some(h) if h.is_deleted());
        if deleted || theirs.contains(c) {
            out.insert(render(doc, c));
        }
    }
    out
}

pub enum OnStale {
    Merge,
    Error,
}

impl OnStale {
    pub fn parse(s: Option<&str>) -> OnStale {
        match s.unwrap_or("error") {
            "merge" => OnStale::Merge,
            "error" => OnStale::Error,
            other => crate::error::fail(
                Code::Invalid,
                &format!("on_stale must be 'error' or 'merge', not '{other}'"),
            ),
        }
    }
}

/// Raise 40001 if the caller's change overlaps writes it had not read.
pub fn enforce(d: &Doc, read: &VersionVector, before: &VersionVector, on_stale: &OnStale) {
    if matches!(on_stale, OnStale::Merge) {
        return;
    }
    let after = d.version();
    let stale = stale_paths(&d.doc, read, before, &after);
    if !stale.is_empty() {
        add(M::StaleRejections, 1);
        let list = stale.into_iter().collect::<Vec<_>>().join(", ");
        let detail = if crate::guc::STALE_CONTEXT.get() {
            format!("stale paths: {list}")
        } else {
            String::new()
        };
        fail_detail(
            Code::Stale,
            "edit is based on a stale read: re-read the document and retry",
            &detail,
        );
    }
}
