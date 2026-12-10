//! Reconciliation: catch payments whose webhook never arrived.
//!
//! [`Reconciler::run_once`]:
//! 1. takes the single lease in `pay_reconcile_lease` (or returns
//!    [`RunOutcome::Skipped`] when another process holds it);
//! 2. records a run in `pay_reconcile_runs`;
//! 3. finds GATEWAY payments still `PENDING` (or open checkouts that FAILED)
//!    after [`ReconcileConfig::pending_after`] (10 minutes by default) and
//!    asks their [`Gateway`](crate::gateway::Gateway) for the status; a
//!    checkout that expired and that the gateway no longer holds open is
//!    closed (EXPIRED), which releases its reservation;
//! 4. applies each result with [`apply_status`], the same forward-only state
//!    machine the webhooks use;
//! 5. finishes the run row and releases the lease.
//!
//! The lease is renewed before every payment and again before a result is
//! written; if renewal fails the run stops at once. Each gateway call is
//! bounded by [`ReconcileConfig::gateway_timeout`], which must be shorter than
//! the lease, so a run cannot outlive its lease while it waits on a gateway.

pub mod lease;

use std::time::Duration;

use chrono::Utc;
use sea_orm::sea_query::Expr;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, Condition, ConnectionTrait, DatabaseConnection, DbBackend,
    DbErr, EntityTrait, QueryFilter, QueryOrder, QuerySelect, Set,
};

use crate::checkout::expired_at_gateway;
use crate::entity::payment::{self, PaymentKind};
use crate::entity::reconcile_run;
use crate::gateway::{GatewayStatus, Gateways};
use crate::history::Cause;
use crate::status::PaymentStatus;
use crate::transition::apply_status;

/// Settings of a [`Reconciler`].
#[derive(Debug, Clone)]
pub struct ReconcileConfig {
    /// A payment is checked once it has been PENDING this long (by `created_at`).
    pub pending_after: Duration,
    /// How long the lease lasts without renewal.
    pub lease_ttl: Duration,
    /// Upper bound for one gateway call; must be shorter than `lease_ttl`.
    pub gateway_timeout: Duration,
    /// At most this many payments per run (oldest first).
    pub batch_size: u64,
}

impl Default for ReconcileConfig {
    fn default() -> Self {
        Self {
            pending_after: Duration::from_secs(10 * 60),
            lease_ttl: Duration::from_secs(60),
            gateway_timeout: Duration::from_secs(20),
            batch_size: 200,
        }
    }
}

/// Counters of a finished run (also stored in `pay_reconcile_runs`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunReport {
    /// The `pay_reconcile_runs` row.
    pub run_id: i64,
    /// Payments asked about.
    pub payments_checked: i32,
    /// Payments whose status changed.
    pub payments_changed: i32,
    /// Payments that could not be checked.
    pub errors: i32,
    /// The last error (scrubbed).
    pub last_error: Option<String>,
    /// The lease was lost mid-run and the run stopped early.
    pub lease_lost: bool,
}

/// Result of [`Reconciler::run_once`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunOutcome {
    /// Another process holds the lease; nothing was done.
    Skipped,
    /// The run happened.
    Completed(RunReport),
}

/// Finds and settles payments whose webhook was lost; see the module docs.
pub struct Reconciler {
    db: DatabaseConnection,
    gateways: Gateways,
    config: ReconcileConfig,
    holder: String,
}

impl Reconciler {
    /// A reconciler with its own lease holder id. Panics if `gateway_timeout` is not shorter than `lease_ttl`.
    pub fn new(db: DatabaseConnection, gateways: Gateways, config: ReconcileConfig) -> Self {
        assert!(
            config.gateway_timeout < config.lease_ttl,
            "gateway_timeout ({:?}) must be shorter than lease_ttl ({:?})",
            config.gateway_timeout,
            config.lease_ttl
        );
        Self {
            db,
            gateways,
            config,
            holder: new_holder_id(),
        }
    }

    /// Unique name of this reconciler in the lease and run rows.
    pub fn holder(&self) -> &str {
        &self.holder
    }

    /// One reconciliation pass; see the [module docs](self).
    pub async fn run_once(&self) -> Result<RunOutcome, DbErr> {
        if !lease::try_acquire(&self.db, &self.holder, self.config.lease_ttl).await? {
            tracing::debug!(holder = %self.holder, "reconcile skipped: lease held by another process");
            return Ok(RunOutcome::Skipped);
        }
        let result = self.run_locked().await;
        if let Err(e) = lease::release(&self.db, &self.holder).await {
            // it expires by itself after lease_ttl
            tracing::warn!(error = %e, "could not release reconcile lease");
        }
        result.map(RunOutcome::Completed)
    }

