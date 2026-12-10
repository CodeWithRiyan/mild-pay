//! Payables, cashier payments, totals and refunds.
//!
//! A *payable* is one app object that is paid for, e.g. `("subscription", 42)`,
//! with the amount due. Every payment (gateway checkout or cashier) belongs to
//! one, and [`totals`] sums them up exactly, in whole Rupiah (`i64`):
//!
//! ```text
//! paid      = Σ amount of payments that were paid (status PAID or REFUNDED)
//! refunded  = Σ refunds that are not FAILED (PENDING ones are reserved)
//! balance   = due − paid + refunded          (0 = settled)
//! reserved  = Σ amount of *open checkouts*   (could still be paid at a gateway)
//!           + Σ PENDING refunds              (could still fail and stay paid)
//! available = balance − reserved             (what may still be charged)
//! ```
//!
//! So `available` only counts money that is certain: a refund frees balance
//! once it SUCCEEDED, an open checkout stops holding it once it is closed.
//! The database enforces the same rule (`available ≥ 0` for every new
//! commitment; see migration `m20261122_000007`).
//!
//! An open checkout is a GATEWAY payment that is PENDING (reserved from the
//! moment its row is written, before the gateway is even called), or FAILED
//! with a checkout page (with Snap, a declined card can still be followed by
//! a bank transfer on the same order). It stays reserved until the gateway can no
//! longer accept it: paid, or closed with
//! [`checkout::close`](crate::checkout::close) / by expiry. That way the
//! money a gateway might still collect is never also charged at the counter,
//! and the balance cannot go negative.
//!
//! Rules:
//! - a new payment (cashier or checkout) may not exceed `available`;
//! - a refund may not exceed what is left of its payment (also a database trigger);
//! - every cashier payment and cashier refund names `verified_by` (database CHECK).
//!
//! Writes for one payable are serialised: the transaction's first statement
//! is a no-op `UPDATE` of the payable row (row lock on PostgreSQL, the write
//! lock on SQLite), so two cashiers cannot both see the same balance.

mod refund;

pub use refund::{record_manual_refund, refund_gateway_payment, retry_gateway_refund};

use chrono::Utc;
use sea_orm::sea_query::Expr;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseConnection, DatabaseTransaction, DbErr,
    EntityTrait, QueryFilter, Set, TransactionTrait,
};

use crate::entity::payable;
use crate::entity::payment::{self, PaymentKind, PaymentStatus};
use crate::entity::refund::{self as refund_entity, RefundStatus};
use crate::gateway::GatewayError;
use crate::history::Cause;
use crate::reference;

/// Identifies a payable by the app object it is for.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PayableRef {
    /// The kind of thing paid for, e.g. `order`.
    pub payable_type: String,
    /// Its id in your app.
    pub payable_id: i64,
}

impl PayableRef {
    /// `PayableRef::new("order", 1001)`.
    pub fn new(payable_type: impl Into<String>, payable_id: i64) -> Self {
        Self {
            payable_type: payable_type.into(),
            payable_id,
        }
    }
}

impl std::fmt::Display for PayableRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}#{}", self.payable_type, self.payable_id)
    }
}

/// Input of [`create_payable`].
#[derive(Debug, Clone)]
pub struct NewPayable {
    /// What is paid for.
    pub payable: PayableRef,
    /// Whole Rupiah, > 0.
    pub amount_due: i64,
    /// The organization it belongs to.
    pub organization_id: i64,
    /// The unit within the organization, if any.
    pub unit_id: Option<i64>,
}

/// Totals of one payable, whole Rupiah.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PayableTotals {
    /// The amount due.
    pub due: i64,
    /// Sum of payments that were paid (PAID or REFUNDED).
    pub paid: i64,
    /// Sum of refunds that did not fail (pending ones included).
    pub refunded: i64,
    /// `due − paid + refunded`: still to pay.
    pub balance: i64,
    /// Open checkouts a gateway may still collect, plus refunds not confirmed yet.
    pub reserved: i64,
    /// `balance − reserved`: the most a new payment may be.
    pub available: i64,
}

impl PayableTotals {
    /// Nothing left to pay.
    pub fn is_settled(&self) -> bool {
        self.balance == 0
    }

    /// More was collected than due: an anomaly that needs a refund. It cannot
    /// come from mild-pay's own checks; see [`overpaid_payables`].
    pub fn is_overpaid(&self) -> bool {
        self.balance < 0
    }
}

/// How a cashier received (or returned) money.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ManualMethod {
    /// Cash at the counter.
    Cash,
    /// Bank transfer checked by the cashier.
    Transfer,
    /// Card terminal.
    Edc,
}

