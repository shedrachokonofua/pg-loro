//! The `pg_loro` document envelope.
//!
//! A Loro snapshot alone cannot represent a document whose updates arrived out of
//! order: updates waiting on missing dependencies are not part of the snapshot.
//! The envelope stores everything needed to resume a document in one value, so a
//! single bytea column (one row, one MVCC version) can never lose pending updates.
//!
//! Layout (all integers little endian):
//!
//! ```text
//! "PGLR" | format u8 | flags u8 | doc_id [16] | parent_id [16] | folded_seq i64
//! section* where section = len u32 | bytes, in this order:
//!   version_vector, frontiers, fork_base, actors (JSON), pending, snapshot
//! ```
//!
//! The version vector and frontiers are cached so `loro.version`, `loro.doc_id`
//! and the binding trigger's change detection never decode the Loro document.
//! The small sections come first, so header reads only need a prefix of the value:
//! the SQL wrappers pass `substring(doc FROM 1 FOR n)`, which PostgreSQL serves as a
//! TOAST slice instead of detoasting the whole document (see [`head_section`]).

use crate::error::{Code, fail};

pub const MAGIC: &[u8; 4] = b"PGLR";
pub const FORMAT: u8 = 1;
pub const FLAG_SHALLOW: u8 = 1;
const HEADER: usize = 4 + 1 + 1 + 16 + 16 + 8;

#[derive(Clone, Debug, Default)]
pub struct Envelope {
    pub flags: u8,
    pub doc_id: [u8; 16],
    pub parent_id: [u8; 16],
    /// Monotone checkpoint generation, at least the highest folded sequence (journal mode).
    pub folded_seq: i64,
    pub snapshot: Vec<u8>,
    pub pending: Vec<u8>,
    pub version: Vec<u8>,
    pub frontiers: Vec<u8>,
    /// Frontiers of the parent at fork time; empty for root documents.
    pub fork_base: Vec<u8>,
    /// Stable actor → Loro peer assignments for server-side writers.
    pub actors: Vec<(String, u64)>,
}

pub fn is_envelope(b: &[u8]) -> bool {
    b.len() >= HEADER && &b[..4] == MAGIC
}

struct Reader<'a> {
    b: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> &'a [u8] {
        if n > self.b.len().saturating_sub(self.at) {
            fail(Code::Corrupt, "truncated pg_loro document envelope");
        }
        let s = &self.b[self.at..self.at + n];
        self.at += n;
        s
    }
    fn section(&mut self) -> &'a [u8] {
        let n = u32::from_le_bytes(self.take(4).try_into().unwrap()) as usize;
        self.take(n)
    }
}

/// Header-only view used on hot paths (no section copies beyond what is asked).
pub struct Header<'a> {
    pub flags: u8,
    pub doc_id: [u8; 16],
    pub parent_id: [u8; 16],
    pub folded_seq: i64,
    sections: [&'a [u8]; SECTIONS],
}

const SECTIONS: usize = 6;
pub const S_VERSION: usize = 0;
pub const S_FRONTIERS: usize = 1;
const S_FORK_BASE: usize = 2;
const S_ACTORS: usize = 3;
const S_PENDING: usize = 4;
const S_SNAPSHOT: usize = 5;

/// Fixed header fields from a prefix of a value: `None` if the prefix is not an envelope.
pub fn head_ids(prefix: &[u8]) -> Option<([u8; 16], [u8; 16])> {
    if !is_envelope(prefix) || prefix[4] != FORMAT {
        return None;
    }
    Some((
        prefix[6..22].try_into().unwrap(),
        prefix[22..38].try_into().unwrap(),
    ))
}

/// Section `idx` from a prefix of an envelope; `None` if the prefix is not an envelope or
/// is too short to contain the section (the caller then falls back to the whole value).
pub fn head_section(prefix: &[u8], idx: usize) -> Option<&[u8]> {
    if !is_envelope(prefix) || prefix[4] != FORMAT || idx >= SECTIONS {
        return None;
    }
    let mut at = HEADER;
    for i in 0..=idx {
        let n = u32::from_le_bytes(prefix.get(at..at + 4)?.try_into().unwrap());
        at += 4;
        let end = crate::decision::section_end(at, n, prefix.len())?;
        if i == idx {
            return prefix.get(at..end);
        }
        at = end;
    }
    None
}

