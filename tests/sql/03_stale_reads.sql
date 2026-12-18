-- 03: stale-read detection. CRDTs converge on "Ship on TuesdayFriday."; pg_loro lets a
-- writer say what it read and refuses (40001) edits to containers changed since.
\set ON_ERROR_STOP 1
SET client_min_messages = warning;
DROP EXTENSION IF EXISTS pg_loro CASCADE;
CREATE EXTENSION pg_loro;

CREATE TEMP TABLE ws (id int PRIMARY KEY, doc bytea NOT NULL);
INSERT INTO ws VALUES (1, loro.patch(loro.new(), $j$[
  {"op":"text_insert","path":"decision","text":"Ship on Monday."},
  {"op":"set","path":"owners/release","value":"alice"},
  {"op":"tree_create","tree":"blocks","as":"b1","containers":{"body":{"kind":"text","value":"Evidence A"}}},
  {"op":"tree_create","tree":"blocks","as":"b2","containers":{"body":{"kind":"text","value":"Evidence B"}}}
]$j$, 'seed'));

-- Both agents read the same version.
CREATE TEMP TABLE reads AS SELECT loro.version(doc) AS v FROM ws;

-- Agent 1 edits the decision.
UPDATE ws SET doc = loro.patch(doc, '{"op":"text_set","path":"decision","text":"Ship on Tuesday."}',
                               'agent:1', NULL, (SELECT v FROM reads));

-- Agent 2 edits the same text from the same (now stale) read: refused, with the path.
DO $$
BEGIN
  UPDATE ws SET doc = loro.patch(doc, '{"op":"text_set","path":"decision","text":"Ship on Friday."}',
                                 'agent:2', NULL, (SELECT v FROM reads));
  RAISE EXCEPTION 'stale edit was accepted';
EXCEPTION WHEN serialization_failure THEN
  ASSERT SQLERRM LIKE '%stale read%', SQLERRM;
END $$;
DO $$
DECLARE detail text;
BEGIN
  UPDATE ws SET doc = loro.patch(doc, '{"op":"text_set","path":"decision","text":"Ship on Friday."}',
                                 'agent:2', NULL, (SELECT v FROM reads));
EXCEPTION WHEN serialization_failure THEN
  GET STACKED DIAGNOSTICS detail = PG_EXCEPTION_DETAIL;
  ASSERT detail = 'stale paths: decision', detail;
END $$;
DO $$ BEGIN ASSERT loro.text((SELECT doc FROM ws), 'decision') = 'Ship on Tuesday.'; END $$;

-- Without a read version (or on_stale => 'merge') CRDT semantics apply: both survive.
DO $$
DECLARE d bytea := (SELECT doc FROM ws); base bytea;
BEGIN
  base := loro.patch(loro.new(), '{"op":"text_insert","path":"t","text":"Ship on Monday."}', 'seed');
  d := loro.merge(loro.patch(base, '{"op":"text_set","path":"t","text":"Ship on Tuesday."}', 'x'),
                  loro.patch(base, '{"op":"text_set","path":"t","text":"Ship on Friday."}', 'y'));
  -- Converged, but semantically wrong (e.g. 'Ship on TuesFriday.'): the reason for 40001.
  ASSERT loro.text(d, 't') NOT IN ('Ship on Tuesday.', 'Ship on Friday.'), loro.text(d, 't');
  ASSERT loro.text(d, 't') LIKE 'Ship on %Fri%', loro.text(d, 't');
END $$;
UPDATE ws SET doc = loro.patch(doc, '{"op":"text_append","path":"decision","text":" (merged)"}',
                               'agent:2', NULL, (SELECT v FROM reads), 'merge');

-- Independent containers do not conflict: a different map key's container, a different
-- block's body, and a tree move vs. a body edit (Loro keeps both).
UPDATE ws SET doc = loro.patch(doc, '{"op":"set","path":"owners/qa","value":"bob"}',
                               'agent:3', NULL, (SELECT v FROM reads));
