# pg_loro 0.1 specification

This page is normative: the envelope format and the semantics that clients and other implementations can rely on. Section 4 lists the tests that check each rule.

## 1. Envelope (format 1)

All integers are little endian. Sections are `len u32 | bytes`.

| Offset | Size | Field |
| ---: | ---: | --- |
| 0 | 4 | magic `"PGLR"` |
| 4 | 1 | format, `1` |
| 5 | 1 | flags; bit 0 = shallow (history before some version was dropped) |
| 6 | 16 | `doc_id` (UUID bytes) |
| 22 | 16 | `parent_id` (UUID bytes; all zero for a root document) |
| 38 | 8 | `folded_seq` (i64): highest `loro.journal.seq` folded into this value |
| 46 | … | section `version`: Loro `VersionVector::encode` of the integrated ops, canonical (§2.3) |
|  | … | section `frontiers`: Loro `Frontiers::encode` |
|  | … | section `fork_base`: parent frontiers at fork time, empty for roots |
|  | … | section `actors`: JSON `[[actor, peer-decimal-string], …]`, empty if none |
|  | … | section `pending`: Loro updates waiting on missing dependencies, empty if none |
|  | … | section `snapshot`: Loro snapshot (or shallow snapshot if flag bit 0) |

A reader must reject:

- a value whose magic does not match;
- a format other than 1;
- a truncated section;
- trailing bytes after the last section.

Raw Loro blobs (no magic) are accepted as input to every reading function and are wrapped on write.

Header readers may parse a prefix of the value. If the prefix ends before the requested section, they must fall back to reading the whole value.

## 2. Semantics

### 2.1 Merge

`apply(doc, u)` imports `u` into the document, then retries every pending update. Updates whose dependencies are still missing are kept in `pending`, so that:

- `apply` is idempotent: `apply(apply(d, u), u) = apply(d, u)` (same state, version and pending);
- `apply` is order-independent: for any permutation of updates, the final state and version are equal, and `pending` is empty once all dependencies are present.

### 2.2 Patch

`patch(doc, ops, actor, message)` applies all ops as one Loro change:

- The change's peer is `actors[actor]`, allocated once per actor per document lineage from a random u64.
- The change's message is `{"actor": actor, "message": message}`.
- Intermediate maps and lists along a path are created as mergeable containers. Their ids are a function of the parent container and key, so concurrent creation converges.
- A root that exists with a different container kind is an error (`22023`). The exception is an empty root, which Loro treats as absent.

### 2.3 Versions

Version bytes returned by pg_loro are canonical: the version vector is encoded from entries sorted by peer. Two equal versions therefore have equal bytes. Wherever a version is accepted, frontiers are accepted too, and are converted with the document's oplog.

`version_cmp(a, b)` returns -1 if a < b, 0 if a = b, 1 if a > b, and NULL if a and b are concurrent.

### 2.4 Stale-read check

Given a document D, a read version R and an incoming change set C:

- W(C) is the set of containers C writes;
- M(D, R) is the set of containers written or deleted by changes in D that are not included in R.

If `on_stale = 'error'` and W(C) ∩ M(D, R) ≠ ∅, the operation raises `40001`. If `pg_loro.stale_detail` is on, the detail is `stale paths: p1, p2, …`, sorted, where each path is rendered by §2.5. Containers whose ancestors were deleted after R count as written.

### 2.5 Paths

A container's path is its root name followed by the index of each container below it:

- map key: the key;
- list or movable-list position: the decimal position;
- tree node: `counter@peer`.

Segments are joined with `/`. Journal `paths` and `changed_paths` contain every container written, including ancestors created along the way.

### 2.6 Fork and branch merge

`fork(doc, at)`:

- assigns a new `doc_id`;
- sets `parent_id` to the source's `doc_id`;
- stores the source's frontiers at the fork point (`at`, or current) in `fork_base`;
- gives every actor a fresh peer.

`branch_diff(base, branch)` is the Loro update containing the changes in `branch` that are not in `base`. Applying it to `base` merges the branch.

### 2.7 Compaction

`compact(doc, keep_from)` replaces the snapshot with a shallow snapshot rooted at `keep_from`, or at the current frontiers. It sets flag bit 0. State and version are unchanged.

After compaction:

