//! Refunds: full or partial, never more than what is left of the payment.
//!
//! - GATEWAY payments: [`refund_gateway_payment`] (by staff member
//!   `requested_by`, kept in the refund's `verified_by`) reserves the amount (a
//!   PENDING row, in its own short transaction), then calls
//!   [`Gateway::refund`](crate::gateway::Gateway::refund) with no transaction
//!   open. Declined -> FAILED (no longer counts). No clear answer (timeout,
//!   5xx) -> stays PENDING and keeps the amount reserved;
//!   [`retry_gateway_refund`] resends it with the same idempotency key.
//! - MANUAL payments: [`record_manual_refund`] records money a cashier handed
//!   back; it names `verified_by` and is final at once.
//!
//! When the succeeded refunds reach the payment's amount, the payment becomes REFUNDED.

use chrono::Utc;
use sea_orm::sea_query::Expr;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseConnection, EntityTrait, QueryFilter,
    Set, TransactionTrait,
};

use super::{LedgerError, ManualMethod};
use crate::entity::payment::{self, PaymentKind, PaymentStatus};
use crate::entity::refund::{self, RefundStatus};
use crate::gateway::{Gateway, Gateways, RefundRequest, RefundState};
use crate::history::Cause;
use crate::transition::apply_status_for_kind;

/// Refunds `amount` of GATEWAY payment `payment_id` through its gateway.
pub async fn refund_gateway_payment(
    db: &DatabaseConnection,
    gateways: &Gateways,
    payment_id: i64,
    amount: i64,
    reason: &str,
    requested_by: i64,
) -> Result<refund::Model, LedgerError> {
    if requested_by <= 0 {
        return Err(LedgerError::InvalidVerifier(requested_by));
    }
    let (payment, row) = reserve(
        db,
        payment_id,
        PaymentKind::Gateway,
        amount,
        None,
        Some(requested_by),
        reason,
    )
    .await?;
    let provider = payment.provider.clone().unwrap_or_default();
    let Some(gateway) = gateways.get(&provider) else {
        mark_failed(db, &row, "no gateway configured").await?;
        return Err(LedgerError::GatewayMissing(provider));
    };
    send(
        db,
        gateway.as_ref(),
        &payment,
        row,
        Cause::Manual {
            user_id: requested_by,
        },
    )
    .await
}

/// Resends a PENDING gateway refund with its original idempotency key.
pub async fn retry_gateway_refund(
    db: &DatabaseConnection,
    gateways: &Gateways,
    refund_id: i64,
    requested_by: i64,
) -> Result<refund::Model, LedgerError> {
    let row = refund::Entity::find_by_id(refund_id)
        .one(db)
        .await?
        .ok_or(LedgerError::UnknownRefund(refund_id))?;
    if row.kind != PaymentKind::Gateway {
        return Err(LedgerError::WrongKind {
            expected: PaymentKind::Gateway,
            actual: row.kind,
        });
    }
    if row.status != RefundStatus::Pending {
        return Err(LedgerError::RefundNotPending(row.status));
    }
    let payment = payment::Entity::find_by_id(row.payment_id)
        .one(db)
        .await?
        .ok_or(LedgerError::UnknownPayment(row.payment_id))?;
    let provider = payment.provider.clone().unwrap_or_default();
    let gateway = gateways
        .get(&provider)
        .ok_or(LedgerError::GatewayMissing(provider))?;
    send(
        db,
        gateway.as_ref(),
        &payment,
        row,
        Cause::Manual {
            user_id: requested_by,
        },
    )
    .await
}

/// Records that a cashier handed back `amount` of MANUAL payment `payment_id`.
pub async fn record_manual_refund(
    db: &DatabaseConnection,
    payment_id: i64,
    method: ManualMethod,
    amount: i64,
    verified_by: i64,
    reason: &str,
) -> Result<refund::Model, LedgerError> {
    if verified_by <= 0 {
        return Err(LedgerError::InvalidVerifier(verified_by));
    }
    let (_, row) = reserve(
        db,
        payment_id,
        PaymentKind::Manual,
        amount,
        Some(method),
        Some(verified_by),
        reason,
    )
    .await?;
    tracing::info!(
        payment_id,
        amount,
        verified_by,
        method = method.as_str(),
        "cashier refund recorded"
    );
    Ok(row)
}