impl<'a> Header<'a> {
    pub fn parse(b: &'a [u8]) -> Header<'a> {
        if !is_envelope(b) {
            fail(Code::Corrupt, "value is not a pg_loro document envelope");
        }
        if b[4] != FORMAT {
            fail(
                Code::Corrupt,
                &format!("unsupported pg_loro envelope format {}", b[4]),
            );
        }
        let mut r = Reader { b, at: 6 };
        let doc_id: [u8; 16] = r.take(16).try_into().unwrap();
        let parent_id: [u8; 16] = r.take(16).try_into().unwrap();
        let folded_seq = i64::from_le_bytes(r.take(8).try_into().unwrap());
        let mut sections: [&[u8]; SECTIONS] = [&[]; SECTIONS];
        for s in sections.iter_mut() {
            *s = r.section();
        }
        if r.at != b.len() {
            fail(Code::Corrupt, "trailing bytes after pg_loro envelope");
        }
        Header {
            flags: b[5],
            doc_id,
            parent_id,
            folded_seq,
            sections,
        }
    }
    /// The header and every section but the snapshot (left empty) from a prefix of an
    /// envelope; `None` if `b` is not an envelope or the prefix ends before the snapshot.
    pub fn parse_prefix(b: &'a [u8]) -> Option<Header<'a>> {
        if !is_envelope(b) || b[4] != FORMAT {
            return None;
        }
        let mut sections: [&[u8]; SECTIONS] = [&[]; SECTIONS];
        let mut at = HEADER;
        for s in sections.iter_mut().take(S_SNAPSHOT) {
            let n = u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?);
            at += 4;
            let end = crate::decision::section_end(at, n, b.len())?;
            *s = b.get(at..end)?;
            at = end;
        }
        Some(Header {
            flags: b[5],
            doc_id: b[6..22].try_into().ok()?,
            parent_id: b[22..38].try_into().ok()?,
            folded_seq: i64::from_le_bytes(b[38..46].try_into().ok()?),
            sections,
        })
    }
    pub fn snapshot(&self) -> &'a [u8] {
        self.sections[S_SNAPSHOT]
    }
    pub fn pending(&self) -> &'a [u8] {
        self.sections[S_PENDING]
    }
    pub fn version(&self) -> &'a [u8] {
        self.sections[S_VERSION]
    }
    pub fn frontiers(&self) -> &'a [u8] {
        self.sections[S_FRONTIERS]
    }
    pub fn fork_base(&self) -> &'a [u8] {
        self.sections[S_FORK_BASE]
    }
    pub fn actors_raw(&self) -> &'a [u8] {
        self.sections[S_ACTORS]
    }
}

impl Envelope {
    pub fn decode(b: &[u8]) -> Envelope {
        let h = Header::parse(b);
        let actors = if h.actors_raw().is_empty() {
            Vec::new()
        } else {
            let v: Vec<(String, String)> = serde_json::from_slice(h.actors_raw())
                .unwrap_or_else(|_| fail(Code::Corrupt, "invalid pg_loro actor map"));
            v.into_iter()
                .map(|(a, p)| {
                    let peer = p
                        .parse::<u64>()
                        .unwrap_or_else(|_| fail(Code::Corrupt, "invalid pg_loro actor peer"));
                    (a, peer)
                })
                .collect()
        };
        Envelope {
            flags: h.flags,
            doc_id: h.doc_id,
            parent_id: h.parent_id,
            folded_seq: h.folded_seq,
            snapshot: h.snapshot().to_vec(),
            pending: h.pending().to_vec(),
            version: h.version().to_vec(),
            frontiers: h.frontiers().to_vec(),
            fork_base: h.fork_base().to_vec(),
            actors,
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        // Peers are serialized as strings: JSON consumers (and JS) lose u64 precision.
        let actors = if self.actors.is_empty() {
            Vec::new()
        } else {
            let v: Vec<(&str, String)> = self
                .actors
                .iter()
                .map(|(a, p)| (a.as_str(), p.to_string()))
                .collect();
            serde_json::to_vec(&v).unwrap()
        };
        let sections: [&[u8]; SECTIONS] = [
            &self.version,
            &self.frontiers,
            &self.fork_base,
            &actors,
            &self.pending,
            &self.snapshot,
        ];
        let mut out =
            Vec::with_capacity(HEADER + sections.iter().map(|s| s.len() + 4).sum::<usize>());
        out.extend_from_slice(MAGIC);
        out.push(FORMAT);
        out.push(self.flags);
        out.extend_from_slice(&self.doc_id);
        out.extend_from_slice(&self.parent_id);
        out.extend_from_slice(&self.folded_seq.to_le_bytes());
        for s in sections {
            out.extend_from_slice(
                &u32::try_from(s.len())
                    .unwrap_or_else(|_| fail(Code::Limit, "section too large"))
                    .to_le_bytes(),
            );
            out.extend_from_slice(s);
        }
        out
    }

    pub fn actor_peer(&self, actor: &str) -> Option<u64> {
        self.actors
            .iter()
            .find(|(a, _)| a == actor)
            .map(|(_, p)| *p)
    }

    pub fn actor_of(&self, peer: u64) -> Option<&str> {
        self.actors
            .iter()
            .find(|(_, p)| *p == peer)
            .map(|(a, _)| a.as_str())
    }
}
