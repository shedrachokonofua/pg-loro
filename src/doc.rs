//! Opening and saving documents with bounded resources.
use crate::envelope::{Envelope, FLAG_SHALLOW, Header, is_envelope};
use crate::error::{Code, OrFail, fail};
use crate::guc;
use crate::metrics;
use loro::{EncodedBlobMode, ExportMode, Frontiers, LoroDoc, MemoryBudget, ToJson, VersionVector};

pub fn limit(n: usize, max: usize, what: &str) {
    if n > max {
        fail(
            Code::Limit,
            &format!("{what} is {n} bytes, over the {max} byte limit"),
        );
    }
}

/// A decoded working document plus the envelope metadata it came from.
pub struct Doc {
    pub doc: LoroDoc,
    pub env: Envelope,
}

fn budgeted() -> LoroDoc {
    let d = LoroDoc::new();
    d.set_memory_budget(MemoryBudget {
        max_doc_bytes: Some(guc::memory_budget()),
        max_import_blob_bytes: Some(guc::max_doc_bytes()),
        max_pending_bytes: Some(guc::max_pending_bytes()),
        ..Default::default()
    });
    d.set_record_timestamp(true);
    // Roots always exist in Loro; hide empty ones so projections only show real content.
    d.set_hide_empty_root_containers(true);
    d
}

fn meta(b: &[u8]) -> loro::ImportBlobMetadata {
    LoroDoc::decode_import_blob_meta(b, true).or_fail(Code::Corrupt, "invalid Loro blob")
}

fn import(d: &LoroDoc, b: &[u8]) {
    d.import(b).or_fail(Code::Corrupt, "Loro import failed");
    reclaim(d);
}

fn reclaim(d: &LoroDoc) {
    if d.try_reclaim_to_budget().is_err() {
        fail(
            Code::Limit,
            &format!(
                "document exceeds pg_loro.memory_budget ({} bytes)",
                guc::memory_budget()
            ),
        );
    }
}

pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    if getrandom::fill(&mut b).is_err() {
        fail(Code::Internal, "OS random source unavailable");
    }
    b
}

pub fn new_doc_id() -> [u8; 16] {
    let mut b = random_bytes::<16>();
    b[6] = (b[6] & 0x0f) | 0x40; // UUIDv4
    b[8] = (b[8] & 0x3f) | 0x80;
    b
}

pub fn random_peer() -> u64 {
    // Loro reserves u64::MAX; keep peers inside JS-safe ranges is not required (they are strings).
    loop {
        let p = u64::from_le_bytes(random_bytes::<8>());
        if p != u64::MAX && p != 0 {
            return p;
        }
    }
}

impl Doc {
    pub fn empty() -> Doc {
        Doc {
            doc: budgeted(),
            env: Envelope {
                doc_id: new_doc_id(),
                ..Default::default()
            },
        }
    }

    /// Open an envelope or a raw Loro snapshot / update blob.
    pub fn open(b: &[u8]) -> Doc {
        limit(b.len(), guc::max_doc_bytes(), "document");
        let t = metrics::Timer::start();
        let out = if is_envelope(b) {
            let env = Envelope::decode(b);
            let doc = budgeted();
            if !env.snapshot.is_empty() {
                let m = meta(&env.snapshot);
                if !matches!(
                    m.mode,
                    EncodedBlobMode::Snapshot | EncodedBlobMode::ShallowSnapshot
                ) {
                    fail(Code::Corrupt, "envelope snapshot is not a Loro snapshot");
                }
                import(&doc, &env.snapshot);
            }
            if !env.pending.is_empty() {
                import(&doc, &env.pending);
            }
            Doc { doc, env }
        } else {
            let mut d = Doc::empty();
            meta(b);
            import(&d.doc, b);
            d.env.flags = if d.doc.is_shallow() { FLAG_SHALLOW } else { 0 };
            d
        };
        metrics::record_open(b.len(), t);
        out
    }

