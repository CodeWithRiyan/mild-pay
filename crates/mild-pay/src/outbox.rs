//! `pay_outbox`: writing events (inside the caller's transaction) and
//! delivering them to the app's [`PayHooks`]. See [`crate::hooks`].
//!
//! Delivery, per undelivered event that is due, oldest first:
//! 1. skipped while an earlier event of the same subject is undelivered
//!    (order per subject), or while another loop holds an unexpired claim;
//! 2. claimed with a compare-and-set on `claim_version`, so only one loop
//!    calls the hook;
//! 3. the hook runs on its own task, bounded by [`OutboxConfig::hook_timeout`];
//!    a panic or timeout counts as a failure;
//! 4. success: `delivered_at` is set and the event is never delivered again;
//!    failure: `attempts` + 1 and the next attempt after [`backoff`]
//!    (1 s, 5 s, 30 s, 5 min, then hourly).

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use sea_orm::sea_query::Expr;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseConnection, DbBackend, DbErr,
    EntityTrait, PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, Set,
};

use crate::entity::outbox;
use crate::hooks::{Event, PayHooks};

/// Wait before the next attempt after the 1st, 2nd, … failure; the last one repeats.
pub const BACKOFF: [Duration; 5] = [
    Duration::from_secs(1),
    Duration::from_secs(5),
    Duration::from_secs(30),
    Duration::from_secs(5 * 60),
    Duration::from_secs(60 * 60),
];

/// Wait after `failed_attempts` failures (1 s, 5 s, 30 s, 5 min, then hourly).
pub fn backoff(failed_attempts: u32) -> Duration {
    let i = (failed_attempts.max(1) as usize - 1).min(BACKOFF.len() - 1);
    BACKOFF[i]
}

/// Writes `event` to the outbox. Call it inside the transaction that makes
/// the change, so both commit or roll back together.
pub async fn enqueue<C: ConnectionTrait>(db: &C, event: &Event) -> Result<(), DbErr> {
    let now = Utc::now();
    outbox::ActiveModel {
        event_id: Set(event.event_id().to_owned()),
        event_type: Set(event.event_type().to_owned()),
        subject: Set(event.subject()),
        payload: Set(event.payload()),
        created_at: Set(now),
        attempts: Set(0),
        next_attempt_at: Set(now),
        delivered_at: Set(None),
        last_error: Set(None),
        claimed_by: Set(None),
        claimed_until: Set(None),
        claim_version: Set(0),
        ..Default::default()
    }
    .insert(db)
    .await?;
    Ok(())
}

/// Settings of the delivery loop.
#[derive(Debug, Clone)]
pub struct OutboxConfig {
    /// Events looked at per pass.
    pub batch_size: u64,
    /// Upper bound for one hook call; must be shorter than `claim_ttl`.
    pub hook_timeout: Duration,
    /// How long a claim protects an event from other loops (if the process
    /// dies mid-delivery, another loop takes over after this).
    pub claim_ttl: Duration,
}

impl Default for OutboxConfig {
    fn default() -> Self {
        Self {
            batch_size: 100,
            hook_timeout: Duration::from_secs(30),
            claim_ttl: Duration::from_secs(120),
        }
    }
}

/// Counts of one [`Outbox::deliver_due`] pass.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeliverySummary {
    /// Hooks that succeeded.
    pub delivered: u32,
    /// Hooks that failed (retried later).
    pub failed: u32,
    /// Held back (earlier event of the subject pending) or taken by another loop.
    pub skipped: u32,
}

/// Delivers `pay_outbox` events to the app's [`PayHooks`]; see the module docs.
pub struct Outbox {
    db: DatabaseConnection,
    hooks: Arc<dyn PayHooks>,
    config: OutboxConfig,
    worker: String,
}

impl Outbox {
    /// A delivery loop for `hooks`. Panics if `hook_timeout` is not shorter than `claim_ttl`.
    pub fn new(db: DatabaseConnection, hooks: Arc<dyn PayHooks>, config: OutboxConfig) -> Self {
        assert!(
            config.hook_timeout < config.claim_ttl,
            "hook_timeout ({:?}) must be shorter than claim_ttl ({:?})",
            config.hook_timeout,
            config.claim_ttl
        );
        let mut bytes = [0u8; 6];
        getrandom::fill(&mut bytes).expect("operating system random source is unavailable");
        let worker = format!("pid{}-{}", std::process::id(), crate::hex::hex(&bytes));
        Self {
            db,
            hooks,
            config,
            worker,
        }
    }

