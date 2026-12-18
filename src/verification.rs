use crate::{decision::*, envelope::*, history::*};
use loro::{ExportMode, LoroDoc, VersionVector};
use proptest::prelude::*;
use stateright::{Checker, Model, Property};
proptest! {
    #![proptest_config(ProptestConfig {
        failure_persistence: Some(Box::new(proptest::test_runner::FileFailurePersistence::WithSource("regressions"))),
        ..ProptestConfig::default()
    })]
    #[test]
    fn limits(root in "[a-z]{1,12}", n in any::<u32>(), limit in any::<u32>()) {
        let allowed = vec![root.clone()];
        prop_assert!(permitted(&allowed, &root));
        prop_assert!(!permitted(&allowed, &(root + "/other")));
        prop_assert_eq!(within_limit(n as usize, limit as usize), n <= limit);
    }

    #[test]
    fn prefix(id in any::<[u8;16]>(), v in prop::collection::vec(any::<u8>(), 0..128), pending in prop::collection::vec(any::<u8>(), 0..32), cut in 0usize..256) {
        let env = Envelope {
            doc_id: id,
            version: v.clone(),
            frontiers: v,
            pending,
            ..Default::default()
        };
        let mut bytes = env.encode();
        let full = Envelope::decode(&bytes);
        let prefix = &bytes[..cut.min(bytes.len())];
        if let Some(h) = Header::parse_prefix(prefix) {
            prop_assert_eq!(h.pending(), full.pending.as_slice());
            prop_assert_eq!(h.doc_id, full.doc_id);
        }
        for (i, expected) in [&full.version, &full.frontiers].iter().enumerate() {
            if let Some(value) = head_section(prefix, i) {
                prop_assert_eq!(value, expected.as_slice());
            }
            prop_assert_eq!(head_section(&bytes, i), Some(expected.as_slice()));
        }
        bytes[4] = 255;
        prop_assert!(head_ids(&bytes).is_none());
    }

    #[test]
    fn conflict(a in 0usize..4, b in 0usize..4, delete in any::<bool>(),
                writer in 1u64..4, editor in 1u64..5, second_peer in any::<bool>()) {
        let d = LoroDoc::new();
        d.set_peer_id(1).unwrap();
        let m = d.get_map("m");
        let t = d.get_tree("t");
        let nodes: Vec<_> = (0..5).map(|_| t.create(None).unwrap()).collect();
        for i in 0..4 {
            m.insert(&i.to_string(), 1).unwrap();
        }
        d.commit();
        if second_peer {
            d.set_peer_id(2).unwrap();
            m.insert("other", 1).unwrap();
            d.commit();
        }
        let original = d.oplog_vv();
        let token = encode_vv(&original);
        d.set_peer_id(writer).unwrap();
        if delete {
            m.delete(&a.to_string()).unwrap()
        } else {
            m.insert(&a.to_string(), 2).unwrap()
        }
        t.mov(nodes[a], nodes[4]).unwrap();
        d.commit();
        let before = d.oplog_vv();
        let read = decode_version(&token).unwrap();
        prop_assert_eq!(&read, &original);
        d.set_peer_id(editor).unwrap();
        m.insert(&b.to_string(), 3).unwrap();
        t.delete(nodes[b]).unwrap();
        d.commit();
        let stale = stale_paths(&d, &read, &before, &d.oplog_vv());
        prop_assert_eq!(stale.len(), if a == b { 2 } else { 0 });
    }

    #[test]
    fn shallow(text in "[a-z]{2,20}"){
        let doc=LoroDoc::new();
        for ch in text.chars(){
            doc.get_text("body").insert(0,&ch.to_string()).unwrap();
            doc.commit();
        }
        let snapshot=doc.export(ExportMode::ShallowSnapshot(std::borrow::Cow::Owned(doc.oplog_frontiers()))).unwrap();
        let compact=LoroDoc::new();
        compact.import(&snapshot).unwrap();
        prop_assert_eq!(doc.get_deep_value(),compact.get_deep_value());
        prop_assert!(retained(&compact,&doc.oplog_vv()));
        prop_assert!(!retained(&compact,&VersionVector::default()));
    }

    #[test]
    fn delivery(ops in prop::collection::vec((0u8..2, 0u8..5, any::<u8>()), 1..14)) {
        let writers = [LoroDoc::new(), LoroDoc::new()];
        let mut messages = vec![];
        for (i, (peer, key, order)) in ops.into_iter().enumerate() {
            let d = &writers[peer as usize];
            let old = d.oplog_vv();
            d.get_map("m").insert(&key.to_string(), i as i64).unwrap();
            d.commit();
            messages.push((order, d.export(ExportMode::updates(&old)).unwrap()));
        }
        let expected = writers[0].fork();
        expected
            .import(
                &writers[1]
                    .export(ExportMode::updates(&VersionVector::default()))
                    .unwrap(),
            )
            .unwrap();
        messages.sort_by_key(|x| x.0);
        let mut replica = LoroDoc::new();
        for (_, msg) in messages {
            replica.import(&msg).unwrap();
            replica.import(&msg).unwrap();
            let mut env = Envelope::default();
            checkpoint(&replica, &mut env).unwrap();
            let saved = Envelope::decode(&env.encode());
            replica = LoroDoc::new();
            replica.import(&saved.snapshot).unwrap();
            if !saved.pending.is_empty() {
                replica.import(&saved.pending).unwrap();
            }
        }
        prop_assert_eq!(replica.get_deep_value(), expected.get_deep_value());
        prop_assert_eq!(
            encode_vv(&replica.oplog_vv()),
            encode_vv(&expected.oplog_vv())
        );
    }
}
struct Protocol {
    depth: u8,
    integrated: Vec<u8>,
}
#[derive(Clone, Debug, Hash, PartialEq, Eq, Default)]
struct State {
    allocated: u8,
    committed: u8,
    append: u8,
    folded: u8,
    checkpoint: u8,
    seq: i64,
    pending: u8,
    stage: Option<u8>,
    compacted: u8,
}
#[derive(Clone, Debug, PartialEq)]
enum Action {
    Allocate,
    Commit(u8),
    BeginFold,
    Crash,
    Install,
    Compact,
    Prune,
}
use Action::*;
impl Model for Protocol {
    type State = State;
    type Action = Action;
    fn init_states(&self) -> Vec<State> {
        vec![State::default()]
    }
    fn actions(&self, s: &State, out: &mut Vec<Action>) {
        if s.allocated < self.depth {
            out.push(Allocate)
        }
        for i in 0..s.allocated {
            if s.committed & (1 << i) == 0 {
                out.push(Commit(1 << i))
            }
        }
        if s.stage.is_some() {
            out.extend([Crash, Install])
        } else {
            if s.append & !s.pending != 0 {
                out.push(BeginFold)
            }
            out.push(Compact)
        }
        if s.folded != 0 {
            out.push(Prune)
        }
    }
    fn next_state(&self, s: &State, a: Action) -> Option<State> {
        let mut t = s.clone();
        match a {
            Allocate => t.allocated += 1,
            Commit(bit) => {
                t.committed |= bit;
                t.append |= bit
            }
            BeginFold => t.stage = Some(s.append),
            Crash => t.stage = None,
            Install => {
                let batch = t.stage.take()?;
                let high = 8 - batch.leading_zeros();
                t.seq = next_checkpoint(s.seq, i64::from(high))?;
                // Message two depends on one. Persist its pending bytes, but
                // never acknowledge the journal row until its VV is included.
                let all = s.checkpoint | batch;
                t.checkpoint = self.integrated[all as usize];
                t.pending = all & !t.checkpoint;
                let mut vv = VersionVector::default();
                for i in 0..self.depth {
                    if t.checkpoint & (1 << i) != 0 {
                        vv.insert(u64::from(i), 1);
                    }
                }
                // Include commits that raced the worker's read in this scan.
                for i in 0..self.depth {
                    let mut required = VersionVector::default();
                    required.insert(u64::from(i), 1);
                    if s.append & (1 << i) != 0 && covers(&vv, &required) {
                        t.folded |= 1 << i;
                        t.append &= !(1 << i);
                    }
                }
            }
            Compact => {
                let open = (1u8 << s.allocated) - 1 != s.committed;
                if can_compact(!open, Some(s.append != 0)) {
                    t.compacted = t.checkpoint;
                }
            }
            Prune => t.folded = 0,
        }
        (t != *s).then_some(t)
    }
    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            Property::<Self>::always("checkpoint plus pending conserves commits", |_, s| {
                s.committed == s.checkpoint | s.append
                    && s.folded & !s.checkpoint == 0
                    && s.pending & !s.append == 0
                    && s.compacted & !s.checkpoint == 0
            }),
            Property::<Self>::sometimes("late commit folded", |_, s| {
                s.seq > i64::from(s.allocated) && s.append == 0
            }),
        ]
    }
}
#[test]
fn explore() {
    let depth = if std::env::var_os("VERIFY_DEEP").is_some() {
        5
    } else {
        3
    };
    // Precompute actual Loro import results for each delivery subset. Peer
    // zero emits two causally ordered messages, all others are concurrent.
    let mut messages = Vec::new();
    let mut writer = LoroDoc::new();
    for i in 0..depth {
        if i != 1 {
            writer = LoroDoc::new();
            writer.set_peer_id(u64::from(i)).unwrap();
        }
        let before = writer.oplog_vv();
        writer.get_map("m").insert(&i.to_string(), true).unwrap();
        writer.commit();
        messages.push(writer.export(ExportMode::updates(&before)).unwrap());
    }
    let integrated = (0..1u8 << depth)
        .map(|bits| {
            let doc = LoroDoc::new();
            for (i, msg) in messages.iter().enumerate().rev() {
                if bits & (1 << i) != 0 {
                    doc.import(msg).unwrap();
                }
            }
            let mut applied = 0u8;
            for i in 0..depth {
                if doc.get_map("m").get(&i.to_string()).is_some() {
                    applied |= 1 << i;
                }
            }
            applied
        })
        .collect();
    let checker = Protocol { depth, integrated }.checker().spawn_bfs().join();
    println!(
        "unique states {} transitions including revisits {}",
        checker.unique_state_count(),
        checker.state_count()
    );
    checker.assert_properties();
}

#[test]
fn returning_peer_read_token() {
    let d = LoroDoc::new();
    d.set_peer_id(1).unwrap();
    let map = d.get_map("doc");
    map.insert("decision", 1).unwrap();
    d.commit();
    let read = d.oplog_vv();
    let bytes = encode_vv(&read);
    map.insert("decision", 2).unwrap();
    d.commit();
    let before = d.oplog_vv();
    // A one-peer VV at counter 1 also names operation 1@1 as a frontier.
    // That operation exists only after the second write.
    let frontier = loro::Frontiers::decode(&bytes).unwrap();
    assert_eq!(d.frontiers_to_vv(&frontier).unwrap(), before);
    let parsed = decode_version(&bytes).unwrap();
    assert_eq!(parsed, read);
    d.set_peer_id(2).unwrap();
    map.insert("decision", 3).unwrap();
    d.commit();
    let after = d.oplog_vv();
    let expected = std::collections::BTreeSet::from(["doc/decision".to_string()]);
    assert_eq!(stale_paths(&d, &read, &before, &after), expected);
    assert_eq!(stale_paths(&d, &parsed, &before, &after), expected);
}
