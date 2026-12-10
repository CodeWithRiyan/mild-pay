//! Read-only queries for support and audit screens.
//!
//! - [`find_payments`]: by reference, payable, status and date;
//! - [`webhook_events_for_payment`]: the notifications received for a payment;
//! - [`reconcile_runs`]: runs with the status changes they made;
//! - [`trace`]: a payment's status history, each change resolved to the
//!   webhook event, reconciliation run, person, subscription or checkout that
//!   caused it.
//!
//! Nothing returned here contains keys, signatures or card/account numbers:
//! webhook events keep only a hash of the body, and error texts are scrubbed
//! before they are stored (see [`crate::redact`]).

use chrono::{DateTime, Utc};
use sea_orm::sea_query::{Expr, SimpleExpr};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DbBackend, DbErr, EntityTrait, QueryFilter, QueryOrder,
    QuerySelect,
};

use crate::entity::payment::{self, PaymentStatus};
use crate::entity::status_history::{self, CauseKind};
use crate::entity::{reconcile_run, subscription, webhook_event};
use crate::ledger::PayableRef;

/// Which payments to list. Every field narrows the result; all empty lists everything.
#[derive(Debug, Clone)]
pub struct PaymentFilter {
    /// Exactly this reference.
    pub reference: Option<String>,
    /// Payments of this payable.
    pub payable: Option<PayableRef>,
    /// Any of these statuses (empty: any status).
    pub statuses: Vec<PaymentStatus>,
    /// Created at or after.
    pub created_from: Option<DateTime<Utc>>,
    /// Created before.
    pub created_before: Option<DateTime<Utc>>,
    /// At most this many (default 100).
    pub limit: u64,
    /// Skip this many (paging).
    pub offset: u64,
}

impl Default for PaymentFilter {
    fn default() -> Self {
        Self {
            reference: None,
            payable: None,
            statuses: Vec::new(),
            created_from: None,
            created_before: None,
            limit: 100,
            offset: 0,
        }
    }
}

/// `column op instant`, correct on SQLite too (where timestamps may be
/// stored in more than one text format, so they are compared as julianday).
fn time_cmp(backend: DbBackend, column: &str, op: &str, at: DateTime<Utc>) -> SimpleExpr {
    match backend {
        DbBackend::Sqlite => Expr::cust_with_values(
            format!("julianday({column}) {op} julianday(?)"),
            [at.to_rfc3339()],
        ),
        _ => Expr::cust_with_values(format!("{column} {op} $1"), [at]),
    }
}

/// Payments matching `filter`, newest first.
pub async fn find_payments<C: ConnectionTrait>(
    db: &C,
    filter: &PaymentFilter,
) -> Result<Vec<payment::Model>, DbErr> {
    let backend = db.get_database_backend();
    let mut q = payment::Entity::find();
    if let Some(r) = &filter.reference {
        q = q.filter(payment::Column::Reference.eq(r));
    }
    if let Some(p) = &filter.payable {
        q = q
            .filter(payment::Column::PayableType.eq(&p.payable_type))
            .filter(payment::Column::PayableId.eq(p.payable_id));
    }
    if !filter.statuses.is_empty() {
        q = q.filter(payment::Column::Status.is_in(filter.statuses.clone()));
    }
    if let Some(from) = filter.created_from {
        q = q.filter(time_cmp(backend, "created_at", ">=", from));
    }
    if let Some(before) = filter.created_before {
        q = q.filter(time_cmp(backend, "created_at", "<", before));
    }
    q.order_by_desc(payment::Column::Id)
        .limit(filter.limit)
        .offset(filter.offset)
        .all(db)
        .await
}

/// The payment with this reference, if any.
pub async fn payment_by_reference<C: ConnectionTrait>(
    db: &C,
    reference: &str,
) -> Result<Option<payment::Model>, DbErr> {
    payment::Entity::find()
        .filter(payment::Column::Reference.eq(reference))
        .one(db)
        .await
}

/// Notifications received for a payment (all providers), oldest first.
pub async fn webhook_events_for_payment<C: ConnectionTrait>(
    db: &C,
    payment_id: i64,
) -> Result<Vec<webhook_event::Model>, DbErr> {
    let Some(p) = payment::Entity::find_by_id(payment_id).one(db).await? else {
        return Ok(Vec::new());
    };
    webhook_event::Entity::find()
        .filter(webhook_event::Column::Reference.eq(p.reference))
        .order_by_asc(webhook_event::Column::Id)
        .all(db)
        .await
}

/// A reconciliation run and the status changes it caused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunWithChanges {
    /// The run.
    pub run: reconcile_run::Model,
    /// The status changes it made, oldest first.
    pub changes: Vec<status_history::Model>,
}

