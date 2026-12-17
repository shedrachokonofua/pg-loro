-- 06: telemetry surfaces and their privileges.
\set ON_ERROR_STOP 1
SET client_min_messages = warning;
DROP EXTENSION IF EXISTS pg_loro CASCADE;
DROP TABLE IF EXISTS docs CASCADE;
DROP ROLE IF EXISTS app_user;
CREATE EXTENSION pg_loro;
SELECT loro.reset_stats();

CREATE TABLE docs (id int PRIMARY KEY, doc bytea, data jsonb);
SELECT loro.attach('docs', 'doc', 'data') IS NOT NULL;
INSERT INTO docs SELECT g, loro.from_json(jsonb_build_object('n', jsonb_build_object('i', g))) FROM generate_series(1, 20) g;
UPDATE docs SET doc = loro.patch(doc, '{"op":"text_append","path":"log","text":"x"}', 'agent');
SELECT count(*) FROM docs, loro.sync(doc, NULL) \gset
SELECT count(*) FROM (SELECT loro.compact(doc) FROM docs) c \gset
ANALYZE docs;

DO $$
DECLARE c jsonb := (SELECT jsonb_object_agg(metric, value) FROM loro.stat_counters);
BEGIN
  ASSERT (c ->> 'patches')::int >= 40, c::text;
  ASSERT (c ->> 'journal_rows')::int = 40, c::text;
  ASSERT (c ->> 'notifications')::int = 40;
  ASSERT (c ->> 'sync_bytes')::int > 0;
  ASSERT (c ->> 'projection_bytes')::int > 0;
  ASSERT (c ->> 'errors')::int = 0, c::text;
END $$;

DO $$
DECLARE l record;
BEGIN
  FOR l IN SELECT * FROM loro.stat_latencies WHERE phase IN ('open','save','projection','patch','trigger','sync','compact') LOOP
    ASSERT l.calls > 0, l.phase;
    ASSERT l.p50_us <= l.p95_us AND l.p95_us <= l.p99_us, row_to_json(l)::text;
    ASSERT l.max_us >= l.p50_us OR l.max_us = 0, row_to_json(l)::text;
    ASSERT (SELECT sum(b) FROM unnest(l.buckets) b) = l.calls;
  END LOOP;
END $$;

-- Flat series follow Prometheus conventions (cumulative buckets ending in +Inf = count).
DO $$
DECLARE inf double precision; cnt double precision;
BEGIN
  SELECT value INTO inf FROM loro.stat_metrics
   WHERE name = 'pg_loro_duration_us_bucket' AND labels = '{"phase":"trigger","le":"+Inf"}';
  SELECT value INTO cnt FROM loro.stat_metrics
   WHERE name = 'pg_loro_duration_us_count' AND labels = '{"phase":"trigger"}';
  ASSERT inf = cnt AND cnt >= 40, format('%s %s', inf, cnt);
  ASSERT (SELECT value FROM loro.stat_metrics WHERE name = 'pg_loro_binding_documents'
           AND labels ->> 'relation' = 'docs') = 20;
  ASSERT (SELECT count(DISTINCT name) FROM loro.stat_metrics) >= 30;
END $$;

DO $$ BEGIN
  ASSERT (SELECT est_documents FROM loro.stat_bindings WHERE relation = 'docs'::regclass) = 20;
  ASSERT (SELECT journal_rows_1h FROM loro.stat_bindings WHERE relation = 'docs'::regclass) = 40;
  ASSERT (SELECT count(*) FROM loro.largest_documents('docs', top => 3)) = 3;
  ASSERT (SELECT bytes FROM loro.largest_documents('docs', top => 1)) > 0;
END $$;

-- Slow-operation log line (pg_otel ships it with the trace context).
SET pg_loro.log_min_duration = 0;
SELECT loro.to_jsonb(doc) IS NOT NULL FROM docs WHERE id = 1;
RESET pg_loro.log_min_duration;
DO $$ BEGIN
  ASSERT (SELECT value FROM loro.stat_counters WHERE metric = 'slow_operations') > 0;
END $$;

-- Telemetry is for pg_monitor; ordinary roles cannot read it or reset it.
CREATE ROLE app_user;
GRANT USAGE ON SCHEMA loro TO app_user;
SET ROLE app_user;
DO $$ BEGIN
  BEGIN PERFORM * FROM loro.stat_metrics; RAISE EXCEPTION 'stat_metrics readable';
  EXCEPTION WHEN insufficient_privilege THEN NULL; END;
  BEGIN PERFORM loro.reset_stats(); RAISE EXCEPTION 'reset allowed';
  EXCEPTION WHEN insufficient_privilege THEN NULL; END;
  BEGIN PERFORM loro.maintain(); RAISE EXCEPTION 'maintain allowed';
  EXCEPTION WHEN insufficient_privilege THEN NULL; END;
  -- value functions remain usable
  ASSERT loro.to_jsonb(loro.from_json('{"a":{"b":1}}')) = '{"a":{"b":1}}';
END $$;
RESET ROLE;
GRANT pg_monitor TO app_user;
SET ROLE app_user;
DO $$ BEGIN ASSERT (SELECT count(*) FROM loro.stat_metrics) > 0; END $$;
RESET ROLE;

-- Errors are counted.
DO $$ BEGIN PERFORM loro.to_jsonb('\xdeadbeef'::bytea); EXCEPTION WHEN OTHERS THEN NULL; END $$;
DO $$ BEGIN ASSERT (SELECT value FROM loro.stat_counters WHERE metric = 'errors') >= 1; END $$;

SELECT loro.reset_stats();
DO $$ BEGIN
  ASSERT (SELECT sum(value) FROM loro.stat_counters) = 0;
  ASSERT loro.stat_reset_time() > now() - interval '1 minute';
END $$;

DROP TABLE docs;
REVOKE pg_monitor FROM app_user;
DROP OWNED BY app_user; DROP ROLE app_user;
SELECT '06_telemetry: ok';
