-- pg_loro 0.1.0: Loro CRDT documents inside PostgreSQL.
\echo Use "CREATE EXTENSION pg_loro" to load this file. \quit

COMMENT ON SCHEMA loro IS 'pg_loro: Loro CRDT documents, sync, history, branching, projections and change feeds';

-------------------------------------------------------------------------------
-- Catalog
-------------------------------------------------------------------------------

CREATE TABLE loro.bindings (
    relation            regclass    NOT NULL,
    doc_column          name        NOT NULL,
    projection_column   name,
    version_column      name,
    mode                text        NOT NULL DEFAULT 'checkpoint' CHECK (mode IN ('checkpoint', 'journal')),
    journal             boolean     NOT NULL DEFAULT true,
    notify              boolean     NOT NULL DEFAULT true,
    allowed_roots       text[],
    max_document_bytes  integer     CHECK (max_document_bytes IS NULL OR max_document_bytes > 0),
    created_at          timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (relation, doc_column)
);
COMMENT ON TABLE loro.bindings IS 'Tables whose document column is maintained by pg_loro (see loro.attach)';
SELECT pg_catalog.pg_extension_config_dump('loro.bindings', '');
-- Anyone may read bindings; only a table's owner may create or change its binding.
-- loro.attach runs as the caller, so CREATE TRIGGER enforces ownership as well.
ALTER TABLE loro.bindings ENABLE ROW LEVEL SECURITY;
CREATE POLICY bindings_read ON loro.bindings FOR SELECT USING (true);
CREATE POLICY bindings_owner ON loro.bindings FOR ALL
  USING (pg_has_role(current_user, (SELECT relowner FROM pg_class WHERE oid = relation), 'USAGE'))
  WITH CHECK (pg_has_role(current_user, (SELECT relowner FROM pg_class WHERE oid = relation), 'USAGE'));

CREATE TABLE loro.journal (
    seq           bigint      GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    doc_id        uuid        NOT NULL,
    relation      regclass,
    kind          text        NOT NULL CHECK (kind IN ('commit', 'append', 'folded')),
    update        bytea       NOT NULL,
    from_version  bytea       NOT NULL,
    to_version    bytea       NOT NULL,
    actor         text,       -- committing identity: pg_loro.actor, else session_user
    writers       text[]      NOT NULL DEFAULT '{}',  -- Loro actors (or client peer ids) whose changes are in update
    paths         text[]      NOT NULL DEFAULT '{}',
    committed_at  timestamptz NOT NULL DEFAULT now(),
    xid           xid8        NOT NULL DEFAULT pg_current_xact_id()
);
COMMENT ON TABLE loro.journal IS
  'Committed Loro deltas per document (kind=commit), journal-mode appends awaiting fold (append) and folded appends (folded). Rows are visible to roles that can see the source row.';
CREATE INDEX journal_doc_seq ON loro.journal (doc_id, seq);
CREATE INDEX journal_unfolded ON loro.journal (doc_id, seq) WHERE kind = 'append';
CREATE INDEX journal_committed_at ON loro.journal (committed_at);
ALTER TABLE loro.journal SET (toast_tuple_target = 8160);
SELECT pg_catalog.pg_extension_config_dump('loro.journal', '');
-- The sequence too, or a restored database would reuse journal sequence numbers.
SELECT pg_catalog.pg_extension_config_dump('loro.journal_seq_seq', '');

-------------------------------------------------------------------------------
-- Construction and writes
-------------------------------------------------------------------------------

CREATE FUNCTION loro.new(doc_id uuid DEFAULT NULL) RETURNS bytea
  AS 'MODULE_PATHNAME', 'loro_new_wrapper' LANGUAGE C VOLATILE PARALLEL SAFE;
COMMENT ON FUNCTION loro.new(uuid) IS 'Empty document with a fresh (or given) document id';

CREATE FUNCTION loro.from_loro(blob bytea, doc_id uuid DEFAULT NULL) RETURNS bytea
  AS 'MODULE_PATHNAME', 'loro_from_loro_wrapper' LANGUAGE C VOLATILE PARALLEL SAFE;
COMMENT ON FUNCTION loro.from_loro(bytea, uuid) IS 'Wrap a raw Loro snapshot or update exported by any Loro client';

CREATE FUNCTION loro.from_json(value jsonb, actor text DEFAULT 'postgres') RETURNS bytea
  AS 'MODULE_PATHNAME', 'loro_from_json_wrapper' LANGUAGE C VOLATILE STRICT PARALLEL SAFE;
COMMENT ON FUNCTION loro.from_json(jsonb, text) IS 'Document from JSON: top-level objects become maps, arrays lists, strings text';

CREATE FUNCTION loro.apply(doc bytea, update bytea, read_version bytea DEFAULT NULL, on_stale text DEFAULT 'merge') RETURNS bytea
  AS 'MODULE_PATHNAME', 'loro_apply_wrapper' LANGUAGE C VOLATILE PARALLEL SAFE;
COMMENT ON FUNCTION loro.apply(bytea, bytea, bytea, text) IS
  'Merge a client update. Idempotent and order-independent; unmet dependencies wait in the document. With read_version and on_stale=>''error'', raises 40001 if the update writes containers changed since that version.';

CREATE FUNCTION loro.apply_batch(doc bytea, updates bytea[]) RETURNS bytea
  AS 'MODULE_PATHNAME', 'loro_apply_batch_wrapper' LANGUAGE C VOLATILE PARALLEL SAFE;