/// Which runs to list.
#[derive(Debug, Clone)]
pub struct RunFilter {
    /// Started at or after.
    pub started_from: Option<DateTime<Utc>>,
    /// Started before.
    pub started_before: Option<DateTime<Utc>>,
    /// Only runs that changed something.
    pub with_changes_only: bool,
    /// At most this many (default 50).
    pub limit: u64,
}

impl Default for RunFilter {
    fn default() -> Self {
        Self {
            started_from: None,
            started_before: None,
            with_changes_only: false,
            limit: 50,
        }
    }
}

/// Reconciliation runs (scheduled and `check_now`), newest first, with their changes.
pub async fn reconcile_runs<C: ConnectionTrait>(
    db: &C,
    filter: &RunFilter,
) -> Result<Vec<RunWithChanges>, DbErr> {
    let backend = db.get_database_backend();
    let mut q = reconcile_run::Entity::find();
    if let Some(from) = filter.started_from {
        q = q.filter(time_cmp(backend, "started_at", ">=", from));
    }
    if let Some(before) = filter.started_before {
        q = q.filter(time_cmp(backend, "started_at", "<", before));
    }
    if filter.with_changes_only {
        q = q.filter(reconcile_run::Column::PaymentsChanged.gt(0));
    }
    let runs = q
        .order_by_desc(reconcile_run::Column::Id)
        .limit(filter.limit)
        .all(db)
        .await?;
    let changes = status_history::Entity::find()
        .filter(status_history::Column::CauseKind.eq(CauseKind::Reconcile))
        .filter(status_history::Column::CauseId.is_in(runs.iter().map(|r| r.id)))
        .order_by_asc(status_history::Column::Id)
        .all(db)
        .await?;
    Ok(runs
        .into_iter()
        .map(|run| {
            let mine = changes
                .iter()
                .filter(|c| c.cause_id == Some(run.id))
                .cloned()
                .collect();
            RunWithChanges { run, changes: mine }
        })
        .collect())
}

/// A payment's status changes, oldest first.
pub async fn status_history<C: ConnectionTrait>(
    db: &C,
    payment_id: i64,
) -> Result<Vec<status_history::Model>, DbErr> {
    status_history::Entity::find()
        .filter(status_history::Column::PaymentId.eq(payment_id))
        .order_by_asc(status_history::Column::Id)
        .all(db)
        .await
}

/// What caused one status change, resolved to its record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TracedCause {
    /// The webhook event.
    Webhook(webhook_event::Model),
    /// The reconciliation run (scheduled or `check_now`).
    Reconcile(reconcile_run::Model),
    /// A person (cashier / staff); the app resolves the user id.
    Manual {
        /// The staff member's user id.
        user_id: i64,
    },
    /// The subscription whose job made the change.
    Subscription(subscription::Model),
    /// The customer opened the checkout.
    Checkout,
    /// The cause's record no longer exists (should not happen).
    Missing {
        /// The recorded kind.
        kind: CauseKind,
        /// The recorded id.
        id: Option<i64>,
    },
}

/// One status change and its cause.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TracedChange {
    /// The change (from, to, when).
    pub change: status_history::Model,
    /// What caused it.
    pub cause: TracedCause,
}

/// A payment's status history with every change resolved to its cause.
pub async fn trace<C: ConnectionTrait>(
    db: &C,
    payment_id: i64,
) -> Result<Vec<TracedChange>, DbErr> {
    let mut out = Vec::new();
    for change in status_history(db, payment_id).await? {
        let missing = TracedCause::Missing {
            kind: change.cause_kind,
            id: change.cause_id,
        };
        let cause = match (change.cause_kind, change.cause_id) {
            (CauseKind::Webhook, Some(id)) => webhook_event::Entity::find_by_id(id)
                .one(db)
                .await?
                .map(TracedCause::Webhook)
                .unwrap_or(missing),
            (CauseKind::Reconcile, Some(id)) => reconcile_run::Entity::find_by_id(id)
                .one(db)
                .await?
                .map(TracedCause::Reconcile)
                .unwrap_or(missing),
            (CauseKind::Subscription, Some(id)) => subscription::Entity::find_by_id(id)
                .one(db)
                .await?
                .map(TracedCause::Subscription)
                .unwrap_or(missing),
            (CauseKind::Manual, Some(user_id)) => TracedCause::Manual { user_id },
            (CauseKind::Checkout, _) => TracedCause::Checkout,
            _ => missing,
        };
        out.push(TracedChange { change, cause });
    }
    Ok(out)
}
