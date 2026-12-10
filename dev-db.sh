#!/usr/bin/env bash
# Local PostgreSQL + Redis for development, run as the current user.
# No root, no system service, no docker: all data, logs, sockets and pid files
# live in ./.dev inside the project folder.
#
#   ./dev-db.sh [start]   init (first run) and start both servers
#   ./dev-db.sh stop      stop both servers
#   ./dev-db.sh status    show whether they are running
#   ./dev-db.sh env       print the connection URLs (for .env)
#   ./dev-db.sh psql [db] open psql on the dev server (default db: mild_pay)
#
# Ports can be changed with MILD_PG_PORT (default 5432) and MILD_REDIS_PORT (default 6379).
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
DEV="$ROOT/.dev"
PG_DATA="$DEV/postgres/data"
PG_RUN="$DEV/postgres/run"     # unix socket directory
PG_LOG="$DEV/postgres/postgres.log"
PG_PORT="${MILD_PG_PORT:-5432}"
PG_USER="mild"
PG_PASSWORD="mild"
PG_DATABASES=(mild_pay mild_pay_test)
REDIS_DIR="$DEV/redis"
REDIS_PORT="${MILD_REDIS_PORT:-6379}"

# Ubuntu keeps the server binaries out of PATH; prefer the newest installed version.
if ! command -v pg_ctl >/dev/null 2>&1; then
    PG_BIN="$(ls -d /usr/lib/postgresql/*/bin 2>/dev/null | sort -V | tail -n1)"
    [ -n "$PG_BIN" ] || { echo "dev-db: PostgreSQL is not installed" >&2; exit 1; }
    PATH="$PG_BIN:$PATH"
fi
command -v redis-server >/dev/null 2>&1 || { echo "dev-db: redis-server is not installed" >&2; exit 1; }

pg_url()    { echo "postgres://$PG_USER:$PG_PASSWORD@127.0.0.1:$PG_PORT/$1"; }
redis_url() { echo "redis://127.0.0.1:$REDIS_PORT"; }

pg_running()    { [ -f "$PG_DATA/PG_VERSION" ] && pg_ctl -D "$PG_DATA" status >/dev/null 2>&1; }
redis_running() { redis-cli -h 127.0.0.1 -p "$REDIS_PORT" ping 2>/dev/null | grep -q PONG; }
port_in_use()   { (exec 3<>"/dev/tcp/127.0.0.1/$1") 2>/dev/null; }
local_psql()    { psql -X -q -h "$PG_RUN" -p "$PG_PORT" -U "$PG_USER" "$@"; }

pg_start() {
    mkdir -p "$PG_RUN"
    if [ ! -f "$PG_DATA/PG_VERSION" ]; then
        echo "dev-db: initialising PostgreSQL cluster in ${PG_DATA#"$ROOT"/}"
        mkdir -p "$PG_DATA"
        local pwfile="$DEV/postgres/.pw"
        ( umask 077; printf '%s\n' "$PG_PASSWORD" >"$pwfile" )
        # socket-only connections are trusted (they need file access to .dev);
        # TCP connections need the password.
        initdb -D "$PG_DATA" -U "$PG_USER" --pwfile="$pwfile" \
            --auth-local=trust --auth-host=scram-sha-256 \
            --encoding=UTF8 --locale=C.UTF-8 >"$DEV/postgres/initdb.log" 2>&1 \
            || { rm -f "$pwfile"; echo "dev-db: initdb failed, see .dev/postgres/initdb.log" >&2; exit 1; }
        rm -f "$pwfile"
    fi
    if pg_running; then
        echo "dev-db: PostgreSQL already running on 127.0.0.1:$PG_PORT"
    else
        if port_in_use "$PG_PORT"; then
            echo "dev-db: port $PG_PORT is taken by another program; set MILD_PG_PORT" >&2; exit 1
        fi
        pg_ctl -D "$PG_DATA" -l "$PG_LOG" -w -t 30 \
            -o "-p $PG_PORT -k '$PG_RUN' -c listen_addresses=127.0.0.1" start >/dev/null \
            || { echo "dev-db: PostgreSQL failed to start, see .dev/postgres/postgres.log" >&2; exit 1; }
        echo "dev-db: PostgreSQL started on 127.0.0.1:$PG_PORT"
    fi
    local db
    for db in "${PG_DATABASES[@]}"; do
        if [ -z "$(local_psql -d postgres -tAc "SELECT 1 FROM pg_database WHERE datname = '$db'")" ]; then
            createdb -h "$PG_RUN" -p "$PG_PORT" -U "$PG_USER" "$db"
            echo "dev-db: created database $db"
        fi
    done
}

redis_start() {
    mkdir -p "$REDIS_DIR"
    if redis_running; then
        echo "dev-db: Redis already running on 127.0.0.1:$REDIS_PORT"
        return
    fi
    if port_in_use "$REDIS_PORT"; then
        echo "dev-db: port $REDIS_PORT is taken by another program; set MILD_REDIS_PORT" >&2; exit 1
    fi
    redis-server --bind 127.0.0.1 --port "$REDIS_PORT" --dir "$REDIS_DIR" \
        --daemonize yes --pidfile "$REDIS_DIR/redis.pid" --logfile "$REDIS_DIR/redis.log" \
        --unixsocket "$REDIS_DIR/redis.sock" --unixsocketperm 700
    local i
    for i in $(seq 50); do redis_running && break; sleep 0.1; done
    redis_running || { echo "dev-db: Redis failed to start, see .dev/redis/redis.log" >&2; exit 1; }
    echo "dev-db: Redis started on 127.0.0.1:$REDIS_PORT"
}

pg_stop() {
    if pg_running; then pg_ctl -D "$PG_DATA" -m fast -w stop >/dev/null; echo "dev-db: PostgreSQL stopped"
    else echo "dev-db: PostgreSQL not running"; fi
}

redis_stop() {
    if redis_running; then redis-cli -h 127.0.0.1 -p "$REDIS_PORT" shutdown >/dev/null 2>&1 || true; echo "dev-db: Redis stopped"
    else echo "dev-db: Redis not running"; fi
}

print_env() {
    echo "DATABASE_URL=$(pg_url mild_pay)"
    echo "MILD_TEST_DATABASE_URL=$(pg_url mild_pay_test)"
    echo "REDIS_URL=$(redis_url)"
}

case "${1:-start}" in
    start)  pg_start; redis_start; echo; print_env ;;
    stop)   pg_stop; redis_stop ;;
    status)
        if pg_running; then echo "PostgreSQL: running  $(pg_url mild_pay)"; else echo "PostgreSQL: stopped"; fi
        if redis_running; then echo "Redis:      running  $(redis_url)"; else echo "Redis:      stopped"; fi ;;
    env)    print_env ;;
    psql)   shift; local_psql -d "${1:-mild_pay}" ;;
    *)      echo "usage: $0 [start|stop|status|env|psql [db]]" >&2; exit 2 ;;
esac
