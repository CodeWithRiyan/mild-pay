//! Plans and subscriptions: renewal, dunning and ending, in local time.
//!
//! Every billing period is a payable `("subscription_period", id)` of the
//! plan's price, so payments, open-checkout reservations, cashier payments
//! and refunds all work on it like on any other payable.
//!
//! [`Subscriptions::run_due`] (every minute from `mild-pay serve`) moves each
//! live subscription along:
//!
//! ```text
//! period paid, now ≥ period end   -> renew: next period + payable + checkout      ACTIVE
//! period paid while PAST_DUE       -> ACTIVE again (dunning cleared)
//! unpaid, now ≥ grace_until        -> ENDED at grace_until, open checkouts closed
//! unpaid, now ≥ next_retry_at      -> retry: close the checkout, open a new one    PAST_DUE
//! unpaid, no open checkout         -> open one
//! ```
//!
//! With the default [`SubscriptionConfig`], an unpaid period is retried 1, 3
//! and 5 days after it started and the subscription ends 7 days after it
//! started, all counted in local calendar days of the subscription's time
//! zone (see [`period`]). Each checkout expires [`CLOSE_MARGIN`] before the
//! next retry (or the end), so the retry can close it without the gateway.
//!
//! Decisions are taken under a row lock on the subscription and committed
//! before any gateway is called; opening a checkout is itself guarded by the
//! payable's reservation, so two workers cannot open two.

pub mod period;

use std::time::Duration;

use chrono::{DateTime, NaiveDate, Utc};
use chrono_tz::Tz;
use sea_orm::sea_query::Expr;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseConnection, DbErr, EntityTrait,
    QueryFilter, QueryOrder, Set, TransactionTrait,
};

use crate::checkout::{self, CLOSE_MARGIN, CheckoutError, Checkouts, NewCheckout};
use crate::entity::plan::{self, PlanPeriod};
use crate::entity::subscription::{self, SubscriptionStatus};
use crate::entity::subscription_period;
use crate::history::Cause;
use crate::hooks::{Event, subscription_event};
use crate::ledger::{self, LedgerError, NewPayable, PayableRef};
use crate::outbox;

/// `payable_type` of subscription periods.
pub const PERIOD_PAYABLE: &str = "subscription_period";

/// The dunning schedule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubscriptionConfig {
    /// Retries of an unpaid period, in local days after it started.
    pub retry_days: [u32; 3],
    /// Local days after the period started at which an unpaid subscription ends.
    pub grace_days: u32,
}

impl Default for SubscriptionConfig {
    fn default() -> Self {
        Self {
            retry_days: [1, 3, 5],
            grace_days: 7,
        }
    }
}

impl SubscriptionConfig {
    fn validate(&self) -> Result<(), SubscriptionError> {
        let [a, b, c] = self.retry_days;
        if !(0 < a && a < b && b < c && c < self.grace_days && self.grace_days < 28) {
            return Err(SubscriptionError::Config(format!(
                "need 0 < retry days ascending < grace_days < 28, got {:?} / {}",
                self.retry_days, self.grace_days
            )));
        }
        Ok(())
    }
}

/// Why a subscription operation failed.
#[derive(Debug)]
pub enum SubscriptionError {
    /// An invalid [`SubscriptionConfig`].
    Config(String),
    /// plan_code must be a lowercase slug: `[a-z][a-z0-9-]{0,31}`.
    InvalidPlanCode(String),
    /// A price not above 0.
    InvalidPrice(i64),
    /// A plan with that code exists.
    PlanExists(String),
    /// No plan with that code.
    UnknownPlan(String),
    /// Not an IANA time-zone name.
    UnknownTimezone(String),
    /// No subscription with that id.
    UnknownSubscription(i64),
    /// The organization already has a live (not ended) subscription.
    AlreadySubscribed {
        /// The organization.
        organization_id: i64,
        /// Its live subscription (0 if found by a concurrent insert).
        subscription_id: i64,
    },
    /// A ledger error (payables).
    Ledger(LedgerError),
    /// A checkout could not be opened or closed.
    Checkout(CheckoutError),
    /// A database error.
    Database(DbErr),
}