DO $$
DECLARE b1 text; b2 text; v bytea;
BEGIN
  SELECT id INTO b1 FROM loro.tree((SELECT doc FROM ws), 'blocks') WHERE meta ->> 'body' = 'Evidence A';
  SELECT id INTO b2 FROM loro.tree((SELECT doc FROM ws), 'blocks') WHERE meta ->> 'body' = 'Evidence B';
  v := loro.version((SELECT doc FROM ws));
  -- human moves block 1 under block 2
  UPDATE ws SET doc = loro.patch(doc, jsonb_build_object('op','tree_move','tree','blocks','node',b1,'parent',b2), 'human');
  -- agent edits block 1's body from the pre-move read: allowed (different container)
  UPDATE ws SET doc = loro.patch(doc, jsonb_build_object('op','text_append','path','blocks/' || b1 || '/body','text',' + trace'),
                                 'agent:4', NULL, v);
  ASSERT (SELECT parent FROM loro.tree((SELECT doc FROM ws), 'blocks') WHERE id = b1) = b2;
  ASSERT (SELECT meta ->> 'body' FROM loro.tree((SELECT doc FROM ws), 'blocks') WHERE id = b1) = 'Evidence A + trace';
  -- but another agent editing block 1's body from the same old read is stale
  BEGIN
    UPDATE ws SET doc = loro.patch(doc, jsonb_build_object('op','text_set','path','blocks/' || b1 || '/body','text','rewrite'),
                                   'agent:5', NULL, v);
    RAISE EXCEPTION 'expected stale';
  EXCEPTION WHEN serialization_failure THEN NULL;
  END;
  -- deleting a block makes edits based on reads before the delete stale
  v := loro.version((SELECT doc FROM ws));
  UPDATE ws SET doc = loro.patch(doc, jsonb_build_object('op','tree_delete','tree','blocks','node',b2), 'human');
END $$;

-- Granularity: maps conflict per key, trees per node.
DO $$
DECLARE base bytea; v bytea; d bytea; n1 text; n2 text; detail text;
BEGIN
  base := loro.patch(loro.new(), '[{"op":"set","path":"findings/cpu","value":1},
                                   {"op":"tree_create","tree":"canvas","as":"a"},
                                   {"op":"tree_create","tree":"canvas","as":"b"},
                                   {"op":"tree_create","tree":"canvas","as":"f"}]', 'seed');
  v := loro.version(base);
  SELECT min(id), max(id) INTO n1, n2 FROM loro.tree(base, 'canvas') WHERE ordinal < 2;
  -- agent 1 writes findings/latency; agent 2, from the same read, writes findings/errors: no conflict
  d := loro.patch(base, '{"op":"set","path":"findings/latency","value":412}', 'agent:1', NULL, v);
  d := loro.patch(d, '{"op":"set","path":"findings/errors","value":3}', 'agent:2', NULL, v);
  ASSERT loro.get(d, 'findings') = '{"cpu": 1, "errors": 3, "latency": 412}', loro.get(d, 'findings')::text;
  -- the same key from the same read is stale, and the detail names the key
  BEGIN
    PERFORM loro.patch(d, '{"op":"set","path":"findings/latency","value":0}', 'agent:2', NULL, v);
    RAISE EXCEPTION 'expected stale';
  EXCEPTION WHEN serialization_failure THEN
    GET STACKED DIAGNOSTICS detail = PG_EXCEPTION_DETAIL;
    ASSERT detail = 'stale paths: findings/latency', detail;
  END;
  -- two users moving different canvas nodes from the same read: no conflict
  d := loro.patch(base, jsonb_build_object('op','tree_move','tree','canvas','node',n1,'index',2), 'human:a', NULL, v);
  d := loro.patch(d, jsonb_build_object('op','tree_move','tree','canvas','node',n2,'index',0), 'human:b', NULL, v);
  -- moving the same node again from that read is stale, named by node
  BEGIN
    PERFORM loro.patch(d, jsonb_build_object('op','tree_move','tree','canvas','node',n1,'index',0), 'human:b', NULL, v);
    RAISE EXCEPTION 'expected stale';
  EXCEPTION WHEN serialization_failure THEN
    GET STACKED DIAGNOSTICS detail = PG_EXCEPTION_DETAIL;
    ASSERT detail = 'stale paths: canvas/' || n1, detail;
  END;
