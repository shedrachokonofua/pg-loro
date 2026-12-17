# pg_loro benchmarks

These numbers come from `tests/10_bench.sh` (`make bench`), run on 2026-12-17.

**Setup.**

- Machine: an aarch64 Colima VM on an Apple-silicon Mac.
- Server: PostgreSQL 19.0 (CNPG standard image), with pg_loro preloaded and default settings.
- Workload: one client session, except where pgbench is noted.
- Statistics: 200 runs per latency cell (50 or 20 for the slow rows), reporting median / p95.
- Documents are read from the table as stored (TOASTed), as an application would read them.

These are single-machine figures for order of magnitude and scaling. They are not capacity planning.

## Repeat reads and binding changes

A separate comparison used one 1,279,794-byte, 3,000-block document copied in binary format into fresh PostgreSQL 19 clusters. The builds ran in the order revised, baseline, baseline, revised. Each cell lists the two run medians in microseconds, with one warm-up and 100 timed iterations per run using the queries in `tests/10_bench.sh`. The baseline was `c2a0644`. The remaining sections report earlier measurements.

| Operation | Baseline (µs) | Revised (µs) |
| --- | ---: | ---: |
| Repeated `loro.get` | 4,098 / 4,099 | 471 / 502 |
| Bound update with unchanged document | 793 / 774 | 431 / 453 |
| Repeated `loro.to_jsonb` | 30,452 / 31,112 | 26,752 / 27,382 |
| One-field `loro.patch` | 7,686 / 7,784 | 7,394 / 7,427 |
| Bound update with one-field patch | 13,325 / 13,541 | 13,062 / 12,755 |

The repeated reads reuse a single decoded document in one backend. A different backend, alternating documents, a disabled cache or an oversized envelope can all require decoding again. The smaller edit differences are sensitive to run variation. In an earlier comparison with independently generated documents the large bound patch took 12.75 ms on the baseline and 13.16 ms on the revised build.

## Documents

Each document is a synthetic agent workspace:

- a block tree (each block has metadata and a text body of four MD5 strings);
- a findings map;
- an event list.

Each block was added by one patch from one of five actors, chained in one session (so the change store is packed; see "Document shape" below).

| Document | Blocks | Envelope bytes | Changes | JSON projection bytes |
| --- | ---: | ---: | ---: | ---: |
| small | 10 | 5,216 | 11 | 3,396 |
| medium | 300 | 127,452 | 301 | 104,306 |
| large | 3,000 | 1,279,939 | 3,001 | 1,125,877 |

## Operation latency (µs, median / p95)

| Operation | small | medium | large |
| --- | ---: | ---: | ---: |
| `loro.version` (header slice) | 14 / 18 | 23 / 29 | 88 / 99 |
| `loro.to_jsonb` (decode + project) | 124 / 137 | 2,713 / 2,763 | 28,936 / 29,722 |
| `loro.patch`, set one field | 76 / 92 | 780 / 832 | 6,967 / 7,422 |
| `UPDATE` of a bound row: patch one field (+ trigger, projection, version) | 171 / 210 | 1,291 / 1,511 | 12,611 / 25,918 |
| `loro.patch`, `text_set` on one text | 77 / 89 | 587 / 636 | 4,910 / 5,301 |
| `loro.apply`, one client update | 82 / 96 | 678 / 724 | 6,170 / 6,622 |
| `loro.diff`, client one change behind | 43 / 50 | 279 / 303 | 2,567 / 2,923 |
| `loro.sync`, client one change behind | 52 / 62 | 303 / 356 | 2,513 / 2,659 |
| `loro.changes`, full history | 148 / 202 | 2,491 / 2,627 | 25,541 / 25,883 |
| `loro.tree`, all blocks as rows | 91 / 111 | 1,472 / 1,506 | 15,334 / 16,292 |
| `loro.repack`, rebuild the change store | 229 / 261 | 4,354 / 4,444 | 44,987 / 45,872 |
| `loro.compact`, drop all history | 196 / 242 | 2,939 / 3,109 | 29,359 / 29,821 |

Reading the table:

- Header reads are close to constant: the envelope keeps small sections first, so PostgreSQL detoasts a prefix of the value. The remainder is TOAST chunk access.
- Every other function decodes the document, so it is linear in document size, at about 5–6 µs per KB of envelope for writes.
- A write to a bound row costs about twice a bare `loro.patch` on the large document. The extra time is PostgreSQL rebuilding the 1.1 MB `jsonb` projection around the changed key (`jsonb_set`, about 3.5 ms) and writing the TOASTed row. The p95 includes checkpoint and WAL flush stalls from writing about 2.4 MB per statement.

