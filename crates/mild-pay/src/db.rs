//! Database connections for PostgreSQL and SQLite.

use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use sea_orm::sqlx::ConnectOptions as _;
use sea_orm::sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use sea_orm::{ConnectOptions, Database, DatabaseConnection, DbErr, SqlxSqliteConnector};

/// How long a SQLite connection waits for a lock held by another connection.
pub const SQLITE_BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// SQLite file used by [`connect_from_env`] when `DATABASE_URL` is not set.
pub const FALLBACK_SQLITE_FILE: &str = "mild_pay.db";

/// Pool size for file-backed SQLite. WAL allows readers next to the one writer;
/// writers queue on the busy timeout.
const SQLITE_FILE_MAX_CONNECTIONS: u32 = 5;

/// Connects to `url` (`postgres://…`, `postgresql://…` or `sqlite:…`).
///
/// Every SQLite connection gets `journal_mode = WAL`, `busy_timeout = 5s` and
/// `foreign_keys = ON`. An in-memory SQLite database (`sqlite::memory:`) is
/// held on one connection that is never closed, because the database
/// disappears when its last connection closes.
pub async fn connect(url: &str) -> Result<DatabaseConnection, DbErr> {
    if url.starts_with("sqlite:") {
        connect_sqlite(url).await
    } else {
        let mut opts = ConnectOptions::new(url);
        opts.sqlx_logging(false);
        Database::connect(opts).await
    }
}

/// Connects to `DATABASE_URL` when it is set and not empty (PostgreSQL in
/// production). Otherwise falls back to the SQLite file `./mild_pay.db`,
/// creating it if missing, and logs one warning naming the file.
pub async fn connect_from_env() -> Result<DatabaseConnection, DbErr> {
    match std::env::var("DATABASE_URL") {
        Ok(url) if !url.trim().is_empty() => connect(url.trim()).await,
        _ => {
            let path = absolute(Path::new(FALLBACK_SQLITE_FILE));
            tracing::warn!(
                file = %path.display(),
                "DATABASE_URL is not set; using SQLite database {}",
                path.display()
            );
            let opts = SqliteConnectOptions::new()
                .filename(&path)
                .create_if_missing(true);
            connect_sqlite_with(opts, false).await
        }
    }
}

async fn connect_sqlite(url: &str) -> Result<DatabaseConnection, DbErr> {
    let opts = SqliteConnectOptions::from_str(url).map_err(conn_err)?;
    connect_sqlite_with(opts, is_sqlite_memory(url)).await
}

async fn connect_sqlite_with(
    opts: SqliteConnectOptions,
    in_memory: bool,
) -> Result<DatabaseConnection, DbErr> {
    let opts = opts
        .journal_mode(SqliteJournalMode::Wal)
        .busy_timeout(SQLITE_BUSY_TIMEOUT)
        .foreign_keys(true)
        .disable_statement_logging();

    let pool = if in_memory {
        // In-memory databases have no WAL (SQLite keeps journal_mode=memory).
        SqlitePoolOptions::new()
            .min_connections(1)
            .max_connections(1)
            .idle_timeout(None)
            .max_lifetime(None)
    } else {
        SqlitePoolOptions::new().max_connections(SQLITE_FILE_MAX_CONNECTIONS)
    }
    .connect_with(opts)
    .await
    .map_err(conn_err)?;

    Ok(SqlxSqliteConnector::from_sqlx_sqlite_pool(pool))
}

fn conn_err(e: sea_orm::sqlx::Error) -> DbErr {
    DbErr::Conn(sea_orm::RuntimeErr::SqlxError(e))
}

fn is_sqlite_memory(url: &str) -> bool {
    url.contains(":memory:") || url.contains("mode=memory")
}

fn absolute(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}
