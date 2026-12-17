-- 01: document values, JSON patch ops, reads, versions and error codes.
\set ON_ERROR_STOP 1
SET client_min_messages = warning;
DROP EXTENSION IF EXISTS pg_loro CASCADE;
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

-- Envelope basics -----------------------------------------------------------
DO $$
DECLARE d bytea := loro.new('6f1d0c1e-0000-4000-8000-000000000001');
BEGIN
  ASSERT loro.is_document(d);
  ASSERT NOT loro.is_document('\x00'::bytea);
  ASSERT loro.doc_id(d) = '6f1d0c1e-0000-4000-8000-000000000001';
  ASSERT loro.parent_id(d) IS NULL;
  ASSERT loro.to_jsonb(d) = '{}'::jsonb;
  ASSERT loro.version_json(loro.version(d)) = '{}'::jsonb;
  ASSERT loro.doc_id(loro.new()) <> loro.doc_id(loro.new()), 'fresh ids are random';
END $$;

-- Every patch op --------------------------------------------------------------
CREATE TEMP TABLE t AS SELECT loro.patch(loro.new(), $j$[
  {"op":"set","path":"obs/cpu","value":85},
  {"op":"set","path":"obs/tags","value":["a","b"]},
  {"op":"merge","path":"obs","value":{"mem":12,"disk":null}},
  {"op":"set","path":"obs/note","container":"text","value":"seed"},
  {"op":"text_insert","path":"reason","index":0,"text":"Ship on Monday."},
  {"op":"text_set","path":"reason","text":"Ship on Tuesday."},
  {"op":"text_append","path":"reason","text":" 🧭"},
  {"op":"push","path":"log","value":"one"},
  {"op":"push","path":"log","value":"two"},
  {"op":"insert","path":"log","index":0,"value":"zero"},
  {"op":"delete","path":"log/1"},
  {"op":"push","path":"layers","container":"map","value":{"z":1}},
  {"op":"set","path":"order/x","value":1},
  {"op":"tree_create","tree":"blocks","as":"frame","meta":{"kind":"frame","x":10}},
  {"op":"tree_create","tree":"blocks","as":"note","containers":{"body":{"kind":"text","value":"Draft"}}},
  {"op":"tree_move","tree":"blocks","node":"$note","parent":"$frame"},
  {"op":"set","path":"blocks/$note/title","value":"Evidence"},
  {"op":"text_insert","path":"rich","text":"bold words"},
  {"op":"mark","path":"rich","start":0,"end":4,"key":"bold"}
]$j$, 'agent:research-1', 'seed workspace') AS d;

DO $$
DECLARE d bytea := (SELECT d FROM t); j jsonb;
BEGIN
  j := loro.to_jsonb(d);
  ASSERT j #>> '{obs,cpu}' = '85', j::text;
  ASSERT j #> '{obs,tags}' = '["a","b"]';
  ASSERT j #>> '{obs,mem}' = '12';
  ASSERT j #> '{obs,disk}' = 'null'::jsonb, 'merge without null_deletes stores null';
  ASSERT j #>> '{obs,note}' = 'seed';
  ASSERT j ->> 'reason' = 'Ship on Tuesday. 🧭', j ->> 'reason';
  ASSERT j -> 'log' = '["zero","two"]', (j -> 'log')::text;
  ASSERT loro.get(d, 'obs/cpu') = '85';
  ASSERT loro.get(d, 'nope/x') IS NULL;
  ASSERT loro.text(d, 'reason') = 'Ship on Tuesday. 🧭';
  ASSERT loro.text(d, 'obs/note') = 'seed';
  ASSERT (SELECT count(*) FROM loro.query(d, '$.obs.cpu')) = 1;
  ASSERT (SELECT array_agg(v) FROM loro.query(d, '$.log[*]') v) = ARRAY['"zero"'::jsonb, '"two"'];
  ASSERT loro.richtext(d, 'rich') -> 0 ->> 'insert' = 'bold', loro.richtext(d, 'rich')::text;
  ASSERT loro.richtext(d, 'rich') #>> '{0,attributes,bold}' = 'true';
  ASSERT loro.richtext(d, 'rich') -> 1 ->> 'insert' = ' words';
  -- tree rows, depth first
  ASSERT (SELECT count(*) FROM loro.tree(d, 'blocks')) = 2;
  ASSERT (SELECT depth FROM loro.tree(d, 'blocks') WHERE meta ->> 'title' = 'Evidence') = 1;
  ASSERT (SELECT parent FROM loro.tree(d, 'blocks') WHERE meta ->> 'title' = 'Evidence')
       = (SELECT id FROM loro.tree(d, 'blocks') WHERE meta ->> 'kind' = 'frame');
  ASSERT (SELECT meta ->> 'body' FROM loro.tree(d, 'blocks') WHERE depth = 1) = 'Draft';
  ASSERT loro.text(d, 'blocks/' || (SELECT id FROM loro.tree(d, 'blocks') WHERE depth = 1) || '/body') = 'Draft';
  -- info / actors
  ASSERT loro.info(d) -> 'actors' -> 0 ->> 'actor' = 'agent:research-1';
  ASSERT (loro.info(d) ->> 'pending_bytes')::int = 0;
  ASSERT (loro.info(d) ->> 'shallow')::boolean = false;
END $$;

