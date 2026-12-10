//! The one place a payment's status is written, shared by webhooks,
//! reconciliation, checkouts and refunds. It also writes the matching hook
//! event (`payment.settled` for PAID, `payment.failed` for FAILED/EXPIRED) to
//! the outbox in the same transaction.

use chrono::Utc;
use sea_orm::sea_query::Expr;
use sea_orm::{ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter, TransactionTrait};

use crate::entity::payment::{self, PaymentKind};
use crate::history::Cause;
use crate::hooks::{Event, payment_event};
use crate::outbox;
use crate::status::PaymentStatus;

/// Moves GATEWAY payment `payment_id` to `incoming` if
/// [`next_status`](crate::status::next_status) allows it from the status the
/// row has *right now*. It is a single conditional `UPDATE … WHERE status IN
/// (<lower ranks>)`, so concurrent callers cannot race, and a late or
/// repeated result changes nothing.
///
/// `cause` is recorded with the change in `pay_status_history`.
///
/// Returns `true` when the row changed. MANUAL payments are never touched.
pub async fn apply_status<C: ConnectionTrait + TransactionTrait>(
    db: &C,
    payment_id: i64,
    incoming: PaymentStatus,
    cause: Cause,
) -> Result<bool, DbErr> {
    apply_status_for_kind(db, payment_id, PaymentKind::Gateway, incoming, cause).await
}

/// [`apply_status`] for a payment of `kind` (used by the ledger to mark a
/// fully refunded cashier payment REFUNDED).
pub(crate) async fn apply_status_for_kind<C: ConnectionTrait + TransactionTrait>(
    db: &C,
    payment_id: i64,
    kind: PaymentKind,
    incoming: PaymentStatus,
    cause: Cause,
) -> Result<bool, DbErr> {
    // its own transaction (a savepoint inside the caller's): status and event together
    let txn = db.begin().await?;
    let res = payment::Entity::update_many()
        .col_expr(payment::Column::Status, Expr::value(incoming))
        .col_expr(payment::Column::UpdatedAt, Expr::value(Utc::now()))
        // recorded in pay_status_history by the database, in this statement
        .col_expr(
            payment::Column::StatusCauseKind,
            Expr::value(cause.kind_str()),
        )
        .col_expr(payment::Column::StatusCauseId, Expr::value(cause.id()))
        .filter(payment::Column::Id.eq(payment_id))
        .filter(payment::Column::Kind.eq(kind))
        .filter(payment::Column::Status.is_in(PaymentStatus::predecessors(incoming)))
        .exec(&txn)
        .await?;
    let changed = res.rows_affected > 0;
    if changed {
        let p = payment::Entity::find_by_id(payment_id)
            .one(&txn)
            .await?
            .ok_or_else(|| DbErr::RecordNotFound(format!("payment {payment_id}")))?;
        let event = match incoming {
            PaymentStatus::Paid => Some(Event::PaymentSettled(payment_event(&p))),
            PaymentStatus::Failed | PaymentStatus::Expired => {
                Some(Event::PaymentFailed(payment_event(&p)))
            }
            PaymentStatus::Pending | PaymentStatus::Refunded => None,
        };
        if let Some(event) = event {
            outbox::enqueue(&txn, &event).await?;
        }
    }
    txn.commit().await?;
    Ok(changed)
}