CREATE FUNCTION loro.patch(doc bytea, ops jsonb, actor text DEFAULT 'postgres', message text DEFAULT NULL,
                           read_version bytea DEFAULT NULL, on_stale text DEFAULT 'error') RETURNS bytea
  AS 'MODULE_PATHNAME', 'loro_patch_wrapper' LANGUAGE C VOLATILE PARALLEL SAFE;
COMMENT ON FUNCTION loro.patch(bytea, jsonb, text, text, bytea, text) IS
  'Edit with JSON ops (set, merge, delete, clear, insert, push, move, text_insert, text_append, text_delete, text_splice, text_set, mark, unmark, tree_create, tree_move, tree_delete) as one change by a stable per-actor peer';

CREATE FUNCTION loro.patch_ex(doc bytea, ops jsonb, actor text DEFAULT 'postgres', message text DEFAULT NULL,
                              read_version bytea DEFAULT NULL, on_stale text DEFAULT 'error',
                              OUT doc bytea, OUT update bytea, OUT created jsonb, OUT version bytea)
  RETURNS SETOF record ROWS 1
  AS 'MODULE_PATHNAME', 'loro_patch_ex_wrapper' LANGUAGE C VOLATILE PARALLEL SAFE;
COMMENT ON FUNCTION loro.patch_ex(bytea, jsonb, text, text, bytea, text) IS
  'loro.patch plus the Loro update to broadcast and ids of created tree nodes (by "as" alias)';

CREATE FUNCTION loro.merge(target bytea, source bytea) RETURNS bytea
  AS 'MODULE_PATHNAME', 'loro_merge_wrapper' LANGUAGE C VOLATILE STRICT PARALLEL SAFE;

CREATE FUNCTION loro.revert(doc bytea, to_version bytea, actor text DEFAULT 'postgres') RETURNS bytea
  AS 'MODULE_PATHNAME', 'loro_revert_wrapper' LANGUAGE C VOLATILE STRICT PARALLEL SAFE;
COMMENT ON FUNCTION loro.revert(bytea, bytea, text) IS 'Undo to a past version by appending inverse ops; history is kept';

-------------------------------------------------------------------------------
-- Branching
-------------------------------------------------------------------------------

CREATE FUNCTION loro.fork(doc bytea, at_version bytea DEFAULT NULL) RETURNS bytea
  AS 'MODULE_PATHNAME', 'loro_fork_wrapper' LANGUAGE C VOLATILE PARALLEL SAFE;
COMMENT ON FUNCTION loro.fork(bytea, bytea) IS 'Branch: new document id, parent_id set, fork base recorded, fresh writer peers';

CREATE FUNCTION loro.branch_diff(base bytea, branch bytea) RETURNS bytea
  AS 'MODULE_PATHNAME', 'loro_branch_diff_wrapper' LANGUAGE C IMMUTABLE STRICT PARALLEL SAFE;
COMMENT ON FUNCTION loro.branch_diff(bytea, bytea) IS 'Changes on branch missing from base, as a Loro update (a merge proposal)';


-------------------------------------------------------------------------------
-- Versions
-------------------------------------------------------------------------------

-- Header reads use a prefix slice of the value (see envelope.rs): a version check on a
-- multi-megabyte document reads a few hundred bytes. NULL-in/NULL-out like STRICT, but
-- not declared STRICT so the planner can inline them (also into index expressions).
CREATE FUNCTION loro._version_head(prefix bytea) RETURNS bytea
  AS 'MODULE_PATHNAME', 'loro_version_head_wrapper' LANGUAGE C IMMUTABLE STRICT PARALLEL SAFE;
CREATE FUNCTION loro._version_full(doc bytea) RETURNS bytea
  AS 'MODULE_PATHNAME', 'loro_version_full_wrapper' LANGUAGE C IMMUTABLE STRICT PARALLEL SAFE;
CREATE FUNCTION loro._frontiers_head(prefix bytea) RETURNS bytea
  AS 'MODULE_PATHNAME', 'loro_frontiers_head_wrapper' LANGUAGE C IMMUTABLE STRICT PARALLEL SAFE;
CREATE FUNCTION loro._frontiers_full(doc bytea) RETURNS bytea
  AS 'MODULE_PATHNAME', 'loro_frontiers_full_wrapper' LANGUAGE C IMMUTABLE STRICT PARALLEL SAFE;
CREATE FUNCTION loro._doc_id_head(prefix bytea) RETURNS uuid
  AS 'MODULE_PATHNAME', 'loro_doc_id_head_wrapper' LANGUAGE C IMMUTABLE STRICT PARALLEL SAFE;
CREATE FUNCTION loro._parent_id_head(prefix bytea) RETURNS uuid
  AS 'MODULE_PATHNAME', 'loro_parent_id_head_wrapper' LANGUAGE C IMMUTABLE STRICT PARALLEL SAFE;

CREATE FUNCTION loro.version(doc bytea) RETURNS bytea LANGUAGE sql IMMUTABLE PARALLEL SAFE
  RETURN coalesce(loro._version_head(substring(doc FROM 1 FOR 2048)), loro._version_full(doc));
COMMENT ON FUNCTION loro.version(bytea) IS 'Encoded Loro version vector (integrated ops); reads only the envelope header';
CREATE FUNCTION loro.frontiers(doc bytea) RETURNS bytea LANGUAGE sql IMMUTABLE PARALLEL SAFE
  RETURN coalesce(loro._frontiers_head(substring(doc FROM 1 FOR 2048)), loro._frontiers_full(doc));
