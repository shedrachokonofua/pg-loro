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

SELECT '03_stale_reads: ok';
