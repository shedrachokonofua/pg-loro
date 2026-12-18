//! Container paths, changed-path queries and stale-read detection.
//!
//! A path is the container's location rendered as `root/key/3/<tree-node>/key`.
//! Staleness is container granular: an edit is stale when a container it writes
//! was also written by someone else after the writer's read version, or no longer
//! exists. Different keys of one map, or different blocks of a tree each holding
//! their own text, are independent; two edits to one text container are not.
use crate::doc::Doc;
use crate::error::{Code, fail_detail};
pub use crate::history::*;
use crate::metrics::{M, add};
use loro::VersionVector;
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
    if !retained(&d.doc, read) {
        crate::error::fail(
            Code::State,
            "read predates retained history; refresh the document",
        );
    }
    let after = d.version();
    add(M::StaleChecks, 1);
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