CREATE FUNCTION loro.doc_id(doc bytea) RETURNS uuid LANGUAGE sql IMMUTABLE PARALLEL SAFE
  RETURN loro._doc_id_head(substring(doc FROM 1 FOR 64));
CREATE FUNCTION loro.parent_id(doc bytea) RETURNS uuid LANGUAGE sql IMMUTABLE PARALLEL SAFE
  RETURN loro._parent_id_head(substring(doc FROM 1 FOR 64));
CREATE FUNCTION loro.version_json(version bytea) RETURNS jsonb
  AS 'MODULE_PATHNAME', 'loro_version_json_wrapper' LANGUAGE C IMMUTABLE STRICT PARALLEL SAFE;
CREATE FUNCTION loro.frontiers_json(frontiers bytea) RETURNS jsonb
  AS 'MODULE_PATHNAME', 'loro_frontiers_json_wrapper' LANGUAGE C IMMUTABLE STRICT PARALLEL SAFE;
CREATE FUNCTION loro.version_cmp(a bytea, b bytea) RETURNS integer
  AS 'MODULE_PATHNAME', 'loro_version_cmp_wrapper' LANGUAGE C IMMUTABLE STRICT PARALLEL SAFE;
COMMENT ON FUNCTION loro.version_cmp(bytea, bytea) IS '-1 a before b, 0 equal, 1 a after b, NULL concurrent';
CREATE FUNCTION loro.includes(doc bytea, version bytea) RETURNS boolean
  AS 'MODULE_PATHNAME', 'loro_includes_wrapper' LANGUAGE C IMMUTABLE STRICT PARALLEL SAFE;

-------------------------------------------------------------------------------
-- Reads
-------------------------------------------------------------------------------

CREATE FUNCTION loro.to_jsonb(doc bytea) RETURNS jsonb
  AS 'MODULE_PATHNAME', 'loro_to_jsonb_wrapper' LANGUAGE C IMMUTABLE STRICT PARALLEL SAFE;
CREATE FUNCTION loro.to_jsonb_at(doc bytea, version bytea) RETURNS jsonb
  AS 'MODULE_PATHNAME', 'loro_to_jsonb_at_wrapper' LANGUAGE C IMMUTABLE STRICT PARALLEL SAFE;
COMMENT ON FUNCTION loro.to_jsonb_at(bytea, bytea) IS 'Time travel: the document as of a version vector or frontiers';
CREATE FUNCTION loro.get(doc bytea, path text) RETURNS jsonb
  AS 'MODULE_PATHNAME', 'loro_get_wrapper' LANGUAGE C IMMUTABLE STRICT PARALLEL SAFE;
CREATE FUNCTION loro.query(doc bytea, jsonpath text) RETURNS SETOF jsonb
  AS 'MODULE_PATHNAME', 'loro_query_wrapper' LANGUAGE C IMMUTABLE STRICT PARALLEL SAFE;
CREATE FUNCTION loro.text(doc bytea, path text) RETURNS text
  AS 'MODULE_PATHNAME', 'loro_text_wrapper' LANGUAGE C IMMUTABLE STRICT PARALLEL SAFE;
CREATE FUNCTION loro.richtext(doc bytea, path text) RETURNS jsonb
  AS 'MODULE_PATHNAME', 'loro_richtext_wrapper' LANGUAGE C IMMUTABLE STRICT PARALLEL SAFE;
CREATE FUNCTION loro.info(doc bytea) RETURNS jsonb
  AS 'MODULE_PATHNAME', 'loro_info_wrapper' LANGUAGE C IMMUTABLE STRICT PARALLEL SAFE;
CREATE FUNCTION loro.tree(doc bytea, tree text,
                          OUT id text, OUT parent text, OUT depth integer, OUT ordinal integer,
                          OUT fractional_index text, OUT meta jsonb) RETURNS SETOF record
  AS 'MODULE_PATHNAME', 'loro_tree_wrapper' LANGUAGE C IMMUTABLE STRICT PARALLEL SAFE;
COMMENT ON FUNCTION loro.tree(bytea, text) IS 'Movable tree as rows in depth-first sibling order (blocks, canvas frames, outlines)';
CREATE FUNCTION loro.is_document(value bytea) RETURNS boolean
  AS 'MODULE_PATHNAME', 'loro_is_document_wrapper' LANGUAGE C IMMUTABLE STRICT PARALLEL SAFE;

-------------------------------------------------------------------------------
-- Sync and history
-------------------------------------------------------------------------------

CREATE FUNCTION loro.diff(doc bytea, since bytea DEFAULT NULL) RETURNS bytea
  AS 'MODULE_PATHNAME', 'loro_diff_wrapper' LANGUAGE C IMMUTABLE PARALLEL SAFE;
CREATE FUNCTION loro.sync(doc bytea, client_version bytea,
                          OUT update bytea, OUT server_version bytea, OUT snapshot_required boolean)
  RETURNS SETOF record ROWS 1
  AS 'MODULE_PATHNAME', 'loro_sync_wrapper' LANGUAGE C IMMUTABLE PARALLEL SAFE;
COMMENT ON FUNCTION loro.sync(bytea, bytea) IS
  'One sync round: what the client lacks (a snapshot if it is older than compacted history) and the server version to compute what the server lacks';
CREATE FUNCTION loro.export_snapshot(doc bytea) RETURNS bytea
  AS 'MODULE_PATHNAME', 'loro_export_snapshot_wrapper' LANGUAGE C IMMUTABLE STRICT PARALLEL SAFE;
