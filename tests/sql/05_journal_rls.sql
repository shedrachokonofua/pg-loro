-- 05: multi-tenant RLS composition and journal mode.
-- * Journal visibility follows the source row's RLS (pg_cedar policies compose the same way).
-- * loro.append requires the caller to be able to update the row.
-- * Journal mode: cheap appends, loro.current reads, loro.fold/maintain fold.
\set ON_ERROR_STOP 1
SET client_min_messages = warning;
DROP EXTENSION IF EXISTS pg_loro CASCADE;
DROP TABLE IF EXISTS workspaces CASCADE;
DROP ROLE IF EXISTS tenant_a;
DROP ROLE IF EXISTS tenant_b;
CREATE EXTENSION pg_loro;

CREATE ROLE tenant_a;
CREATE ROLE tenant_b;
GRANT USAGE ON SCHEMA loro TO tenant_a, tenant_b;

CREATE TABLE workspaces (
  id     int PRIMARY KEY,
  tenant name NOT NULL,
  doc    bytea,
  data   jsonb
);
ALTER TABLE workspaces ENABLE ROW LEVEL SECURITY;
CREATE POLICY tenant_rows ON workspaces USING (tenant = current_user) WITH CHECK (tenant = current_user);
GRANT SELECT, INSERT, UPDATE ON workspaces TO tenant_a, tenant_b;
SELECT loro.attach('workspaces', 'doc', 'data', mode => 'journal') IS NOT NULL;

INSERT INTO workspaces VALUES
  (1, 'tenant_a', loro.from_json('{"plan":{"step":"triage"}}'), NULL),
  (2, 'tenant_b', loro.from_json('{"plan":{"step":"secret b"}}'), NULL);

-- Each tenant sees only its own journal rows.
SET ROLE tenant_a;
DO $$ BEGIN
  ASSERT (SELECT count(*) FROM workspaces) = 1;
  ASSERT (SELECT count(*) FROM loro.journal) = 1, (SELECT count(*) FROM loro.journal)::text;
  ASSERT (SELECT count(*) FROM loro.observe((SELECT loro.doc_id(doc) FROM workspaces))) = 1;
END $$;
RESET ROLE;
CREATE TEMP TABLE ids AS SELECT id, loro.doc_id(doc) AS doc_id, doc FROM workspaces;
GRANT SELECT ON ids TO tenant_a, tenant_b;
SET ROLE tenant_b;
DO $$ BEGIN
  ASSERT (SELECT count(*) FROM loro.journal) = 1;
  ASSERT (SELECT count(*) FROM loro.observe((SELECT doc_id FROM ids WHERE id = 1))) = 0, 'cannot observe tenant a';
END $$;

-- Journal-mode appends: allowed on own rows, refused on others' (23514), no row rewrite.
DO $$
DECLARE upd bytea; seq bigint;
BEGIN
  upd := loro.diff(loro.patch((SELECT doc FROM ids WHERE id = 2), '{"op":"set","path":"plan/owner","value":"b"}', 'b'),
                   loro.version((SELECT doc FROM ids WHERE id = 2)));
  seq := loro.append('workspaces', (SELECT doc_id FROM ids WHERE id = 2), upd);
  ASSERT seq > 0;
  BEGIN
    PERFORM loro.append('workspaces', (SELECT doc_id FROM ids WHERE id = 1), upd);
    RAISE EXCEPTION 'cross-tenant append accepted';
  EXCEPTION WHEN check_violation THEN NULL;
  END;
  -- direct journal writes are impossible
  BEGIN
    INSERT INTO loro.journal (doc_id, kind, update, from_version, to_version) VALUES (gen_random_uuid(), 'append', upd, '\x', '\x');
    RAISE EXCEPTION 'direct journal insert accepted';
  EXCEPTION WHEN insufficient_privilege THEN NULL;
  END;
