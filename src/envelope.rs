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
//!   snapshot, pending, version_vector, frontiers, fork_base, actors (JSON)
//! ```
//!
//! The version vector and frontiers are cached so `loro.version`, `loro.doc_id`
//! and the binding trigger's change detection never decode the Loro document.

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
    /// Highest `loro.journal` sequence folded into this value (journal mode).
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
        if self.at + n > self.b.len() {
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
    sections: [&'a [u8]; 6],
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
        let mut sections: [&[u8]; 6] = [&[]; 6];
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
    pub fn snapshot(&self) -> &'a [u8] {
        self.sections[0]
    }
    pub fn pending(&self) -> &'a [u8] {
        self.sections[1]
    }
    pub fn version(&self) -> &'a [u8] {
        self.sections[2]
    }
    pub fn frontiers(&self) -> &'a [u8] {
        self.sections[3]
    }
    pub fn fork_base(&self) -> &'a [u8] {
        self.sections[4]
    }
    pub fn actors_raw(&self) -> &'a [u8] {
        self.sections[5]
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
        let sections: [&[u8]; 6] = [
            &self.snapshot,
            &self.pending,
            &self.version,
            &self.frontiers,
            &self.fork_base,
            &actors,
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
            out.extend_from_slice(&(s.len() as u32).to_le_bytes());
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let e = Envelope {
            flags: FLAG_SHALLOW,
            doc_id: [7; 16],
            parent_id: [9; 16],
            folded_seq: 42,
            snapshot: vec![1, 2, 3],
            pending: vec![],
            version: vec![4],
            frontiers: vec![5, 6],
            fork_base: vec![],
            actors: vec![("agent:a".into(), u64::MAX)],
        };
        let d = Envelope::decode(&e.encode());
        assert_eq!(d.doc_id, e.doc_id);
        assert_eq!(d.parent_id, e.parent_id);
        assert_eq!(d.folded_seq, 42);
        assert_eq!(d.snapshot, e.snapshot);
        assert_eq!(d.frontiers, e.frontiers);
        assert_eq!(d.actor_peer("agent:a"), Some(u64::MAX));
        assert!(is_envelope(&e.encode()));
    }
}
