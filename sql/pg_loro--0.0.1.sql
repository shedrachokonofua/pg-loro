CREATE FUNCTION loro.version_vector(snapshot bytea) RETURNS bytea
AS 'MODULE_PATHNAME','loro_version_wrapper' LANGUAGE C STRICT STABLE PARALLEL UNSAFE;
CREATE FUNCTION loro.to_jsonb(snapshot bytea) RETURNS jsonb
AS 'MODULE_PATHNAME','loro_json_wrapper' LANGUAGE C STRICT STABLE PARALLEL UNSAFE;
CREATE FUNCTION loro.diff(snapshot bytea, since bytea) RETURNS bytea
AS 'MODULE_PATHNAME','loro_diff_wrapper' LANGUAGE C STRICT STABLE PARALLEL UNSAFE;
CREATE FUNCTION loro.apply_update(snapshot bytea, pending bytea, delta bytea)
RETURNS TABLE(next_snapshot bytea, next_pending bytea, version_vector bytea, data jsonb)
AS 'MODULE_PATHNAME','loro_apply_wrapper' LANGUAGE C STRICT VOLATILE PARALLEL UNSAFE ROWS 1;
REVOKE EXECUTE ON FUNCTION loro.version_vector(bytea), loro.to_jsonb(bytea),
    loro.diff(bytea,bytea), loro.apply_update(bytea,bytea,bytea) FROM PUBLIC;
