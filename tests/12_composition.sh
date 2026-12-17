#!/bin/sh
# 12: composition with pg_lattice (skipped when pg_lattice is not installed, e.g. the stock image).
# pg_loro and pg_lattice never call each other: pg_loro maintains an ordinary jsonb column,
# pg_lattice types it. The binding trigger (_a_loro_*) sorts before lattice's (_lat_tg*), so
# lattice's L3 sync trigger sees the projection the same row update produced.
set -eu
q() { psql -XqAt -v ON_ERROR_STOP=1 "$@"; }
export PGOPTIONS='-c client_min_messages=warning'

if [ "$(q -c "SELECT count(*) FROM pg_available_extensions WHERE name = 'pg_lattice'")" = 0 ]; then
    echo "  12_composition: skipped (pg_lattice not installed)"
    exit 0
fi

q <<'SQL'
CREATE EXTENSION pg_loro;
CREATE EXTENSION pg_lattice;
CREATE SCHEMA app;
CREATE SCHEMA reports;
CREATE TABLE app.incidents (id int PRIMARY KEY, doc bytea NOT NULL, data jsonb NOT NULL);
SELECT FROM loro.attach('app.incidents', 'doc', 'data') \g /dev/null
INSERT INTO app.incidents
  SELECT g, loro.from_json(jsonb_build_object('meta', jsonb_build_object('severity', g % 4, 'service', 'svc-' || (g % 7))))
    FROM generate_series(1, 200) g;
SELECT lattice.attach('app.incidents'::regclass, 'data', 'reports.incidents', '{"mode":"observe"}'::jsonb) AS bid \gset
SELECT lattice.discover(:'bid', 1000) \g /dev/null
SELECT lattice.publish(:'bid', 0, '[
    {"path":["meta","severity"],"as":"severity","type":"bigint"},
    {"path":["meta","service"],"as":"service","type":"text"}
]'::jsonb) \g /dev/null

DO $$ BEGIN
  -- lattice types the projection like any jsonb table
  ASSERT (SELECT count(*) FROM reports.incidents) = 200;
  ASSERT (SELECT count(*) FROM reports.incidents WHERE severity = 3 AND service LIKE 'svc-%') = 50;
END $$;

-- L3: lattice materializes severity as a native column kept in sync by its own trigger
SELECT lattice.promote('reports.incidents', 'severity', 'L3') \g /dev/null
DO $$ BEGIN
  ASSERT (SELECT level FROM lattice.fields('reports.incidents') WHERE alias = 'severity') = 'L3';
END $$;
SQL

# agents edit the CRDT; the projection and lattice's physical column follow in the same row update
q <<'SQL'
UPDATE app.incidents SET doc = loro.patch(doc, '{"op":"set","path":"meta/severity","value":9}', 'agent:triage') WHERE id <= 10;
DO $$
DECLARE pcol name := (SELECT physical_column FROM lattice.fields('reports.incidents') WHERE alias = 'severity');
        n bigint;
BEGIN
  ASSERT (SELECT count(*) FROM app.incidents WHERE (data #>> '{meta,severity}')::int = 9) = 10;
  ASSERT (SELECT count(*) FROM reports.incidents WHERE severity = 9) = 10, 'lattice view follows CRDT edits';
  -- lattice's L3 physical column was synced from the projection in the same row update
  EXECUTE format('SELECT count(*) FROM app.incidents WHERE %I = 9', pcol) INTO n;
  ASSERT n = 10, format('L3 column %s has %s rows at 9', pcol, n);
  -- trigger firing order: pg_loro's binding trigger first, then lattice
  ASSERT (SELECT tgname FROM pg_trigger WHERE tgrelid = 'app.incidents'::regclass AND NOT tgisinternal
           ORDER BY tgname LIMIT 1) = '_a_loro_doc';
END $$;
-- the journal still records the change with its paths
DO $$ BEGIN
  ASSERT (SELECT count(*) FROM loro.journal WHERE kind = 'commit' AND 'meta' = ANY (paths) AND writers = ARRAY['agent:triage']) = 10;
END $$;
SQL
echo "  12_composition: ok"
