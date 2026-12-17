#!/bin/sh
# 07: crash recovery and dump/restore.
# * Kill -9 the postmaster mid-workload; after recovery every committed document is
#   consistent with its replayed journal and pending (out-of-order) updates survive.
# * pg_dump/pg_restore keeps bindings, journal and documents; loro.reinstall() restores triggers.
set -eu
q() { psql -XqAt -v ON_ERROR_STOP=1 "$@"; }

q <<'SQL'
SET client_min_messages = warning;
CREATE EXTENSION pg_loro;
CREATE TABLE ws (id int PRIMARY KEY, doc bytea NOT NULL, data jsonb);
SELECT count(*) = 1 FROM loro.attach('ws', 'doc', 'data');
INSERT INTO ws SELECT g, loro.from_json(jsonb_build_object('meta', jsonb_build_object('id', g))) FROM generate_series(1, 20) g;
-- a document holding an update whose dependency has not arrived yet
CREATE TABLE stash (u bytea);
DO $$
DECLARE base bytea := (SELECT doc FROM ws WHERE id = 1); p bytea; first bytea; second bytea;
BEGIN
  p := loro.patch(base, '{"op":"text_insert","path":"r","text":"a"}', 'peer');
  first := loro.diff(p, loro.version(base));
  p := loro.patch(p, '{"op":"text_append","path":"r","text":"b"}', 'peer');
  second := loro.diff(p, loro.version(loro.apply(base, first)));
  UPDATE ws SET doc = loro.apply(doc, second) WHERE id = 1;
  INSERT INTO stash VALUES (first);
END $$;
SQL

# Concurrent writers, then an immediate (crash) stop while they run.
cat > "$PGHOST/w.sql" <<'SQL'
\set id random(2, 20)
UPDATE ws SET doc = loro.patch(doc, jsonb_build_object('op','text_append','path','log','text','x'), 'agent:' || :client_id) WHERE id = :id;
SQL
pgbench -n -c 8 -T 30 -f "$PGHOST/w.sql" >/dev/null 2>&1 &
BENCH=$!
sleep 3
pg_ctl -m immediate -w stop >/dev/null
wait $BENCH 2>/dev/null || true
pg_ctl -l "$PGHOST/log" -o "$(cat "$PGHOST/opts")" -w start >/dev/null

q <<'SQL'
DO $$
DECLARE r record; n int := 0;
BEGIN
  FOR r IN SELECT id, doc, data FROM ws LOOP
    -- envelope intact, projection consistent, journal replays to the same state
    ASSERT loro.is_document(r.doc);
    ASSERT r.data = loro.to_jsonb(r.doc), r.id::text;
    ASSERT loro.to_jsonb(loro.apply_batch(NULL, (SELECT array_agg(update ORDER BY seq) FROM loro.journal
                                                  WHERE doc_id = loro.doc_id(r.doc)))) = loro.to_jsonb(r.doc),
           'journal replay ' || r.id;
    n := n + coalesce(length(loro.text(r.doc, 'log')), 0);
  END LOOP;
  ASSERT n > 0, 'workload committed something before the crash';
  -- every committed transaction appended exactly one "x"
  ASSERT n = (SELECT count(*) FROM loro.journal WHERE 'log' = ANY (paths)), format('%s vs %s', n, (SELECT count(*) FROM loro.journal WHERE 'log' = ANY (paths)));
  -- the pending update survived the crash and integrates when its dependency arrives
  ASSERT loro.pending((SELECT doc FROM ws WHERE id = 1)) IS NOT NULL;
  UPDATE ws SET doc = loro.apply(doc, (SELECT u FROM stash)) WHERE id = 1;
  ASSERT loro.text((SELECT doc FROM ws WHERE id = 1), 'r') = 'ab';
  RAISE NOTICE 'recovered % committed appends', n;
END $$;
SQL

# Dump and restore into a fresh database.
pg_dump -Fc -f "$PGHOST/dump" postgres
createdb restored
pg_restore -d restored "$PGHOST/dump" 2>"$PGHOST/restore.err" || { cat "$PGHOST/restore.err"; exit 1; }
q -d restored <<'SQL'
DO $$ BEGIN
  ASSERT (SELECT count(*) FROM loro.bindings) = 1;
  ASSERT (SELECT count(*) FROM ws) = 20;
  ASSERT (SELECT count(*) FROM loro.journal) > 8;
  ASSERT (SELECT bool_and(data = loro.to_jsonb(doc)) FROM ws);
END $$;
SELECT loro.reinstall();
UPDATE ws SET doc = loro.patch(doc, '{"op":"set","path":"meta/restored","value":true}') WHERE id = 2;
DO $$ BEGIN
  ASSERT (SELECT data #>> '{meta,restored}' FROM ws WHERE id = 2) = 'true', 'trigger active after restore';
END $$;
SQL
echo "  07_recovery: ok"
