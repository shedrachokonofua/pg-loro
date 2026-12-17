-- 04: table bindings: projection, version column, normalization, journal, NOTIFY,
-- root allow-lists, size limits, unchanged-skip, detach, backfill and pg_dump config.
\set ON_ERROR_STOP 1
SET client_min_messages = warning;
DROP EXTENSION IF EXISTS pg_loro CASCADE;
DROP TABLE IF EXISTS canvases, notes, gen CASCADE;
CREATE EXTENSION pg_loro;

CREATE FUNCTION pg_temp.expect_error(sql text, state text) RETURNS void LANGUAGE plpgsql AS $$
BEGIN
  EXECUTE sql;
  RAISE EXCEPTION 'expected SQLSTATE % from: %', state, sql;
EXCEPTION WHEN OTHERS THEN
  IF SQLSTATE <> state THEN
    RAISE EXCEPTION 'expected SQLSTATE %, got % (%) from: %', state, SQLSTATE, SQLERRM, sql;
  END IF;
END $$;

CREATE TABLE canvases (
  id      uuid PRIMARY KEY DEFAULT gen_random_uuid(),
  org_id  uuid NOT NULL,
  doc     bytea,
  data    jsonb,          -- ordinary column: pg_lattice, indexes, RLS and CDC see plain jsonb
  version bytea
);
SELECT relation, mode FROM loro.attach('canvases', 'doc', 'data', 'version',
  allowed_roots => ARRAY['canvas', 'meta']) \gset

-- The trigger sorts before pg_lattice's _lat_tg* sync triggers.
DO $$ BEGIN
  ASSERT (SELECT tgname FROM pg_trigger WHERE tgrelid = 'canvases'::regclass AND NOT tgisinternal) = '_a_loro_doc';
  ASSERT '_a_loro_doc' < '_lat_tg';
  ASSERT EXISTS (SELECT 1 FROM pg_indexes WHERE tablename = 'canvases' AND indexdef LIKE '%loro.doc_id(doc)%');
END $$;