## Write path: where the time goes

`loro.stat_latencies` splits a bound-row write on the large document into phases. The two "whole `UPDATE`" figures come from two builds run back to back: the same document (built one patch per transaction, 1.36 MB), the same VM, the same statement, median of 30 repeated writes to one row. The phase rows come from `loro.stat_latencies` on the old build. Rows marked * came from timing checkpoints added temporarily to the trigger, before each fix.

| Phase (ms per write) | before | after |
| --- | ---: | ---: |
| whole `UPDATE` | 56.7 | 11.0 |
| decode in `loro.patch` | 4.0 | 0 when this backend wrote the row last (decode cache) |
| decode again in the trigger | 4.0 | 0 (decode cache) |
| projection: Loro value to JSON | 22.6 | 0.3–0.6 (changed subtree only) |
| projection: JSON to `jsonb` * | 7.9 | 3.5 (`jsonb_set` on the old projection) |
| OLD row: detoast the whole document for its header * | 1.2 | 0.2 (64 KB TOAST slice) |
| tuple copies: one 2.4 MB copy per column set * | 0.5 each | one `heap_modify_tuple` for all columns |

The changes behind the "after" column:

- **Incremental projection.** The trigger lists the containers the write changed. For each, it finds the nearest ancestor reachable from a root through map keys only, recomputes that subtree, and splices it into the previous row's projection with `jsonb_set` (or `jsonb_delete_path`). It falls back to a full projection when it cannot prove the splice correct: a different document, a projection that is missing or was written directly, history behind a shallow root, or a missing parent. `tests/sql/07_projection.sql` compares the result with a full projection after each of 400 random writes; ten more seeds (6,000 writes) also passed. `pg_loro.incremental_projection = off` turns it off.
- **Decode cache.** Each backend keeps the last document it saved or read in a binding trigger, keyed by its exact envelope bytes. The trigger reuses the document `loro.patch` just encoded, and the next write to the same row reuses the trigger's. A hit is valid by construction, because the state is a function of the bytes.
- **One serialization.** Projections go from Loro's value to JSON text in one pass, then through `jsonb_in`. Before, they went through a `serde_json` tree, were serialized once to measure their size, and then serialized again.

Counters `projections_incremental`, `projections_full` and `doc_cache_hits`, and phases `jsonb` and `journal`, expose all of this in `loro.stat_counters` and `loro.stat_latencies`.

## Document shape and `loro.repack`

Loro stores history in blocks of up to 4 KB. Decoding a document keeps its blocks as they are. A change committed to a freshly decoded document starts a new block. So a document written one transaction at a time, each decoding from bytes, ends up with one small block per change. A document edited repeatedly in memory fills its blocks.

The same 3,000-patch workspace built both ways (µs, median of 30):

| Shape | Envelope bytes | `loro.diff` | `loro.patch` | `loro.changes` |
| --- | ---: | ---: | ---: | ---: |
| one block per change (each patch decodes from bytes) | 1,358,213 | 3,951 | 10,063 | 32,117 |
| packed (chained in one session, or after `loro.repack`) | 1,287,597 | 2,302 | 7,201 | 25,494 |

`loro.repack(doc)` rebuilds the change store by importing the whole history into a fresh document. It keeps the identity, version, history, state and pending updates. On the large document it takes about 45 ms. The decode cache keeps documents packed for runs of writes to one row from one backend. Documents written from many backends fragment, and an occasional `UPDATE t SET doc = loro.repack(doc)` restores them. Maintenance does not repack automatically yet, because Loro does not expose a cheap fragmentation measure to decide when.

## Compared with Loro in Node

