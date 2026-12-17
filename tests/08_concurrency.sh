#!/bin/sh
# 08: concurrency. 32 clients write one hot document and 200 cold documents at once.
# Row locks serialize writers per document; every committed edit must be present exactly
# once, versions must stay monotonic, and per-actor peers must never be reused concurrently.
set -eu
q() { psql -XqAt -v ON_ERROR_STOP=1 "$@"; }

q <<'SQL'
SET client_min_messages = warning;
CREATE EXTENSION pg_loro;
CREATE TABLE ws (id int PRIMARY KEY, doc bytea NOT NULL, data jsonb);
SELECT count(*) = 1 FROM loro.attach('ws', 'doc', 'data');
INSERT INTO ws SELECT g, loro.new() FROM generate_series(0, 200) g;
SQL

cat > "$PGHOST/hot.sql" <<'SQL'
UPDATE ws SET doc = loro.patch(doc, jsonb_build_object('op','push','path','events','value', :client_id), 'agent:' || (:client_id % 4)) WHERE id = 0;
SQL
cat > "$PGHOST/cold.sql" <<'SQL'
\set id random(1, 200)
UPDATE ws SET doc = loro.patch(doc, jsonb_build_object('op','text_append','path','log','text','.'), 'agent:' || :client_id) WHERE id = :id;
SQL
pgbench -n -c 16 -j 4 -T 15 -f "$PGHOST/hot.sql" >"$PGHOST/hot.out" 2>&1 &
H=$!
pgbench -n -c 16 -j 4 -T 15 -f "$PGHOST/cold.sql" >"$PGHOST/cold.out" 2>&1
wait $H
grep -E "^(number of transactions actually processed|number of failed transactions|tps)" "$PGHOST/hot.out" "$PGHOST/cold.out" | sed 's/^/    /'
HOT=$(sed -n 's/^number of transactions actually processed: \([0-9]*\).*/\1/p' "$PGHOST/hot.out")
COLD=$(sed -n 's/^number of transactions actually processed: \([0-9]*\).*/\1/p' "$PGHOST/cold.out")

q -c "CREATE TABLE expected AS SELECT $HOT AS hot, $COLD AS cold"
q <<'SQL'
DO $$
DECLARE hot int := (SELECT hot FROM expected); cold int := (SELECT cold FROM expected);
        d bytea := (SELECT doc FROM ws WHERE id = 0);
BEGIN
  ASSERT jsonb_array_length(loro.get(d, 'events')) = hot, format('hot %s vs %s', jsonb_array_length(loro.get(d, 'events')), hot);
  ASSERT (SELECT sum(coalesce(length(loro.text(doc, 'log')), 0)) FROM ws WHERE id > 0) = cold, 'cold';
  -- 4 actors on the hot document: exactly 4 peers despite thousands of writes
  ASSERT (SELECT count(*) FROM jsonb_object_keys(loro.version_json(loro.version(d)))) = 4,
         loro.version_json(loro.version(d))::text;
  ASSERT (SELECT count(*) FROM loro.journal WHERE doc_id = loro.doc_id(d)) = hot;
  -- journal versions are a strictly increasing chain
  ASSERT NOT EXISTS (
    SELECT 1 FROM (SELECT to_version, lead(from_version) OVER (ORDER BY seq) nxt FROM loro.journal WHERE doc_id = loro.doc_id(d)) c
    WHERE nxt IS NOT NULL AND loro.version_cmp(to_version, nxt) IS DISTINCT FROM 0);
  ASSERT (SELECT bool_and(data = loro.to_jsonb(doc)) FROM ws);
END $$;
SQL
echo "  08_concurrency: ok (hot=$HOT cold=$COLD)"
