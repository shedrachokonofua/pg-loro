-- 07: incremental projection. The binding updates the previous row's projection in
-- place for the containers a write changed. Differential test: after every one of many
-- seeded random writes (all op kinds, concurrent branches merged in, roots emptied and
-- recreated), the projection must equal a full loro.to_jsonb(doc).
\set ON_ERROR_STOP 1
SET client_min_messages = warning;
DROP EXTENSION IF EXISTS pg_loro CASCADE;
CREATE EXTENSION pg_loro;

CREATE TEMP TABLE ws (id int PRIMARY KEY, doc bytea NOT NULL DEFAULT loro.new(), data jsonb, version bytea);
SELECT count(*) = 1 FROM loro.attach('pg_temp.ws', 'doc', 'data', 'version');
INSERT INTO ws (id) VALUES (1), (2);

CREATE FUNCTION pg_temp.random_ops(n int) RETURNS jsonb LANGUAGE plpgsql AS $$
DECLARE r float := random(); k text := 'k' || (n % 7); nodes text[];
BEGIN
  SELECT array_agg(id) INTO nodes FROM loro.tree((SELECT doc FROM ws WHERE id = 1), 'canvas');
  RETURN CASE
    WHEN r < 0.12 THEN jsonb_build_object('op','set','path','findings/' || k,'value', n)
    WHEN r < 0.20 THEN jsonb_build_object('op','set','path','findings/' || k,'value', jsonb_build_object('n', n, 'tags', jsonb_build_array('a', n)))
    WHEN r < 0.26 THEN jsonb_build_object('op','delete','path','findings/' || k)
    WHEN r < 0.34 THEN jsonb_build_object('op','set','path','meta/deep/' || k || '/leaf','value', n)
    WHEN r < 0.40 THEN jsonb_build_object('op','set','path','meta/' || k,'value', 'text ' || n, 'container', 'text')
    WHEN r < 0.48 THEN jsonb_build_object('op','push','path','events','value', jsonb_build_object('n', n))
    WHEN r < 0.52 AND n % 3 = 0 THEN jsonb_build_object('op','clear','path','events')
    WHEN r < 0.60 THEN jsonb_build_object('op','text_append','path','notes','text', ' ' || n)
    WHEN r < 0.63 THEN jsonb_build_object('op','text_set','path','notes','text', 'rewrite ' || n)
    WHEN r < 0.70 THEN jsonb_build_object('op','tree_create','tree','canvas','meta', jsonb_build_object('n', n),
                         'containers', jsonb_build_object('body', jsonb_build_object('kind','text','value','b' || n)))
    WHEN r < 0.76 AND nodes IS NOT NULL THEN jsonb_build_object('op','tree_move','tree','canvas','node', nodes[1 + n % array_length(nodes, 1)], 'index', 0)
    WHEN r < 0.80 AND nodes IS NOT NULL THEN jsonb_build_object('op','set','path','canvas/' || nodes[1 + n % array_length(nodes, 1)] || '/n','value', -n)
    WHEN r < 0.83 AND nodes IS NOT NULL AND array_length(nodes, 1) > 3 THEN jsonb_build_object('op','tree_delete','tree','canvas','node', nodes[1])
    WHEN r < 0.86 THEN jsonb_build_object('op','clear','path','findings')
    WHEN r < 0.90 THEN jsonb_build_object('op','set','path','root' || (n % 3) || '/x','value', n)
    WHEN r < 0.93 THEN jsonb_build_object('op','clear','path','root' || (n % 3))
    ELSE jsonb_build_array(jsonb_build_object('op','set','path','findings/' || k,'value', n),
                           jsonb_build_object('op','text_append','path','notes','text','+'),
                           jsonb_build_object('op','set','path','meta/deep/' || k || '/other','value', true))
  END;
END $$;

SELECT setseed(0.42);
SELECT loro.reset_stats();
DO $$
DECLARE i int; ops jsonb; branch bytea;
BEGIN
  FOR i IN 1..400 LOOP
    ops := pg_temp.random_ops(i);
    BEGIN
      UPDATE ws SET doc = loro.patch(doc, ops, 'agent:' || (i % 4)) WHERE id = 1;
    EXCEPTION WHEN invalid_parameter_value THEN
      NULL;  -- e.g. clear of a root that does not exist yet
    END;
    -- every 25 writes, merge in a concurrent branch edited from an older version
    IF i % 25 = 0 THEN
      SELECT loro.fork(doc) INTO branch FROM ws WHERE id = 1;
      branch := loro.patch(branch, pg_temp.random_ops(i + 1000), 'branch');
      UPDATE ws SET doc = loro.patch(doc, pg_temp.random_ops(i + 2000), 'agent:x') WHERE id = 1;
      UPDATE ws SET doc = loro.apply(doc, loro.branch_diff(doc, branch)) WHERE id = 1;
    END IF;
    ASSERT (SELECT data = loro.to_jsonb(doc) AND version = loro.version(doc) FROM ws WHERE id = 1),
           format('write %s (%s): projection diverged: %s vs %s', i, ops,
                  (SELECT data FROM ws WHERE id = 1), (SELECT loro.to_jsonb(doc) FROM ws WHERE id = 1));
  END LOOP;