`tests/bench_node.cjs` runs the same workspaces and operations through `loro-crdt` 1.21.1 (Loro's Rust core compiled to WASM) on Node 24, in the same VM. It measures two modes:

- **stateless:** each operation starts from bytes and ends with bytes, which is the work one pg_loro call does;
- **stateful:** the document stays decoded in a long-lived process, the way a Node sync server would hold it.

Figures are medians in µs; each cell is pg_loro / Node. Both sides build packed documents of the same size (1.28 MB / 1.27 MB for large) and ran back to back.

| Operation | small | medium | large |
| --- | ---: | ---: | ---: |
| full JSON (`to_jsonb` / `toJSON`, stateless) | 124 / 173 | 2,713 / 2,546 | 28,936 / 30,132 |
| one-field edit, bytes in and out | 76 / 127 | 780 / 1,455 | 6,967 / 9,050 |
| apply one client update, bytes in and out | 82 / 123 | 678 / 727 | 6,170 / 8,093 |
| diff for a client one change behind | 43 / 58 | 279 / 337 | 2,567 / 4,611 |
| compact to a shallow snapshot | 196 / 249 | 2,939 / 4,877 | 29,359 / 86,806 |
| Node stateful: `toJSON` of a decoded document | | 1,962 | 21,980 |
| Node stateful: one-field edit + export the update | | 12 | 12 |
| Node stateful: diff for a client one change behind | | 74 | 70 |

How to read this:

- **Same work, comparable or lower cost.** For the same bytes-in, bytes-out work, pg_loro is at or below Node in every cell but one: medium full JSON, which is 7% slower. Native code beats WASM most on decode-heavy work (diff, compaction). pg_loro also skips the JSON tree that JS builds.
- **Stateless pays for decode and encode.** A process that keeps the document decoded edits it in microseconds whatever its size. A pg_loro call decodes the stored bytes, unless the backend's decode cache holds them, and every checkpoint write re-encodes the snapshot. So a one-field edit to a 1.3 MB document costs about 7 ms instead of 12 µs.
- **Choosing between them.** That gap is the price of documents being transactional, durable and queryable column values with no extra process. For hot documents, journal mode avoids re-encoding: an append is one small insert, measured below at about 9,700 transactions/s on one document. A server that holds decoded documents in memory can stay in front of pg_loro and use it as the durable store and change feed, sending each update through `loro.append` or `loro.apply`.

## WAL per write

These figures are for the medium document, 200 sequential one-field writes, each its own transaction.

| Write path | WAL bytes per write |
| --- | ---: |
| checkpoint binding (envelope + projection + journal row) | 188,210 |
| plain `bytea` column, no binding (envelope only) | 127,805 |
| journal mode, `loro.append` (one journal row) | 1,306 – 6,840 (2,300 in the latest run) |

A checkpoint write rewrites the whole document. A journal-mode append writes the update, plus the journal row and its index entries. The range covers three runs.

## Throughput (pgbench, 16 clients, 10 s)

| Workload | Transactions/s |
| --- | ---: |
| 1,000 small documents, random edits (checkpoint binding) | 6,660 |
| one medium document, all clients (checkpoint binding; the row lock serializes writers) | 296 |
| one medium document, all clients (journal mode, `loro.append`) | 9,675 |

The journal-mode figure appends a pre-encoded update, so it measures the append path (authorization check, journal insert, notify), not update generation. The earlier build measured 2,512–4,254 and 104–119 for the two checkpoint rows. Most of the gain is the incremental projection and the decode cache: a hot row is written by the backend that wrote it last more often than not.

## Concurrency (`tests/08_concurrency.sh`)

The test ran for 15 s:

- 16 clients patched one hot document, using 4 actors;
- 16 clients patched 200 cold documents.

| Run | Hot tx | Hot tx/s | Cold tx | Cold tx/s | Failed |
| --- | ---: | ---: | ---: | ---: | ---: |
| 1 | 1,981 | 131 | 40,835 | 2,722 | 0 |
| 2 | 2,325 | 154 | 53,126 | 3,541 | 0 |
| 3 (incremental projection, decode cache) | 3,416 | 227 | 85,711 | 5,699 | 0 |

In every run, each committed edit was present exactly once. The hot document's version vector had exactly 4 peers, and its journal formed an unbroken version chain.

## Recovery (`tests/07_recovery.sh`)

The test ran 8 pgbench clients appending to 19 documents, plus one document holding an out-of-order pending update, then stopped the server with `pg_ctl -m immediate` after 3 s. After restart:

- 8,661 and 11,465 committed appends were recovered (two runs);
- every projection equaled its document;
- every document equaled the replay of its journal;
- the pending update survived and integrated when its dependency arrived.

## Compaction (`tests/09_worker.sh`)

A document carried 300 `text_set` rewrites of a 1.3 KB body. The background worker compacted it from 334,619 bytes to 773–7,425 bytes, with no application involvement. Across runs the result depends on how much history falls inside the keep window.

## Memory

| Document bytes | Backend peak RSS after `to_jsonb` + `compact` + `changes` + `tree` |
| ---: | ---: |
| 1,279,939 | 46,792 kB |

## Not yet measured

- The soak (`tests/11_soak.sh`) has not completed a run: the first run ended in I/O errors when the host disk filled.
- No x86-64 figures.
- No comparison against storing Loro snapshots in a plain `bytea` column from application code. The "plain bytea" WAL row is the closest proxy.
