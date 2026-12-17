# pg_loro benchmarks

These numbers come from `tests/10_bench.sh` (`make bench`), run on 2026-12-17.

**Setup.**

- Machine: an aarch64 Colima VM on an Apple-silicon Mac.
- Server: PostgreSQL 19.0 (CNPG standard image), with pg_loro preloaded and default settings.
- Workload: one client session, except where pgbench is noted.
- Statistics: 200 runs per latency cell (50 or 20 for the slow rows), reporting median / p95.
- Documents are read from the table as stored (TOASTed), as an application would read them.

These are single-machine figures for order of magnitude and scaling. They are not capacity planning.

## Documents

Each document is a synthetic agent workspace:

- a block tree (each block has metadata and a text body of four MD5 strings);
- a findings map;
- an event list.

Each block was added by one patch from one of five actors.

| Document | Blocks | Envelope bytes | Changes | JSON projection bytes |
| --- | ---: | ---: | ---: | ---: |
| small | 10 | 5,247 | 11 | 3,390 |
| medium | 300 | 134,671 | 301 | 104,246 |
| large | 3,000 | 1,378,898 | 3,001 | 1,125,877 |

## Operation latency (µs, median / p95)

| Operation | small | medium | large |
| --- | ---: | ---: | ---: |
| `loro.version` (header slice) | 15 / 18 | 23 / 24 | 96 / 103 |
| `loro.to_jsonb` (decode + project) | 174 / 185 | 4,091 / 4,177 | 43,293 / 46,524 |
| `loro.patch`, set one field | 106 / 115 | 1,337 / 1,383 | 13,378 / 14,258 |
| `loro.patch`, `text_set` on one text | 98 / 110 | 1,112 / 1,220 | 10,628 / 11,301 |
| `loro.apply`, one client update | 106 / 116 | 1,155 / 1,187 | 11,446 / 11,939 |
| `loro.diff`, client one change behind | 56 / 65 | 535 / 556 | 5,254 / 5,565 |
| `loro.sync`, client one change behind | 63 / 69 | 537 / 559 | 5,088 / 5,482 |
| `loro.changes`, full history | 212 / 270 | 3,953 / 4,169 | 39,662 / 43,527 |
| `loro.tree`, all blocks as rows | 117 / 153 | 1,997 / 2,022 | 20,791 / 21,204 |
| `loro.compact`, drop all history | 249 / 301 | 3,992 / 4,045 | 40,503 / 41,173 |

Reading the table:

- Header reads are close to constant: the envelope keeps small sections first, so PostgreSQL detoasts a prefix of the value. Before that change, `loro.version` on the large document took 485 µs. Now it takes 96 µs, and the remainder is TOAST chunk access.
- Every other operation decodes the document, so it is linear in document size, at about 9–10 µs per KB of envelope for writes.
- Writes (`patch`, `apply`) cost about a third of a full projection. The binding trigger adds one projection per write, which is why checkpoint-mode writes to large documents should move to journal mode.

## WAL per write

These figures are for the medium document, 200 sequential one-field writes, each its own transaction.

| Write path | WAL bytes per write |
| --- | ---: |
| checkpoint binding (envelope + projection + journal row) | 191,545 |
| plain `bytea` column, no binding (envelope only) | 144,145 |
| journal mode, `loro.append` (one journal row) | 1,306 – 6,840 |

A checkpoint write rewrites the whole document. A journal-mode append writes the update, plus the journal row and its index entries. The range covers three runs.

## Throughput (pgbench, 16 clients, 10 s)

| Workload | Transactions/s |
| --- | ---: |
| 1,000 small documents, random edits (checkpoint binding) | 2,512 – 4,254 |
| one medium document, all clients (checkpoint binding; the row lock serializes writers) | 104 – 119 |
| one medium document, all clients (journal mode, `loro.append`) | 7,053 – 9,089 |

The journal-mode figure appends a pre-encoded update, so it measures the append path (authorization check, journal insert, notify), not update generation. Ranges cover three runs on a shared VM.

## Concurrency (`tests/08_concurrency.sh`)

The test ran for 15 s:

- 16 clients patched one hot document, using 4 actors;
- 16 clients patched 200 cold documents.

| Run | Hot tx | Hot tx/s | Cold tx | Cold tx/s | Failed |
| --- | ---: | ---: | ---: | ---: | ---: |
| 1 | 1,981 | 131 | 40,835 | 2,722 | 0 |
| 2 | 2,325 | 154 | 53,126 | 3,541 | 0 |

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
| 1,378,898 | 49,588 kB |

## Not yet measured

- The soak (`tests/11_soak.sh`) has not completed a run: the first run ended in I/O errors when the host disk filled.
- No x86-64 figures.
- No comparison against storing Loro snapshots in a plain `bytea` column from application code. The "plain bytea" WAL row is the closest proxy.
