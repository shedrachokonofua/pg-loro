#!/bin/sh
# 09: the preloaded maintenance worker folds journal-mode documents and compacts large ones
# without any application involvement, and telemetry is cluster-wide (shared memory).
set -eu
q() { psql -XqAt -v ON_ERROR_STOP=1 "$@"; }

q <<'SQL'
SET client_min_messages = warning;
CREATE EXTENSION pg_loro;
ALTER SYSTEM SET pg_loro.fold_threshold = 10;
ALTER SYSTEM SET pg_loro.compact_threshold = '64kB';
ALTER SYSTEM SET pg_loro.compact_keep_hours = 0;
SELECT pg_reload_conf() \g /dev/null
CREATE TABLE hot (id int PRIMARY KEY, doc bytea, data jsonb);
SELECT count(*) = 1 FROM loro.attach('hot', 'doc', 'data', mode => 'journal');
INSERT INTO hot VALUES (1, loro.new(), NULL);
CREATE TABLE big (id int PRIMARY KEY, doc bytea, data jsonb);
SELECT count(*) = 1 FROM loro.attach('big', 'doc', 'data', journal => false);
INSERT INTO big VALUES (1, loro.new(), NULL);
DO $$
DECLARE d bytea := (SELECT doc FROM hot); v bytea; i int;
BEGIN
  FOR i IN 1..25 LOOP
    v := loro.version(d);
    d := loro.patch(d, jsonb_build_object('op','push','path','events','value', i), 'agent');
    PERFORM loro.append('hot', loro.doc_id(d), loro.diff(d, v));
  END LOOP;
END $$;
DO $$
DECLARE i int;
BEGIN
  FOR i IN 1..300 LOOP
    UPDATE big SET doc = loro.patch(doc, jsonb_build_object('op','text_set','path','body','text', md5(i::text) || repeat(md5((i*7)::text), 40)), 'writer');
  END LOOP;
END $$;
SQL
BEFORE=$(q -c "SELECT octet_length(doc) FROM big")

# The worker runs maintain(compact => true) on its first cycle after a restart.
pg_ctl -l "$PGHOST/log" -o "$(cat "$PGHOST/opts")" -w restart >/dev/null
i=0
until [ "$(q -c "SELECT jsonb_array_length(data -> 'events') FROM hot" 2>/dev/null)" = "25" ] \
   && [ "$(q -c "SELECT (loro.info(doc) ->> 'shallow') FROM big")" = "true" ]; do
    i=$((i + 1)); [ $i -gt 100 ] && { echo "worker did not fold/compact"; tail -20 "$PGHOST/log"; exit 1; }
    sleep 0.2
done
AFTER=$(q -c "SELECT octet_length(doc) FROM big")
q <<'SQL'
DO $$ BEGIN
  ASSERT (SELECT count(*) FROM loro.journal WHERE kind = 'append') = 0;
  ASSERT (SELECT data FROM big) = loro.to_jsonb((SELECT doc FROM big));
  ASSERT (SELECT value FROM loro.stat_counters WHERE metric = 'compaction_bytes_saved') > 0, 'worker activity visible cluster-wide';
  ASSERT (SELECT calls FROM loro.stat_latencies WHERE phase = 'compact') >= 1;
  ASSERT (loro.status() ->> 'preloaded')::boolean;
END $$;
SQL
grep -q "pg_loro_worker: started" "$PGHOST/log"
echo "  09_worker: ok (compacted $BEFORE -> $AFTER bytes)"
