#!/usr/bin/env bash
# CI: build, lint, and run the whole test suite on BOTH SQLite and PostgreSQL;
# then the docs: doctests, a build without default features, rustdoc, examples.
#
# Which databases are used depends on MILD_TEST_DATABASE_URL (environment or .env;
# an exported variable wins over .env):
#   unset / empty        SQLite  = sqlite::memory:          Postgres = ./dev-db.sh (mild_pay_test)
#   sqlite:<file>        SQLite  = files next to <file>     Postgres = ./dev-db.sh (mild_pay_test)
#   postgres[ql]://...   SQLite  = sqlite::memory:          Postgres = that server
# Every test gets a freshly migrated database: its own schema on Postgres, its own
# file for an external SQLite file (both removed afterwards), a new in-memory database otherwise.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")"
ROOT="$PWD"

step() { printf '\n\033[1m==> %s\033[0m\n' "$*"; }
die()  { echo "ci: $*" >&2; exit 1; }

# --- .env: KEY=VALUE lines, '#' comments, optional 'export ' and quotes -------
if [ -f .env ]; then
    while IFS= read -r line || [ -n "$line" ]; do
        line="${line#"${line%%[![:space:]]*}"}"
        [[ -z "$line" || "$line" == \#* ]] && continue
        line="${line#export }"
        [[ "$line" == *=* ]] || continue
        key="${line%%=*}"; value="${line#*=}"
        [[ "$key" =~ ^[A-Za-z_][A-Za-z0-9_]*$ ]] || continue
        [[ "$value" =~ ^\"(.*)\"$ || "$value" =~ ^\'(.*)\'$ ]] && value="${BASH_REMATCH[1]}"
        [ -z "${!key+x}" ] && export "$key=$value"
    done < .env
fi

# --- pick the two test databases ---------------------------------------------
SQLITE_URL="sqlite::memory:"
PG_URL=""
SQLITE_EXTERNAL=0
url="${MILD_TEST_DATABASE_URL:-}"
case "$url" in
    "") ;;
    sqlite:*)
        SQLITE_EXTERNAL=1
        # make a relative file path absolute: tests run from the crate folder
        if [[ "$url" =~ ^sqlite:(//)?([^?]*)(\?.*)?$ ]]; then
            path="${BASH_REMATCH[2]}"; query="${BASH_REMATCH[3]}"
            if [[ "$path" == ":memory:" || -z "$path" ]]; then
                SQLITE_EXTERNAL=0
            elif [[ "$path" != /* ]]; then
                url="sqlite://$ROOT/$path$query"
            fi
        fi
        SQLITE_URL="$url" ;;
    postgres://* | postgresql://*) PG_URL="$url" ;;
    *) die "MILD_TEST_DATABASE_URL must start with sqlite:, postgres:// or postgresql:// (got '${url%%:*}:...')" ;;
esac

if [ -z "$PG_URL" ]; then
    step "Starting local PostgreSQL (dev-db.sh)"
    ./dev-db.sh start >/dev/null
    PG_URL="$(./dev-db.sh env | sed -n 's/^MILD_TEST_DATABASE_URL=//p')"
fi

redact() { sed -E 's#(://[^:/@]*):[^@]*@#\1:***@#' <<<"$1"; }
drop_test_schemas() {
    # one DROP per statement (\gexec, autocommit): each is its own transaction,
    # so any number of leftover schemas stays within max_locks_per_transaction
    PGOPTIONS="-c client_min_messages=warning" psql -X -q -v ON_ERROR_STOP=1 "$PG_URL" >/dev/null <<'SQL'
SELECT format('DROP SCHEMA %I CASCADE', nspname)
  FROM pg_namespace
 WHERE nspname LIKE 'mild\_test\_%'
\gexec
SQL
}

# --- checks ---------------------------------------------------------------------
step "cargo fmt --check"
cargo fmt --all -- --check

step "cargo build --locked"
cargo build --locked --all-features --all-targets

step "cargo clippy"
cargo clippy --locked --all-features --all-targets -- -D warnings

step "Tests on SQLite: $SQLITE_URL"
# with an external file x.db, every test uses its own x.db-t<pid>_<n>.db next to it
drop_test_files() {
    if [ "$SQLITE_EXTERNAL" = 1 ] && [[ "$SQLITE_URL" =~ ^sqlite:(//)?([^?]*) ]]; then
        rm -f "${BASH_REMATCH[2]}"-t*_*.db "${BASH_REMATCH[2]}"-t*_*.db-wal "${BASH_REMATCH[2]}"-t*_*.db-shm
    fi
}
drop_test_files
MILD_TEST_DATABASE_URL="$SQLITE_URL" cargo nextest run --locked --all-features --no-fail-fast
drop_test_files

step "Tests on PostgreSQL: $(redact "$PG_URL")"
drop_test_schemas
trap drop_test_schemas EXIT
MILD_TEST_DATABASE_URL="$PG_URL" cargo nextest run --locked --all-features --no-fail-fast

step "Doc tests (API docs, README and guides: every Rust block runs)"
cargo test --locked --all-features --doc

step "Without default features (no subscriptions)"
cargo build --locked -p mild-pay --no-default-features --all-targets
MILD_TEST_DATABASE_URL="sqlite::memory:" cargo nextest run --locked -p mild-pay --no-default-features

step "API documentation (warnings are errors)"
RUSTDOCFLAGS="-D warnings" cargo doc --locked --no-deps --workspace
RUSTDOCFLAGS="-D warnings" cargo doc --locked --no-deps -p mild-pay --no-default-features

step "Examples"
for example in cashier checkout subscription hooks; do
    echo "--- $example"
    cargo run --locked -q -p mild-pay --example "$example"
done

step "CI passed (SQLite + PostgreSQL)"
