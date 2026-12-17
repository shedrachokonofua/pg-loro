# pg_loro

Experimental PostgreSQL 19 extension for Loro 1.21.1. The WIP exposes four Rust/pgrx primitives to trusted callers. It requires no preload, network service or background worker.

## Run the interoperability test

From the project root with Docker, Node 24 and npm installed, run

```sh
docker build -t pg-loro:pg19 .
npm ci --prefix tests --ignore-scripts
node tests/postgres.cjs pg-loro:pg19
```

The test uses a disposable database with networking disabled. JavaScript creates a canvas and agent workspace. Postgres merges a concurrent block move and Unicode edit, handles duplicate delivery, and restores an out-of-order update after a restart and transaction rollback. JavaScript checks the snapshot, incremental diff, and version vector.

## SQL contract

Install with `CREATE EXTENSION pg_loro`. The fixed schema is `loro`. Function execution is revoked from PUBLIC.

| Function | Result |
| --- | --- |
| `loro.apply_update(snapshot, pending, delta)` | One row containing next_snapshot, next_pending, version_vector and data |
| `loro.version_vector(snapshot)` | Binary integrated version |
| `loro.diff(snapshot, since)` | Binary changes from a known version |
| `loro.to_jsonb(snapshot)` | Read projection of integrated state |

All inputs are bytea. Supply a full snapshot exported by Loro and an empty bytea for the initial pending buffer. Persist both output buffers together, even when next_pending is empty. [Loro snapshots omit updates awaiting dependencies](https://www.loro.dev/docs/tutorial/persistence). The version vector covers integrated operations only. Keep raw state private to one authorization domain. JSONB is a derived read model and cannot reconstruct history.

A caller with a single locked document row can apply a delta atomically using a parameterized statement.

```sql
UPDATE workspace
SET (snapshot, pending, version_vector, data) =
    (SELECT * FROM loro.apply_update(snapshot, pending, $1))
WHERE org_id = $2 AND id = $3 AND epoch = $4;
```

Check the affected row count. The caller owns authentication, authorization, epoch management, validation and commit acknowledgments. This example assumes an ordinary data column.

## Limits and open work

Trusted synthetic inputs only. Full checkpoints and JSON projections are capped at 4 MiB each, pending data at 1 MiB, deltas at 256 KiB and vectors at 64 KiB. The 64 MiB Loro memory budget is estimated. It does not bound total backend memory or transient allocations. No shallow snapshots, automatic compaction, durable journal, cross-document transactions API or authorization layer are provided. Qualify resource usage and encoding compatibility before deployment.
