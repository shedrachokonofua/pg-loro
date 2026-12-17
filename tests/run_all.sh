#!/bin/sh
# pg_loro PostgreSQL 19 qualification suite.
#   tests/run_all.sh [quick|full]
# quick: SQL suites; full: + recovery, concurrency, interop (needs node) and benchmarks.
set -eu

TEST_DIR="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"
MODE="${1:-full}"

if [ "$(id -u)" = 0 ]; then
    chmod -R a+rX "$TEST_DIR"
    exec su postgres -s /bin/sh -c "$0 $MODE"
fi

echo "================================================================="
echo "  pg_loro PostgreSQL 19 qualification suite (mode=$MODE)"
echo "================================================================="

# run_isolated_pg PRELOAD EXTRA_OPTS cmd...
run_isolated_pg() {
    PRELOAD="$1"; EXTRA_OPTS="$2"; shift 2
    export PGHOST="$(mktemp -d)" PGUSER=postgres PGDATABASE=postgres
    export PGDATA="$PGHOST/db"
    initdb -U postgres -A trust >/dev/null 2>&1
    OPTS="-k $PGHOST -c listen_addresses='' -c fsync=off $EXTRA_OPTS"
    [ -n "$PRELOAD" ] && OPTS="$OPTS -c shared_preload_libraries='$PRELOAD'"
    echo "$OPTS" > "$PGHOST/opts"
    pg_ctl -l "$PGHOST/log" -o "$OPTS" -w start >/dev/null
    set +e
    ( set -eu; "$@" )
    RC=$?
    set -e
    if [ "$RC" -ne 0 ]; then
        echo "--- PostgreSQL server log ---"
        tail -n 40 "$PGHOST/log" || true
    fi
    pg_ctl -m fast -w stop >/dev/null 2>&1 || true
    rm -rf "$PGHOST"
    return "$RC"
}

sql_suite() {
    for f in "$TEST_DIR"/sql/*.sql; do
        printf '  %-28s' "$(basename "$f")"
        out="$(psql -XqAt -v ON_ERROR_STOP=1 -f "$f" 2>&1)" || { echo FAIL; echo "$out"; return 1; }
        echo "$out" | tail -n 1
    done
}

echo "[1/2] SQL suites, standalone (no preload: per-backend telemetry, no worker)"
run_isolated_pg "" "" sql_suite
echo "[2/2] SQL suites, preloaded (shared telemetry, maintenance worker)"
run_isolated_pg "pg_loro" "-c pg_loro.worker_interval=200" sql_suite

if [ "$MODE" = full ]; then
    for s in "$TEST_DIR"/[0-9]*.sh; do
        echo "[$(basename "$s")]"
        run_isolated_pg "pg_loro" "-c pg_loro.worker_interval=200" sh "$s"
    done
    if command -v node >/dev/null 2>&1 && [ -d "$TEST_DIR/node_modules/loro-crdt" ]; then
        echo "[interop.cjs]"
        run_isolated_pg "pg_loro" "" node "$TEST_DIR/interop.cjs"
    else
        echo "[interop.cjs] skipped: node and tests/node_modules required (run it from the host: make interop)"
    fi
fi
echo "ALL PASSED"