-- Insert a fresh document: projection + version maintained, delta journaled.
INSERT INTO canvases (org_id, doc) VALUES
  ('00000000-0000-4000-8000-0000000000aa',
   loro.patch(loro.new(), '[{"op":"tree_create","tree":"canvas","as":"c","meta":{"kind":"card","x":10,"y":20}},
                            {"op":"set","path":"meta/title","value":"Incident 42"}]', 'human:shed'));
DO $$
DECLARE r canvases;
BEGIN
  SELECT * INTO r FROM canvases;
  ASSERT r.data #>> '{meta,title}' = 'Incident 42', r.data::text;
  ASSERT r.data #>> '{canvas,0,meta,kind}' = 'card';
  ASSERT r.version = loro.version(r.doc);
  ASSERT (SELECT count(*) FROM loro.journal WHERE doc_id = loro.doc_id(r.doc) AND kind = 'commit') = 1;
  -- tree structure, the new node's metadata (canvas/<node-id>) and the meta map
  ASSERT (SELECT paths FROM loro.journal WHERE doc_id = loro.doc_id(r.doc))
       = ARRAY['canvas', 'canvas/' || (SELECT id FROM loro.tree(r.doc, 'canvas')), 'meta'],
         (SELECT paths FROM loro.journal WHERE doc_id = loro.doc_id(r.doc))::text;
  ASSERT loro.get(r.doc, (SELECT paths[2] FROM loro.journal WHERE doc_id = loro.doc_id(r.doc)) || '/kind') = '"card"';
  ASSERT (SELECT relation FROM loro.journal WHERE doc_id = loro.doc_id(r.doc)) = 'canvases'::regclass;
  ASSERT (SELECT writers FROM loro.journal WHERE doc_id = loro.doc_id(r.doc)) = ARRAY['human:shed'];
  ASSERT (SELECT actor FROM loro.journal WHERE doc_id = loro.doc_id(r.doc)) = session_user;
END $$;

-- The binding owns the projection and version: direct writes are recomputed from the document.
UPDATE canvases SET data = '{"forged": true}', version = '\x00';
DO $$ BEGIN
  ASSERT (SELECT data = loro.to_jsonb(doc) AND version = loro.version(doc) FROM canvases), 'forged projection survived';
END $$;

-- The data column is queryable and indexable like any jsonb column.
CREATE INDEX ON canvases ((data #>> '{meta,title}'));
DO $$ BEGIN ASSERT (SELECT count(*) FROM canvases WHERE data #>> '{meta,title}' = 'Incident 42') = 1; END $$;

-- Updates journal exactly the committed delta, tagged with pg_loro.actor.
BEGIN;
SET LOCAL pg_loro.actor = 'agent:investigator';
UPDATE canvases SET doc = loro.patch(doc, '{"op":"set","path":"meta/status","value":"open"}', 'agent:investigator');
COMMIT;
DO $$
DECLARE j loro.journal; d bytea := (SELECT doc FROM canvases);
BEGIN
  SELECT * INTO j FROM loro.journal WHERE doc_id = loro.doc_id(d) ORDER BY seq DESC LIMIT 1;
  ASSERT j.actor = 'agent:investigator', j.actor;
  ASSERT j.writers = ARRAY['agent:investigator'], j.writers::text;
  ASSERT j.paths = ARRAY['meta'];
  ASSERT j.to_version = loro.version(d);
  -- replaying the journal reconstructs the document
  ASSERT loro.to_jsonb(loro.apply_batch(NULL, (SELECT array_agg(update ORDER BY seq) FROM loro.journal
                                                WHERE doc_id = loro.doc_id(d))))
       = loro.to_jsonb(d);
  ASSERT (SELECT count(*) FROM loro.observe(loro.doc_id(d))) = 2;
  ASSERT (SELECT count(*) FROM loro.observe(loro.doc_id(d), j.seq)) = 0;
END $$;

-- Rolled-back writes leave no journal rows.
BEGIN;
UPDATE canvases SET doc = loro.patch(doc, '{"op":"set","path":"meta/status","value":"rolled back"}');
ROLLBACK;
DO $$ BEGIN
  ASSERT (SELECT count(*) FROM loro.journal) = 2;
  ASSERT (SELECT data #>> '{meta,status}' FROM canvases) = 'open';
END $$;

-- Unchanged document (e.g. another column updated): no recompute, no journal row.
UPDATE canvases SET org_id = '00000000-0000-4000-8000-0000000000bb';
DO $$ BEGIN ASSERT (SELECT count(*) FROM loro.journal) = 2; END $$;

-- Client updates via loro.apply journal too; raw Loro blobs are normalized on write.
UPDATE canvases SET doc = loro.apply(doc, loro.diff(loro.patch(doc, '{"op":"set","path":"meta/owner","value":"bob"}', 'client')));
INSERT INTO canvases (org_id, doc) VALUES ('00000000-0000-4000-8000-0000000000aa',
  loro.export_snapshot(loro.patch(loro.new(), '{"op":"set","path":"meta/title","value":"raw"}')));
DO $$ BEGIN
  ASSERT (SELECT bool_and(loro.is_document(doc)) FROM canvases);
  ASSERT (SELECT data #>> '{meta,title}' FROM canvases WHERE data #>> '{meta,title}' = 'raw') = 'raw';
  ASSERT (SELECT data #>> '{meta,owner}' FROM canvases WHERE data #>> '{meta,title}' = 'Incident 42') = 'bob';
END $$;

-- Root allow-list: writes to other roots are rejected (23514) with the offending root.
SELECT pg_temp.expect_error($$UPDATE canvases SET doc = loro.patch(doc, '{"op":"set","path":"secrets/k","value":1}')$$, '23514');
DO $$
DECLARE detail text;
BEGIN
  UPDATE canvases SET doc = loro.patch(doc, '{"op":"set","path":"secrets/k","value":1}');
EXCEPTION WHEN check_violation THEN
  GET STACKED DIAGNOSTICS detail = PG_EXCEPTION_DETAIL;
  ASSERT detail LIKE 'roots: secrets; allowed: canvas, meta%', detail;
END $$;

-- NULL documents clear the projection.
INSERT INTO canvases (org_id, doc, data) VALUES ('00000000-0000-4000-8000-0000000000aa', NULL, '{"stale":true}');
DO $$ BEGIN ASSERT (SELECT data FROM canvases WHERE doc IS NULL) IS NULL; END $$;

-- Per-binding size limit (54000).
SELECT loro.attach('canvases', 'doc', 'data', 'version', allowed_roots => ARRAY['canvas','meta'], max_document_bytes => 4096) IS NOT NULL;
SELECT pg_temp.expect_error($$UPDATE canvases SET doc = loro.patch(doc, jsonb_build_object('op','set','path','meta/blob','value',(SELECT string_agg(md5(g::text), '') FROM generate_series(1, 600) g))) WHERE doc IS NOT NULL$$, '54000');

-- Generated projection columns are refused (pg_lattice needs ordinary columns).
CREATE TABLE gen (doc bytea, data jsonb GENERATED ALWAYS AS (loro.to_jsonb(doc)) STORED);
SELECT pg_temp.expect_error($$SELECT loro.attach('gen', 'doc', 'data')$$, '42804');
SELECT pg_temp.expect_error($$SELECT loro.attach('gen', 'data')$$, '42804');

-- Backfill: attaching an existing table normalizes and projects existing rows.
CREATE TABLE notes (id serial PRIMARY KEY, doc bytea, body jsonb);
INSERT INTO notes (doc) SELECT loro.export_snapshot(loro.from_json(jsonb_build_object('n', jsonb_build_object('i', g))))
  FROM generate_series(1, 50) g;
SELECT loro.attach('notes', 'doc', 'body', journal => false) IS NOT NULL;
DO $$ BEGIN
  ASSERT (SELECT count(*) FROM notes WHERE loro.is_document(doc) AND body IS NOT NULL) = 50;
  ASSERT (SELECT sum((body #>> '{n,i}')::int) FROM notes) = 1275;
  ASSERT NOT EXISTS (SELECT 1 FROM loro.journal j JOIN notes n ON loro.doc_id(n.doc) = j.doc_id), 'journal => false';
END $$;

-- Detach removes the trigger; the column becomes plain bytea again.
DO $$ BEGIN
  ASSERT loro.detach('notes', 'doc');
  ASSERT NOT EXISTS (SELECT 1 FROM pg_trigger WHERE tgrelid = 'notes'::regclass AND NOT tgisinternal);
  ASSERT NOT EXISTS (SELECT 1 FROM loro.bindings WHERE relation = 'notes'::regclass);
END $$;

-- Only the table owner may attach.
CREATE ROLE loro_intruder;
GRANT USAGE ON SCHEMA loro TO loro_intruder;
SET ROLE loro_intruder;
SELECT pg_temp.expect_error($$SELECT loro.attach('notes', 'doc')$$, '42501');
SELECT pg_temp.expect_error($$INSERT INTO loro.journal (doc_id, kind, update, from_version, to_version) VALUES (gen_random_uuid(), 'commit', '\x', '\x', '\x')$$, '42501');
RESET ROLE;
DROP OWNED BY loro_intruder; DROP ROLE loro_intruder;

-- Bindings and journal are dumped as extension configuration; reinstall restores triggers.
DO $$ BEGIN
  ASSERT (SELECT array_agg(c::regclass::text ORDER BY c::regclass::text) FROM pg_extension e, unnest(e.extconfig) c
          WHERE e.extname = 'pg_loro') = ARRAY['loro.bindings', 'loro.journal', 'loro.journal_seq_seq'];
  ASSERT loro.reinstall() = 1;
END $$;

DROP TABLE canvases, notes, gen;
SELECT '04_bindings: ok';
