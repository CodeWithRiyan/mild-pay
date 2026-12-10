//! Shared helpers for integration tests.
#![allow(dead_code)]

pub mod mock_gateway;

/// Cause used by tests that change statuses directly (as staff user 1 would).
pub const TEST_CAUSE: mild_pay::history::Cause = mild_pay::history::Cause::Manual { user_id: 1 };

use mild_pay::migration::{Migrator, MigratorTrait};
use sea_orm::{ConnectionTrait, DatabaseConnection, DbBackend, DbErr, RuntimeErr};

/// Database URL for tests: `MILD_TEST_DATABASE_URL`, or in-memory SQLite when unset/empty.
pub fn test_database_url() -> String {
    std::env::var("MILD_TEST_DATABASE_URL")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "sqlite::memory:".to_owned())
}

/// Connects to `MILD_TEST_DATABASE_URL` and runs all migrations.
///
/// - in-memory SQLite: every call is a new, empty database;
/// - SQLite file `x.db`: every call gets its own new file `x.db-t<pid>_<n>.db`
///   in the same directory (ci.sh deletes them afterwards);
/// - PostgreSQL: every call gets its own new schema `mild_test_<pid>_<n>`,
///   so tests run in parallel and each one starts from a freshly migrated
///   schema. ci.sh drops these schemas afterwards.
pub async fn test_db() -> DatabaseConnection {
    test_db_with_url().await.0
}

/// Like [`test_db`], plus a URL that opens an *independent* pool on the same
/// database (what a second process would see). `None` for in-memory SQLite,
/// which cannot be opened twice.
pub async fn test_db_with_url() -> (DatabaseConnection, Option<String>) {
    let url = test_database_url();
    let (db, reopen) = if url.starts_with("postgres://") || url.starts_with("postgresql://") {
        let (db, scoped) = postgres_isolated(&url).await;
        (db, Some(scoped))
    } else if url.contains(":memory:") || url.contains("mode=memory") {
        let db = mild_pay::db::connect(&url)
            .await
            .unwrap_or_else(|e| panic!("connect to {url}: {e}"));
        (db, None)
    } else {
        // external SQLite file: every test gets its own file next to it
        let own = isolated_sqlite_url(&url);
        let db = mild_pay::db::connect(&own)
            .await
            .unwrap_or_else(|e| panic!("connect to {own}: {e}"));
        (db, Some(own))
    };
    Migrator::up(&db, None).await.expect("migrations run");
    (db, reopen)
}

/// A second pool on the test database, or a clone of `db` for in-memory SQLite.
pub async fn second_connection(
    db: &DatabaseConnection,
    url: &Option<String>,
) -> DatabaseConnection {
    match url {
        Some(url) => mild_pay::db::connect(url).await.expect("second connection"),
        None => db.clone(),
    }
}

async fn postgres_isolated(url: &str) -> (DatabaseConnection, String) {
    let scoped = create_pg_schema(url).await;
    let db = mild_pay::db::connect(&scoped)
        .await
        .expect("connect to test schema");
    assert_eq!(db.get_database_backend(), DbBackend::Postgres);
    (db, scoped)
}

/// Creates an empty schema `mild_test_<pid>_<n>` and returns `url` scoped to it.
async fn create_pg_schema(url: &str) -> String {
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};
    static SEQ: AtomicU32 = AtomicU32::new(0);

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    let schema = format!(
        "mild_test_{}_{}_{}",
        std::process::id(),
        nanos,
        SEQ.fetch_add(1, Ordering::Relaxed)
    );
    let admin = mild_pay::db::connect(url)
        .await
        .unwrap_or_else(|e| panic!("connect to {}: {e}", redact(url)));
    admin
        .execute_unprepared(&format!("CREATE SCHEMA \"{schema}\""))
        .await
        .expect("create test schema");
    admin.close().await.ok();

    // libpq-style `options` sets search_path on every pooled connection.
    let sep = if url.contains('?') { '&' } else { '?' };
    format!("{url}{sep}options=-c%20search_path%3D{schema}")
}

/// URL of a new, empty (unmigrated) database that other *processes* can open:
/// a fresh schema on PostgreSQL, a fresh file for SQLite.
pub async fn fresh_database_url(name: &str) -> String {
    let url = test_database_url();
    if url.starts_with("postgres://") || url.starts_with("postgresql://") {
        return create_pg_schema(&url).await;
    }
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("fresh-db");
    std::fs::create_dir_all(&dir).unwrap();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let file = dir.join(format!("{name}-{}-{nanos}.db", std::process::id()));
    format!("sqlite://{}?mode=rwc", file.display())
}

/// `sqlite://dir/x.db?…` -> `sqlite://dir/x.db-t<pid>_<n>.db?mode=rwc…`.
fn isolated_sqlite_url(url: &str) -> String {
    use std::sync::atomic::{AtomicU32, Ordering};
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let rest = url
        .strip_prefix("sqlite://")
        .or_else(|| url.strip_prefix("sqlite:"))
        .expect("sqlite url");
    let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
    let own = format!(
        "{path}-t{}_{}.db",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    );
    let _ = std::fs::remove_file(&own);
    let query = if query.contains("mode=") {
        query.to_owned()
    } else if query.is_empty() {
        "mode=rwc".into()
    } else {
        format!("{query}&mode=rwc")
    };
    format!("sqlite://{own}?{query}")
}

fn redact(url: &str) -> String {
    match (url.find("://"), url.rfind('@')) {
        (Some(s), Some(at)) if at > s => format!("{}://***{}", &url[..s], &url[at..]),
        _ => url.to_owned(),
    }
}

/// The database-level error behind a SeaORM error, if any.
pub fn database_error(err: &DbErr) -> Option<&dyn sea_orm::sqlx::error::DatabaseError> {
    match err {
        DbErr::Exec(RuntimeErr::SqlxError(sea_orm::sqlx::Error::Database(e)))
        | DbErr::Query(RuntimeErr::SqlxError(sea_orm::sqlx::Error::Database(e)))
        | DbErr::Conn(RuntimeErr::SqlxError(sea_orm::sqlx::Error::Database(e))) => Some(e.as_ref()),
        _ => None,
    }
}

/// True when `err` is a CHECK constraint violation (SQLite and PostgreSQL).
pub fn is_check_violation(err: &DbErr) -> bool {
    database_error(err).is_some_and(|e| e.is_check_violation())
}
