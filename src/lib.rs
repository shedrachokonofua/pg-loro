//! Trusted-input interoperability prototype. No shared backend state.
use loro::{EncodedBlobMode, ExportMode, LoroDoc, MemoryBudget, ToJson, VersionVector};
use pgrx::JsonB;
use pgrx::prelude::*;
pgrx::pg_module_magic!();

const MIB: usize = 1024 * 1024;
const SNAP: usize = 4 * MIB;
const UPDATE: usize = 256 * 1024;
const VECTOR: usize = 64 * 1024;

fn limit(n: usize, max: usize) {
    if n > max {
        error!("pg_loro size limit exceeded");
    }
}

fn import(d: &LoroDoc, b: &[u8], mode: EncodedBlobMode) {
    let meta =
        LoroDoc::decode_import_blob_meta(b, true).unwrap_or_else(|_| error!("invalid Loro blob"));
    if meta.mode != mode {
        error!("unexpected Loro blob kind");
    }
    d.import(b).unwrap_or_else(|_| error!("Loro import failed"));
    d.try_reclaim_to_budget()
        .unwrap_or_else(|_| error!("Loro memory budget exceeded"));
}

fn restore(s: &[u8]) -> LoroDoc {
    limit(s.len(), SNAP);
    let d = LoroDoc::new();
    d.set_memory_budget(MemoryBudget {
        max_doc_bytes: Some(64 * MIB),
        max_import_blob_bytes: Some(SNAP),
        max_pending_bytes: Some(MIB),
        ..Default::default()
    });
    import(&d, s, EncodedBlobMode::Snapshot);
    d
}

fn vv(d: &LoroDoc) -> Vec<u8> {
    let v = d.oplog_vv().encode();
    limit(v.len(), VECTOR);
    v
}

fn projection(d: &LoroDoc) -> JsonB {
    let j = d.get_deep_value().to_json_value();
    limit(
        serde_json::to_vec(&j)
            .unwrap_or_else(|_| error!("Loro projection failed"))
            .len(),
        SNAP,
    );
    JsonB(j)
}

#[pg_extern]
fn loro_version(snapshot: &[u8]) -> Vec<u8> {
    vv(&restore(snapshot))
}

#[pg_extern]
fn loro_json(snapshot: &[u8]) -> JsonB {
    projection(&restore(snapshot))
}

#[pg_extern]
fn loro_diff(snapshot: &[u8], since: &[u8]) -> Vec<u8> {
    limit(since.len(), VECTOR);
    let d = restore(snapshot);
    let v = VersionVector::decode(since).unwrap_or_else(|_| error!("invalid Loro version"));
    if !d.oplog_vv().includes_vv(&v) {
        error!("version outside checkpoint history");
    }
    let b = d
        .export(ExportMode::updates(&v))
        .unwrap_or_else(|_| error!("cannot export Loro changes"));
    limit(b.len(), UPDATE);
    b
}

// All four values describe the same document. An empty pending buffer clears old dependencies.
#[pg_extern]
fn loro_apply(
    snapshot: &[u8],
    pending: &[u8],
    delta: &[u8],
) -> TableIterator<
    'static,
    (
        name!(next_snapshot, Vec<u8>),
        name!(next_pending, Vec<u8>),
        name!(version_vector, Vec<u8>),
        name!(data, JsonB),
    ),
> {
    limit(pending.len(), MIB);
    limit(delta.len(), UPDATE);
    let d = restore(snapshot);
    if !pending.is_empty() {
        import(&d, pending, EncodedBlobMode::Updates);
    }
    import(&d, delta, EncodedBlobMode::Updates);
    let s = d
        .export(ExportMode::Snapshot)
        .unwrap_or_else(|_| error!("cannot encode Loro snapshot"));
    let p = d
        .export_pending_updates()
        .unwrap_or_else(|_| error!("cannot encode pending updates"))
        .unwrap_or_default();
    limit(s.len(), SNAP);
    limit(p.len(), MIB);
    TableIterator::once((s, p, vv(&d), projection(&d)))
}