impl ManualMethod {
    /// Database value (`pay_payments.method`, `pay_refunds.method`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cash => "CASH",
            Self::Transfer => "TRANSFER",
            Self::Edc => "EDC",
        }
    }
}

/// Why a ledger operation was refused; nothing was written.
#[derive(Debug)]
pub enum LedgerError {
    /// No payable with that reference.
    UnknownPayable(PayableRef),
    /// A payable with that reference already exists.
    PayableExists(PayableRef),
    /// The amount is not above 0.
    InvalidAmount(i64),
    /// `verified_by` must be a user id (> 0).
    InvalidVerifier(i64),
    /// The payment would take the payable past its amount due, counting open
    /// checkouts (`available`). Close those first with [`crate::checkout::close`].
    Overpayment {
        /// The payment asked for.
        amount: i64,
        /// What may still be paid.
        available: i64,
    },
    /// No payment with that id.
    UnknownPayment(i64),
    /// No refund with that id.
    UnknownRefund(i64),
    /// Gateway payments are refunded through the gateway, cashier payments by a cashier.
    WrongKind {
        /// The kind this operation is for.
        expected: PaymentKind,
        /// The payment's kind.
        actual: PaymentKind,
    },
    /// Only paid payments can be refunded.
    NotPaid(PaymentStatus),
    /// The refund is more than what is left of the payment.
    ExceedsRefundable {
        /// The refund asked for.
        amount: i64,
        /// What is left to refund.
        refundable: i64,
    },
    /// Only a PENDING refund can be retried.
    RefundNotPending(RefundStatus),
    /// No gateway is configured for the payment's provider.
    GatewayMissing(String),
    /// The gateway declined; the refund is FAILED and nothing was returned.
    Gateway(GatewayError),
    /// No clear answer from the gateway: the refund stays PENDING (reserved).
    /// Retry it with [`retry_gateway_refund`]; the same key never refunds twice.
    RefundUncertain {
        /// The refund kept PENDING (reserved).
        refund_id: i64,
        /// What went wrong.
        error: GatewayError,
    },
    /// Totals do not fit in i64.
    Overflow,
    /// A database error.
    Database(DbErr),
}

impl std::fmt::Display for LedgerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownPayable(p) => write!(f, "unknown payable {p}"),
            Self::PayableExists(p) => write!(f, "payable {p} already exists"),
            Self::InvalidAmount(a) => write!(f, "amount must be > 0, got {a}"),
            Self::InvalidVerifier(v) => write!(f, "verified_by must be a user id, got {v}"),
            Self::Overpayment { amount, available } => {
                write!(
                    f,
                    "payment of {amount} exceeds the {available} still available (open checkouts are reserved)"
                )
            }
            Self::UnknownPayment(id) => write!(f, "unknown payment {id}"),
            Self::UnknownRefund(id) => write!(f, "unknown refund {id}"),
            Self::WrongKind { expected, actual } => {
                write!(f, "expected a {expected:?} payment, this one is {actual:?}")
            }
            Self::NotPaid(s) => write!(f, "payment is {s:?}, only paid payments can be refunded"),
            Self::ExceedsRefundable { amount, refundable } => {
                write!(
                    f,
                    "refund of {amount} exceeds the {refundable} still refundable"
                )
            }
            Self::RefundNotPending(s) => write!(f, "refund is {s:?}, not pending"),
            Self::GatewayMissing(p) => write!(f, "no gateway configured for {p:?}"),
            Self::Gateway(e) => write!(f, "refund failed: {e}"),
            Self::RefundUncertain { refund_id, error } => {
                write!(f, "refund {refund_id} not confirmed ({error}); retry it")
            }
            Self::Overflow => f.write_str("totals overflow"),
            Self::Database(e) => write!(f, "database: {e}"),
        }
    }
}

impl std::error::Error for LedgerError {}

impl From<DbErr> for LedgerError {
    fn from(e: DbErr) -> Self {
        Self::Database(e)
    }
}

fn is_unique_violation(e: &DbErr) -> bool {
    matches!(
        e.sql_err(),
        Some(sea_orm::SqlErr::UniqueConstraintViolation(_))
    )
}