END $$;

-- Client updates get the same check via loro.apply(read_version, on_stale => 'error'),
-- and loro.stale_paths previews it without writing.
DO $$
DECLARE base bytea; a bytea; b bytea; ub bytea;
BEGIN
  base := loro.patch(loro.new(), '[{"op":"text_insert","path":"x","text":"1"},{"op":"text_insert","path":"y","text":"1"}]', 'seed');
  a := loro.patch(base, '{"op":"text_append","path":"x","text":"a"}', 'a');
  b := loro.patch(base, '[{"op":"text_append","path":"x","text":"b"},{"op":"text_append","path":"y","text":"b"}]', 'b');
  ub := loro.diff(b, loro.version(base));
  ASSERT (SELECT array_agg(p) FROM loro.stale_paths(a, loro.version(base), ub) p) = ARRAY['x'];
  BEGIN
    PERFORM loro.apply(a, ub, loro.version(base), 'error');
    RAISE EXCEPTION 'expected stale';
  EXCEPTION WHEN serialization_failure THEN NULL;
  END;
  ASSERT loro.text(loro.apply(a, ub, loro.version(base)), 'x') IN ('1ab', '1ba'), 'default merge';
  ASSERT (SELECT count(*) FROM loro.stale_paths(a, loro.version(a), ub)) = 0, 'fresh read: nothing stale';
END $$;

-- INV-LORO-02: test the bytea read token, including when its counter is
-- also a valid operation ID on the newer document.
DO $$
DECLARE
  seed bytea := loro.patch(loro.new(), '{"op":"set","path":"doc/decision","value":1}', 'A');
  base bytea; v bytea; newer bytea; delta bytea; actor text; detail text;
  paths text[]; rejected boolean;
  edit jsonb := '{"op":"set","path":"doc/decision","value":3}';
BEGIN
  -- A returns alone, C is fresh, D returns with A unchanged, then both advance.
  FOREACH actor IN ARRAY ARRAY['A','C','D','both'] LOOP
    base := seed;
    IF actor IN ('D','both') THEN
      base := loro.patch(base,'{"op":"set","path":"doc/other","value":0}', 'D');
    END IF;
    v := loro.version(base);
    newer := base;
    IF actor='both' THEN
      newer := loro.patch(base,'{"op":"set","path":"doc/unrelated","value":1}', 'A');
    END IF;
    newer := loro.patch(newer,'{"op":"set","path":"doc/decision","value":2}',CASE WHEN actor='both' THEN 'D' ELSE actor END);
    delta := loro.diff(loro.patch(base,edit,'B'),v);
    paths := ARRAY(SELECT loro.stale_paths(newer,v,delta));
    rejected := false;
    BEGIN
      PERFORM loro.patch(newer,edit,'B',NULL,v,'error');
    EXCEPTION WHEN serialization_failure THEN
      GET STACKED DIAGNOSTICS detail = PG_EXCEPTION_DETAIL;
      ASSERT detail = 'stale paths: doc/decision', detail;
      rejected := true;
    END;
    ASSERT rejected AND paths=ARRAY['doc/decision'],actor;
    ASSERT 'doc' IN (SELECT loro.changed_paths(newer,v)),actor;
    BEGIN
      PERFORM loro.apply(newer,delta,v,'error');
      RAISE EXCEPTION 'stale update accepted after writer %',actor;
    EXCEPTION WHEN serialization_failure THEN
      GET STACKED DIAGNOSTICS detail = PG_EXCEPTION_DETAIL;
      ASSERT detail = 'stale paths: doc/decision', detail;
    END;
    PERFORM loro.patch(newer,'{"op":"set","path":"doc/other","value":4}', 'B',NULL,v,'error');
    PERFORM loro.patch(newer,edit,'B',NULL,loro.version(newer),'error');
  END LOOP;
END $$;

SELECT '03_stale_reads: ok';
