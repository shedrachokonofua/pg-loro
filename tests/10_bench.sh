#!/bin/sh
# 10: benchmarks. Prints markdown tables (copied into README.md).
#   * latency of each operation at 3 document sizes (median / p95 of N runs)
#   * WAL bytes per write: checkpoint binding vs journal-mode append vs plain bytea UPDATE
#   * pgbench throughput: many documents vs one hot document, checkpoint vs journal mode
#   * peak backend memory for the largest document
set -eu
q() { psql -XqAt -v ON_ERROR_STOP=1 "$@"; }
export PGOPTIONS='-c client_min_messages=warning'
RUNS="${BENCH_RUNS:-200}"
SECS="${BENCH_SECS:-10}"

q <<'SQL'
SET client_min_messages = warning;
CREATE EXTENSION pg_loro;
-- Synthetic agent workspace: a block tree with text bodies, a findings map, an event log.
CREATE FUNCTION mkdoc(blocks int) RETURNS bytea LANGUAGE plpgsql AS $$
DECLARE d bytea := loro.new(); i int; ops jsonb;
BEGIN
  FOR i IN 1..blocks LOOP
    ops := jsonb_build_array(
      jsonb_build_object('op','tree_create','tree','blocks','meta', jsonb_build_object('kind','note','n',i),
                         'containers', jsonb_build_object('body', jsonb_build_object('kind','text','value',
                            'Observation ' || i || ': ' || string_agg_md5(i)))),
      jsonb_build_object('op','set','path','findings/k' || i,'value', i),
      jsonb_build_object('op','push','path','events','value', jsonb_build_object('i', i, 'at', 'agent:' || (i % 5))));
    d := loro.patch(d, ops, 'agent:' || (i % 5));
  END LOOP;
  RETURN d;
END $$;
CREATE FUNCTION string_agg_md5(i int) RETURNS text LANGUAGE sql IMMUTABLE
  RETURN (SELECT string_agg(md5((i * 1000 + g)::text), ' ') FROM generate_series(1, 4) g);
CREATE TABLE sizes (name text PRIMARY KEY, doc bytea);
INSERT INTO sizes VALUES ('small', mkdoc(10)), ('medium', mkdoc(300)), ('large', mkdoc(3000));
-- behind: the version one change ago (a client that missed one edit)
-- upd: a client's one-field update against the current version
ALTER TABLE sizes ADD behind bytea, ADD upd bytea;
UPDATE sizes SET behind = loro.version(doc), doc = loro.patch(doc, '{"op":"set","path":"findings/last","value":1}', 'agent:1');
UPDATE sizes SET upd = loro.diff(loro.patch(doc, '{"op":"set","path":"client/x","value":1}', 'client'), loro.version(doc));
-- bound: the same documents in a binding (projection + version columns)
CREATE TABLE bound (name text PRIMARY KEY, doc bytea NOT NULL, data jsonb, version bytea);
SELECT FROM loro.attach('bound', 'doc', 'data', 'version');
INSERT INTO bound SELECT name, doc FROM sizes;

-- time `sql` RUNS times, $1 = the size name; median and p95 in microseconds. Documents are
-- read from the table as stored (TOASTed), like an application would.
CREATE FUNCTION bench(sql text, d text, runs int) RETURNS TABLE (p50 numeric, p95 numeric) LANGUAGE plpgsql AS $$
DECLARE t timestamptz; xs numeric[] := '{}'; i int;
BEGIN
  EXECUTE sql USING d;  -- warm
  FOR i IN 1..runs LOOP
    t := clock_timestamp();
    EXECUTE sql USING d;
    xs := xs || (extract(epoch FROM clock_timestamp() - t) * 1e6)::numeric;
  END LOOP;
  RETURN QUERY SELECT round(percentile_cont(0.5) WITHIN GROUP (ORDER BY x)::numeric), round(percentile_cont(0.95) WITHIN GROUP (ORDER BY x)::numeric)
    FROM unnest(xs) x;
END $$;
SQL

