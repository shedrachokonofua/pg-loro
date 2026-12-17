#!/bin/sh
# Run one test script against a fresh, preloaded, socket-only cluster.
#   tests/run_one.sh tests/10_bench.sh
set -eu
if [ "$(id -u)" = 0 ]; then exec su postgres -s /bin/sh -c "$0 $*"; fi
export PGHOST="$(mktemp -d)" PGUSER=postgres PGDATABASE=postgres
export PGDATA="$PGHOST/db"
initdb -U postgres -A trust >/dev/null
OPTS="-k $PGHOST -c listen_addresses= -c shared_preload_libraries=pg_loro ${PG_LORO_OPTS:-}"
echo "$OPTS" > "$PGHOST/opts"
pg_ctl -l "$PGHOST/log" -o "$OPTS" -w start >/dev/null
set +e; sh "$1"; RC=$?; set -e
[ $RC -ne 0 ] && { echo "--- PostgreSQL server log ---"; tail -30 "$PGHOST/log"; }
pg_ctl -m fast -w stop >/dev/null
exit $RC