END $$;

-- The fast path was actually taken, and the fallback too.
DO $$ BEGIN
  ASSERT (SELECT value FROM loro.stat_counters WHERE metric = 'projections_incremental') > 200,
         (SELECT value FROM loro.stat_counters WHERE metric = 'projections_incremental')::text;
  ASSERT (SELECT calls FROM loro.stat_latencies WHERE phase = 'jsonb') > 0;
  ASSERT (SELECT calls FROM loro.stat_latencies WHERE phase = 'journal') > 0;
END $$;

-- A projection set to NULL is rebuilt in full; the switch turns the fast path off.
UPDATE ws SET data = NULL WHERE id = 1;
DO $$ BEGIN ASSERT (SELECT data = loro.to_jsonb(doc) FROM ws WHERE id = 1); END $$;
SET pg_loro.incremental_projection = off;
SELECT loro.reset_stats();
UPDATE ws SET doc = loro.patch(doc, '{"op":"set","path":"findings/off","value":1}') WHERE id = 1;
DO $$ BEGIN
  ASSERT (SELECT data = loro.to_jsonb(doc) FROM ws WHERE id = 1);
  ASSERT (SELECT value FROM loro.stat_counters WHERE metric = 'projections_incremental') = 0;
END $$;
RESET pg_loro.incremental_projection;

-- The decoded document is handed from loro.patch to the trigger (and to the next write).
SELECT loro.reset_stats();
UPDATE ws SET doc = loro.patch(doc, '{"op":"set","path":"findings/cache","value":1}') WHERE id = 2;
UPDATE ws SET doc = loro.patch(doc, '{"op":"set","path":"findings/cache","value":2}') WHERE id = 2;
DO $$ BEGIN
  ASSERT (SELECT value FROM loro.stat_counters WHERE metric = 'doc_cache_hits') >= 3,
         (SELECT value FROM loro.stat_counters WHERE metric = 'doc_cache_hits')::text;
  ASSERT (SELECT data #>> '{findings,cache}' FROM ws WHERE id = 2) = '2';
END $$;

-- With the cache off nothing is reused, and results are the same.
SET pg_loro.decode_cache_size = 0;
SELECT loro.reset_stats();
UPDATE ws SET doc = loro.patch(doc, '{"op":"set","path":"findings/cache","value":3}') WHERE id = 2;
UPDATE ws SET doc = loro.patch(doc, '{"op":"set","path":"findings/cache","value":4}') WHERE id = 2;
DO $$ BEGIN
  ASSERT (SELECT value FROM loro.stat_counters WHERE metric = 'doc_cache_hits') = 0;
  ASSERT (SELECT data = loro.to_jsonb(doc) AND data #>> '{findings,cache}' = '4' FROM ws WHERE id = 2);
  ASSERT (loro.status()->>'decode_cache_bytes')::int = 0;
END $$;
RESET pg_loro.decode_cache_size;

-- Read-only operations return the exact decoded document to the cache.
DO $$
DECLARE d bytea := (SELECT doc FROM ws WHERE id = 2);
BEGIN
  PERFORM loro.get(d, 'findings/cache');
  PERFORM loro.reset_stats();
  ASSERT loro.get(d, 'findings/cache') = '4';
  ASSERT loro.to_jsonb(d) = (SELECT data FROM ws WHERE id = 2);
  ASSERT (SELECT value FROM loro.stat_counters WHERE metric = 'doc_cache_hits') = 2;
  SET LOCAL pg_loro.memory_budget = '128MB';
  PERFORM loro.get(d, 'findings/cache');
  ASSERT (SELECT value FROM loro.stat_counters WHERE metric = 'doc_cache_hits') = 2;
  SET LOCAL pg_loro.decode_cache_size = 0;
  PERFORM loro.get(d, 'findings/cache');
  PERFORM loro.get(d, 'findings/cache');
  ASSERT (SELECT value FROM loro.stat_counters WHERE metric = 'doc_cache_hits') = 2;
END $$;

-- Restoring an older snapshot must remove newer keys from the projection.
DO $$
DECLARE original bytea := (SELECT doc FROM ws WHERE id = 2);
BEGIN
  UPDATE ws SET doc = loro.patch(doc, '{"op":"set","path":"later/key","value":5}') WHERE id = 2;
  UPDATE ws SET doc = original WHERE id = 2;
  ASSERT (SELECT data = loro.to_jsonb(doc) AND version = loro.version(doc) FROM ws WHERE id = 2);
END $$;

-- A later schema change must be caught before comparing raw column values.
ALTER TABLE ws ALTER COLUMN version TYPE integer USING 1;
DO $$ BEGIN
  UPDATE ws SET id = id WHERE id = 2;
  RAISE EXCEPTION 'binding accepted a changed column type';
EXCEPTION WHEN SQLSTATE '55000' THEN
  ASSERT SQLERRM LIKE '%binding column version%';
END $$;

DROP TABLE ws;
SELECT '07_projection: ok';
