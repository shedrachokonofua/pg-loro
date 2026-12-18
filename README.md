# pg_loro

`pg_loro` is a PostgreSQL 19 extension (Rust, pgrx 0.19, Loro 1.21.1). It stores [Loro](https://loro.dev) CRDT documents in ordinary `bytea` columns and gives SQL the Loro primitives:

- merge, diff, version vectors and frontiers;
- time travel, fork and merge-back, revert;
- shallow-snapshot compaction;
- JSON patches over maps, lists, text, rich text and movable trees.

A binding keeps an ordinary `jsonb` projection and a version column in step with the document, all in the same row update. It records every committed delta in a change journal, and from SQL it can refuse edits made against a stale read.

There is no service and no protocol to run. A document is a column value, so MVCC, row locks, WAL, replication, backups, RLS and `pg_dump` behave as they do for any other column. Loro clients (JS/WASM, Swift, Rust) exchange the same bytes with SQL that they exchange with each other.

Status: 0.1.0 runs on CloudNativePG PostgreSQL 19. Every claim below has a test in `tests/`; measurements are in [docs/BENCHMARKS.md](docs/BENCHMARKS.md). The format and semantics are specified in [docs/SPEC.md](docs/SPEC.md), and the design in [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

## Contents

- [Model](#model)
- [Quickstart](#quickstart)
- [Agent workspaces](#agent-workspaces)
- [Canvases, trees and rich text](#canvases-trees-and-rich-text)
- [Syncing Loro clients](#syncing-loro-clients)
- [Bindings: checkpoint and journal mode](#bindings-checkpoint-and-journal-mode)
- [Consistency](#consistency)
- [Size, memory and compaction](#size-memory-and-compaction)
- [Telemetry](#telemetry)
- [Security model](#security-model)
- [Composition with pg_lattice and pg_cedar](#composition-with-pg_lattice-and-pg_cedar)
- [SQL reference](#sql-reference)
- [Patch operations](#patch-operations)
- [Errors](#errors)
- [Configuration](#configuration)
- [Installation and operations](#installation-and-operations)
- [Testing](#testing)
- [Limits and open questions](#limits-and-open-questions)

## Model

```mermaid
flowchart LR
    subgraph Clients
        JS["Loro clients<br/>(browser, agents)"]
        SQLW["SQL writers<br/>(loro.patch / loro.apply)"]
    end
    subgraph Row["One table row (one MVCC tuple)"]
        DOC["doc bytea<br/>PGLR envelope:<br/>header · pending · snapshot"]
        PROJ["data jsonb<br/>ordinary column"]
        VER["version bytea"]
    end
    TRG["binding trigger _a_loro_doc<br/>(BEFORE INSERT/UPDATE)"]
    J[("loro.journal<br/>commit · append · folded")]
    W["maintenance worker<br/>fold · compact · prune"]

    JS -- "update bytes" --> SQLW
    SQLW -- "UPDATE … SET doc = loro.apply(doc, $1)" --> TRG
    TRG --> DOC
    TRG --> PROJ
    TRG --> VER
    TRG -- "exact committed delta,<br/>paths, writers" --> J
    J -- "LISTEN loro / loro.observe()" --> JS
    W --> DOC
    W --> J
```

- **Document.** A `bytea` value in the PGLR envelope. It holds:
  - the Loro snapshot;
  - updates waiting on missing dependencies (out-of-order delivery is never lost);
  - the cached version vector and frontiers;
  - a document id and parent id;
  - the fork base;
  - the map from server-side actor names to Loro peers.

  Functions take and return envelopes, so a document can live in a column, a variable or a CTE. Raw Loro blobs from any client are accepted as input and wrapped on write.
- **Projection.** `loro.to_jsonb(doc)` as an ordinary `jsonb` column, written by the binding trigger in the same row update. It is not a generated column: it can be indexed, typed by pg_lattice, published or replicated like any other column.
- **Journal.** `loro.journal` holds one row per committed change to a bound document. The row carries the exact Loro delta, its from/to versions, the paths it wrote, its Loro writers and the committing identity. It doubles as the change feed (`LISTEN loro`, `loro.observe()`) and as the write path for hot documents in journal mode.
- **Maintenance.** `loro.maintain()`, run by a background worker when the library is preloaded, does three jobs:
  - folds journal-mode appends into their rows;
  - compacts large documents to shallow snapshots;
  - prunes old journal rows.

## Quickstart

```sh
make build            # pg-loro:pg19, stock CNPG PostgreSQL 19 + pg_loro; runs the full suite during the build
docker run --rm -it --entrypoint bash pg-loro:pg19
```

```sql
CREATE EXTENSION pg_loro;

CREATE TABLE workspaces (
  id      uuid PRIMARY KEY DEFAULT gen_random_uuid(),
  org_id  uuid NOT NULL,
  doc     bytea NOT NULL DEFAULT loro.new(),
  data    jsonb,
  version bytea
);
SELECT loro.attach('workspaces', 'doc', projection_column => 'data', version_column => 'version');

-- Server-side edit: one Loro change by a stable per-actor peer.
INSERT INTO workspaces (org_id) VALUES ('00000000-0000-4000-8000-0000000000aa');
UPDATE workspaces
   SET doc = loro.patch(doc, '[{"op":"set","path":"meta/title","value":"Checkout latency"},
                               {"op":"text_insert","path":"notes","text":"p99 up since 09:10"}]',
                        'agent:triage', 'open incident');

SELECT data FROM workspaces;
-- {"meta": {"title": "Checkout latency"}, "notes": "p99 up since 09:10"}

-- Client edit: bytes from a Loro client (any order, duplicates are no-ops).
UPDATE workspaces SET doc = loro.apply(doc, $1) WHERE id = $2;

-- What a client at version $1 is missing.
SELECT update, server_version, snapshot_required FROM loro.sync((SELECT doc FROM workspaces WHERE id = $2), $1);
```

## Agent workspaces

A Daimyo-style workspace is a document that many agents and humans read and edit. Each workspace verb maps to one SQL statement:

| Verb | SQL |
| --- | --- |
| read | `SELECT data, version FROM workspaces WHERE id = $1` (or `loro.get(doc, 'findings/latency')`, `loro.text(doc, 'notes')`) |
| patch | `UPDATE workspaces SET doc = loro.patch(doc, $ops, $actor, $message, read_version => $v) WHERE id = $1` |
| observe | `LISTEN loro;` then `SELECT * FROM loro.observe($doc_id, after_seq => $last)` |
| fork | `INSERT INTO workspaces (org_id, doc) SELECT org_id, loro.fork(doc) FROM workspaces WHERE id = $1` |
| diff | `SELECT * FROM loro.branch_paths(base.doc, fork.doc)`; `loro.branch_diff(base.doc, fork.doc)` gives the bytes |
| propose_merge | store `loro.branch_diff(base, fork)` (an ordinary Loro update) for review; preview with `loro.stale_paths` |
| merge | `UPDATE workspaces SET doc = loro.apply(doc, $proposal) WHERE id = $base` |
| history | `loro.changes(doc)`, `loro.to_jsonb_at(doc, $version)`, `loro.revert(doc, $version, $actor)` |

**Stale reads.** CRDTs always converge, and sometimes the result is wrong. Say two agents read "Ship on Monday." and concurrently rewrite it to "Ship on Tuesday." and "Ship on Friday.". The text CRDT merges both edits into a sentence neither agent wrote, for example "Ship on TuesFriday.".

`loro.patch` and `loro.apply` accept the version the writer read (`read_version`). Writes to a container that someone else changed after that version raise `40001`, with the conflicting paths in the detail:

```sql
UPDATE workspaces SET doc = loro.patch(doc, '{"op":"text_set","path":"decision","text":"Ship on Friday."}',
                                       'agent:2', read_version => $read)
 WHERE id = $1;
-- ERROR:  40001: pg_loro: stale read
-- DETAIL: stale paths: decision
```

Stale-read checks compare map keys and tree nodes individually. Edits to different keys in the same map can merge. Text and list edits conflict across the whole container. `on_stale => 'merge'` turns the check off for one call. That is the default for `loro.apply`, because clients usually want convergence. `loro.stale_paths(doc, read_version, update)` previews the check without raising.

`40001` is `serialization_failure`, so standard retry loops already handle it: re-read, re-plan, re-patch.

**Actors.** The `actor` argument names who made the change, for example `agent:triage` or `human:alice`. Each actor gets a stable Loro peer, recorded in the envelope. Thousands of patches from four actors leave four entries in the version vector, not thousands. `loro.changes(doc)` returns the actor, time, message and paths of every change. The journal's `writers` column lists the actors in each committed delta, and `actor` holds the committing identity: `pg_loro.actor` if set, otherwise `session_user`. A broker sets `pg_loro.actor` per transaction for audit.

## Canvases, trees and rich text

Trees are Loro movable trees. Nodes carry a metadata map and child containers. Moves are CRDT operations: two users moving the same node at the same time converge without producing a cycle.

```sql
UPDATE canvases SET doc = loro.patch(doc, '[
  {"op":"tree_create","tree":"canvas","as":"frame","meta":{"kind":"frame","x":0,"y":0}},
  {"op":"tree_create","tree":"canvas","parent":"$frame","as":"card",
   "meta":{"kind":"card","x":40,"y":60},
   "containers":{"body":{"kind":"text","value":"Hypothesis: lock contention"}}},
  {"op":"mark","path":"canvas/$card/body","start":0,"end":10,"key":"bold"}
]', 'human:alice');

SELECT id, parent, depth, ordinal, meta FROM loro.tree((SELECT doc FROM canvases WHERE id = $1), 'canvas');
-- one row per node, depth-first in sibling order; id and parent are TreeIDs ("<counter>@<peer>"),
-- meta is the node's metadata map including its child containers (body as a string)

SELECT loro.richtext(doc, 'canvas/' || $card_id || '/body') FROM canvases;   -- Quill delta with marks
```

`loro.patch_ex` returns the created node ids, keyed by their `as` aliases, along with the Loro update to broadcast to connected clients.

## Syncing Loro clients

A client keeps its own Loro document and talks to SQL through any transport the application already has (HTTP, SSE, WebSocket, a queue):

1. **Pull.** `loro.sync(doc, client_version)` returns the update the client lacks and the server's version. If the client is older than the compacted history, it gets a snapshot instead (`snapshot_required`).
2. **Push.** The client exports `doc.export({mode: "update", from: server_version})` and sends it. The server runs `loro.apply(doc, $bytes)`. Updates are idempotent and order-independent. Out-of-order updates wait in the envelope's pending section until their dependencies arrive.
3. **Live.** `LISTEN loro`. Each committed change sends `{"doc_id","seq","kind"}`, and `loro.observe(doc_id, after_seq)` returns the deltas. Notifications are delivered only on commit, in commit order.

`tests/interop.cjs` checks every step byte-for-byte against `loro-crdt` 1.21.1 (JS/WASM). It covers:

- out-of-order and duplicate delivery;
- concurrent tree moves;
- mergeable child containers created concurrently in JS and SQL;
- rich-text marks;
- shallow snapshots;
- journal replay;
- fork and merge-back.

## Bindings: checkpoint and journal mode

`loro.attach(relation, doc_column, …)` installs one `BEFORE INSERT OR UPDATE` trigger, `_a_loro_<column>`, and records the binding in `loro.bindings`. It also builds an index on `loro.doc_id(<column>)`, then backfills the projection and version. The trigger:

- normalizes raw Loro blobs into envelopes and assigns a document id;
- enforces `max_document_bytes` and the `allowed_roots` allow-list (`23514`);
- writes the projection and version columns. The projection is updated in place: only the subtrees the write changed are recomputed and spliced into the previous projection with `jsonb_set`. Anything it cannot prove correct falls back to a full rebuild;
- journals the committed delta with its changed paths and writers, and sends `NOTIFY loro`;
- skips all work when the document did not change (same id, version, pending and fold position).

**Checkpoint mode** (default) rewrites the document on every write. Reads are a plain column read. It suits documents that are small or written at modest rates.

**Journal mode** (`mode => 'journal'`) is for hot documents. A write is `loro.append(relation, doc_id, update)`: one small journal insert, with no row rewrite. Reads use `loro.current(doc)` or `loro.current_jsonb(doc)`, which merge the unfolded appends. Maintenance folds appends into the row once `pg_loro.fold_threshold` of them have accumulated or the oldest is a minute old. Until then, the projection column reflects the last fold.

| Medium document (127 KB), one-field edit | Checkpoint | Journal |
| --- | ---: | ---: |
| WAL per write | 188 KB | 1–7 KB |
| 16 clients on one document | 296 tx/s (row lock serializes) | 9,675 tx/s |

On the large benchmark document (1.3 MB), a checkpoint-mode `UPDATE` that patches one field takes 12.6 ms, against 7.0 ms for `loro.patch` alone. Before the in-place projection it took 57 ms ([BENCHMARKS](docs/BENCHMARKS.md#write-path-where-the-time-goes)).

Appends require `UPDATE` privilege and must pass the source table’s update RLS policies. Ordinary appends lock the row `FOR KEY SHARE`. Bindings with `allowed_roots` or `max_document_bytes` use `FOR NO KEY UPDATE` to serialize validation.

## Consistency

- One document is one row. Writers to the same document serialize on its row lock, and nothing is lost: 32 clients × 15 s in `tests/08_concurrency.sh` lose no edits, and the journal forms an unbroken version chain.
- Merges are deterministic and commutative. Delivery order, duplicates and retries do not change the result.
- Journal rows are inserted in the same transaction as the row update. A rolled-back update leaves no journal row and sends no notification.
- Crash recovery is ordinary WAL replay. `tests/07_recovery.sh` crash-stops the server (`pg_ctl -m immediate`, no checkpoint) under 8 concurrent writers. Afterwards every document is intact, every projection matches its document, every journal replays to its document and pending updates survive.
- Version bytes are canonical (sorted peers), so `=` on versions means equal versions.

## Size, memory and compaction

All limits raise `54000` before work is done, unless noted:

- documents: `pg_loro.max_document_size`, 64 MB;
- single updates: `max_update_size`, 8 MB;
- the pending buffer: `max_pending_size`, 4 MB;
- projections: `max_projection_size`, 32 MB;
- version vectors and frontiers: `max_version_size`, 256 kB;
- per-lineage actors: `max_actors`, 1024.

Each open document runs under a Loro memory budget (`pg_loro.memory_budget`, 256 MB), and its memory is freed at the end of each call, with one exception. Each backend keeps the last eligible document decoded for reuse after writes, binding triggers, `loro.get` and `loro.to_jsonb`. It does so only for documents up to `pg_loro.decode_cache_size` (16 MB of envelope; 0 disables), and only one at a time. The binding trigger reuses the document `loro.patch` just encoded, and the next write to the same row reuses the trigger's. The entry is keyed by the exact envelope bytes, so a hit is correct whatever happened in between. A 1.3 MB document with 3,000 changes peaks at 47 MB backend RSS across `to_jsonb`, `compact`, `changes` and `tree`.

Header reads (`loro.version`, `loro.doc_id`, `loro.frontiers`, `loro.parent_id`) read only a slice of the value. The envelope keeps its small sections first, and PostgreSQL detoasts just the prefix. That takes 88 µs on a 1.3 MB document, against 29 ms for a full decode and projection.

Compaction replaces history before a point with a shallow snapshot. State is unchanged, and the document and its clients keep syncing. `loro.compact(doc)` drops all history, `loro.compact_history(doc, interval '7 days')` keeps a window, and `loro.maintain()` compacts documents above `pg_loro.compact_threshold`. In the worker test a 335 KB document compacts to 1–7 KB. `loro.repack(doc)` keeps all history and only rebuilds Loro's change store. A document written one transaction at a time stores each change in its own block, and repacking makes it about 6% smaller and its decode-bound operations 1.3–1.7× faster (see [BENCHMARKS](docs/BENCHMARKS.md#document-shape-and-lororepack)). A client older than the compacted history gets a snapshot from `loro.sync`. History requests before the shallow root raise `55000`.

## Telemetry

Counters and per-phase latency histograms are kept in shared memory when the library is preloaded, so they cover the whole cluster. Otherwise they are per backend. The histograms cover eleven phases: open, merge, save, projection, patch, trigger, sync, compact, fold, jsonb (building and splicing `jsonb` values) and journal (exporting the delta and writing the journal row).

| View | Content |
| --- | --- |
| `loro.stat_counters` | 25 counters, including `projections_incremental`, `projections_full`, `doc_cache_hits`, `patches`, `patch_ops`, `stale_checks`, `stale_rejections`, `forbidden_rejections`, `sync_bytes`, `journal_rows`, `notifications`, `folded_updates`, `compaction_bytes_saved`, `slow_operations` and `errors` |
| `loro.stat_latencies` | per phase: calls, total, mean, p50/p95/p99 (bucket bounds), max, 15-bucket histogram (10 µs – 500 ms, +Inf) |
| `loro.stat_bindings` | per binding: estimated documents, heap and TOAST bytes, unfolded appends and their age, journal rows in the last hour |
| `loro.stat_metrics` | all of the above as `(name, labels, value)` with Prometheus conventions (`_total`, `_bucket{le}`, `_sum`, `_count`) |
| `loro.largest_documents(rel)` | growth drill-down (scans the table) |
| `loro.status()` | version, preload state, effective limits |

**Prometheus via CloudNativePG.** Add [`deploy/cnpg-monitoring.yaml`](deploy/cnpg-monitoring.yaml) to the Cluster's `spec.monitoring.customQueriesConfigMap`. The exporter's monitoring role is in `pg_monitor`, which has the grants it needs. Queries are skipped in databases without the extension.

**Logs.** Operations slower than `pg_loro.log_min_duration` (default 250 ms) emit one `LOG` line: `pg_loro slow operation: phase=Patch duration_us=… bytes=…`. With pg_otel, these lines reach ClickHouse as OTLP logs with the rest of the server log. Errors carry their SQLSTATE and, for stale reads and forbidden roots, a machine-readable detail.

## Security model

- **Value functions are pure.** They compute over bytes the caller already holds. Using them requires `USAGE` on schema `loro`. They touch no tables, and limits bound their cost.
- **The journal follows the source rows.** `loro.journal` has RLS: a row is visible only if the caller can see the source row (`journal_follows_source`). That uses the caller's own privileges and policies, so pg_cedar or any other RLS on the bound table also governs who sees its change feed.
- **Callers cannot write the journal.** Only the binding trigger and `loro.append` insert rows, by switching to the journal owner the way PostgreSQL's RI triggers do.
- **Attach is owner-only.** `loro.attach` runs as the caller. The table owner (or a member of the owning role) can attach and detach (`42501` otherwise), and `loro.bindings` RLS enforces the same rule.
- **Maintenance runs as the table owner.** `loro.maintain()` is run by a superuser or the worker. It runs each binding as the table's owner in a security-restricted context, as autovacuum and `REINDEX` do. Owner triggers and index expressions never run with superuser rights, and cannot `SET ROLE` back (tested in `05_journal_rls.sql`).
- **Writes are confined by root.** `allowed_roots` limits which root containers a binding accepts (`23514`), so clients cannot smuggle data into containers the application does not read.
- **Administrative functions are revoked.** `maintain`, `reinstall`, `reset_stats` and the telemetry views are revoked from PUBLIC. The telemetry views are granted to `pg_monitor`.
- **What pg_loro does not do.** It does not authenticate clients or authorize individual paths inside a document. Authorization is per row, with GRANT, RLS or pg_cedar on the bound table.

## Composition with pg_lattice and pg_cedar

pg_loro calls neither extension, and neither calls pg_loro. They meet at plain PostgreSQL objects:

- **pg_lattice** types the projection column like any `jsonb` column: views, statistics, indexes, and L3 physical columns kept in sync by its own trigger. `_a_loro_*` sorts before `_lat_tg*`, so lattice's trigger sees the projection that the same row update produced. Lattice requires a `NOT NULL` document column; declare the projection `NOT NULL`, since the binding fills it before constraints are checked. `tests/12_composition.sh` runs on the aether cedar+lattice image. It attaches lattice to a pg_loro projection, promotes a field to L3, patches the CRDT and checks that lattice's view and physical column follow.
- **pg_cedar** governs bound tables with restrictive RLS, and the journal's visibility follows those tables. The mechanism is tested with plain RLS policies (`05_journal_rls.sql`), not with a live pg_cedar binding.

## SQL reference

All functions live in schema `loro`. Documents are `bytea` envelopes. Raw Loro snapshots and updates are accepted wherever a document is read. Versions are encoded Loro version vectors; where a version is expected, frontiers are also accepted.

### Documents and writes

| Function | Result |
| --- | --- |
| `new(doc_id uuid = NULL)` | empty document |
| `from_json(value jsonb, actor = 'postgres')` | document from JSON: objects become maps, arrays lists, strings text |
| `from_loro(blob bytea, doc_id = NULL)` | wrap a raw Loro snapshot or update |
| `apply(doc, update, read_version = NULL, on_stale = 'merge')` | merge a client update; unmet dependencies wait in the document |
| `apply_batch(doc, updates bytea[])` | merge many updates with one open and save |
| `patch(doc, ops jsonb, actor = 'postgres', message = NULL, read_version = NULL, on_stale = 'error')` | edit with [JSON operations](#patch-operations) as one Loro change |
| `patch_ex(…same…)` → `(doc, update, created, version)` | patch, plus the update to broadcast and the ids of created nodes |
| `merge(target, source)` | merge two documents of the same lineage |
| `revert(doc, to_version, actor = 'postgres')` | undo to a version by appending inverse operations |
| `fork(doc, at_version = NULL)` | branch: new id, `parent_id` set, fork base recorded |
| `branch_diff(base, branch)` / `branch_paths(base, branch)` | what the branch has that the base lacks, as an update and as paths |

### Reads

| Function | Result |
| --- | --- |
| `to_jsonb(doc)` / `to_jsonb_at(doc, version)` | projection, now or at a past version |
| `get(doc, path)` / `text(doc, path)` / `richtext(doc, path)` | one value, text or Quill delta |
| `query(doc, jsonpath)` | Loro JSONPath |
| `tree(doc, tree)` → `(id, parent, depth, ordinal, fractional_index, meta)` | movable tree as rows, depth-first |
| `info(doc)` | ids, sizes, changes, ops, peers, actors, version, frontiers, roots, shallow flag |
| `is_document(value)` | is this a PGLR envelope |

### Versions, history and sync

| Function | Result |
| --- | --- |
| `version(doc)` / `frontiers(doc)` / `doc_id(doc)` / `parent_id(doc)` | header reads from a prefix slice |
| `version_json(v)` / `frontiers_json(f)` | JSON forms, with peers as strings |
| `version_cmp(a, b)` | -1, 0, 1, or NULL if concurrent |
| `includes(doc, version)` | has the document integrated this version |
| `diff(doc, since = NULL)` | Loro update since a version (`55000` if before a shallow root) |
| `sync(doc, client_version)` → `(update, server_version, snapshot_required)` | one sync round |
| `export_snapshot(doc)` / `export_shallow(doc, keep_from)` | raw Loro bytes for clients |
| `pending(doc)` | updates waiting on dependencies, or NULL |
| `changes(doc, since = NULL)` → `(peer, actor, counter, lamport, committed_at, message, ops, deps, paths)` | history |
| `changed_paths(doc, since)` / `changed_roots(doc, since)` | what was written after a version |
| `stale_paths(doc, read_version, update)` | preview of the `40001` check |
| `compact(doc, keep_from = NULL)` / `compact_history(doc, keep interval)` | shallow snapshot |
| `repack(doc)` | same document with its change store rebuilt into full blocks: smaller and faster to decode |

### Bindings, journal and maintenance

| Function | Result |
| --- | --- |
| `attach(relation, doc_column = 'doc', projection_column, version_column, mode = 'checkpoint', journal = true, notify = true, allowed_roots, max_document_bytes, backfill = true)` | install a binding |
| `detach(relation, doc_column = 'doc')` | remove it (columns and journal rows are kept) |
| `reinstall()` | recreate binding triggers, e.g. after a restore |
| `append(relation, doc_id, update, actor = NULL)` → `seq` | journal-mode write |
| `current(doc)` / `current_jsonb(doc)` | journal-mode read: row plus unfolded appends |
| `fold(doc)` | fold appends into a document (maintenance does this) |
| `observe(doc_id, after_seq = 0, max_rows = 1000)` | committed journal rows after a sequence number |
| `maintain(max_documents, compact = true, fold_threshold, compact_threshold)` → jsonb | one maintenance pass |
| `status()`, `stat_*` views, `reset_stats()`, `stat_reset_time()`, `largest_documents(…)` | telemetry |

`loro.journal (seq, doc_id, relation, kind, update, from_version, to_version, actor, writers, paths, committed_at, xid)` and `loro.bindings` are registered with `pg_extension_config_dump` (the journal's sequence too), so `pg_dump` keeps them.

## Patch operations

`loro.patch(doc, ops)` takes one operation object or an array, applied in order as one Loro change. Paths are `/`-separated: `root/key/…`. List positions are integers, and tree nodes are written as `<counter>@<peer>`. Maps and lists missing along a path are created as mergeable containers, so concurrent creation of the same path converges instead of forking. An `as` alias in an earlier op can be referenced as `$alias` in later paths and node fields. Text positions count Unicode scalar values.

| `op` | Fields | Effect |
| --- | --- | --- |
| `set` | `path`, `value`, `container` | set a map key to a plain JSON value (last writer wins on the whole value); with `container` (`map`, `list`, `movable_list`, `text`, `tree`), create that container filled from `value`, so later edits inside it merge |
| `merge` | `path`, `value`, `null_deletes` | deep-merge an object into a map |
| `delete` | `path`, `len` | delete a key, or `len` list items |
| `clear` | `path` | clear a map, list or text |
| `insert` / `push` | `path`, `index`, `value`, `container` | insert into a list (`push` appends); `container` as for `set` |
| `move` | `path`, `from`, `to` | movable-list move |
| `text_insert` / `text_append` | `path`, `index`, `text` | edit text |
| `text_delete` | `path`, `index`, `len` | edit text |
| `text_splice` | `path`, `index`, `len`, `text` | replace a range |
| `text_set` | `path`, `text`, `by_line` | replace the whole text by minimal diff, so concurrent edits elsewhere survive |
| `mark` / `unmark` | `path`, `start`, `end`, `key`, `value` | rich-text style |
| `tree_create` | `tree`, `parent`, `index`, `as`, `meta`, `containers` | create a node, with metadata and child containers |
| `tree_move` | `tree`, `node`, `parent` + `index`, or `after` / `before` | move a node |
| `tree_delete` | `tree`, `node` | delete a node and its subtree |

## Errors

| SQLSTATE | Name | When |
| --- | --- | --- |
| `40001` | serialization_failure | stale read: the write touches containers changed since `read_version`; the detail is `stale paths: …` |
| `54000` | program_limit_exceeded | a size, memory or actor limit |
| `22023` | invalid_parameter_value | a malformed op, path, version or argument; a root of a different kind than requested |
| `22P03` | invalid_binary_representation | bytes that are not a valid envelope or Loro blob |
| `23514` | check_violation | a binding's `allowed_roots` (detail `roots: …; allowed: …`); `append` without row access |
| `55000` | object_not_in_prerequisite_state | history before a shallow root; `append` without a journal-mode binding |
| `42501` | insufficient_privilege | attach or detach by a non-owner |
| `42804` | datatype_mismatch | attach to columns of the wrong type, or to a generated projection column |
| `XX000` | internal_error | Loro or SPI failures that should not happen |

## Configuration

| Setting | Default | Context | Meaning |
| --- | --- | --- | --- |
| `pg_loro.max_document_size` | 64MB | superuser | largest stored envelope |
| `pg_loro.max_update_size` | 8MB | superuser | largest single update |
| `pg_loro.max_pending_size` | 4MB | superuser | largest pending buffer |
| `pg_loro.max_projection_size` | 32MB | superuser | largest JSON projection |
| `pg_loro.max_version_size` | 256kB | superuser | largest version vector or frontiers |
| `pg_loro.memory_budget` | 256MB | superuser | Loro memory budget per open document |
| `pg_loro.max_actors` | 1024 | superuser | server-side actors per lineage |
| `pg_loro.actor` | (empty) | user | committing identity on journal rows (defaults to `session_user`) |
| `pg_loro.stale_detail` | on | user | include paths in `40001` details |
| `pg_loro.incremental_projection` | on | user | update binding projections in place (off: full rebuild per write) |
| `pg_loro.decode_cache_size` | 16MB | user | largest document a backend keeps decoded between calls (0 disables) |
| `pg_loro.log_min_duration` | 250ms | superuser | slow-operation log threshold (-1 disables) |
| `pg_loro.compact_threshold` | 8MB | sighup | maintenance compacts larger documents |
| `pg_loro.compact_keep_hours` | 168 | sighup | history kept by maintenance compaction; journal retention is at least 1 h |
| `pg_loro.fold_threshold` | 64 | sighup | unfolded appends that trigger a fold |
| `pg_loro.worker_enabled` | on | sighup | run the maintenance worker (preload only) |
| `pg_loro.worker_interval` | 1000ms | sighup | worker cycle; compaction runs every 60th cycle |
| `pg_loro.worker_batch` | 100 | sighup | documents per binding per cycle |
| `pg_loro.worker_database` | postgres | postmaster | database the worker maintains (preload only) |

## Installation and operations

The Dockerfile has three targets:

```sh
docker build -t pg-loro:pg19 .                                   # stock CNPG PG19 + pg_loro + tests (suite runs during build)
docker build --target artifacts -o out .                         # .so, control and SQL only
docker build --build-arg RUNTIME_BASE=aether-postgres:19.0 -t aether-postgres:19.0-loro .
```

In another image: `COPY --from=<artifacts> /usr/lib/postgresql/19/lib/pg_loro.so …` and `/usr/share/postgresql/19/extension/pg_loro*`.

**CloudNativePG.**

```yaml
spec:
  postgresql:
    shared_preload_libraries: [pg_loro]        # optional: shared telemetry + maintenance worker
    parameters:
      pg_loro.worker_database: app
  bootstrap:
    initdb:
      postInitApplicationSQL: ["CREATE EXTENSION pg_loro"]
  monitoring:
    customQueriesConfigMap: [{ name: pg-loro-monitoring, key: queries }]
```

Without preload, everything works except shared telemetry and the worker: run `SELECT loro.maintain()` from cron or a CronJob instead.

**Backups and restore.** Documents, bindings and the journal are in ordinary tables, and `pg_dump` and `pg_restore` keep them. After a logical restore, run `SELECT loro.reinstall()` to recreate binding triggers. `tests/07_recovery.sh` covers this path. Physical backups and replicas need nothing extra.

**Upgrades.** The envelope has a format byte. A future format will read the old one and write the new one on the next save.

## Testing

### Continuous verification

Proptest exercises CRDT convergence, stale writes, envelope decoding, shallow history and limits. Stateright explores out-of-order commits, fold retries, compaction and pruning. The [invariant registry](docs/invariants.md) maps `INV-LORO-01` through `06` to the code, PG19 regressions and Kani proofs.

**Journal ordering.** Sequence numbers reflect allocation order. A lower sequence can commit after a higher one has folded. A fold checks version coverage before acknowledging each append. If compaction raises `55000` because writers are active or appends remain, let the writers finish, fold the journal and retry compaction.

Run the fast and deep Rust checks from the repository root without PostgreSQL.

```sh
PROPTEST_CASES=128 cargo test --locked --no-default-features --lib -- --nocapture
VERIFY_DEEP=1 PROPTEST_CASES=2048 cargo test --locked --no-default-features --lib -- --nocapture
cargo clippy --locked --no-default-features --lib --tests -- -D warnings
```

GitLab runs `verify-mr` on merge requests and `verify-nightly` on scheduled pipelines. Both retain logs and regression seeds for 30 days. The optional scheduled `qualify-kani` job checks selected production functions separately. See the registry for exploration bounds and assumptions.

### PostgreSQL 19 tests and benchmarks

```sh
make test          # in-image: 7 SQL suites standalone + preloaded, recovery, concurrency, worker, composition
make interop       # loro-crdt (JS/WASM) <-> pg_loro, byte-for-byte (needs node on the host)
make bench         # docs/BENCHMARKS.md tables
make soak          # SOAK_MINUTES=10: growth, compaction, memory under continuous load
make lint          # rustfmt, Clippy and unsafe code checks
```

| Suite | Covers |
| --- | --- |
| `01_values` | constructors, versions, header slices, patch ops, limits |
| `02_merge_sync` | out-of-order and duplicate delivery, sync, diff, shallow history errors |
| `03_stale_reads` | stale-read detection, path details, merge opt-out, the TuesFriday merge |
| `04_bindings` | trigger, projection, version, root allow-list, journal paths and writers, attach privileges, dump config |
| `05_journal_rls` | journal visibility through RLS, append authorization, fold, owner-context maintenance |
| `06_telemetry` | counters, histograms, Prometheus series, privileges |
| `07_projection` | projection consistency after document changes |
| `07_recovery` | immediate (crash) stop under load, pending survival, dump/restore and reinstall |
| `08_concurrency` | 32 clients, a hot document and 200 cold ones, version chain, peer reuse |
| `08_journal` | late commits, rolled-back folds, compaction races and restricted appends |
| `09_worker` | background fold and compaction, cluster-wide telemetry |
| `12_composition` | pg_lattice over a pg_loro projection, L3 sync (skipped without lattice) |
| `interop.cjs` | 10 JS↔SQL checks |

The GitLab image build runs the full PG19 suite before publishing the image.

## Limits and open questions

- **Conflict precision.** If Loro cannot export the operations for a history span, the check falls back to whole containers and may reject disjoint edits.
- **Checkpoint mode is O(document) per write.** Use journal mode for large hot documents. Sub-document storage, splitting one document across rows, is not implemented.
- **Projection lag in journal mode.** The projection reflects the last fold. Read `current_jsonb` for up-to-date state.
- **No path-level authorization.** Authorization is per row. `allowed_roots` is the only intra-document control.
- **Cedar composition untested live.** It is tested through the RLS mechanism, not against a running pg_cedar.
- **Single architecture measured.** Benchmarks ran on aarch64 (Apple silicon, Colima VM).

License: Apache-2.0.
