-- 02: merging, out-of-order delivery, sync, branching, history, time travel, compaction.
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

-- Two replicas edit concurrently; merge converges in either order; duplicates are no-ops.
DO $$
DECLARE
  base bytea := loro.patch(loro.new(), '{"op":"text_insert","path":"doc","text":"ac"}', 'seed');
  a bytea; b bytea; ab bytea; ba bytea; ua bytea; ub bytea;
BEGIN
  a := loro.patch(base, '{"op":"text_insert","path":"doc","index":1,"text":"b"}', 'alice');
  b := loro.patch(base, '[{"op":"set","path":"meta/owner","value":"bob"},{"op":"text_append","path":"doc","text":"!"}]', 'bob');
  ua := loro.diff(a, loro.version(base));
  ub := loro.diff(b, loro.version(base));
  ab := loro.apply(loro.apply(base, ua), ub);
  ba := loro.apply(loro.apply(base, ub), ua);
  ASSERT loro.to_jsonb(ab) = loro.to_jsonb(ba), 'order independent';
  ASSERT loro.text(ab, 'doc') = 'abc!', loro.text(ab, 'doc');
  ASSERT loro.get(ab, 'meta/owner') = '"bob"';
  ASSERT loro.version(loro.apply(ab, ua)) = loro.version(ab), 'duplicate delivery is a no-op';
  ASSERT loro.to_jsonb(loro.merge(a, b)) = loro.to_jsonb(ab), 'merge(a,b) = apply both';
  ASSERT loro.to_jsonb(loro.apply_batch(base, ARRAY[ub, ua, ua])) = loro.to_jsonb(ab);
END $$;

-- Out-of-order: the dependent update waits in the document (survives storage) until
-- its dependency arrives. Loro snapshots alone lose it; the envelope does not.
CREATE TEMP TABLE w (d bytea);
DO $$
DECLARE
  base bytea := loro.patch(loro.new(), '{"op":"text_insert","path":"r","text":"ac"}', 'seed');
  p bytea; first bytea; second bytea;
BEGIN
  p := loro.patch(base, '{"op":"text_insert","path":"r","index":1,"text":"b"}', 'peer');
  first := loro.diff(p, loro.version(base));
  p := loro.patch(p, '{"op":"text_insert","path":"r","index":2,"text":"!"}', 'peer');
  second := loro.diff(p, loro.version(loro.apply(base, first)));
  INSERT INTO w VALUES (loro.apply(base, second));
  ASSERT loro.text((SELECT d FROM w), 'r') = 'ac', 'dependent op not yet visible';
  ASSERT loro.pending((SELECT d FROM w)) IS NOT NULL, 'kept as pending';
  ASSERT (loro.info((SELECT d FROM w)) ->> 'pending_bytes')::int > 0;
  ASSERT loro.export_snapshot((SELECT d FROM w)) IS NOT NULL;
  -- stash the first update for after the "restart" (new transaction/statement)
  CREATE TEMP TABLE first_update AS SELECT first AS u;
END $$;
UPDATE w SET d = loro.apply(d, (SELECT u FROM first_update));
DO $$
BEGIN
  ASSERT loro.text((SELECT d FROM w), 'r') = 'ab!c', loro.text((SELECT d FROM w), 'r');
  ASSERT loro.pending((SELECT d FROM w)) IS NULL, 'pending cleared once integrated';
END $$;

-- Sync protocol: each side sends only what the other lacks.
DO $$
DECLARE
  server bytea := loro.from_json('{"todo":["a"]}');
  client bytea; s record; mine bytea;
BEGIN
  client := loro.apply(NULL, loro.diff(server));                        -- client bootstraps
  server := loro.patch(server, '{"op":"push","path":"todo","value":"b"}', 'srv');
  client := loro.patch(client, '{"op":"push","path":"todo","value":"c"}', 'cli');
  SELECT * INTO s FROM loro.sync(server, loro.version(client));
  ASSERT NOT s.snapshot_required;
  mine := loro.diff(client, s.server_version);                          -- what server lacks
  client := loro.apply(client, s.update);
  server := loro.apply(server, mine);
  ASSERT loro.to_jsonb(client) = loro.to_jsonb(server);
  ASSERT jsonb_array_length(loro.get(server, 'todo')) = 3;
  ASSERT length(s.update) < length(loro.diff(server)), 'incremental, not full history';
  ASSERT length(loro.diff(server, loro.version(server))) <= 32, 'nothing to send when up to date';
