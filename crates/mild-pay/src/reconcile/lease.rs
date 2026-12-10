//! The single-row lease in `pay_reconcile_lease`.
//!
//! All three operations are one conditional `UPDATE` each, timed by the
//! *database* clock, so processes on different machines agree on expiry:
//! - [`try_acquire`]: succeeds only if nobody holds the lease or it expired;
//! - [`renew`]: succeeds only for the current, unexpired holder;
//! - [`release`]: only the holder can release.
//!
//! On PostgreSQL a concurrent `UPDATE` of the row waits for the other one and
//! then re-checks the `WHERE`; on SQLite writes are serialised. Either way at
//! most one caller gets `true` from [`try_acquire`] for a given expiry.

use std::time::Duration;

use sea_orm::{ConnectionTrait, DbBackend, DbErr, Statement, Value};

fn ttl_args(backend: DbBackend, ttl: Duration) -> Value {
    match backend {
        DbBackend::Sqlite => format!("+{:.3} seconds", ttl.as_secs_f64()).into(),
        _ => ttl.as_secs_f64().into(),
    }
}

async fn exec<C: ConnectionTrait>(
    db: &C,
    pg: &str,
    sqlite: &str,
    values: Vec<Value>,
) -> Result<bool, DbErr> {
    let backend = db.get_database_backend();
    let sql = match backend {
        DbBackend::Postgres => pg,
        DbBackend::Sqlite => sqlite,
        other => {
            return Err(DbErr::Custom(format!(
                "reconcile lease: unsupported backend {other:?}"
            )));
        }
    };
    let res = db
        .execute(Statement::from_sql_and_values(backend, sql, values))
        .await?;
    Ok(res.rows_affected() == 1)
}

/// Takes the lease for `holder` until now + `ttl` if it is free or expired.
pub async fn try_acquire<C: ConnectionTrait>(
    db: &C,
    holder: &str,
    ttl: Duration,
) -> Result<bool, DbErr> {
    let ttl = ttl_args(db.get_database_backend(), ttl);
    exec(
        db,
        "UPDATE pay_reconcile_lease
            SET holder = $1, acquired_at = clock_timestamp(),
                expires_at = clock_timestamp() + make_interval(secs => $2)
          WHERE id = 1 AND (holder IS NULL OR expires_at <= clock_timestamp())",
        "UPDATE pay_reconcile_lease
            SET holder = ?1, acquired_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
                expires_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now', ?2)
          WHERE id = 1 AND (holder IS NULL OR julianday(expires_at) <= julianday('now'))",
        vec![holder.into(), ttl],
    )
    .await
}

/// Extends the lease to now + `ttl`; `false` if `holder` no longer holds it.
pub async fn renew<C: ConnectionTrait>(db: &C, holder: &str, ttl: Duration) -> Result<bool, DbErr> {
    let ttl = ttl_args(db.get_database_backend(), ttl);
    exec(
        db,
        "UPDATE pay_reconcile_lease
            SET expires_at = clock_timestamp() + make_interval(secs => $2)
          WHERE id = 1 AND holder = $1 AND expires_at > clock_timestamp()",
        "UPDATE pay_reconcile_lease
            SET expires_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now', ?2)
          WHERE id = 1 AND holder = ?1 AND julianday(expires_at) > julianday('now')",
        vec![holder.into(), ttl],
    )
    .await
}

/// Gives the lease up; a no-op unless `holder` holds it.
pub async fn release<C: ConnectionTrait>(db: &C, holder: &str) -> Result<bool, DbErr> {
    exec(
        db,
        "UPDATE pay_reconcile_lease SET holder = NULL, expires_at = NULL WHERE id = 1 AND holder = $1",
        "UPDATE pay_reconcile_lease SET holder = NULL, expires_at = NULL WHERE id = 1 AND holder = ?1",
        vec![holder.into()],
    )
    .await
}