CREATE FUNCTION loro.export_shallow(doc bytea, keep_from bytea DEFAULT NULL) RETURNS bytea
  AS 'MODULE_PATHNAME', 'loro_export_shallow_wrapper' LANGUAGE C IMMUTABLE PARALLEL SAFE;
CREATE FUNCTION loro.pending(doc bytea) RETURNS bytea
  AS 'MODULE_PATHNAME', 'loro_pending_wrapper' LANGUAGE C IMMUTABLE STRICT PARALLEL SAFE;

CREATE FUNCTION loro._changes(doc bytea, since bytea DEFAULT NULL,
                              OUT peer text, OUT actor text, OUT counter integer, OUT lamport bigint,
                              OUT ts bigint, OUT message text, OUT ops integer, OUT deps jsonb, OUT paths text[])
  RETURNS SETOF record
  AS 'MODULE_PATHNAME', 'loro_changes_wrapper' LANGUAGE C IMMUTABLE PARALLEL SAFE;
CREATE FUNCTION loro.changes(doc bytea, since bytea DEFAULT NULL,
                             OUT peer text, OUT actor text, OUT counter integer, OUT lamport bigint,
                             OUT committed_at timestamptz, OUT message text, OUT ops integer, OUT deps jsonb, OUT paths text[])
  RETURNS SETOF record LANGUAGE sql IMMUTABLE PARALLEL SAFE
  BEGIN ATOMIC
    SELECT c.peer, c.actor, c.counter, c.lamport,
           CASE WHEN c.ts > 0 THEN to_timestamp(c.ts) END, c.message, c.ops, c.deps, c.paths
    FROM loro._changes(doc, since) c;
  END;
COMMENT ON FUNCTION loro.changes(bytea, bytea) IS 'History: one row per change in causal (lamport) order with actor, time, message and the paths it wrote';

CREATE FUNCTION loro.changed_paths(doc bytea, since bytea) RETURNS SETOF text
  AS 'MODULE_PATHNAME', 'loro_changed_paths_wrapper' LANGUAGE C IMMUTABLE STRICT PARALLEL SAFE;
CREATE FUNCTION loro.branch_paths(base bytea, branch bytea) RETURNS SETOF text
  LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
  BEGIN ATOMIC SELECT loro.changed_paths(loro.merge(base, branch), loro.version(base)); END;

CREATE FUNCTION loro.changed_roots(doc bytea, since bytea) RETURNS text[]
  AS 'MODULE_PATHNAME', 'loro_changed_roots_wrapper' LANGUAGE C IMMUTABLE STRICT PARALLEL SAFE;
CREATE FUNCTION loro.stale_paths(doc bytea, read_version bytea, update bytea) RETURNS SETOF text
  AS 'MODULE_PATHNAME', 'loro_stale_paths_wrapper' LANGUAGE C IMMUTABLE STRICT PARALLEL SAFE;
COMMENT ON FUNCTION loro.stale_paths(bytea, bytea, bytea) IS 'Paths the update writes that others changed after read_version (preview of the 40001 check)';

-------------------------------------------------------------------------------
-- Compaction
-------------------------------------------------------------------------------

CREATE FUNCTION loro.compact(doc bytea, keep_from bytea DEFAULT NULL) RETURNS bytea
  AS 'MODULE_PATHNAME', 'loro_compact_wrapper' LANGUAGE C VOLATILE PARALLEL SAFE;
COMMENT ON FUNCTION loro.compact(bytea, bytea) IS 'Shallow snapshot: drop history before keep_from (default: all history); state is unchanged';
CREATE FUNCTION loro.repack(doc bytea) RETURNS bytea
  AS 'MODULE_PATHNAME', 'loro_repack_wrapper' LANGUAGE C VOLATILE STRICT PARALLEL SAFE;
COMMENT ON FUNCTION loro.repack(bytea) IS 'Rebuild the change store into full blocks: same history, state, version and identity; smaller and faster to decode';
CREATE FUNCTION loro._compact_before(doc bytea, cutoff_epoch bigint) RETURNS bytea
  AS 'MODULE_PATHNAME', 'loro_compact_older_than_wrapper' LANGUAGE C VOLATILE STRICT PARALLEL SAFE;
CREATE FUNCTION loro.compact_history(doc bytea, keep interval) RETURNS bytea
  LANGUAGE sql VOLATILE STRICT PARALLEL SAFE
  RETURN loro._compact_before(doc, extract(epoch FROM now() - keep)::bigint);
COMMENT ON FUNCTION loro.compact_history(bytea, interval) IS 'Keep only history newer than keep (e.g. interval ''7 days'')';

-------------------------------------------------------------------------------
-- Journal mode
-------------------------------------------------------------------------------

CREATE FUNCTION loro.append(relation regclass, doc_id uuid, update bytea, actor text DEFAULT NULL) RETURNS bigint
  AS 'MODULE_PATHNAME', 'loro_append_wrapper' LANGUAGE C VOLATILE PARALLEL UNSAFE;
COMMENT ON FUNCTION loro.append(regclass, uuid, bytea, text) IS
  'Journal-mode write: one small insert instead of a checkpoint rewrite. Caller must be able to lock the row FOR KEY SHARE (UPDATE privilege and UPDATE RLS).';
CREATE FUNCTION loro.current(doc bytea) RETURNS bytea
  AS 'MODULE_PATHNAME', 'loro_current_wrapper' LANGUAGE C STABLE STRICT PARALLEL SAFE;
CREATE FUNCTION loro.current_jsonb(doc bytea) RETURNS jsonb
  AS 'MODULE_PATHNAME', 'loro_current_jsonb_wrapper' LANGUAGE C STABLE STRICT PARALLEL SAFE;