END $$;

-- Branching: fork, edit both sides, inspect the proposal, merge back.
DO $$
DECLARE
  main bytea := loro.from_json('{"plan":{"step":"investigate"},"notes":"start"}');
  br bytea; proposal bytea; merged bytea;
BEGIN
  br := loro.fork(main);
  ASSERT loro.doc_id(br) <> loro.doc_id(main);
  ASSERT loro.parent_id(br) = loro.doc_id(main);
  ASSERT loro.info(br) -> 'fork_base' IS NOT NULL;
  br := loro.patch(br, '[{"op":"set","path":"plan/step","value":"rollback"},{"op":"set","path":"plan/why","value":"p99 regression"}]', 'agent:alt');
  main := loro.patch(main, '{"op":"text_append","path":"notes","text":" + human note"}', 'human');
  proposal := loro.branch_diff(main, br);
  ASSERT (SELECT array_agg(p ORDER BY p) FROM loro.branch_paths(main, br) p) = ARRAY['plan'],
         (SELECT array_agg(p ORDER BY p) FROM loro.branch_paths(main, br) p)::text;
  merged := loro.apply(main, proposal);
  ASSERT loro.to_jsonb(merged) = '{"plan":{"step":"rollback","why":"p99 regression"},"notes":"start + human note"}',
         loro.to_jsonb(merged)::text;
  ASSERT loro.to_jsonb(loro.merge(main, br)) = loro.to_jsonb(merged);
  -- fork at a past version
  ASSERT loro.to_jsonb(loro.fork(merged, loro.version(loro.from_json('{}')))) IS NOT NULL;
END $$;

-- History, actors, time travel and revert.
DO $$
DECLARE
  d bytea := loro.patch(loro.new(), '{"op":"set","path":"cfg/mode","value":"safe"}', 'agent:a', 'initial');
  v1 bytea; c record; n int;
BEGIN
  v1 := loro.version(d);
  d := loro.patch(d, '{"op":"set","path":"cfg/mode","value":"fast"}', 'agent:b', 'speed it up');
  d := loro.patch(d, '{"op":"text_insert","path":"log","text":"changed"}', 'agent:b');
  SELECT count(*) INTO n FROM loro.changes(d);
  ASSERT n = 3, n::text;
  SELECT * INTO c FROM loro.changes(d) ORDER BY lamport LIMIT 1;
  ASSERT c.actor = 'agent:a' AND c.message = 'initial' AND c.paths = ARRAY['cfg'], row_to_json(c)::text;
  ASSERT c.committed_at > now() - interval '1 minute';
  ASSERT (SELECT count(*) FROM loro.changes(d, v1)) = 2;
  ASSERT (SELECT message FROM loro.changes(d, v1) ORDER BY lamport LIMIT 1) = 'speed it up';
  ASSERT (SELECT array_agg(p ORDER BY p) FROM loro.changed_paths(d, v1) p) = ARRAY['cfg', 'log'];
  ASSERT loro.changed_roots(d, v1) = ARRAY['cfg', 'log'];
  ASSERT loro.to_jsonb_at(d, v1) = '{"cfg":{"mode":"safe"}}', loro.to_jsonb_at(d, v1)::text;
  ASSERT loro.to_jsonb_at(d, loro.frontiers(d)) = loro.to_jsonb(d), 'frontiers work too';
  d := loro.revert(d, v1, 'human:undo');
  ASSERT loro.get(d, 'cfg/mode') = '"safe"';
  ASSERT (SELECT count(*) FROM loro.changes(d)) = 4, 'revert appends, history kept';
END $$;

-- Compaction drops history, keeps state; old peers must take a snapshot.
DO $$
DECLARE
  d bytea := loro.new(); old_client bytea; c bytea; s record; i int;