    pub fn import_update(&self, update: &[u8]) -> loro::ImportStatus {
        limit(update.len(), guc::max_update_bytes(), "update");
        let m = meta(update);
        if !matches!(
            m.mode,
            EncodedBlobMode::Updates
                | EncodedBlobMode::Snapshot
                | EncodedBlobMode::ShallowSnapshot
                | EncodedBlobMode::OutdatedRle
                | EncodedBlobMode::OutdatedSnapshot
        ) {
            fail(Code::Corrupt, "unsupported Loro blob kind");
        }
        let t = metrics::Timer::start();
        let st = self
            .doc
            .import(update)
            .or_fail(Code::Corrupt, "Loro import failed");
        reclaim(&self.doc);
        metrics::record_merge(update.len(), t);
        st
    }

    pub fn version(&self) -> VersionVector {
        self.doc.oplog_vv()
    }

    /// Serialize back into an envelope, enforcing size limits.
    pub fn save(mut self) -> Vec<u8> {
        let t = metrics::Timer::start();
        self.doc.commit();
        let shallow = self.doc.is_shallow();
        let snapshot = self
            .doc
            .export(ExportMode::Snapshot)
            .or_fail(Code::Internal, "cannot encode Loro snapshot");
        let pending = self
            .doc
            .export_pending_updates()
            .or_fail(Code::Internal, "cannot encode pending updates")
            .unwrap_or_default();
        limit(pending.len(), guc::max_pending_bytes(), "pending updates");
        self.env.snapshot = snapshot;
        self.env.pending = pending;
        self.env.version = encode_vv(&self.doc.oplog_vv());
        self.env.frontiers = self.doc.oplog_frontiers().encode();
        self.env.flags = if shallow { FLAG_SHALLOW } else { 0 };
        limit(
            self.env.version.len(),
            guc::max_version_bytes(),
            "version vector",
        );
        let out = self.env.encode();
        limit(out.len(), guc::max_doc_bytes(), "document");
        metrics::record_save(out.len(), t);
        out
    }

    pub fn projection(&self) -> serde_json::Value {
        let t = metrics::Timer::start();
        let j = self.doc.get_deep_value().to_json_value();
        let n = serde_json::to_vec(&j)
            .or_fail(Code::Internal, "cannot serialize projection")
            .len();
        limit(n, guc::max_projection_bytes(), "JSON projection");
        metrics::record_projection(n, t);
        j
    }

    /// Server-side writer peer for an actor. Stable per (document lineage, actor) so
    /// that repeated agent writes do not grow the version vector with one peer per call.
    /// Safe because writes happen against a state containing all of that peer's ops.
    pub fn bind_actor(&mut self, actor: &str) {
        if actor.is_empty() || actor.len() > 200 {
            fail(Code::Invalid, "actor must be 1..200 bytes");
        }
        let peer = match self.env.actor_peer(actor) {
            Some(p) => p,
            None => {
                if self.env.actors.len() >= guc::max_actors() {
                    fail(
                        Code::Limit,
                        &format!(
                            "document has {} server actors (pg_loro.max_actors)",
                            self.env.actors.len()
                        ),
                    );
                }
                let p = random_peer();
                self.env.actors.push((actor.to_string(), p));
                p
            }
        };
        self.doc
            .set_peer_id(peer)
            .or_fail(Code::Internal, "cannot set Loro peer");
    }
}

pub fn decode_vv(b: &[u8]) -> VersionVector {
    limit(b.len(), guc::max_version_bytes(), "version vector");
    if b.is_empty() {
        return VersionVector::default();
    }
    VersionVector::decode(b).or_fail(Code::Corrupt, "invalid Loro version vector")
}

pub fn decode_frontiers(b: &[u8]) -> Frontiers {
    limit(b.len(), guc::max_version_bytes(), "frontiers");
    if b.is_empty() {
        return Frontiers::default();
    }
    Frontiers::decode(b).or_fail(Code::Corrupt, "invalid Loro frontiers")
}

/// Version vector without decoding the document, for envelopes; decodes raw blobs.
pub fn cheap_version(b: &[u8]) -> Vec<u8> {
    if is_envelope(b) {
        Header::parse(b).version().to_vec()
    } else {
        encode_vv(&Doc::open(b).version())
    }
}

/// Accept a version vector *or* frontiers wherever a version is asked for.
pub fn to_frontiers(d: &LoroDoc, version: &[u8]) -> Frontiers {
    if let Ok(f) = Frontiers::decode(version) {
        if d.frontiers_to_vv(&f).is_some() {
            return f;
        }
    }
    let vv = decode_vv(version);
    d.vv_to_frontiers(&vv)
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