    async fn run_locked(&self) -> Result<RunReport, DbErr> {
        let run = reconcile_run::ActiveModel {
            holder: Set(self.holder.clone()),
            started_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(&self.db)
        .await?;

        let mut report = RunReport {
            run_id: run.id,
            payments_checked: 0,
            payments_changed: 0,
            errors: 0,
            last_error: None,
            lease_lost: false,
        };

        for p in self.stale_pending().await? {
            if !lease::renew(&self.db, &self.holder, self.config.lease_ttl).await? {
                report.lease_lost = true;
                fail(&mut report, "lease lost; run stopped".into());
                break;
            }
            report.payments_checked += 1;

            let provider = p.provider.clone().unwrap_or_default();
            let Some(gateway) = self.gateways.get(&provider) else {
                fail(
                    &mut report,
                    format!("{}: no gateway for provider {provider:?}", p.reference),
                );
                continue;
            };
            let answer =
                match tokio::time::timeout(self.config.gateway_timeout, gateway.status(&p)).await {
                    Err(_) => {
                        fail(&mut report, format!("{}: gateway timed out", p.reference));
                        continue;
                    }
                    Ok(Err(e)) => {
                        fail(&mut report, format!("{}: {e}", p.reference));
                        continue;
                    }
                    Ok(Ok(answer)) => answer,
                };
            // the gateway's status, or EXPIRED for a checkout it no longer holds open
            let Some(to) = decide(&p, &answer, Utc::now()) else {
                tracing::debug!(reference = %p.reference, ?answer, "nothing to apply");
                continue;
            };

            // still ours? (a slow gateway call could have outlived the lease)
            if !lease::renew(&self.db, &self.holder, self.config.lease_ttl).await? {
                report.lease_lost = true;
                fail(&mut report, "lease lost; run stopped".into());
                break;
            }
            match apply_status(
                &self.db,
                p.id,
                to,
                Cause::Reconcile {
                    run_id: report.run_id,
                },
            )
            .await
            {
                Ok(true) => {
                    report.payments_changed += 1;
                    tracing::info!(reference = %p.reference, from = ?p.status, ?to, "reconciled");
                    if to == PaymentStatus::Paid {
                        crate::ledger::warn_if_overpaid(&self.db, p.id).await.ok();
                    }
                }
                Ok(false) => {}
                Err(e) => fail(&mut report, format!("{}: {e}", p.reference)),
            }
        }

        let mut run: reconcile_run::ActiveModel = run.into();
        run.finished_at = Set(Some(Utc::now()));
        run.payments_checked = Set(report.payments_checked);
        run.payments_changed = Set(report.payments_changed);
        run.errors = Set(report.errors);
        run.last_error = Set(report.last_error.clone());
        run.update(&self.db).await?;

        tracing::info!(?report, "reconcile run finished");
        Ok(report)
    }

    /// GATEWAY payments PENDING (or open FAILED checkouts) for longer than
    /// `pending_after`, by the database clock.
    async fn stale_pending(&self) -> Result<Vec<payment::Model>, DbErr> {
        let secs = self.config.pending_after.as_secs_f64();
        let older = match self.db.get_database_backend() {
            // created_at may be stored in two text formats on SQLite; julianday() reads both
            // (sea-query substitutes `?` on SQLite and `$N` on PostgreSQL)
            DbBackend::Sqlite => Expr::cust_with_values(
                "julianday(created_at) < julianday('now', ?)",
                [format!("-{secs:.3} seconds")],
            ),
            _ => Expr::cust_with_values(
                "created_at < clock_timestamp() - make_interval(secs => $1)",
                [secs],
            ),
        };
        payment::Entity::find()
            .filter(payment::Column::Kind.eq(PaymentKind::Gateway))
            // PENDING, or an open checkout that failed (it may still be paid or expire)
            .filter(
                Condition::any()
                    .add(payment::Column::Status.eq(PaymentStatus::Pending))
                    .add(
                        Condition::all()
                            .add(payment::Column::Status.eq(PaymentStatus::Failed))
                            .add(payment::Column::CheckoutUrl.is_not_null()),
                    ),
            )
            .filter(older)
            .order_by_asc(payment::Column::Id)
            .limit(self.config.batch_size)
            .all(&self.db)
            .await
    }
}

/// What to apply for the gateway's `answer`: its status; or, for a checkout
/// that expired and that the gateway no longer holds open, EXPIRED (which
/// releases its reservation). `None`: nothing to apply.
fn decide(
    p: &payment::Model,
    answer: &GatewayStatus,
    now: chrono::DateTime<Utc>,
) -> Option<PaymentStatus> {
    if p.checkout_url.is_some() && expired_at_gateway(p, answer, now) {
        return Some(PaymentStatus::Expired);
    }
    match answer {
        GatewayStatus::Known(s) => Some(*s),
        _ => None,
    }
}

fn fail(report: &mut RunReport, msg: String) {
    tracing::warn!(run_id = report.run_id, "{msg}");
    report.errors += 1;
    report.last_error = Some(msg);
}

fn new_holder_id() -> String {
    let mut bytes = [0u8; 6];
    getrandom::fill(&mut bytes).expect("operating system random source is unavailable");
    format!("pid{}-{}", std::process::id(), crate::hex::hex(&bytes))
}

/// Runs [`Reconciler::run_once`] every `interval` until `shutdown` resolves.
pub async fn run_every(
    reconciler: &Reconciler,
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
                if let Err(e) = reconciler.run_once().await {
                    tracing::error!(error = %e, "reconcile run failed");
                }
            }
        }
    }
}