BEGIN
  FOR i IN 1..200 LOOP
    d := loro.patch(d, jsonb_build_object('op','text_set','path','body','text', repeat('line ' || i || E'\n', 20)), 'writer');
  END LOOP;
  old_client := loro.apply(NULL, loro.diff(d, NULL));
  d := loro.patch(d, '{"op":"set","path":"k/v","value":1}', 'writer');
  c := loro.compact(d);
  ASSERT loro.to_jsonb(c) = loro.to_jsonb(d);
  ASSERT (loro.info(c) ->> 'shallow')::boolean;
  ASSERT length(c) < length(d) / 2, format('%s -> %s', length(d), length(c));
  ASSERT (SELECT count(*) FROM loro.changes(c)) < (SELECT count(*) FROM loro.changes(d));
  ASSERT loro.doc_id(c) = loro.doc_id(d), 'identity survives compaction';
  -- a fresh client gets a snapshot; edits continue normally
  SELECT * INTO s FROM loro.sync(c, NULL);
  ASSERT s.snapshot_required;
  ASSERT loro.to_jsonb(loro.apply(NULL, s.update)) = loro.to_jsonb(c);
  -- a client that predates the compaction point is told to resync
  SELECT * INTO s FROM loro.sync(c, loro.version(loro.from_json('{"x":{"y":1}}')));
  ASSERT s.snapshot_required;
  -- an up-to-date client syncs incrementally
  SELECT * INTO s FROM loro.sync(c, loro.version(d));
  ASSERT NOT s.snapshot_required;
  c := loro.patch(c, '{"op":"set","path":"k/v","value":2}', 'writer');
  ASSERT loro.get(c, 'k/v') = '2';
  -- compact_history keeps recent changes
  ASSERT loro.to_jsonb(loro.compact_history(d, interval '1 hour')) = loro.to_jsonb(d);
  ASSERT (SELECT count(*) FROM loro.changes(loro.compact_history(d, interval '1 hour')))
       = (SELECT count(*) FROM loro.changes(d)), 'nothing older than an hour: history unchanged';
END $$;
-- A peer with no history cannot be served incrementally once history is compacted away.
SELECT pg_temp.expect_error($$SELECT loro.diff(loro.compact(loro.patch(loro.patch(loro.new(),
  '{"op":"set","path":"a/b","value":1}', 'w'), '{"op":"set","path":"a/b","value":2}', 'w')), NULL)$$, '55000');

-- Repack: same document (identity, version, history, state, pending), packed change store.
-- Built "cold" (another document saved between patches, so each patch decodes from bytes),
-- every change lands in its own block; repack packs them.
DO $$
DECLARE d bytea := loro.new(); r bytea; f bytea; i int; orphan bytea;
BEGIN
  FOR i IN 1..200 LOOP
    d := loro.patch(d, jsonb_build_object('op','set','path','m/k' || i,'value', repeat('x', 40) || i), 'w' || (i % 3));
    PERFORM loro.patch(loro.new(), '{"op":"set","path":"o/k","value":1}');
  END LOOP;
  -- a pending update (its dependency is missing) must survive
  f := loro.patch(loro.fork(d), '{"op":"set","path":"p/a","value":1}', 'x');
  orphan := loro.diff(loro.patch(f, '{"op":"set","path":"p/b","value":2}', 'x'), loro.version(f));
  d := loro.apply(d, orphan);
  r := loro.repack(d);
  ASSERT loro.doc_id(r) = loro.doc_id(d) AND loro.version(r) = loro.version(d);
  ASSERT loro.to_jsonb(r) = loro.to_jsonb(d);
  ASSERT (SELECT count(*) FROM loro.changes(r)) = (SELECT count(*) FROM loro.changes(d));
  ASSERT (loro.info(r)->>'pending_bytes')::int > 0, 'pending updates kept';
  ASSERT octet_length(r) < octet_length(d), format('repacked %s >= %s', octet_length(r), octet_length(d));
  -- a shallow (compacted) document repacks too
  ASSERT loro.to_jsonb(loro.repack(loro.compact(d))) = loro.to_jsonb(d);
END $$;
-- Documents built by compaction behave like decoded ones (empty roots stay hidden), also
-- when a later call in the same backend reuses the decoded document.
DO $$
DECLARE d bytea;
BEGIN
  d := loro.patch(loro.patch(loro.new(), '{"op":"set","path":"a/b","value":1}'), '{"op":"delete","path":"a/b"}');
  d := loro.compact(d);
  ASSERT loro.to_jsonb(d) = '{}', loro.to_jsonb(d)::text;
END $$;

SELECT '02_merge_sync: ok';
