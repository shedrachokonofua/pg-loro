# pg_loro architecture

This page explains why pg_loro is shaped the way it is. The [README](../README.md) covers usage, and [SPEC.md](SPEC.md) covers the byte format and semantics.

## Starting point

A Loro document is a replicated data structure: any replica can edit it, and replicas that exchange updates converge. PostgreSQL already gives the things a document store needs: transactions, row locks, WAL, replication, backups and row-level authorization. The question is how to give PostgreSQL the Loro operations without a second system of record.

pg_loro answers it with four choices.

1. **A document is a column value.** It is one `bytea` and one MVCC tuple. A document's state and its pending out-of-order updates commit or roll back together, and there is nothing else to keep consistent. Every PostgreSQL mechanism (locks, WAL, replicas, `pg_dump`, RLS) applies unchanged.
2. **Functions are pure over values.** `loro.apply(doc, update) → doc` touches no tables. Callers compose functions with `UPDATE … SET doc = f(doc, …)`, and the row lock serializes writers to one document. The same functions work on variables, CTEs and other extensions' columns.
3. **Bindings are opt-in triggers.** Projection, journal, limits and the root allow-list are side effects of storing a document, so they live in one `BEFORE` trigger per bound column. Unbound columns cost nothing beyond the functions called on them.
4. **No integration points.** pg_lattice, pg_cedar and applications see ordinary columns, tables, triggers and notifications. Nothing in pg_loro names another extension.

## The envelope

A Loro snapshot cannot hold updates whose dependencies have not arrived. Loro's documentation says to persist those separately. If they lived in a second column or table, a crash or a partial write could separate them from the snapshot. The envelope puts both in one value:

```
"PGLR" | format | flags | doc_id | parent_id | folded_seq | version | frontiers | fork_base | actors | pending | snapshot
```

The envelope also caches the version vector and frontiers. Version checks, sync handshakes, index expressions on `doc_id` and the trigger's no-change test therefore never decode Loro. The small sections come before the snapshot. The SQL wrappers for header reads pass `substring(doc FROM 1 FOR n)`, which PostgreSQL serves as a TOAST slice, so `loro.version` on a 1.3 MB document reads a few hundred bytes.

The envelope also carries identity. `doc_id` is stable across edits, so journals, notifications and appends can name a document independent of its table's key. `parent_id` and `fork_base` record lineage for fork and merge-back.

## Server-side actors

Every Loro writer needs a peer id, and version vectors grow by one entry per peer. Giving each SQL call a random peer would make a document's version vector as long as its edit count. pg_loro instead maps actor names (`agent:triage`, `human:alice`) to peers stored in the envelope. This is safe because two writers can only use the same peer on the same document if they both hold its row lock, and then they are not concurrent. A fork gets fresh peers for every actor, because the parent and the fork are concurrent replicas. Without fresh peers they would reuse the same (peer, counter) for different operations.

Commit messages carry `{"actor", "message"}`, so `loro.changes` can attribute every change, including changes from client peers that are not in the actor map.

## Mergeable containers

When a patch writes `findings/latency/p99` and `findings/latency` does not exist, pg_loro creates the intermediate maps with Loro's `ensure_mergeable_*`. Their container ids derive from the path, not from the creating operation. So if a JS client and an SQL patch both create `findings/latency` concurrently, both writes land in one map. Ordinary `insert_container` would create two maps, and one would silently win.

## Stale reads

CRDT convergence is mechanical: two concurrent rewrites of a sentence produce an interleaving neither writer intended. Agents need what optimistic concurrency gives a relational row: fail if what I read has changed. The check compares containers. For an incoming change it collects the containers the change writes. For the changes the document gained after the writer's `read_version`, it collects the containers those changes wrote or deleted. A non-empty intersection raises `40001` and names the paths.

Maps and trees are compared at a finer grain: a map write conflicts only on the same key, and a tree write only on the same node. Other containers (text, lists, counters) are compared whole. This matches how applications structure documents: one text per field, one map per object, one tree node per block. The error tells the writer which part of the document to re-read. Text-range granularity is possible later without changing the API.

## Projection

The JSON projection is written by the trigger into an ordinary column, not a generated column. There are three reasons:

- generated columns cannot call functions that read GUCs or allocate past limits in a controlled way;
- pg_lattice's L3 promotion adds its own trigger-maintained columns, which must see the projection in the same row update;
- applications index, publish and replicate the projection like any column.

The binding trigger is named `_a_loro_<column>` so it sorts before other `BEFORE` triggers, including pg_lattice's `_lat_tg*`.

A full projection costs O(document): decoding, building Loro's deep value, and converting it to `jsonb`. On the 1.3 MB benchmark document that is about 30 ms, most of a write. So the trigger updates the previous row's projection instead:

1. It lists the containers the write changed, from the oplog between the old and new versions. The journal needs the same list.
2. For each container, it walks up to the nearest ancestor reachable from a root through map keys only. That ancestor is the smallest subtree whose JSON is known to have changed and can be addressed by a `jsonb` path.
3. It keeps only the shallowest of nested paths, recomputes each subtree's value, and splices it into the old projection with `jsonb_set`. When a root became empty (empty roots are hidden), it uses `jsonb_delete_path` instead.