-- A second patch by the same actor reuses its peer (version vector does not grow).
DO $$
DECLARE d bytea := (SELECT d FROM t); d2 bytea; d3 bytea;
BEGIN
  d2 := loro.patch(d, '{"op":"set","path":"obs/cpu","value":90}', 'agent:research-1');
  ASSERT (SELECT count(*) FROM jsonb_object_keys(loro.version_json(loro.version(d2))))
       = (SELECT count(*) FROM jsonb_object_keys(loro.version_json(loro.version(d))));
  d3 := loro.patch(d2, '{"op":"set","path":"obs/cpu","value":95}', 'human:shed');
  ASSERT (SELECT count(*) FROM jsonb_object_keys(loro.version_json(loro.version(d3))))
       = 1 + (SELECT count(*) FROM jsonb_object_keys(loro.version_json(loro.version(d2))));
  ASSERT loro.version_cmp(loro.version(d), loro.version(d2)) = -1;
  ASSERT loro.version_cmp(loro.version(d3), loro.version(d2)) = 1;
  ASSERT loro.version_cmp(loro.version(d2), loro.version(d2)) = 0;
  ASSERT loro.includes(d3, loro.version(d));
  ASSERT NOT loro.includes(d, loro.version(d3));
  ASSERT jsonb_array_length(loro.frontiers_json(loro.frontiers(d3))) = 1;
END $$;

-- patch_ex returns the update to broadcast and created aliases.
DO $$
DECLARE r record;
BEGIN
  SELECT * INTO r FROM loro.patch_ex(loro.new(), '[{"op":"tree_create","tree":"canvas","as":"card","meta":{"x":1}}]');
  ASSERT r.created ? 'card';
  ASSERT loro.to_jsonb(loro.apply(loro.new(), r.update)) #>> '{canvas,0,meta,x}' = '1',
         loro.to_jsonb(loro.apply(loro.new(), r.update))::text;
  ASSERT r.version = loro.version(r.doc);
END $$;

-- from_json
DO $$
DECLARE d bytea := loro.from_json('{"settings":{"theme":"dark"},"items":[1,2],"body":"hello"}');
BEGIN
  ASSERT loro.to_jsonb(d) = '{"settings":{"theme":"dark"},"items":[1,2],"body":"hello"}', loro.to_jsonb(d)::text;
END $$;

-- Raw Loro blobs are accepted wherever a document is.
DO $$
DECLARE d bytea := (SELECT d FROM t); raw bytea;
BEGIN
  raw := loro.export_snapshot(d);
  ASSERT NOT loro.is_document(raw);
  ASSERT loro.to_jsonb(raw) = loro.to_jsonb(d);
  ASSERT loro.is_document(loro.from_loro(raw));
  ASSERT loro.to_jsonb(loro.from_loro(raw)) = loro.to_jsonb(d);
END $$;

-- Errors carry stable SQLSTATEs.
SELECT pg_temp.expect_error($$SELECT loro.to_jsonb('\x50474c52'::bytea)$$, '22P03');
SELECT pg_temp.expect_error($$SELECT loro.to_jsonb('\xdeadbeef'::bytea)$$, '22P03');
SELECT pg_temp.expect_error($$SELECT loro.apply(loro.new(), '\x0102'::bytea)$$, '22P03');
SELECT pg_temp.expect_error($$SELECT loro.patch(loro.new(), '{"op":"explode"}')$$, '22023');
SELECT pg_temp.expect_error($$SELECT loro.patch(loro.new(), '{"op":"set","path":"x"}')$$, '22023');
SELECT pg_temp.expect_error($$SELECT loro.patch(loro.new(), '[{"op":"text_insert","path":"a","text":"x"},{"op":"push","path":"a","value":1}]')$$, '22023');
SELECT pg_temp.expect_error($$SELECT loro.patch(loro.new(), '{"op":"set","path":"a/b","value":1}', '')$$, '22023');
SELECT pg_temp.expect_error($$SELECT loro.patch(loro.new(), '{"op":"set","path":"a/b","value":1}', 'x', NULL, '\x00'::bytea, 'sometimes')$$, '22023');
SET pg_loro.max_update_size = '1kB';
SELECT pg_temp.expect_error($$SELECT loro.apply(loro.new(), loro.diff(loro.from_json(jsonb_build_object('t', repeat('x', 5000)))))$$, '54000');
RESET pg_loro.max_update_size;
SET pg_loro.max_projection_size = '1kB';
SELECT pg_temp.expect_error($$SELECT loro.to_jsonb(loro.from_json(jsonb_build_object('t', repeat('x', 5000))))$$, '54000');
RESET pg_loro.max_projection_size;

-- Header reads come from a prefix slice; they must equal a full decode, including the
-- fallback when the version vector does not fit the slice (200 peers ~ 2.4kB > 2048).
DO $$
DECLARE d bytea := loro.new(); i int; big bytea;
BEGIN
  FOR i IN 1..200 LOOP
    d := loro.patch(d, jsonb_build_object('op','set','path','m/k' || i,'value', i), 'actor-' || i);
  END LOOP;
  ASSERT octet_length(loro.version(d)) > 2048, octet_length(loro.version(d))::text;
  ASSERT loro.version(d) = loro._version_full(d);
  ASSERT loro.frontiers(d) = loro._frontiers_full(d);
  big := loro.patch(loro.new(), jsonb_build_object('op','set','path','x/y','value', (SELECT string_agg(md5(g::text), '') FROM generate_series(1, 20000) g)));
  ASSERT loro._version_head(substring(big FROM 1 FOR 2048)) = loro._version_full(big);
  ASSERT loro.doc_id(big) IS NOT NULL AND loro.parent_id(big) IS NULL;
  ASSERT loro.parent_id(loro.fork(big)) = loro.doc_id(big);
  -- raw Loro blobs: no identity, version through the full path
  ASSERT loro.doc_id(loro.export_snapshot(big)) IS NULL;
  ASSERT loro.version(loro.export_snapshot(big)) = loro.version(big);
END $$;

SELECT '01_values: ok';
