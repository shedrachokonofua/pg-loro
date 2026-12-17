#!/bin/sh
# 11: soak. Agents patch a pool of workspaces for SOAK_MINUTES while the maintenance worker
# folds, compacts and prunes. Every minute it samples document size, journal size, backend
# memory and the worker's progress, and at the end asserts:
#   * the largest document stays under a bound (compaction keeps up with growth)
#   (journal rows grow: they are pruned after max(compact_keep_hours, 1h))
#   * backend RSS does not grow from the second sample on (no leak per operation)
#   * every projection still equals its document
set -eu
q() { psql -XqAt -v ON_ERROR_STOP=1 "$@"; }
export PGOPTIONS='-c client_min_messages=warning'
MIN="${SOAK_MINUTES:-10}"

q <<'SQL'
CREATE EXTENSION pg_loro;
ALTER SYSTEM SET pg_loro.compact_threshold = '256kB';
ALTER SYSTEM SET pg_loro.compact_keep_hours = 0;
ALTER SYSTEM SET pg_loro.worker_interval = 1000;
SELECT pg_reload_conf() \g /dev/null
CREATE TABLE ws (id int PRIMARY KEY, doc bytea NOT NULL, data jsonb);
SELECT FROM loro.attach('ws', 'doc', 'data') \g /dev/null
INSERT INTO ws SELECT g, loro.new() FROM generate_series(1, 50) g;
CREATE TABLE samples (minute int, max_doc int, journal_rows bigint, rss_kb bigint, compactions bigint);
SQL

cat > "$PGHOST/agent.sql" <<'SQL'
\set id random(1, 50)
\set n random(1, 1000)
UPDATE ws SET doc = loro.patch(doc, jsonb_build_array(
  jsonb_build_object('op','text_set','path','notes','text', md5(:n::text) || ' ' || md5((:n * 3)::text)),
  jsonb_build_object('op','set','path','findings/k' || (:n % 40),'value', :n),
  jsonb_build_object('op','push','path','events','value', :n)), 'agent:' || (:client_id % 6)) WHERE id = :id;
UPDATE ws SET doc = loro.patch(doc, '{"op":"clear","path":"events"}', 'janitor') WHERE id = :id AND jsonb_array_length(data -> 'events') > 200;
SQL

# A long-lived session whose RSS we sample: it reads every document each minute.
mkfifo "$PGHOST/reader.in"
psql -XqAt -o "$PGHOST/reader.out" < "$PGHOST/reader.in" &
READER=$!
exec 3>"$PGHOST/reader.in"

pgbench -n -c 8 -j 4 -T $((MIN * 60)) -f "$PGHOST/agent.sql" >"$PGHOST/soak.out" 2>&1 &
BENCH=$!
m=0
while [ $m -lt "$MIN" ]; do
    sleep 60
    m=$((m + 1))
    cat >&3 <<SQL
SELECT sum(octet_length(loro.to_jsonb(doc)::text)) FROM ws \g /dev/null
SELECT count(*) FROM ws, loro.changes(doc) \g /dev/null
INSERT INTO samples SELECT $m, (SELECT max(octet_length(doc)) FROM ws), (SELECT count(*) FROM loro.journal),
  substring(pg_read_file('/proc/' || pg_backend_pid() || '/status') FROM 'VmRSS:\\s*([0-9]+) kB')::bigint,
  (SELECT calls FROM loro.stat_latencies WHERE phase = 'compact');
SQL
done
wait $BENCH
exec 3>&-
wait $READER

echo "| Minute | Largest document | Journal rows | Reader RSS (kB) | Compactions |"
echo "| ---: | ---: | ---: | ---: | ---: |"
q -c "SELECT '| ' || minute || ' | ' || max_doc || ' | ' || journal_rows || ' | ' || rss_kb || ' | ' || compactions || ' |' FROM samples ORDER BY minute"
grep -E "^(number of transactions actually processed|number of failed transactions|tps)" "$PGHOST/soak.out" | sed 's/^/    /'
q <<'SQL'
DO $$
DECLARE first_rss bigint; last_rss bigint;
BEGIN
  ASSERT (SELECT count(*) FROM samples) >= 2, 'need at least 2 samples (SOAK_MINUTES >= 2)';
  ASSERT (SELECT max(max_doc) FROM samples) < 2 * 1024 * 1024, 'documents bounded by compaction';
  ASSERT (SELECT max(compactions) FROM samples) > 0, 'worker compacted';
  SELECT rss_kb INTO first_rss FROM samples ORDER BY minute OFFSET 1 LIMIT 1;
  SELECT rss_kb INTO last_rss FROM samples ORDER BY minute DESC LIMIT 1;
  ASSERT last_rss <= first_rss * 1.25 + 8192, format('reader RSS grew %s -> %s kB', first_rss, last_rss);
  ASSERT (SELECT bool_and(data = loro.to_jsonb(doc)) FROM ws);
END $$;
SQL
echo "  11_soak: ok"
