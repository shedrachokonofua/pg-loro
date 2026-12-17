//! Opening and saving documents with bounded resources.
use crate::envelope::{Envelope, FLAG_SHALLOW, Header, is_envelope};
use crate::error::{Code, OrFail, fail};
use crate::guc;
use crate::metrics;
use loro::{EncodedBlobMode, ExportMode, Frontiers, LoroDoc, MemoryBudget, VersionVector};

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
    configure(&d);
    d
}

/// The settings every pg_loro document runs with, whatever created it (decode, fork,
/// compaction): a document handed out by the decode cache must behave like a decoded one.
fn configure(d: &LoroDoc) {
    d.set_memory_budget(MemoryBudget {
        max_doc_bytes: Some(guc::memory_budget()),
        max_import_blob_bytes: Some(guc::max_doc_bytes()),
        max_pending_bytes: Some(guc::max_pending_bytes()),
        ..Default::default()
    });
    d.set_record_timestamp(true);
    // Roots always exist in Loro; hide empty ones so projections only show real content.
    d.set_hide_empty_root_containers(true);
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

thread_local! {
    /// The last document this backend saved or finished reading, with its exact envelope
    /// bytes. `Doc::open` of the same bytes takes it instead of decoding: the state is a
    /// function of the bytes, so a hit is valid whatever happened in between (other
    /// writers, rollbacks). One entry; `open` takes it out, so it is never shared.
    static CACHE: std::cell::RefCell<Option<(Vec<u8>, Doc)>> = const { std::cell::RefCell::new(None) };
}

fn take_cached(b: &[u8]) -> Option<Doc> {
    CACHE.with(|c| {
        let mut c = c.borrow_mut();
        if guc::decode_cache_bytes() == 0 {
            // Disabled since the entry was stored: free it.
            *c = None;
            return None;
        }
        match c.as_ref() {
            Some((k, _)) if k.as_slice() == b => c.take().map(|(_, d)| d),
            _ => None,
        }
    })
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
        if let Some(d) = take_cached(b) {
            metrics::add(metrics::M::DocCacheHits, 1);
            return d;
        }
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

    /// The same document (history, state, pending updates, envelope) with its change store
    /// rebuilt. Each write to a freshly decoded document adds its change as a new block of
    /// the change store; importing all updates into a new document packs them into full
    /// blocks, which makes the snapshot smaller and faster to decode and export.
    pub fn repacked(self) -> Doc {
        let mode = if self.doc.is_shallow() {
            ExportMode::ShallowSnapshot(std::borrow::Cow::Owned(self.doc.shallow_since_frontiers()))
        } else {
            ExportMode::all_updates()
        };
        let bytes = self
            .doc
            .export(mode)
            .or_fail(Code::Internal, "cannot export document history");
        let doc = budgeted();
        import(&doc, &bytes);
        if !self.env.pending.is_empty() {
            import(&doc, &self.env.pending);
        }
        Doc { doc, env: self.env }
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
        if out.len() <= guc::decode_cache_bytes() {
            self.keep(out.clone());
        }
        out
    }

    /// Keep this decoded document for the next `open` of exactly these bytes in this
    /// backend: the binding trigger right after a write, or the next write to the same row.
    /// Only documents up to `pg_loro.decode_cache_size` are kept, so a backend holds at
    /// most one decoded document of bounded size between calls; a new entry replaces
    /// (and frees) the previous one.
    pub fn keep(self, bytes: Vec<u8>) {
        if is_envelope(&bytes) && bytes.len() <= guc::decode_cache_bytes() {
            configure(&self.doc);
            CACHE.with(|c| *c.borrow_mut() = Some((bytes, self)));
        }
    }

    /// The document as jsonb, built from JSON text in one pass. The size limit applies to
    /// the text before PostgreSQL parses it.
    pub fn projection(&self) -> crate::projection::RawJsonb {
        let t = metrics::Timer::start();
        let text = crate::projection::json_text(&self.doc.get_deep_value());
        limit(text.len(), guc::max_projection_bytes(), "JSON projection");
        metrics::record_projection(text.len(), t);
        crate::projection::text_to_jsonb(text)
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
    if let Ok(f) = Frontiers::decode(version)
        && d.frontiers_to_vv(&f).is_some()
    {
        return f;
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