CREATE FUNCTION loro.fold(doc bytea) RETURNS bytea
  AS 'MODULE_PATHNAME', 'loro_fold_wrapper' LANGUAGE C VOLATILE STRICT PARALLEL UNSAFE;

-------------------------------------------------------------------------------
-- Journal visibility follows source-row visibility
-------------------------------------------------------------------------------

CREATE FUNCTION loro._row_visible(relation regclass, doc_id uuid) RETURNS boolean
  LANGUAGE plpgsql STABLE PARALLEL SAFE SET search_path = pg_catalog, pg_temp AS $$
DECLARE
  col name;
  ok boolean;
BEGIN
  IF relation IS NULL OR NOT has_table_privilege(relation, 'SELECT') THEN
    RETURN false;
  END IF;
  SELECT b.doc_column INTO col FROM loro.bindings b WHERE b.relation = _row_visible.relation LIMIT 1;
  IF col IS NULL THEN
    RETURN false;
  END IF;
  -- Runs as the caller: the source table's RLS (including pg_cedar policies) decides.
  EXECUTE format('SELECT EXISTS (SELECT 1 FROM %s WHERE loro.doc_id(%I) = $1)', relation, col)
    INTO ok USING doc_id;
  RETURN ok;
END $$;

ALTER TABLE loro.journal ENABLE ROW LEVEL SECURITY;
CREATE POLICY journal_follows_source ON loro.journal FOR SELECT
  USING (loro._row_visible(relation, doc_id));

CREATE FUNCTION loro.observe(doc_id uuid, after_seq bigint DEFAULT 0, max_rows integer DEFAULT 1000)
  RETURNS SETOF loro.journal LANGUAGE sql STABLE PARALLEL SAFE
  BEGIN ATOMIC
    SELECT * FROM loro.journal j
    WHERE j.doc_id = observe.doc_id AND j.seq > observe.after_seq AND j.kind IN ('commit', 'append')
    ORDER BY j.seq LIMIT observe.max_rows;
  END;
COMMENT ON FUNCTION loro.observe(uuid, bigint, integer) IS
  'Committed changes of one document after a sequence number (LISTEN loro for wake-ups); subject to source-row visibility';

-------------------------------------------------------------------------------
-- Bindings
-------------------------------------------------------------------------------

CREATE FUNCTION loro.binding_trigger() RETURNS trigger
  AS 'MODULE_PATHNAME', 'loro_binding_trigger_wrapper' LANGUAGE C;

CREATE FUNCTION loro._trigger_name(doc_column name) RETURNS name
  LANGUAGE sql IMMUTABLE RETURN left('_a_loro_' || doc_column, 63)::name;

CREATE FUNCTION loro._install(b loro.bindings) RETURNS void
  LANGUAGE plpgsql SET search_path = pg_catalog, pg_temp AS $$
BEGIN
  IF EXISTS (SELECT 1 FROM pg_trigger WHERE tgrelid = b.relation AND tgname = loro._trigger_name(b.doc_column)) THEN
    EXECUTE format('DROP TRIGGER %I ON %s', loro._trigger_name(b.doc_column), b.relation);
  END IF;
  EXECUTE format(
    'CREATE TRIGGER %I BEFORE INSERT OR UPDATE ON %s FOR EACH ROW EXECUTE FUNCTION loro.binding_trigger(%L, %L, %L, %L, %L, %L, %L)',
    loro._trigger_name(b.doc_column), b.relation, b.doc_column,
    coalesce(b.projection_column, ''), coalesce(b.version_column, ''),
    CASE WHEN b.journal THEN 't' ELSE 'f' END, CASE WHEN b.notify THEN 't' ELSE 'f' END,
    array_to_string(coalesce(b.allowed_roots, '{}'), ','), coalesce(b.max_document_bytes, 0));
END $$;

CREATE FUNCTION loro.attach(
    relation regclass,
    doc_column name DEFAULT 'doc',
    projection_column name DEFAULT NULL,
    version_column name DEFAULT NULL,
    mode text DEFAULT 'checkpoint',
    journal boolean DEFAULT true,
    notify boolean DEFAULT true,
    allowed_roots text[] DEFAULT NULL,
    max_document_bytes integer DEFAULT NULL,
    backfill boolean DEFAULT true) RETURNS loro.bindings
  LANGUAGE plpgsql SET search_path = pg_catalog, pg_temp AS $$
DECLARE
  b loro.bindings;
  t name;
  nrows bigint;