- `diff(doc, since)` raises `55000` for a `since` before the shallow root;
- `sync(doc, v)` returns `snapshot_required = true` and a full shallow snapshot for such a `v`.

`repack(doc)` returns the same document with Loro's change store rebuilt. `doc_id`, `parent_id`, `fork_base`, actors, `folded_seq`, version, frontiers, history (including the shallow root) and pending updates are unchanged, and so is `to_jsonb`. Only the snapshot bytes differ.

### 2.8 Bindings

For a bound column, the binding trigger guarantees, on every inserted or updated row:

1. The column holds an envelope (raw blobs are wrapped and given a `doc_id`).
2. `octet_length(doc) ≤ max_document_bytes`, else `54000`.
3. If `allowed_roots` is set, every root container written in this update is in it, else `23514`.
4. The projection column equals `to_jsonb(doc)`, and the version column equals `version(doc)`. This holds whether the projection was rebuilt or updated in place (`pg_loro.incremental_projection`). A value the statement wrote to either column is replaced.
5. If journaling is enabled and the version advanced, exactly one `commit` row is inserted, with:
   - `update` = the Loro update from the old version to the new;
   - `from_version`, `to_version` = the canonical old and new versions;
   - `paths` = §2.5 paths of containers written by that update;
   - `writers` = the actors (or decimal peer ids for unknown peers) whose counters advanced;
   - `actor` = `pg_loro.actor`, else `session_user`;

   and, if notify is enabled, `pg_notify('loro', {"doc_id","seq","kind"})`.
6. If the document did not change (same `doc_id`, version, pending and `folded_seq`, with a non-NULL projection), no work is done.
7. Setting the column to NULL sets the projection and version to NULL.

### 2.9 Journal mode

`append(relation, doc_id, u)`:

- requires a journal-mode binding on `relation` (`55000`);
- requires the caller to be able to lock the source row `FOR KEY SHARE` (`23514`);
- inserts one `append` row.

`current(doc)` is `doc` with every `append` row of its `doc_id` with `seq > folded_seq` applied in sequence order. `fold(doc)` returns `current(doc)` with `folded_seq` set to the highest such sequence. The trigger then marks those rows `folded` and does not journal the fold as a commit.

### 2.10 Journal visibility

A journal row with a non-NULL `relation` is visible to a role iff that role can `SELECT` a row of `relation` whose `doc_id(doc_column)` equals the journal row's `doc_id`. This is evaluated with the role's privileges and the relation's RLS policies.

## 3. Limits

Each input is checked before it is decoded. If a limit is exceeded the operation raises `54000`:

| Input | Limit |
| --- | --- |
| envelope or raw document | `pg_loro.max_document_size` |
| single update | `pg_loro.max_update_size` |
| pending section | `pg_loro.max_pending_size` |
| projection | `pg_loro.max_projection_size` |
| version vectors and frontiers | `pg_loro.max_version_size` |
| actors per lineage | `pg_loro.max_actors` |

Decoded documents run under `pg_loro.memory_budget`.

## 4. Conformance tests

| Rule | Test |
| --- | --- |
| 1, 2.3 header slices | `tests/sql/01_values.sql` |
| 2.1 idempotence, order independence, pending | `tests/sql/02_merge_sync.sql`, `tests/interop.cjs` |
| 2.2 actors, mergeable containers | `tests/sql/01_values.sql`, `tests/08_concurrency.sh`, `tests/interop.cjs` |
| 2.4, 2.5 stale reads and paths | `tests/sql/03_stale_reads.sql`, `tests/sql/04_bindings.sql` |
| 2.6 fork and merge | `tests/sql/02_merge_sync.sql`, `tests/interop.cjs` |
| 2.7 compaction | `tests/sql/02_merge_sync.sql`, `tests/09_worker.sh`, `tests/interop.cjs` |
| 2.8 bindings | `tests/sql/04_bindings.sql`, `tests/sql/07_projection.sql`, `tests/07_recovery.sh`, `tests/12_composition.sh` |
| 2.9 journal mode | `tests/sql/05_journal_rls.sql`, `tests/09_worker.sh` |
| 2.10 visibility | `tests/sql/05_journal_rls.sql` |
| 3 limits | `tests/sql/01_values.sql`, `tests/sql/04_bindings.sql` |