/// Checks and records a refund under a lock on the payment row. GATEWAY
/// refunds start PENDING; MANUAL ones are SUCCEEDED at once.
async fn reserve(
    db: &DatabaseConnection,
    payment_id: i64,
    kind: PaymentKind,
    amount: i64,
    method: Option<ManualMethod>,
    verified_by: Option<i64>,
    reason: &str,
) -> Result<(payment::Model, refund::Model), LedgerError> {
    if amount <= 0 {
        return Err(LedgerError::InvalidAmount(amount));
    }
    let txn = db.begin().await?;
    // no-op write: row lock (PostgreSQL) / write lock (SQLite) until commit
    let locked = payment::Entity::update_many()
        .col_expr(
            payment::Column::UpdatedAt,
            Expr::col(payment::Column::UpdatedAt).into(),
        )
        .filter(payment::Column::Id.eq(payment_id))
        .exec(&txn)
        .await?;
    if locked.rows_affected == 0 {
        return Err(LedgerError::UnknownPayment(payment_id));
    }
    let payment = payment::Entity::find_by_id(payment_id)
        .one(&txn)
        .await?
        .ok_or(LedgerError::UnknownPayment(payment_id))?;
    if payment.kind != kind {
        return Err(LedgerError::WrongKind {
            expected: kind,
            actual: payment.kind,
        });
    }
    if !matches!(
        payment.status,
        PaymentStatus::Paid | PaymentStatus::Refunded
    ) {
        return Err(LedgerError::NotPaid(payment.status));
    }
    let already = counted_refunds(&txn, payment_id).await?;
    let refundable = if payment.status == PaymentStatus::Refunded {
        0
    } else {
        payment.amount - already
    };
    if amount > refundable {
        return Err(LedgerError::ExceedsRefundable { amount, refundable });
    }

    let status = match kind {
        PaymentKind::Gateway => RefundStatus::Pending,
        PaymentKind::Manual => RefundStatus::Succeeded,
    };
    let now = Utc::now();
    let row = refund::ActiveModel {
        payment_id: Set(payment_id),
        kind: Set(kind),
        amount: Set(amount),
        status: Set(status),
        method: Set(method.map(|m| m.as_str().to_owned())),
        verified_by: Set(verified_by),
        refund_key: Set(new_refund_key()),
        reason: Set(Some(reason.to_owned()).filter(|r| !r.is_empty())),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(&txn)
    .await?;
    if status == RefundStatus::Succeeded {
        let cashier = verified_by.expect("manual refunds name the cashier");
        mark_refunded_if_complete(&txn, &payment, Cause::Manual { user_id: cashier }).await?;
    }
    txn.commit().await?;
    Ok((payment, row))
}

/// Sum of refunds that count (PENDING and SUCCEEDED).
async fn counted_refunds<C: ConnectionTrait>(db: &C, payment_id: i64) -> Result<i64, LedgerError> {
    let rows = refund::Entity::find()
        .filter(refund::Column::PaymentId.eq(payment_id))
        .filter(refund::Column::Status.ne(RefundStatus::Failed))
        .all(db)
        .await?;
    rows.iter()
        .try_fold(0i64, |acc, r| acc.checked_add(r.amount))
        .ok_or(LedgerError::Overflow)
}

/// REFUNDED once the succeeded refunds cover the whole payment.
async fn mark_refunded_if_complete<C: ConnectionTrait + sea_orm::TransactionTrait>(
    db: &C,
    payment: &payment::Model,
    cause: Cause,
) -> Result<(), LedgerError> {
    let succeeded: i64 = refund::Entity::find()
        .filter(refund::Column::PaymentId.eq(payment.id))
        .filter(refund::Column::Status.eq(RefundStatus::Succeeded))
        .all(db)
        .await?
        .iter()
        .map(|r| r.amount)
        .sum();
    if succeeded >= payment.amount {
        apply_status_for_kind(db, payment.id, payment.kind, PaymentStatus::Refunded, cause).await?;
    }
    Ok(())
}

async fn send(
    db: &DatabaseConnection,
    gateway: &dyn Gateway,
    payment: &payment::Model,
    row: refund::Model,
    cause: Cause,
) -> Result<refund::Model, LedgerError> {
    let request = RefundRequest {
        refund_key: row.refund_key.clone(),
        amount: row.amount,
        reason: row.reason.clone().unwrap_or_default(),
    };
    match gateway.refund(payment, &request).await {
        Ok(result) => {
            let mut active: refund::ActiveModel = row.into();
            active.status = Set(match result.state {
                RefundState::Succeeded => RefundStatus::Succeeded,
                RefundState::Pending => RefundStatus::Pending,
            });
            active.provider_refund_id = Set(Some(result.provider_refund_id));
            active.error = Set(None);
            active.updated_at = Set(Utc::now());
            let txn = db.begin().await?;
            let row = active.update(&txn).await?;
            if row.status == RefundStatus::Succeeded {
                mark_refunded_if_complete(&txn, payment, cause).await?;
            }
            txn.commit().await?;
            tracing::info!(payment_id = payment.id, refund_id = row.id, amount = row.amount, status = ?row.status,
                "gateway refund accepted");
            Ok(row)
        }
        Err(error) if error.may_have_succeeded() => {
            let refund_id = row.id;
            let mut active: refund::ActiveModel = row.into();
            active.error = Set(Some(error.to_string()));
            active.updated_at = Set(Utc::now());
            active.update(db).await?;
            tracing::warn!(payment_id = payment.id, refund_id, %error, "gateway refund not confirmed; kept reserved");
            Err(LedgerError::RefundUncertain { refund_id, error })
        }
        Err(error) => {
            mark_failed(db, &row, &error.to_string()).await?;
            Err(LedgerError::Gateway(error))
        }
    }
}

async fn mark_failed(
    db: &DatabaseConnection,
    row: &refund::Model,
    error: &str,
) -> Result<(), LedgerError> {
    let mut active: refund::ActiveModel = row.clone().into();
    active.status = Set(RefundStatus::Failed);
    active.error = Set(Some(error.to_owned()));
    active.updated_at = Set(Utc::now());
    active.update(db).await?;
    Ok(())
}

/// `RFD-` + 16 hex characters (64 random bits).
fn new_refund_key() -> String {
    let mut bytes = [0u8; 8];
    getrandom::fill(&mut bytes).expect("operating system random source is unavailable");
    format!("RFD-{}", crate::hex::hex(&bytes).to_uppercase())
}
