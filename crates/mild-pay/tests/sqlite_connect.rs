//! db::connect() SQLite pragmas (always SQLite, independent of MILD_TEST_DATABASE_URL).

use sea_orm::{ConnectionTrait, DatabaseConnection, Statement};

async fn pragma(db: &DatabaseConnection, name: &str) -> String {
    let row = db
        .query_one(Statement::from_string(
            db.get_database_backend(),
            format!("PRAGMA {name}"),
        ))
        .await
        .unwrap()
        .unwrap();
    row.try_get_by_index::<String>(0)
        .or_else(|_| row.try_get_by_index::<i64>(0).map(|v| v.to_string()))
        .unwrap()
}

#[tokio::test]
async fn file_database_uses_wal_busy_timeout_and_foreign_keys() {
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("sqlite_connect");
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("pragmas.db");
    let _ = std::fs::remove_file(&file);

    let db = mild_pay::db::connect(&format!("sqlite://{}?mode=rwc", file.display()))
        .await
        .unwrap();
    assert_eq!(pragma(&db, "journal_mode").await, "wal");
    assert_eq!(pragma(&db, "busy_timeout").await, "5000");
    assert_eq!(pragma(&db, "foreign_keys").await, "1");
    assert!(file.exists());
}

#[tokio::test]
async fn memory_database_keeps_foreign_keys_and_busy_timeout() {
    let db = mild_pay::db::connect("sqlite::memory:").await.unwrap();
    assert_eq!(pragma(&db, "busy_timeout").await, "5000");
    assert_eq!(pragma(&db, "foreign_keys").await, "1");
    // data survives across statements (single, never-recycled connection)
    db.execute_unprepared("CREATE TABLE t (x INTEGER)")
        .await
        .unwrap();
    db.execute_unprepared("INSERT INTO t VALUES (1)")
        .await
        .unwrap();
    let count = db
        .query_one(Statement::from_string(
            db.get_database_backend(),
            "SELECT count(*) FROM t",
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get_by_index::<i64>(0)
        .unwrap();
    assert_eq!(count, 1);
}