impl std::fmt::Display for SubscriptionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Config(e) => write!(f, "subscription configuration: {e}"),
            Self::InvalidPlanCode(c) => write!(
                f,
                "plan_code {c:?} must be a lowercase slug such as \"pro\""
            ),
            Self::InvalidPrice(p) => write!(f, "price must be > 0, got {p}"),
            Self::PlanExists(c) => write!(f, "plan {c:?} already exists"),
            Self::UnknownPlan(c) => write!(f, "unknown plan {c:?}"),
            Self::UnknownTimezone(t) => write!(f, "unknown time zone {t:?}"),
            Self::UnknownSubscription(id) => write!(f, "unknown subscription {id}"),
            Self::AlreadySubscribed {
                organization_id,
                subscription_id,
            } => write!(
                f,
                "organization {organization_id} already has subscription {subscription_id}"
            ),
            Self::Ledger(e) => e.fmt(f),
            Self::Checkout(e) => e.fmt(f),
            Self::Database(e) => write!(f, "database: {e}"),
        }
    }
}

impl std::error::Error for SubscriptionError {}

impl From<DbErr> for SubscriptionError {
    fn from(e: DbErr) -> Self {
        Self::Database(e)
    }
}

impl From<LedgerError> for SubscriptionError {
    fn from(e: LedgerError) -> Self {
        match e {
            LedgerError::Database(e) => Self::Database(e),
            other => Self::Ledger(other),
        }
    }
}

impl From<CheckoutError> for SubscriptionError {
    fn from(e: CheckoutError) -> Self {
        match e {
            CheckoutError::Database(e) => Self::Database(e),
            other => Self::Checkout(other),
        }
    }
}

/// True for `[a-z][a-z0-9-]{0,31}`.
pub fn is_plan_code(code: &str) -> bool {
    let b = code.as_bytes();
    (1..=32).contains(&b.len())
        && b[0].is_ascii_lowercase()
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

/// Input of [`create_plan`].
#[derive(Debug, Clone)]
pub struct NewPlan {
    /// A lowercase slug such as `pro`.
    pub plan_code: String,
    /// Whole Rupiah per period, > 0.
    pub price: i64,
    /// Monthly or yearly.
    pub period: PlanPeriod,
}

/// Creates a plan.
pub async fn create_plan<C: ConnectionTrait>(
    db: &C,
    new: NewPlan,
) -> Result<plan::Model, SubscriptionError> {
    if !is_plan_code(&new.plan_code) {
        return Err(SubscriptionError::InvalidPlanCode(new.plan_code));
    }
    if new.price <= 0 {
        return Err(SubscriptionError::InvalidPrice(new.price));
    }
    let now = Utc::now();
    plan::ActiveModel {
        plan_code: Set(new.plan_code.clone()),
        price: Set(new.price),
        period: Set(new.period),
        created_at: Set(now),
        updated_at: Set(now),
    }
    .insert(db)
    .await
    .map_err(|e| match e.sql_err() {
        Some(sea_orm::SqlErr::UniqueConstraintViolation(_)) => {
            SubscriptionError::PlanExists(new.plan_code)
        }
        _ => e.into(),
    })
}

/// Input of [`Subscriptions::subscribe`].
#[derive(Debug, Clone)]
pub struct NewSubscription {
    /// The subscribing organization (one live subscription each).
    pub organization_id: i64,
    /// The plan.
    pub plan_code: String,
    /// IANA name, e.g. `Asia/Jakarta`.
    pub timezone: String,
    /// Local date the first period starts (at local midnight).
    pub start_date: NaiveDate,
}

/// Counts of one [`Subscriptions::run_due`] pass.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunSummary {
    /// Live subscriptions looked at.
    pub checked: u32,
    /// New periods started.
    pub renewed: u32,
    /// Past-due subscriptions paid again.
    pub reactivated: u32,
    /// Payment retries.
    pub retried: u32,
    /// Subscriptions ended.
    pub ended: u32,
    /// Checkout links opened.
    pub checkouts_opened: u32,
    /// Subscriptions that could not be processed (retried next run).
    pub errors: u32,
}