echo
echo "#### Document sizes"
echo
echo "| Document | Blocks | Envelope bytes | Changes | JSON projection bytes |"
echo "| --- | ---: | ---: | ---: | ---: |"
q -F ' | ' -c "SELECT '| ' || name, CASE name WHEN 'small' THEN 10 WHEN 'medium' THEN 300 ELSE 3000 END, octet_length(doc), loro.info(doc)->>'changes', octet_length(loro.to_jsonb(doc)::text) || ' |' FROM sizes ORDER BY octet_length(doc)"

echo
echo "#### Operation latency (µs, median / p95 of $RUNS runs, single backend)"
echo
echo "| Operation | small | medium | large |"
echo "| --- | ---: | ---: | ---: |"
row() {
  label="$1"; sql="$2"; runs="${3:-$RUNS}"
  line="| $label"
  for n in small medium large; do
    r=$(q -c "SELECT p50 || ' / ' || p95 FROM bench(\$q\$$sql\$q\$, '$n', $runs)")
    line="$line | $r"
  done
  echo "$line |"
}
row "loro.version (header only)"            'SELECT loro.version(doc) FROM sizes WHERE name = $1'
row "loro.get (repeat field read)" 'SELECT loro.get(doc, $p$findings/k1$p$) FROM sizes WHERE name = $1'
row "UPDATE bound row: unchanged document" 'UPDATE bound SET name = name WHERE name = $1'
row "loro.to_jsonb (repeat projection)"      'SELECT loro.to_jsonb(doc) FROM sizes WHERE name = $1'
row "loro.patch set 1 field (decode+edit+encode)" 'SELECT loro.patch(doc, $j${"op":"set","path":"findings/hot","value":1}$j$, $a$agent:0$a$) FROM sizes WHERE name = $1'
row "UPDATE bound row: patch 1 field (+ trigger, projection)" 'UPDATE bound SET doc = loro.patch(doc, jsonb_build_object($k$op$k$,$k$set$k$,$k$path$k$,$k$findings/hot$k$,$k$value$k$,random()), $a$agent:0$a$) WHERE name = $1'
row "loro.patch text_set on one block"      'SELECT loro.patch(doc, jsonb_build_object($k$op$k$,$k$text_set$k$,$k$path$k$,$k$summary$k$,$k$text$k$,$k$new summary$k$), $a$agent:0$a$) FROM sizes WHERE name = $1'
row "loro.apply 1 client update"            'SELECT loro.apply(doc, upd) FROM sizes WHERE name = $1'
row "loro.diff for a client 1 change behind" 'SELECT loro.diff(doc, behind) FROM sizes WHERE name = $1'
row "loro.sync for a client 1 change behind" 'SELECT update FROM sizes, loro.sync(doc, behind) WHERE name = $1'
row "loro.changes (full history)"           'SELECT count(*) FROM sizes, loro.changes(doc) WHERE name = $1' 20
row "loro.tree (all blocks as rows)"        'SELECT count(*) FROM sizes, loro.tree(doc, $t$blocks$t$) WHERE name = $1' 50
row "loro.repack (rebuild the change store)" 'SELECT loro.repack(doc) FROM sizes WHERE name = $1' 20
row "loro.compact (drop all history)"       'SELECT loro.compact(doc) FROM sizes WHERE name = $1' 20

echo
echo "#### WAL per write (medium document, 200 sequential writes, one field each)"
echo
q <<'SQL'
CREATE TABLE ck (id int PRIMARY KEY, doc bytea, data jsonb);
CREATE TABLE jn (id int PRIMARY KEY, doc bytea, data jsonb);
CREATE TABLE plain (id int PRIMARY KEY, doc bytea);
SELECT FROM loro.attach('ck', 'doc', 'data');
SELECT FROM loro.attach('jn', 'doc', 'data', mode => 'journal');
INSERT INTO ck SELECT 1, doc FROM sizes WHERE name = 'medium';
INSERT INTO jn SELECT 1, doc FROM sizes WHERE name = 'medium';
INSERT INTO plain SELECT 1, doc FROM sizes WHERE name = 'medium';
CHECKPOINT;
SQL
wal() { q -c "SELECT pg_current_wal_insert_lsn()"; }
walrun() {
  a=$(wal)
  q -c "DO \$\$ DECLARE i int; BEGIN FOR i IN 1..200 LOOP $1; COMMIT; END LOOP; END \$\$"
  b=$(wal)
  q -c "SELECT round(pg_wal_lsn_diff('$b', '$a') / 200)"
}
CK=$(walrun "UPDATE ck SET doc = loro.patch(doc, jsonb_build_object('op','set','path','findings/hot','value',i), 'agent:0') WHERE id = 1")
PL=$(walrun "UPDATE plain SET doc = loro.patch(doc, jsonb_build_object('op','set','path','findings/hot','value',i), 'agent:0') WHERE id = 1")
JN=$(walrun "PERFORM loro.append('jn', (SELECT loro.doc_id(doc) FROM jn), loro.diff(loro.patch((SELECT doc FROM jn), jsonb_build_object('op','set','path','findings/hot','value',i), 'agent:' || i), (SELECT loro.version(doc) FROM jn)))")
echo "| Write path | WAL bytes / write |"
echo "| --- | ---: |"
echo "| Checkpoint binding (envelope + projection + journal row) | $CK |"
echo "| Plain bytea column, no binding (envelope only) | $PL |"
echo "| Journal mode: loro.append (one journal row) | $JN |"