/// Registers what is due for `new.payable`.
pub async fn create_payable<C: ConnectionTrait>(
    db: &C,
    new: NewPayable,
) -> Result<payable::Model, LedgerError> {
    if new.amount_due <= 0 {
        return Err(LedgerError::InvalidAmount(new.amount_due));
    }
    let now = Utc::now();
    payable::ActiveModel {
        payable_type: Set(new.payable.payable_type.clone()),
        payable_id: Set(new.payable.payable_id),
        amount_due: Set(new.amount_due),
        organization_id: Set(new.organization_id),
        unit_id: Set(new.unit_id),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .map_err(|e| {
        if is_unique_violation(&e) {
            LedgerError::PayableExists(new.payable)
        } else {
            e.into()
        }
    })
}

/// The payable, if it exists.
pub async fn find_payable<C: ConnectionTrait>(
    db: &C,
    r: &PayableRef,
) -> Result<Option<payable::Model>, DbErr> {
    payable::Entity::find()
        .filter(payable::Column::PayableType.eq(&r.payable_type))
        .filter(payable::Column::PayableId.eq(r.payable_id))
        .one(db)
        .await
}

/// Locks the payable row for the rest of `txn` (see module docs) and returns it.
pub(crate) async fn lock_payable(
    txn: &DatabaseTransaction,
    r: &PayableRef,
) -> Result<payable::Model, LedgerError> {
    let res = payable::Entity::update_many()
        .col_expr(
            payable::Column::UpdatedAt,
            Expr::col(payable::Column::UpdatedAt).into(),
        )
        .filter(payable::Column::PayableType.eq(&r.payable_type))
        .filter(payable::Column::PayableId.eq(r.payable_id))
        .exec(txn)
        .await?;
    if res.rows_affected == 0 {
        return Err(LedgerError::UnknownPayable(r.clone()));
    }
    find_payable(txn, r)
        .await?
        .ok_or_else(|| LedgerError::UnknownPayable(r.clone()))
}

/// Due, paid, refunded and balance of a payable; see the module docs.
pub async fn totals<C: ConnectionTrait>(
    db: &C,
    r: &PayableRef,
) -> Result<PayableTotals, LedgerError> {
    let payable = find_payable(db, r)
        .await?
        .ok_or_else(|| LedgerError::UnknownPayable(r.clone()))?;
    let payments = payment::Entity::find()
        .filter(payment::Column::PayableType.eq(&r.payable_type))
        .filter(payment::Column::PayableId.eq(r.payable_id))
        .filter(payment::Column::Status.is_in([PaymentStatus::Paid, PaymentStatus::Refunded]))
        .all(db)
        .await?;
    let refunds = refund_entity::Entity::find()
        .filter(refund_entity::Column::PaymentId.is_in(payments.iter().map(|p| p.id)))
        .filter(refund_entity::Column::Status.ne(RefundStatus::Failed))
        .all(db)
        .await?;

    let mut paid: i128 = 0;
    let mut refunded: i128 = 0;
    let mut pending_refunds: i128 = 0;
    for p in &payments {
        paid += i128::from(p.amount);
        let recorded: i128 = refunds
            .iter()
            .filter(|r| r.payment_id == p.id)
            .map(|r| i128::from(r.amount))
            .sum();
        // A payment the gateway reports REFUNDED counts in full even if the
        // refund was made outside mild-pay (e.g. in the gateway's dashboard).
        let this = if p.status == PaymentStatus::Refunded {
            recorded.max(i128::from(p.amount))
        } else {
            recorded
        };
        refunded += this;
        // a refund that is not confirmed yet may still fail: until then it does
        // not free anything for new payments
        if p.status == PaymentStatus::Paid {
            pending_refunds += refunds
                .iter()
                .filter(|r| r.payment_id == p.id && r.status == RefundStatus::Pending)
                .map(|r| i128::from(r.amount))
                .sum::<i128>();
        }
    }
    let open: i128 = open_checkouts(db, r)
        .await?
        .iter()
        .map(|p| i128::from(p.amount))
        .sum();
    let reserved = open + pending_refunds;
    let due = i128::from(payable.amount_due);
    let balance = due - paid + refunded;
    let fit = |v: i128| i64::try_from(v).map_err(|_| LedgerError::Overflow);
    Ok(PayableTotals {
        due: fit(due)?,
        paid: fit(paid)?,
        refunded: fit(refunded)?,
        balance: fit(balance)?,
        reserved: fit(reserved)?,
        available: fit(balance - reserved)?,
    })
}

/// Checkouts of `r` that a gateway may still collect: GATEWAY payments that
/// are PENDING, or FAILED with a checkout page (see the module docs).
pub async fn open_checkouts<C: ConnectionTrait>(
    db: &C,
    r: &PayableRef,
) -> Result<Vec<payment::Model>, DbErr> {
    payment::Entity::find()
        .filter(payment::Column::PayableType.eq(&r.payable_type))
        .filter(payment::Column::PayableId.eq(r.payable_id))
        .filter(payment::Column::Kind.eq(PaymentKind::Gateway))
        .filter(
            sea_orm::Condition::any()
                .add(payment::Column::Status.eq(PaymentStatus::Pending))
                .add(
                    sea_orm::Condition::all()
                        .add(payment::Column::Status.eq(PaymentStatus::Failed))
                        .add(payment::Column::CheckoutUrl.is_not_null()),
                ),
        )
        .all(db)
        .await
}

/// Payables that collected more than due. mild-pay never lets that happen
/// by itself (open checkouts are reserved), so an entry here means a gateway
/// accepted money it should not have; it needs a refund.
pub async fn overpaid_payables<C: ConnectionTrait>(
    db: &C,
) -> Result<Vec<(PayableRef, PayableTotals)>, LedgerError> {
    let mut out = Vec::new();
    for p in payable::Entity::find().all(db).await? {
        let r = PayableRef::new(p.payable_type, p.payable_id);
        let t = totals(db, &r).await?;
        if t.is_overpaid() {
            out.push((r, t));
        }
    }
    Ok(out)
}

/// Logs an error if `payment_id`'s payable is overpaid (after a gateway
/// reported a payment): an anomaly to refund by hand.
pub(crate) async fn warn_if_overpaid<C: ConnectionTrait>(
    db: &C,
    payment_id: i64,
) -> Result<(), LedgerError> {
    let Some(p) = payment::Entity::find_by_id(payment_id).one(db).await? else {
        return Ok(());
    };
    let r = PayableRef::new(p.payable_type, p.payable_id);
    if find_payable(db, &r).await?.is_none() {
        return Ok(());
    }
    let t = totals(db, &r).await?;
    if t.is_overpaid() {
        tracing::error!(payable = %r, reference = %p.reference, balance = t.balance,
            "payable is OVERPAID: a gateway collected more than due; refund {} by hand", -t.balance);
    }
    Ok(())
}

/// Inserts a payment built by `row(reference)`, drawing a new reference if
/// one collides (inside a savepoint, so `txn` stays usable on PostgreSQL).
pub(crate) async fn insert_payment(
    txn: &DatabaseTransaction,
    row: impl Fn(String) -> payment::ActiveModel,
) -> Result<payment::Model, LedgerError> {
    let mut attempts = 0;
    loop {
        let savepoint = txn.begin().await?;
        match row(reference::generate()).insert(&savepoint).await {
            Ok(p) => {
                savepoint.commit().await?;
                return Ok(p);
            }
            Err(e) if attempts < 5 && is_unique_violation(&e) => {
                savepoint.rollback().await?;
                attempts += 1;
            }
            Err(e) => return Err(e.into()),
        }
    }
}

/// Records a cashier payment (cash, transfer or EDC) for `payable`. It is
/// PAID at once and names `verified_by`, the person who checked the money.
/// Rejected when it would exceed the payable's balance.
pub async fn record_manual(
    db: &DatabaseConnection,
    payable: &PayableRef,
    method: ManualMethod,
    amount: i64,
    verified_by: i64,
) -> Result<payment::Model, LedgerError> {
    if amount <= 0 {
        return Err(LedgerError::InvalidAmount(amount));
    }
    if verified_by <= 0 {
        return Err(LedgerError::InvalidVerifier(verified_by));
    }
    let txn = db.begin().await?;
    let row = lock_payable(&txn, payable).await?;
    let before = totals(&txn, payable).await?;
    if amount > before.available {
        return Err(LedgerError::Overpayment {
            amount,
            available: before.available,
        });
    }
    let now = Utc::now();
    let payment = insert_payment(&txn, |reference| payment::ActiveModel {
        reference: Set(reference),
        payable_type: Set(row.payable_type.clone()),
        payable_id: Set(row.payable_id),
        kind: Set(PaymentKind::Manual),
        provider: Set(None),
        method: Set(Some(method.as_str().to_owned())),
        amount: Set(amount),
        status: Set(PaymentStatus::Paid),
        verified_by: Set(Some(verified_by)),
        organization_id: Set(row.organization_id),
        unit_id: Set(row.unit_id),
        created_at: Set(now),
        updated_at: Set(now),
        status_cause_kind: Set(Some(
            Cause::Manual {
                user_id: verified_by,
            }
            .kind_str()
            .to_owned(),
        )),
        status_cause_id: Set(Some(verified_by)),
        ..Default::default()
    })
    .await?;
    crate::outbox::enqueue(
        &txn,
        &crate::hooks::Event::PaymentSettled(crate::hooks::payment_event(&payment)),
    )
    .await?;
    txn.commit().await?;
    tracing::info!(payable = %payable, reference = %payment.reference, amount, method = method.as_str(), verified_by,
        "cashier payment recorded");
    Ok(payment)
}
