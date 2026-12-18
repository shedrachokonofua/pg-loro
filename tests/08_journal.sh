#!/bin/sh
# Hold the first append open while another session commits and folds a higher seq.
set -eu
query(){ psql -XqAt -v ON_ERROR_STOP=1 "$@"; }
query <<'SQL'
CREATE EXTENSION pg_loro;
CREATE TABLE race(id int PRIMARY KEY, doc bytea NOT NULL, data jsonb);
SELECT loro.attach('race','doc','data',mode=>'journal');
INSERT INTO race VALUES(1,loro.new());
CREATE TABLE baseline AS SELECT loro.version(doc) AS v FROM race;
CREATE FUNCTION edit(k text) RETURNS bigint LANGUAGE SQL AS $$
 SELECT loro.append('race',loro.doc_id(doc),loro.diff(loro.patch(doc,
 jsonb_build_object('op','set','path','m/'||k,'value',1),k),loro.version(doc))) FROM race
$$;
SQL
query <<'SQL' &
BEGIN;
SELECT edit('first');
\! touch "$PGHOST/ready"
\! for i in $(seq 1 300); do test -e "$PGHOST/release" && break; sleep .05; done
COMMIT;
SQL
writer=$!
for i in $(seq 1 200); do test -e "$PGHOST/ready" && break; sleep .05; done
test -e "$PGHOST/ready"
query <<'SQL'
SET statement_timeout='5s';
SELECT edit('second');
BEGIN;
UPDATE race SET doc=loro.fold(doc);
ROLLBACK;
UPDATE race SET doc=loro.fold(doc);
DO $$ BEGIN ASSERT (SELECT data = '{"m":{"second":1}}' FROM race); END $$;
SQL
# Compact the checkpoint while the lower sequence is still uncommitted.
query <<'SQL'
SET statement_timeout='5s';
DO $$ BEGIN
 UPDATE race SET doc=loro.compact(doc);
 RAISE EXCEPTION 'compacted past a pending writer';
EXCEPTION WHEN SQLSTATE '55000' THEN NULL;
END $$;
SQL
touch "$PGHOST/release"
wait "$writer"
query <<'SQL'
DO $$ BEGIN ASSERT (SELECT loro.current_jsonb(doc) = '{"m":{"first":1,"second":1}}' FROM race); END $$;
SELECT loro.maintain(compact=>false,fold_threshold=>1);
DO $$ BEGIN
 ASSERT NOT EXISTS(SELECT FROM loro.journal WHERE kind='append');
 ASSERT (SELECT data = '{"m":{"first":1,"second":1}}' FROM race);
 BEGIN
 UPDATE race SET doc=loro.patch(doc,'{"op":"delete","path":"m/first"}','third',NULL,(SELECT v FROM baseline));
 RAISE EXCEPTION 'missed stale delete';
 EXCEPTION WHEN serialization_failure THEN NULL; END;
END $$;
UPDATE race SET doc=loro.compact(doc);
DO $$ BEGIN ASSERT (SELECT loro.to_jsonb(doc)=data FROM race); END $$;
SQL
query <<'SQL'
SELECT loro.attach('race','doc','data',mode=>'journal',allowed_roots=>ARRAY['m']);
DO $$ DECLARE d bytea := (SELECT doc FROM race);
BEGIN
 BEGIN
  PERFORM loro.append('race',loro.doc_id(d),loro.diff(loro.patch(d,
   '{"op":"set","path":"forbidden/key","value":1}','other'),loro.version(d)));
  RAISE EXCEPTION 'restricted append bypassed roots';
 EXCEPTION WHEN check_violation THEN NULL; END;
 BEGIN
  PERFORM loro.attach('race','doc',allowed_roots=>ARRAY['m,other']);
  RAISE EXCEPTION 'ambiguous root accepted';
 EXCEPTION WHEN invalid_parameter_value THEN NULL; END;
END $$;
SQL