BEGIN
  IF NOT pg_has_role(current_user, (SELECT relowner FROM pg_class WHERE oid = relation), 'USAGE') THEN
    RAISE EXCEPTION 'pg_loro: only the owner of % can attach it', relation USING ERRCODE = '42501';
  END IF;
  SELECT format_type(atttypid, atttypmod) INTO t FROM pg_attribute
   WHERE attrelid = relation AND attname = doc_column AND NOT attisdropped;
  IF t IS DISTINCT FROM 'bytea' THEN
    RAISE EXCEPTION 'pg_loro: %.% must be a bytea column (found %)', relation, doc_column, coalesce(t, 'nothing')
      USING ERRCODE = '42804';
  END IF;
  -- Trigger arguments use a comma-delimited representation. Never silently
  -- widen an empty or ambiguous allowlist into an unrestricted binding.
  IF allowed_roots IS NOT NULL AND (cardinality(allowed_roots)=0 OR EXISTS (
    SELECT FROM unnest(allowed_roots) AS r WHERE r IS NULL OR r='' OR r LIKE '%,%'
  )) THEN
    RAISE EXCEPTION 'pg_loro: invalid allowed_roots' USING ERRCODE='22023';
  END IF;
  IF projection_column IS NOT NULL THEN
    SELECT format_type(atttypid, atttypmod) INTO t FROM pg_attribute
     WHERE attrelid = relation AND attname = projection_column AND NOT attisdropped AND attgenerated = '';
    IF t IS DISTINCT FROM 'jsonb' THEN
      RAISE EXCEPTION 'pg_loro: projection %.% must be an ordinary (non-generated) jsonb column', relation, projection_column
        USING ERRCODE = '42804';
    END IF;
  END IF;
  IF version_column IS NOT NULL THEN
    SELECT format_type(atttypid, atttypmod) INTO t FROM pg_attribute
     WHERE attrelid = relation AND attname = version_column AND NOT attisdropped;
    IF t IS DISTINCT FROM 'bytea' THEN
      RAISE EXCEPTION 'pg_loro: version %.% must be a bytea column', relation, version_column USING ERRCODE = '42804';
    END IF;
  END IF;
  INSERT INTO loro.bindings AS x (relation, doc_column, projection_column, version_column, mode, journal, notify, allowed_roots, max_document_bytes)
  VALUES (relation, doc_column, projection_column, version_column, mode, journal, notify, allowed_roots, max_document_bytes)
  ON CONFLICT ON CONSTRAINT bindings_pkey DO UPDATE SET
    projection_column = EXCLUDED.projection_column, version_column = EXCLUDED.version_column,
    mode = EXCLUDED.mode, journal = EXCLUDED.journal, notify = EXCLUDED.notify,
    allowed_roots = EXCLUDED.allowed_roots, max_document_bytes = EXCLUDED.max_document_bytes
  RETURNING * INTO b;
  PERFORM loro._install(b);
  IF backfill THEN
    -- Normalize raw blobs and fill projections: touch rows whose document is not yet
    -- an envelope or whose projection is missing.
    EXECUTE format('UPDATE %1$s SET %2$I = %2$I || ''''::bytea WHERE %2$I IS NOT NULL AND (NOT loro.is_document(%2$I)%3$s)',
                   relation, doc_column,
                   CASE WHEN projection_column IS NOT NULL THEN format(' OR %I IS NULL', projection_column) ELSE '' END);
    GET DIAGNOSTICS nrows = ROW_COUNT;
    IF nrows > 0 THEN
      RAISE NOTICE 'pg_loro: backfilled % rows of %', nrows, relation;
    END IF;
  END IF;
  -- Locate a row by document id in O(log n) (journal fold, append, visibility checks).
  EXECUTE format('CREATE INDEX IF NOT EXISTS %I ON %s (loro.doc_id(%I))',
                 left(format('%s_%s_loro_doc_id', (SELECT relname FROM pg_class WHERE oid = relation), doc_column), 63),
                 relation, doc_column);
  RETURN b;
END $$;
COMMENT ON FUNCTION loro.attach(regclass, name, name, name, text, boolean, boolean, text[], integer, boolean) IS
  'Maintain a document column: normalize, enforce limits and root allow-list, keep an ordinary jsonb projection and version column, journal committed deltas and NOTIFY loro';

CREATE FUNCTION loro.detach(relation regclass, doc_column name DEFAULT 'doc') RETURNS boolean
  LANGUAGE plpgsql SET search_path = pg_catalog, pg_temp AS $$
BEGIN
  IF NOT pg_has_role(current_user, (SELECT relowner FROM pg_class WHERE oid = relation), 'USAGE') THEN
    RAISE EXCEPTION 'pg_loro: only the owner of % can detach it', relation USING ERRCODE = '42501';
  END IF;
  IF EXISTS (SELECT 1 FROM pg_trigger WHERE tgrelid = relation AND tgname = loro._trigger_name(doc_column)) THEN
    EXECUTE format('DROP TRIGGER %I ON %s', loro._trigger_name(doc_column), relation);
  END IF;
  DELETE FROM loro.bindings b WHERE b.relation = detach.relation AND b.doc_column = detach.doc_column;
  RETURN FOUND;
END $$;

-- Recreate triggers after pg_restore (bindings are dumped as extension config).
CREATE FUNCTION loro.reinstall() RETURNS integer
  LANGUAGE plpgsql SET search_path = pg_catalog, pg_temp AS $$
DECLARE b loro.bindings; n integer := 0;
BEGIN
  FOR b IN SELECT * FROM loro.bindings LOOP
    PERFORM loro._install(b); n := n + 1;
  END LOOP;
  RETURN n;
END $$;

-------------------------------------------------------------------------------
-- Maintenance (the preloaded worker calls this; pg_cron works too)
-------------------------------------------------------------------------------

CREATE FUNCTION loro._exec_as_owner(relation regclass, stmt text, a bigint, b bigint, c interval) RETURNS bigint
  AS 'MODULE_PATHNAME', 'loro_exec_as_owner_wrapper' LANGUAGE C VOLATILE STRICT;
REVOKE EXECUTE ON FUNCTION loro._exec_as_owner(regclass, text, bigint, bigint, interval) FROM PUBLIC;

CREATE FUNCTION loro.maintain(max_documents integer DEFAULT NULL, compact boolean DEFAULT true,
                              fold_threshold integer DEFAULT NULL, compact_threshold bigint DEFAULT NULL) RETURNS jsonb
  LANGUAGE plpgsql SET search_path = pg_catalog, pg_temp AS $$
DECLARE
  b loro.bindings;
  lim integer := coalesce(max_documents, current_setting('pg_loro.worker_batch')::integer);
  fold_min integer := coalesce(fold_threshold, current_setting('pg_loro.fold_threshold')::integer);
  threshold bigint := coalesce(compact_threshold, pg_size_bytes(current_setting('pg_loro.compact_threshold')));
  keep interval := make_interval(hours => current_setting('pg_loro.compact_keep_hours')::integer);
  retention interval := make_interval(hours => greatest(current_setting('pg_loro.compact_keep_hours')::integer, 1));
  folded bigint := 0; compacted bigint := 0; pruned bigint := 0;
BEGIN
  -- Each step runs as the table owner in a security-restricted context (loro._exec_as_owner),
  -- and a failing binding is reported and skipped rather than stopping maintenance.
  FOR b IN SELECT * FROM loro.bindings ORDER BY relation::text LOOP
    BEGIN
      IF b.mode = 'journal' THEN
        folded := folded + loro._exec_as_owner(b.relation, format(
          'UPDATE %1$s SET %2$I = loro.fold(%2$I) WHERE ctid = ANY (ARRAY(
             SELECT t.ctid FROM %1$s t
             JOIN (SELECT doc_id FROM loro.journal WHERE kind = ''append'' AND relation = %3$L::regclass
                   GROUP BY doc_id HAVING count(*) >= $1 OR min(committed_at) < now() - interval ''1 minute''
                   LIMIT $2) j ON loro.doc_id(t.%2$I) = j.doc_id
             FOR NO KEY UPDATE OF t SKIP LOCKED))', b.relation, b.doc_column, b.relation::oid),
          fold_min, lim, keep);
      END IF;
      IF compact THEN
        compacted := compacted + loro._exec_as_owner(b.relation, format(
          'UPDATE %1$s SET %2$I = loro.compact_history(%2$I, $3) WHERE ctid = ANY (ARRAY(
             SELECT ctid FROM %1$s WHERE octet_length(%2$I) > $1 LIMIT $2 FOR NO KEY UPDATE SKIP LOCKED))',
          b.relation, b.doc_column),
          threshold, lim, keep);
      END IF;
    EXCEPTION WHEN OTHERS THEN
      RAISE WARNING 'pg_loro: maintenance of %.% failed: %', b.relation, b.doc_column, SQLERRM;
    END;
  END LOOP;
  DELETE FROM loro.journal WHERE kind IN ('commit', 'folded') AND committed_at < now() - retention;
  GET DIAGNOSTICS pruned = ROW_COUNT;
  RETURN jsonb_build_object('folded', folded, 'compacted', compacted, 'journal_pruned', pruned);
END $$;
COMMENT ON FUNCTION loro.maintain(integer, boolean, integer, bigint) IS
  'Fold journal-mode appends, compact documents over pg_loro.compact_threshold keeping pg_loro.compact_keep_hours of history, prune the journal';

-------------------------------------------------------------------------------
-- Telemetry
-------------------------------------------------------------------------------

CREATE FUNCTION loro.status() RETURNS jsonb
  AS 'MODULE_PATHNAME', 'loro_status_wrapper' LANGUAGE C STABLE PARALLEL SAFE;
CREATE FUNCTION loro._stat_counters(OUT metric text, OUT value bigint) RETURNS SETOF record
  AS 'MODULE_PATHNAME', 'loro_stat_counters_wrapper' LANGUAGE C VOLATILE PARALLEL SAFE;
CREATE FUNCTION loro._stat_latencies(OUT phase text, OUT calls bigint, OUT total_us bigint, OUT mean_us double precision,
                                     OUT p50_us bigint, OUT p95_us bigint, OUT p99_us bigint, OUT max_us bigint,
                                     OUT buckets bigint[]) RETURNS SETOF record
  AS 'MODULE_PATHNAME', 'loro_stat_latencies_wrapper' LANGUAGE C VOLATILE PARALLEL SAFE;
CREATE FUNCTION loro._stat_reset_epoch() RETURNS bigint
  AS 'MODULE_PATHNAME', 'loro_stat_reset_epoch_wrapper' LANGUAGE C VOLATILE PARALLEL SAFE;
CREATE FUNCTION loro.stat_reset_time() RETURNS timestamptz
  LANGUAGE sql VOLATILE RETURN to_timestamp(loro._stat_reset_epoch());
CREATE FUNCTION loro.reset_stats() RETURNS void
  AS 'MODULE_PATHNAME', 'loro_reset_stats_wrapper' LANGUAGE C VOLATILE;

CREATE VIEW loro.stat_counters AS SELECT * FROM loro._stat_counters();
COMMENT ON VIEW loro.stat_counters IS 'Cumulative counters since loro.stat_reset_time() (cluster-wide when preloaded)';

CREATE VIEW loro.stat_latencies AS SELECT * FROM loro._stat_latencies();
COMMENT ON VIEW loro.stat_latencies IS 'Per-phase latency: calls, mean, p50/p95/p99 (bucket bounds), max, histogram';

CREATE FUNCTION loro.stat_bindings(
    OUT relation regclass, OUT doc_column name, OUT mode text, OUT est_documents bigint,
    OUT table_bytes bigint, OUT toast_bytes bigint, OUT unfolded_appends bigint,
    OUT oldest_unfolded timestamptz, OUT journal_rows_1h bigint) RETURNS SETOF record
  LANGUAGE sql STABLE SET search_path = pg_catalog, pg_temp
  BEGIN ATOMIC
    SELECT b.relation, b.doc_column, b.mode,
           greatest(c.reltuples, 0)::bigint,
           pg_total_relation_size(b.relation),
           coalesce(pg_total_relation_size(nullif(c.reltoastrelid, 0)), 0),
           (SELECT count(*) FROM loro.journal j WHERE j.kind = 'append' AND j.relation = b.relation),
           (SELECT min(j.committed_at) FROM loro.journal j WHERE j.kind = 'append' AND j.relation = b.relation),
           (SELECT count(*) FROM loro.journal j WHERE j.relation = b.relation AND j.committed_at > now() - interval '1 hour')
    FROM loro.bindings b JOIN pg_class c ON c.oid = b.relation;
  END;
CREATE VIEW loro.stat_bindings AS SELECT * FROM loro.stat_bindings();
COMMENT ON VIEW loro.stat_bindings IS 'Per binding: estimated documents, heap/TOAST bytes, journal-mode backlog and journal rate (cheap; no document scans)';

CREATE FUNCTION loro.largest_documents(relation regclass, doc_column name DEFAULT 'doc', top integer DEFAULT 20,
    OUT doc_id uuid, OUT bytes integer, OUT info jsonb) RETURNS SETOF record
  LANGUAGE plpgsql STABLE SET search_path = pg_catalog, pg_temp AS $$
BEGIN
  RETURN QUERY EXECUTE format(
    'SELECT loro.doc_id(%2$I), octet_length(%2$I), loro.info(%2$I) FROM %1$s
     WHERE %2$I IS NOT NULL ORDER BY octet_length(%2$I) DESC LIMIT $1', relation, doc_column) USING top;
END $$;
COMMENT ON FUNCTION loro.largest_documents(regclass, name, integer) IS 'Document growth drill-down (scans the table)';

CREATE VIEW loro.stat_metrics AS
  SELECT 'pg_loro_' || metric || '_total' AS name, '{}'::jsonb AS labels, value::double precision AS value
    FROM loro._stat_counters()
  UNION ALL
  SELECT 'pg_loro_duration_us_bucket', jsonb_build_object('phase', l.phase, 'le', b.le),
         (sum(b.n) OVER (PARTITION BY l.phase ORDER BY b.i))::double precision
    FROM loro._stat_latencies() l,
         LATERAL unnest(l.buckets, ARRAY['10','25','50','100','250','500','1000','2500','5000','10000','25000','50000','100000','500000','+Inf'])
           WITH ORDINALITY AS b(n, le, i)
  UNION ALL
  SELECT 'pg_loro_duration_us_sum', jsonb_build_object('phase', phase), total_us::double precision FROM loro._stat_latencies()
  UNION ALL
  SELECT 'pg_loro_duration_us_count', jsonb_build_object('phase', phase), calls::double precision FROM loro._stat_latencies()
  UNION ALL
  SELECT 'pg_loro_duration_us_max', jsonb_build_object('phase', phase), max_us::double precision FROM loro._stat_latencies()
  UNION ALL
  SELECT m.name, jsonb_build_object('relation', s.relation::text, 'column', s.doc_column), m.value
    FROM loro.stat_bindings() s,
         LATERAL (VALUES ('pg_loro_binding_documents', s.est_documents::double precision),
                         ('pg_loro_binding_bytes', s.table_bytes::double precision),
                         ('pg_loro_binding_toast_bytes', s.toast_bytes::double precision),
                         ('pg_loro_binding_unfolded_appends', s.unfolded_appends::double precision),
                         ('pg_loro_binding_unfolded_age_seconds',
                            coalesce(extract(epoch FROM now() - s.oldest_unfolded), 0)::double precision),
                         ('pg_loro_binding_journal_rows_1h', s.journal_rows_1h::double precision)) AS m(name, value);
COMMENT ON VIEW loro.stat_metrics IS 'Flat (name, labels, value) series for the CNPG exporter, OTel Collector or ClickHouse (Prometheus histogram conventions)';

-------------------------------------------------------------------------------
-- Privileges
--
-- Value functions are pure: callers can only compute over bytes they already hold, and
-- limits bound the cost. Usage is gated by GRANT USAGE ON SCHEMA loro. Journal rows are
-- filtered by source-row visibility. Administrative and telemetry functions are not
-- granted to PUBLIC.
-------------------------------------------------------------------------------

REVOKE ALL ON loro.journal FROM PUBLIC;
GRANT SELECT ON loro.journal TO PUBLIC;
GRANT SELECT, INSERT, UPDATE, DELETE ON loro.bindings TO PUBLIC;
REVOKE EXECUTE ON FUNCTION loro.maintain(integer, boolean, integer, bigint), loro.reset_stats(), loro.reinstall() FROM PUBLIC;
-- loro._install stays callable: attach runs as the caller and CREATE TRIGGER requires ownership.
REVOKE ALL ON loro.stat_counters, loro.stat_latencies, loro.stat_bindings, loro.stat_metrics FROM PUBLIC;
REVOKE EXECUTE ON FUNCTION loro._stat_counters(), loro._stat_latencies(), loro.stat_bindings(),
  loro.largest_documents(regclass, name, integer) FROM PUBLIC;
GRANT USAGE ON SCHEMA loro TO pg_monitor;
GRANT SELECT ON loro.stat_counters, loro.stat_latencies, loro.stat_bindings, loro.stat_metrics TO pg_monitor;
GRANT EXECUTE ON FUNCTION loro._stat_counters(), loro._stat_latencies(), loro.stat_bindings() TO pg_monitor;