    /// Delivers every due event once; see the module docs. `now` is the
    /// current time (a parameter so the backoff can be tested).
    pub async fn deliver_due(&self, now: DateTime<Utc>) -> Result<DeliverySummary, DbErr> {
        let mut summary = DeliverySummary::default();
        for row in self.due(now).await? {
            if row.claimed_until.is_some_and(|until| until > now) || self.held_back(&row).await? {
                summary.skipped += 1;
                continue;
            }
            let version = row.claim_version + 1;
            let claimed = outbox::Entity::update_many()
                .col_expr(outbox::Column::ClaimedBy, Expr::value(self.worker.clone()))
                .col_expr(
                    outbox::Column::ClaimedUntil,
                    Expr::value(now + ttl(self.config.claim_ttl)),
                )
                .col_expr(outbox::Column::ClaimVersion, Expr::value(version))
                .filter(outbox::Column::Id.eq(row.id))
                .filter(outbox::Column::ClaimVersion.eq(row.claim_version))
                .filter(outbox::Column::DeliveredAt.is_null())
                .exec(&self.db)
                .await?;
            if claimed.rows_affected == 0 {
                summary.skipped += 1; // another loop got it first
                continue;
            }

            let result = self.call(&row).await;
            let mut update = outbox::Entity::update_many()
                .col_expr(
                    outbox::Column::ClaimedBy,
                    Expr::value(Option::<String>::None),
                )
                .col_expr(
                    outbox::Column::ClaimedUntil,
                    Expr::value(Option::<DateTime<Utc>>::None),
                );
            match &result {
                Ok(()) => {
                    update = update.col_expr(outbox::Column::DeliveredAt, Expr::value(now));
                    summary.delivered += 1;
                }
                Err(error) => {
                    let attempts = row.attempts + 1;
                    let next = now + ttl(backoff(attempts as u32));
                    update = update
                        .col_expr(outbox::Column::Attempts, Expr::value(attempts))
                        .col_expr(outbox::Column::NextAttemptAt, Expr::value(next))
                        .col_expr(outbox::Column::LastError, Expr::value(error.clone()));
                    summary.failed += 1;
                    tracing::warn!(event_id = %row.event_id, event_type = %row.event_type, attempts, %next, %error,
                        "hook failed; retrying later");
                }
            }
            let done = update
                .filter(outbox::Column::Id.eq(row.id))
                .filter(outbox::Column::ClaimVersion.eq(version))
                .exec(&self.db)
                .await?;
            if done.rows_affected == 0 {
                // our claim expired and another loop took the event over
                tracing::warn!(event_id = %row.event_id, "claim lost while the hook ran");
            }
        }
        Ok(summary)
    }

    /// Runs [`deliver_due`](Self::deliver_due) every `interval` until `shutdown` resolves.
    pub async fn run_every(
        &self,
        interval: Duration,
        shutdown: impl std::future::Future<Output = ()>,
    ) {
        let mut shutdown = std::pin::pin!(shutdown);
        let mut tick = tokio::time::interval(interval);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = &mut shutdown => return,
                _ = tick.tick() => {
                    if let Err(e) = self.deliver_due(Utc::now()).await {
                        tracing::error!(error = %e, "outbox delivery failed");
                    }
                }
            }
        }
    }

    /// Undelivered events whose next attempt is due, oldest first.
    async fn due(&self, now: DateTime<Utc>) -> Result<Vec<outbox::Model>, DbErr> {
        let due = match self.db.get_database_backend() {
            // timestamps may be stored in more than one text format on SQLite
            DbBackend::Sqlite => Expr::cust_with_values(
                "julianday(next_attempt_at) <= julianday(?)",
                [now.to_rfc3339()],
            ),
            _ => Expr::cust_with_values("next_attempt_at <= $1", [now]),
        };
        outbox::Entity::find()
            .filter(outbox::Column::DeliveredAt.is_null())
            .filter(due)
            .order_by_asc(outbox::Column::Id)
            .limit(self.config.batch_size)
            .all(&self.db)
            .await
    }

    /// An earlier event of the same subject is still undelivered.
    async fn held_back(&self, row: &outbox::Model) -> Result<bool, DbErr> {
        Ok(outbox::Entity::find()
            .filter(outbox::Column::Subject.eq(&row.subject))
            .filter(outbox::Column::Id.lt(row.id))
            .filter(outbox::Column::DeliveredAt.is_null())
            .count(&self.db)
            .await?
            > 0)
    }

    /// Calls the hook on its own task: a panic or a timeout is a failure.
    async fn call(&self, row: &outbox::Model) -> Result<(), String> {
        let event = Event::decode(&row.event_type, &row.payload)?;
        let hooks = self.hooks.clone();
        let task = tokio::spawn(async move { event.dispatch(hooks.as_ref()).await });
        let abort = task.abort_handle();
        match tokio::time::timeout(self.config.hook_timeout, task).await {
            Err(_) => {
                abort.abort();
                Err(format!(
                    "hook timed out after {:?}",
                    self.config.hook_timeout
                ))
            }
            Ok(Err(join)) if join.is_panic() => Err("hook panicked".into()),
            Ok(Err(join)) => Err(format!("hook task failed: {join}")),
            // the app's message is stored and logged: scrub it
            Ok(Ok(Err(e))) => Err(crate::redact::scrub(&e.0)),
            Ok(Ok(Ok(()))) => Ok(()),
        }
    }
}

fn ttl(d: Duration) -> chrono::Duration {
    chrono::Duration::from_std(d).expect("short duration")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_schedule() {
        let secs: Vec<u64> = (1..=8).map(|n| backoff(n).as_secs()).collect();
        assert_eq!(secs, [1, 5, 30, 300, 3600, 3600, 3600, 3600]);
    }
}