echo
echo "#### Throughput (pgbench, 16 clients, ${SECS}s)"
echo
q <<'SQL'
CREATE TABLE many (id int PRIMARY KEY, doc bytea, data jsonb);
SELECT FROM loro.attach('many', 'doc', 'data');
INSERT INTO many SELECT g, (SELECT doc FROM sizes WHERE name = 'small') FROM generate_series(1, 1000) g;
UPDATE many SET doc = loro.fork(doc);
SQL
cat > "$PGHOST/many.sql" <<'SQL'
\set id random(1, 1000)
UPDATE many SET doc = loro.patch(doc, '{"op":"text_append","path":"log","text":"."}', 'agent:' || :client_id) WHERE id = :id;
SQL
cat > "$PGHOST/hotck.sql" <<'SQL'
UPDATE ck SET doc = loro.patch(doc, '{"op":"text_append","path":"log","text":"."}', 'agent:' || (:client_id % 4)) WHERE id = 1;
SQL
ID=$(q -c "SELECT loro.doc_id(doc) FROM jn")
UPD=$(q -c "SELECT loro.diff(loro.patch(doc, '{\"op\":\"set\",\"path\":\"z/z\",\"value\":1}', 'bench'), loro.version(doc)) FROM jn")
echo "SELECT loro.append('jn', '$ID'::uuid, '$UPD'::bytea);" > "$PGHOST/hotjn.sql"
tps() { pgbench -n -c 16 -j 4 -T "$SECS" -f "$1" 2>/dev/null | sed -n 's/^tps = \([0-9.]*\).*/\1/p' | cut -d. -f1; }
lat() { pgbench -n -c 16 -j 4 -T "$SECS" -f "$1" 2>/dev/null | sed -n 's/^latency average = \([0-9.]*\).*/\1/p'; }
M=$(tps "$PGHOST/many.sql")
H=$(tps "$PGHOST/hotck.sql")
J=$(tps "$PGHOST/hotjn.sql")
echo "| Workload | Transactions / s |"
echo "| --- | ---: |"
echo "| 1,000 small documents, random edits (checkpoint binding) | $M |"
echo "| One medium document, all clients (checkpoint binding, serialized by row lock) | $H |"
echo "| One medium document, all clients (journal mode loro.append) | $J |"

echo
echo "#### Memory (backend peak RSS, large document)"
echo
echo "| Document bytes | Backend peak RSS (VmHWM) after to_jsonb + compact + changes + tree |"
echo "| ---: | ---: |"
q <<'SQL'
SELECT count(*) FROM (SELECT loro.to_jsonb(doc), loro.compact(doc), (SELECT count(*) FROM loro.changes(doc)),
                             (SELECT count(*) FROM loro.tree(doc, 'blocks')) FROM sizes WHERE name = 'large') x \g /dev/null
SELECT '| ' || (SELECT octet_length(doc) FROM sizes WHERE name = 'large') || ' | ' ||
       trim(substring(pg_read_file('/proc/' || pg_backend_pid() || '/status') FROM 'VmHWM:\s*([0-9]+ kB)')) || ' |';
SQL
echo
echo "  10_bench: ok"