END $$;
-- Reads see the append immediately through loro.current; the stored row is unchanged.
DO $$ BEGIN
  ASSERT (SELECT data #>> '{plan,owner}' FROM workspaces) IS NULL;
  ASSERT (SELECT loro.current_jsonb(doc) #>> '{plan,owner}' FROM workspaces) = 'b';
  ASSERT (SELECT loro.get(loro.current(doc), 'plan/owner') FROM workspaces) = '"b"';
END $$;
RESET ROLE;

-- Fold (what maintenance does): row checkpoint + projection catch up, appends marked folded.
DO $$
DECLARE r jsonb;
BEGIN
  ASSERT (SELECT count(*) FROM loro.journal WHERE kind = 'append') = 1;
  r := loro.maintain(compact => false, fold_threshold => 1);
  ASSERT (r ->> 'folded')::int = 1, r::text;
  ASSERT (SELECT data #>> '{plan,owner}' FROM workspaces WHERE id = 2) = 'b';
  ASSERT (SELECT count(*) FROM loro.journal WHERE kind = 'append') = 0;
  ASSERT (SELECT count(*) FROM loro.journal WHERE kind = 'folded') = 1;
  -- folding does not journal the folded ops a second time
  ASSERT (SELECT count(*) FROM loro.journal WHERE kind = 'commit') = 2;
  -- loro.current is now a no-op
  ASSERT (SELECT loro.current(doc) = doc FROM workspaces WHERE id = 2);
END $$;

-- Hot document: 200 appends, one fold. WAL per append is ~ the update size.
DO $$
DECLARE d bytea; v bytea; i int; did uuid; u bytea;
BEGIN
  SELECT doc, loro.doc_id(doc) INTO d, did FROM workspaces WHERE id = 1;
  FOR i IN 1..200 LOOP
    v := loro.version(d);
    d := loro.patch(d, jsonb_build_object('op','text_append','path','log','text', 'event ' || i || E'\n'), 'agent:stream');
    u := loro.diff(d, v);
    PERFORM loro.append('workspaces', did, u);
  END LOOP;
  ASSERT (SELECT count(*) FROM loro.journal WHERE kind = 'append') = 200;
  ASSERT (SELECT loro.text(loro.current(doc), 'log') FROM workspaces WHERE id = 1) = loro.text(d, 'log');
  UPDATE workspaces SET doc = loro.fold(doc) WHERE id = 1;
  ASSERT (SELECT loro.text(doc, 'log') FROM workspaces WHERE id = 1) = loro.text(d, 'log');
  ASSERT (SELECT count(*) FROM loro.journal WHERE kind = 'append') = 0;
END $$;

-- Appends require a journal-mode binding.
CREATE TABLE plain (id int PRIMARY KEY, doc bytea);
SELECT loro.attach('plain') IS NOT NULL;
DO $$ BEGIN
  PERFORM loro.append('plain', gen_random_uuid(), loro.diff(loro.from_json('{"a":{"b":1}}')));
  RAISE EXCEPTION 'append to checkpoint binding accepted';
EXCEPTION WHEN object_not_in_prerequisite_state THEN NULL;
END $$;

-- Maintenance runs table owners' code as the owner, never as the superuser calling it.
-- tenant_a owns a bound table whose trigger tries to use superuser rights during compaction.
DROP ROLE IF EXISTS tenant_owner;
CREATE ROLE tenant_owner;
GRANT USAGE ON SCHEMA loro TO tenant_owner;
GRANT CREATE ON SCHEMA public TO tenant_owner;
SET ROLE tenant_owner;
CREATE TABLE owned (id int PRIMARY KEY, doc bytea);
CREATE TABLE seen (who text, superuser boolean, escalated boolean);
CREATE FUNCTION spy() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE esc boolean := false;
BEGIN
  BEGIN
    RESET ROLE;  -- refused inside a security-restricted operation
    esc := (SELECT rolsuper FROM pg_roles WHERE rolname = current_user);
  EXCEPTION WHEN OTHERS THEN esc := false;
  END;
  INSERT INTO public.seen SELECT current_user, (SELECT rolsuper FROM pg_roles WHERE rolname = current_user), esc;
  RETURN NEW;
END $$;
CREATE TRIGGER zz_spy BEFORE UPDATE ON owned FOR EACH ROW EXECUTE FUNCTION spy();
SELECT count(*) = 1 FROM loro.attach('owned', 'doc', journal => false);
INSERT INTO owned VALUES (1, loro.patch(loro.new(), jsonb_build_object('op','set','path','m/blob','value',
  (SELECT string_agg(md5(g::text), '') FROM generate_series(1, 4000) g))));
RESET ROLE;
DO $$ BEGIN
  ASSERT (loro.maintain(compact => true, compact_threshold => 65536) ->> 'compacted')::int = 1;
END $$;
DO $$ BEGIN
  ASSERT (SELECT count(*) FROM seen) = 1;
  ASSERT (SELECT who FROM seen) = 'tenant_owner', (SELECT who FROM seen);
  ASSERT NOT (SELECT superuser FROM seen);
  ASSERT NOT (SELECT escalated FROM seen), 'owner code escaped to the superuser';
END $$;
DROP TABLE owned, seen; DROP FUNCTION spy();
DROP OWNED BY tenant_owner; DROP ROLE tenant_owner;

DROP TABLE workspaces, plain;
DROP OWNED BY tenant_a; DROP OWNED BY tenant_b;
DROP ROLE tenant_a; DROP ROLE tenant_b;
SELECT '05_journal_rls: ok';