/// What phase 1 decided to do with gateways after committing.
enum Follow {
    Nothing,
    EnsureCheckout,
    Retry,
    CloseAll,
}

/// The subscription service; see the module docs.
#[derive(Clone)]
pub struct Subscriptions {
    db: DatabaseConnection,
    checkouts: Checkouts,
    config: SubscriptionConfig,
}

fn tz_of(sub: &subscription::Model) -> Result<Tz, SubscriptionError> {
    period::parse_tz(&sub.timezone)
        .ok_or_else(|| SubscriptionError::UnknownTimezone(sub.timezone.clone()))
}

impl Subscriptions {
    /// Checks `config`; `checkouts` opens the renewal links.
    pub fn new(
        db: DatabaseConnection,
        checkouts: Checkouts,
        config: SubscriptionConfig,
    ) -> Result<Self, SubscriptionError> {
        config.validate()?;
        Ok(Self {
            db,
            checkouts,
            config,
        })
    }

    /// The dunning schedule in use.
    pub fn config(&self) -> &SubscriptionConfig {
        &self.config
    }

    /// Starts a subscription whose first period begins at local midnight of
    /// `start_date`. It is ACTIVE; its first period is collected like a renewal
    /// (checkout on the next [`run_due`](Self::run_due), retries, end after grace).
    pub async fn subscribe(
        &self,
        new: NewSubscription,
    ) -> Result<subscription::Model, SubscriptionError> {
        let tz = period::parse_tz(&new.timezone)
            .ok_or_else(|| SubscriptionError::UnknownTimezone(new.timezone.clone()))?;
        let txn = self.db.begin().await?;
        let plan = plan::Entity::find_by_id(new.plan_code.clone())
            .one(&txn)
            .await?
            .ok_or_else(|| SubscriptionError::UnknownPlan(new.plan_code.clone()))?;
        if let Some(live) = subscription::Entity::find()
            .filter(subscription::Column::OrganizationId.eq(new.organization_id))
            .filter(subscription::Column::Status.ne(SubscriptionStatus::Ended))
            .one(&txn)
            .await?
        {
            return Err(SubscriptionError::AlreadySubscribed {
                organization_id: new.organization_id,
                subscription_id: live.id,
            });
        }
        let start = period::period_start(tz, new.start_date, plan.period, 0);
        let end = period::period_start(tz, new.start_date, plan.period, 1);
        let now = Utc::now();
        let sub = subscription::ActiveModel {
            organization_id: Set(new.organization_id),
            plan_code: Set(plan.plan_code.clone()),
            status: Set(SubscriptionStatus::Active),
            timezone: Set(new.timezone.clone()),
            anchor_date: Set(new.start_date),
            period_number: Set(0),
            current_period_start: Set(start),
            current_period_end: Set(end),
            grace_until: Set(Some(period::add_local_days(
                tz,
                start,
                self.config.grace_days,
            ))),
            next_retry_at: Set(Some(period::add_local_days(
                tz,
                start,
                self.config.retry_days[0],
            ))),
            dunning_step: Set(0),
            ended_at: Set(None),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(&txn)
        .await
        .map_err(|e| match e.sql_err() {
            Some(sea_orm::SqlErr::UniqueConstraintViolation(_)) => {
                SubscriptionError::AlreadySubscribed {
                    organization_id: new.organization_id,
                    subscription_id: 0,
                }
            }
            _ => e.into(),
        })?;
        create_period(&txn, &sub, 0, start, end, plan.price).await?;
        outbox::enqueue(&txn, &Event::SubscriptionActive(subscription_event(&sub))).await?;
        txn.commit().await?;
        tracing::info!(subscription_id = sub.id, plan = %sub.plan_code, %start, "subscribed");
        Ok(sub)
    }

    /// One pass over every live subscription at time `now`; see the module docs.
    pub async fn run_due(&self, now: DateTime<Utc>) -> Result<RunSummary, SubscriptionError> {
        let ids: Vec<i64> = subscription::Entity::find()
            .filter(subscription::Column::Status.ne(SubscriptionStatus::Ended))
            .order_by_asc(subscription::Column::Id)
            .all(&self.db)
            .await?
            .into_iter()
            .map(|s| s.id)
            .collect();
        let mut summary = RunSummary::default();
        for id in ids {
            summary.checked += 1;
            // a run that comes late (e.g. after an outage) catches up in one go:
            // keep going while the subscription renews, retries or ends
            for _ in 0..6 {
                let before = (summary.renewed, summary.retried, summary.ended);
                if let Err(e) = self.process(id, now, &mut summary).await {
                    summary.errors += 1;
                    tracing::warn!(subscription_id = id, error = %e, "subscription step failed; retried next run");
                    break;
                }
                if (summary.renewed, summary.retried, summary.ended) == before {
                    break;
                }
            }
        }
        Ok(summary)
    }

    /// Moves one subscription along (phase 1 under its row lock, then gateways).
    async fn process(
        &self,
        id: i64,
        now: DateTime<Utc>,
        summary: &mut RunSummary,
    ) -> Result<(), SubscriptionError> {
        let txn = self.db.begin().await?;
        // no-op write: row lock (PostgreSQL) / write lock (SQLite) until commit
        let locked = subscription::Entity::update_many()
            .col_expr(
                subscription::Column::UpdatedAt,
                Expr::col(subscription::Column::UpdatedAt).into(),
            )
            .filter(subscription::Column::Id.eq(id))
            .exec(&txn)
            .await?;
        if locked.rows_affected == 0 {
            return Err(SubscriptionError::UnknownSubscription(id));
        }
        let sub = subscription::Entity::find_by_id(id)
            .one(&txn)
            .await?
            .ok_or(SubscriptionError::UnknownSubscription(id))?;
        if sub.status == SubscriptionStatus::Ended {
            return Ok(());
        }
        let tz = tz_of(&sub)?;
        let current = current_period(&txn, &sub).await?;
        let payable = period_payable(&current);
        let settled = ledger::totals(&txn, &payable).await?.is_settled();

        let mut row: subscription::ActiveModel = sub.clone().into();
        let mut follow = Follow::Nothing;
        if settled {
            if sub.status != SubscriptionStatus::Active || sub.grace_until.is_some() {
                row.status = Set(SubscriptionStatus::Active);
                row.grace_until = Set(None);
                row.next_retry_at = Set(None);
                row.dunning_step = Set(0);
                if sub.status == SubscriptionStatus::PastDue {
                    summary.reactivated += 1;
                    tracing::info!(subscription_id = id, "period paid; active again");
                }
            }
            if now >= sub.current_period_end {
                let plan = plan::Entity::find_by_id(sub.plan_code.clone())
                    .one(&txn)
                    .await?
                    .ok_or_else(|| SubscriptionError::UnknownPlan(sub.plan_code.clone()))?;
                let n = u32::try_from(sub.period_number + 1).expect("period number is >= 0");
                let start = sub.current_period_end;
                let end = period::period_start(tz, sub.anchor_date, plan.period, n + 1);
                create_period(&txn, &sub, n, start, end, plan.price).await?;
                row.period_number = Set(n as i32);
                row.current_period_start = Set(start);
                row.current_period_end = Set(end);
                row.status = Set(SubscriptionStatus::Active);
                row.grace_until = Set(Some(period::add_local_days(
                    tz,
                    start,
                    self.config.grace_days,
                )));
                row.next_retry_at = Set(Some(period::add_local_days(
                    tz,
                    start,
                    self.config.retry_days[0],
                )));
                row.dunning_step = Set(0);
                follow = Follow::EnsureCheckout;
                summary.renewed += 1;
                tracing::info!(subscription_id = id, period = n, %start, %end, "renewed");
            }
        } else {
            let grace = sub.grace_until.unwrap_or_else(|| {
                period::add_local_days(tz, sub.current_period_start, self.config.grace_days)
            });
            if now >= grace {
                row.status = Set(SubscriptionStatus::Ended);
                row.ended_at = Set(Some(grace));
                row.next_retry_at = Set(None);
                follow = Follow::CloseAll;
                summary.ended += 1;
                tracing::info!(subscription_id = id, ended_at = %grace, "unpaid after grace; ended");
            } else if sub.next_retry_at.is_some_and(|r| now >= r) {
                let step = sub.dunning_step + 1;
                let next = self
                    .config
                    .retry_days
                    .get(step as usize)
                    .map(|days| period::add_local_days(tz, sub.current_period_start, *days));
                row.status = Set(SubscriptionStatus::PastDue);
                row.grace_until = Set(Some(grace));
                row.dunning_step = Set(step);
                row.next_retry_at = Set(next);
                follow = Follow::Retry;
                summary.retried += 1;
                tracing::info!(subscription_id = id, retry = step, "payment retry");
            } else {
                follow = Follow::EnsureCheckout;
            }
        }
        // write only real changes, so an idle run leaves the row untouched
        let before = sub.status;
        let sub = if row.is_changed() {
            row.updated_at = Set(Utc::now());
            row.update(&txn).await?
        } else {
            sub
        };
        // hook events, in the same transaction as the status change
        match (before, sub.status) {
            (SubscriptionStatus::PastDue, SubscriptionStatus::Active) => {
                outbox::enqueue(&txn, &Event::SubscriptionActive(subscription_event(&sub))).await?;
            }
            (b, SubscriptionStatus::Ended) if b != SubscriptionStatus::Ended => {
                outbox::enqueue(&txn, &Event::SubscriptionEnded(subscription_event(&sub))).await?;
            }
            _ => {}
        }
        txn.commit().await?;

        // phase 2: gateways, no transaction open
        let current = current_period(&self.db, &sub).await?;
        let payable = period_payable(&current);
        let gateways = self.checkouts.gateways();
        match follow {
            Follow::Nothing => {}
            Follow::CloseAll => {
                checkout::close_open(
                    &self.db,
                    gateways,
                    &payable,
                    now,
                    Cause::Subscription {
                        subscription_id: sub.id,
                    },
                )
                .await?;
            }
            Follow::Retry => {
                checkout::close_open(
                    &self.db,
                    gateways,
                    &payable,
                    now,
                    Cause::Subscription {
                        subscription_id: sub.id,
                    },
                )
                .await?;
                if self.ensure_checkout(&sub, &current, now).await? {
                    summary.checkouts_opened += 1;
                }
            }
            Follow::EnsureCheckout => {
                if self.ensure_checkout(&sub, &current, now).await? {
                    summary.checkouts_opened += 1;
                }
            }
        }
        Ok(())
    }

    /// Opens a checkout for what is still available on the period, valid until
    /// [`CLOSE_MARGIN`] before the next retry (or the end). `true` if one was opened.
    async fn ensure_checkout(
        &self,
        sub: &subscription::Model,
        current: &subscription_period::Model,
        now: DateTime<Utc>,
    ) -> Result<bool, SubscriptionError> {
        let payable = period_payable(current);
        let available = ledger::totals(&self.db, &payable).await?.available;
        if available <= 0 {
            return Ok(false); // paid, or a checkout is already open
        }
        let Some(deadline) = sub.next_retry_at.or(sub.grace_until) else {
            return Ok(false);
        };
        let margin = chrono::Duration::from_std(CLOSE_MARGIN).expect("small");
        let expires_at = deadline - margin;
        if expires_at <= now + chrono::Duration::minutes(1) {
            return Ok(false); // too close to the next step
        }
        let new = NewCheckout {
            payable,
            amount: available,
            description: format!(
                "{} subscription, period {} ({} - {})",
                sub.plan_code,
                current.period_number + 1,
                current.starts_at.with_timezone(&tz_of(sub)?).date_naive(),
                current.ends_at.with_timezone(&tz_of(sub)?).date_naive()
            ),
            payer_email: None,
            success_url: None,
            failure_url: None,
            expires_in: Duration::ZERO, // replaced by expires_at below
            opened_by: None,
        };
        let cause = Cause::Subscription {
            subscription_id: sub.id,
        };
        match self.checkouts.open_with(new, expires_at, cause).await {
            Ok(opened) => {
                tracing::info!(subscription_id = sub.id, reference = %opened.payment.reference, "renewal checkout opened");
                Ok(true)
            }
            // another worker opened one in the meantime
            Err(CheckoutError::Ledger(LedgerError::Overpayment { .. })) => Ok(false),
            Err(e) => Err(e.into()),
        }
    }
}

async fn create_period<C: ConnectionTrait>(
    db: &C,
    sub: &subscription::Model,
    n: u32,
    starts_at: DateTime<Utc>,
    ends_at: DateTime<Utc>,
    amount: i64,
) -> Result<subscription_period::Model, SubscriptionError> {
    let row = subscription_period::ActiveModel {
        subscription_id: Set(sub.id),
        period_number: Set(n as i32),
        starts_at: Set(starts_at),
        ends_at: Set(ends_at),
        amount: Set(amount),
        created_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(db)
    .await?;
    ledger::create_payable(
        db,
        NewPayable {
            payable: period_payable(&row),
            amount_due: amount,
            organization_id: sub.organization_id,
            unit_id: None,
        },
    )
    .await?;
    Ok(row)
}

async fn current_period<C: ConnectionTrait>(
    db: &C,
    sub: &subscription::Model,
) -> Result<subscription_period::Model, SubscriptionError> {
    subscription_period::Entity::find()
        .filter(subscription_period::Column::SubscriptionId.eq(sub.id))
        .filter(subscription_period::Column::PeriodNumber.eq(sub.period_number))
        .one(db)
        .await?
        .ok_or_else(|| {
            SubscriptionError::Database(DbErr::RecordNotFound(format!(
                "period {} of subscription {}",
                sub.period_number, sub.id
            )))
        })
}

/// The payable of a period.
pub fn period_payable(p: &subscription_period::Model) -> PayableRef {
    PayableRef::new(PERIOD_PAYABLE, p.id)
}

/// The open checkout of a subscription's current period, if any (to show its link).
pub async fn current_checkout<C: ConnectionTrait>(
    db: &C,
    subscription_id: i64,
) -> Result<Option<crate::entity::payment::Model>, SubscriptionError> {
    let sub = subscription::Entity::find_by_id(subscription_id)
        .one(db)
        .await?
        .ok_or(SubscriptionError::UnknownSubscription(subscription_id))?;
    let current = current_period(db, &sub).await?;
    Ok(ledger::open_checkouts(db, &period_payable(&current))
        .await?
        .into_iter()
        .next())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_codes() {
        for ok in ["pro", "team-annual", "p2", "a", "x".repeat(32).as_str()] {
            assert!(is_plan_code(ok), "{ok}");
        }
        for bad in [
            "",
            "Pro",
            "2pro",
            "-pro",
            "pro plan",
            "pro_plan",
            "próf",
            &"x".repeat(33),
        ] {
            assert!(!is_plan_code(bad), "{bad}");
        }
    }

    #[test]
    fn config_is_checked() {
        assert!(SubscriptionConfig::default().validate().is_ok());
        assert!(
            SubscriptionConfig {
                retry_days: [1, 3, 5],
                grace_days: 5
            }
            .validate()
            .is_err()
        );
        assert!(
            SubscriptionConfig {
                retry_days: [3, 1, 5],
                grace_days: 7
            }
            .validate()
            .is_err()
        );
        assert!(
            SubscriptionConfig {
                retry_days: [1, 3, 5],
                grace_days: 30
            }
            .validate()
            .is_err()
        );
    }
}