/// Result of [`Reconciler::check_now`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckResult {
    /// The `pay_reconcile_runs` row recorded for this check (the cause of any change).
    pub run_id: i64,
    /// What the gateway said.
    pub answer: GatewayStatus,
    /// The payment's status changed.
    pub changed: bool,
    /// The payment after the check.
    pub payment: payment::Model,
}

/// Why [`Reconciler::check_now`] could not check a payment.
#[derive(Debug)]
pub enum CheckError {
    /// No payment with that id.
    UnknownPayment(i64),
    /// MANUAL payments have no gateway to ask.
    NotGateway(i64),
    /// No gateway is configured for its provider.
    GatewayMissing(String),
    /// The gateway could not be asked (recorded in the run); nothing changed.
    Gateway {
        /// The run that recorded the error.
        run_id: i64,
        /// What went wrong.
        error: crate::gateway::GatewayError,
    },
    /// The gateway did not answer in time.
    Timeout {
        /// The run that recorded the timeout.
        run_id: i64,
    },
    /// A database error.
    Database(DbErr),
}

impl std::fmt::Display for CheckError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownPayment(id) => write!(f, "unknown payment {id}"),
            Self::NotGateway(id) => write!(
                f,
                "payment {id} is a cashier payment; there is no gateway to ask"
            ),
            Self::GatewayMissing(p) => write!(f, "no gateway configured for {p:?}"),
            Self::Gateway { run_id, error } => write!(f, "run {run_id}: {error}"),
            Self::Timeout { run_id } => write!(f, "run {run_id}: gateway timed out"),
            Self::Database(e) => write!(f, "database: {e}"),
        }
    }
}

impl std::error::Error for CheckError {}

impl From<DbErr> for CheckError {
    fn from(e: DbErr) -> Self {
        Self::Database(e)
    }
}

impl Reconciler {
    /// Reconciles one payment right now, whatever its status or age, and
    /// returns what happened. It is recorded as its own run in
    /// `pay_reconcile_runs` (holder `check_now ...`), which is the cause of
    /// any change. It does not take the lease: a single forward-only update
    /// cannot conflict with a scheduled run.
    pub async fn check_now(
        &self,
        payment_id: i64,
        requested_by: Option<i64>,
    ) -> Result<CheckResult, CheckError> {
        let p = payment::Entity::find_by_id(payment_id)
            .one(&self.db)
            .await?
            .ok_or(CheckError::UnknownPayment(payment_id))?;
        if p.kind != PaymentKind::Gateway {
            return Err(CheckError::NotGateway(payment_id));
        }
        let provider = p.provider.clone().unwrap_or_default();
        let gateway = self
            .gateways
            .get(&provider)
            .ok_or_else(|| CheckError::GatewayMissing(provider.clone()))?;

        let holder = match requested_by {
            Some(user) => format!("check_now by user {user}"),
            None => "check_now".to_owned(),
        };
        let run = reconcile_run::ActiveModel {
            holder: Set(holder),
            started_at: Set(Utc::now()),
            payments_checked: Set(1),
            ..Default::default()
        }
        .insert(&self.db)
        .await?;
        let finish = |changed: bool, error: Option<String>| {
            let mut row: reconcile_run::ActiveModel = run.clone().into();
            row.finished_at = Set(Some(Utc::now()));
            row.payments_changed = Set(i32::from(changed));
            row.errors = Set(i32::from(error.is_some()));
            row.last_error = Set(error);
            row
        };

        let answer =
            match tokio::time::timeout(self.config.gateway_timeout, gateway.status(&p)).await {
                Err(_) => {
                    finish(false, Some(format!("{}: gateway timed out", p.reference)))
                        .update(&self.db)
                        .await?;
                    return Err(CheckError::Timeout { run_id: run.id });
                }
                Ok(Err(error)) => {
                    finish(false, Some(format!("{}: {error}", p.reference)))
                        .update(&self.db)
                        .await?;
                    return Err(CheckError::Gateway {
                        run_id: run.id,
                        error,
                    });
                }
                Ok(Ok(answer)) => answer,
            };
        let changed = match decide(&p, &answer, Utc::now()) {
            Some(to) => {
                let changed =
                    apply_status(&self.db, p.id, to, Cause::Reconcile { run_id: run.id }).await?;
                if changed && to == PaymentStatus::Paid {
                    crate::ledger::warn_if_overpaid(&self.db, p.id).await.ok();
                }
                changed
            }
            None => false,
        };
        finish(changed, None).update(&self.db).await?;
        let payment = payment::Entity::find_by_id(p.id)
            .one(&self.db)
            .await?
            .ok_or(CheckError::UnknownPayment(payment_id))?;
        tracing::info!(run_id = run.id, reference = %p.reference, ?answer, changed, "checked now");
        Ok(CheckResult {
            run_id: run.id,
            answer,
            changed,
            payment,
        })
    }
}
