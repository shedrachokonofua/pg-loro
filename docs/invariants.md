# Loro invariant registry

Stable IDs refer to production modules in `src`. Tests in `verification.rs` compile those modules without pgrx. Only the SQL error sink is replaced with a panic in this build.

| ID | Safety | Production and verification |
|---|---|---|
| INV-LORO-01 | Valid updates converge after all dependencies arrive, independent of order and duplicates. Saving preserves pending bytes. Equal versions have canonical encodings. | `history.rs` checkpoint and encode_vv, `doc.rs`, `api.rs`. Proptest `delivery` compares a fork/merge oracle against two peers, 1–13 map updates, duplicate delivery and envelope recovery after each delivery. PG19 `02_merge_sync.sql` covers fork, branch diff, merge, repack and sync. |
| INV-LORO-02 | With retained history and complete exported op spans, concurrent writes or deletes on the same map key or tree node conflict. Disjoint units do not. A deleted target conflicts. Read tokens decode strictly as version vectors independent of document history. Error mode raises 40001. | `history.rs` decode_version, written and stale_paths, `decision.rs` overlap, `paths.rs` enforce. Proptest `conflict` covers four map keys, four tree nodes, a parent, and returning/fresh peers; unit test `returning_peer_read_token` covers VV/frontier wire ambiguity. Kani `intersection` checks existence of an intersection of two ordered pairs of arbitrary u8 values, unwind 12. PG19 `03_stale_reads.sql` and `08_journal.sh`. |
| INV-LORO-03 | A complete PGLR v1 prefix agrees with full decoding for the fields it contains. Short prefixes fall back. Section arithmetic must fit within available bytes. | `envelope.rs`, `decision.rs` section_end. Proptest `prefix` varies IDs, section bytes and cuts 0–255, including unknown format. Kani `bounds` checks arbitrary usize offsets and u32 lengths. PG19 envelope and projection SQL tests. |
| INV-LORO-04 | Pre-root diffs require resync (55000). Restricted bindings check root names and sizes, including journal appends and normalized values. An ambiguous allowlist cannot become unrestricted. | `history.rs` retained, `api.rs`, `bind.rs`, `journal.rs`, `decision.rs`, `sql/pg_loro--0.1.0.sql`. Proptest `shallow` and `limits`, PG19 `02_merge_sync.sql`, `04_bindings.sql`, `08_journal.sh`. NULL means unrestricted. Empty arrays, null entries, empty names and comma-delimited names are rejected. Restricted roots reject opaque pending writes. |
| INV-LORO-05 | Every committed append remains recoverable from the checkpoint or outstanding journal. Only integrated versions can be acknowledged. Prune excludes appends. A shallow checkpoint must not strand an outstanding writer. | `journal.rs` fold_into, mark_folded and guard_compaction, `history.rs` covers, `decision.rs` next_checkpoint and can_compact. Kani `journal`, Stateright `explore`, PG19 `07_recovery.sh`, `08_concurrency.sh`, `08_journal.sh`, `09_worker.sh`. |
| INV-LORO-06 | Journal SELECT visibility follows the source row. Append requires update visibility. | SQL _row_visible and journal_follows_source, `journal.rs` loro_append. PG19 `05_journal_rls.sql` tests separate roles and owner execution. SQL policies are outside the Rust state space. |

## Model and progress

BFS visited **256 and 7,830 unique states** for 3 and 5 allocated messages. Commits reorder, the second update depends on the first, and other peers are independent. The model precomputes delivery subsets with real Loro imports. Fold snapshots may crash or install after racing commits. Acknowledgment checks version coverage, and compaction requires no open writers or outstanding appends. Prune removes folded entries. The model checks conservation and reaches a late commit followed by a successful fold. Progress requires eventual dependency delivery, fair retries, sufficient budgets and a writable worker. Compaction may need to retry after 55000.

Two PG19 regressions hold the lower sequence uncommitted across a higher commit and fold, then attempt compaction before releasing the writer. A high-water filter lost the lower update. Compaction could also trim history required by that update. Checkpoints now advance independently of commit order. Appends take a shared transaction advisory lock, and compaction checks exclusive access and outstanding rows. Hash collisions may force retries.

## Trust and limits

Trust Loro import/export and peer uniqueness, Rust, pgrx/C, SPI, TOAST, PostgreSQL 19 triggers, row and advisory locks, RLS and transaction recovery. Assume well-formed authentic snapshots, globally unique document identities, one journal binding per relation, READ COMMITTED and writes through the supported API. Arbitrarily forged bytea values, malicious peer reuse, multiple bindings sharing IDs, old transaction snapshots and unrestricted administrator writes are outside the checks. Header slicing cannot authenticate the unseen suffix. The conservative whole-container fallback for unavailable op exports may over-reject. No claim of zero classification errors outside the tested operation families. Sequence ordering is allocation order. These checks do not prove gap-free client polling by sequence. The SQL install script applies to new installations. Existing databases need the updated attach definition before relying on the new allowlist validation.

## Continuous checks

Run from the repository root with the locked dependency graph.

```sh
PROPTEST_CASES=128 cargo test --locked --no-default-features --lib -- --nocapture
VERIFY_DEEP=1 PROPTEST_CASES=2048 cargo test --locked --no-default-features --lib -- --nocapture
cargo clippy --locked --no-default-features --lib --tests -- -D warnings
```

GitLab `verify-mr` and `verify-nightly` run these fast and deep bounds respectively. The latter needs a scheduled pipeline. Each retains verification.log with model traces and minimized failures plus persisted regression seeds for 30 days. Reproduce failures locally and commit the seed or a focused regression before increasing bounds. `pg-loro-19` exercises PG19 on image builds. Joint tests require both installed extensions.

The separate scheduled `qualify-kani` job runs `kani proofs.rs` with Kani 0.68.0, a 120-second solver command limit and a 15-minute job limit. Harnesses import production source by path. The job retains kani.log and allows failure. A timeout is inconclusive. Kani is absent from the normal build graph. No Verus or JVM toolchain is required.