The splice is used only when the old projection is known to be this binding's projection of the old version. That means the same document id, a new version that includes the old version, a projection that is present and that the statement did not assign (the datum is byte-identical to OLD), and, for shallow documents, an old version at or past the shallow root. In every other case, and whenever a path's parent is missing from the old JSON, the trigger builds the full projection. `tests/sql/07_projection.sql` checks the result against a full projection after each of 400 random writes, covering every op kind, concurrent merges, and roots emptied and recreated. `pg_loro.incremental_projection = off` disables the splice.

The splice still costs O(projection) inside PostgreSQL, because `jsonb_set` rebuilds the value: 3.5 ms for 1.1 MB. Avoiding that would take a projection split across rows. That is the same structural change as sub-document storage, and it is not implemented.

**Decode cache.** A write decodes the document twice: once in `loro.patch`, and once in the binding trigger that receives the patch's output. Each backend keeps one decoded document together with its exact envelope bytes. Writes, the binding trigger, `loro.get` and `loro.to_jsonb` can populate this entry. A hit transfers ownership of the existing bytes. Observational reads return the entry only after success. Changing the memory, document or pending-update limits invalidates the entry on the next lookup. `Doc::open` of byte-identical input takes the cached document instead of decoding. Because the state is a function of the bytes, a hit is correct whatever happened in between: other writers, rollbacks, other documents. Only one entry is kept, and only for envelopes up to `pg_loro.decode_cache_size`. A hit also keeps the document's change store packed (see `loro.repack`).

## Journal

`loro.journal` has three jobs:

- **Change feed.** A `commit` row holds the exact delta between the old and new row versions, which is what observers need. Inserting it in the same transaction as the row update means rolled-back writes never appear. `pg_notify` is delivered only on commit.
- **Write path for hot documents.** Checkpoint mode costs O(document) per write in CPU and WAL. In journal mode a write is one insert of the update (`append`). Readers merge unfolded appends with `loro.current`, and maintenance folds them into the row. Folding writes the fold position (`folded_seq`) into the envelope, and the trigger marks those rows `folded`, so a fold applies exactly once.
- **History beyond compaction.** Journal rows keep deltas after the document itself has been compacted. They are pruned after `pg_loro.compact_keep_hours`, with a minimum of 1 hour.

Callers never write the journal directly. The trigger and `loro.append` insert rows as the journal's owner, by the same user switch PostgreSQL's RI triggers use. Reads go through RLS: a journal row is visible when the caller can see its source row under the caller's own privileges and policies. So the change feed of a table governed by pg_cedar is governed by pg_cedar too, without pg_loro knowing about it.

## Maintenance

`loro.maintain()` makes one bounded pass:

- it folds journal-mode documents with enough appends, or with old ones;
- it compacts documents above `pg_loro.compact_threshold`, keeping `pg_loro.compact_keep_hours` of history;
- it prunes the journal.

Each binding's work runs as the table's owner in a security-restricted context, as autovacuum does. Maintenance therefore never runs an owner's trigger with superuser rights, and that code cannot `SET ROLE` back. A failing binding is logged and skipped, and rows locked by writers are skipped (`SKIP LOCKED`). When the library is preloaded, a background worker calls `maintain` every `worker_interval` and compacts every 60th cycle. Without preload, run `maintain` from any scheduler.

## Memory and size

Loro allocates in Rust, outside PostgreSQL memory contexts, so pg_loro bounds Loro directly:

- every input is checked against a size limit before decoding;
- each open document runs under a Loro memory budget;
- every document is dropped before its function returns, except the one decoded document a backend may keep for reuse (bounded by `pg_loro.decode_cache_size`).

Rust panics are converted to PostgreSQL errors at the function boundary, so a Loro failure aborts the statement, not the backend.

## Telemetry

Counters and fixed-bucket latency histograms live in a small shared-memory segment behind one LWLock when the library is preloaded, and in backend-local memory otherwise. The views expose them three ways:

- raw;
- with percentiles;
- as flat Prometheus-style series, for the CNPG exporter or an OTel collector.

Slow operations log one line, which pg_otel ships as an OTLP log.

## Unsafe code

The crate denies `unsafe_code` by default. The exceptions are `pg.rs` for tuple and JSONB operations, extension initialization, the worker entry point, the shared telemetry declarations and `with_user`. The trigger and projection planner use safe interfaces. CI runs `tests/check_unsafe.sh` to check for nearby `SAFETY` comments on blocks, functions, implementations and attributes.

PostgreSQL process plumbing:

- reading `process_shared_preload_libraries_in_progress`;
- reserving the GUC prefix;
- defining the shared-memory lock;
- getting and setting the user id and security context (journal owner, table owner);
- three background-worker entry calls.

Datums handled in place, where the safe pgrx conversions would copy or re-parse megabytes per write:

- reading raw OLD/NEW attributes in the binding trigger, comparing them with `datumIsEqual`, and reading the OLD header in a 4 KiB slice, retrying with 64 KiB and then the full value if needed;
- checking attribute numbers and types before reading raw values, then reusing those checked columns for one `heap_modify_tuple`;
- building `jsonb` with `jsonb_in`, and splicing with `jsonb_set`, `jsonb_delete_path` and `jsonb #>` on a once-detoasted old projection;
- returning such a `jsonb` datum from a function.

Everything else is safe Rust over pgrx and Loro.
