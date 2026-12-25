# shellcheck shell=bash
# Databases for a suite's PostgreSQL legs, on the server PG_ADMIN_URL names. Source it, then set
# PG_ADMIN_URL and PG_PREFIX (each suite its own). PG_DB is set only while this run owns a database.
PG_DB=; PG_N=0; PG_URL=

# pg_sql SQL: one statement against the admin database. The image's psql is the fallback for a runner with none.
pg_sql() {
  if command -v psql >/dev/null 2>&1; then
    psql "$PG_ADMIN_URL" -tAc "$1" 2>&1
  else
    docker run --rm --network host postgres:16@sha256:8c56a5f8982cf54400049fdfa1887ac6c3894f9a3c2e1c96646a69a7b9751084 psql "$PG_ADMIN_URL" -tAc "$1" 2>&1
  fi
}

pg_drop_db() { # drop this run's database, if it has one
  [ -n "$PG_DB" ] || return 0
  pg_sql "DROP DATABASE IF EXISTS $PG_DB WITH (FORCE)" >/dev/null
  PG_DB=
}

# pg_fresh_db: drop the previous database, create an empty one, and set PG_URL to it.
pg_fresh_db() {
  local base="${PG_ADMIN_URL%%\?*}" q='' name out
  [ "$base" != "$PG_ADMIN_URL" ] && q="?${PG_ADMIN_URL#*\?}"
  pg_drop_db
  PG_N=$((PG_N+1)); name="$PG_PREFIX$$_$PG_N"
  # A name whose CREATE failed can be another run's database, so PG_DB is set only after it.
  out="$(pg_sql "CREATE DATABASE $name")" || { echo "CREATE DATABASE $name: $out"; return 1; }
  PG_DB="$name"
  PG_URL="${base%/*}/$PG_DB$q"
}
