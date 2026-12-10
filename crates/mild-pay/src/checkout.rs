//! Opening a checkout (hosted payment page) at the configured gateway.
//!
//! `gateway.primary` is tried first. `gateway.fallback` is tried only when
//! the primary failed with a connection error or a 5xx
//! ([`GatewayError::allows_fallback`]); a 4xx is returned as is, because
//! another gateway would not fix a refused request.
//!
//! Open checkouts are reserved against their payable (see [`crate::ledger`])
//! until [`close`] (or the reconciler, after expiry) closes them.
//!
//! The payable must exist and the amount may not exceed what is available
//! (checked under the payable's lock, like cashier payments). The payment row
//! is written *before* any gateway is called, so a fast webhook always finds
//! it; `provider` ends up naming the gateway that actually opened the
//! checkout. If no gateway succeeds the payment is marked FAILED.

use std::time::Duration;

use chrono::Utc;
use sea_orm::{ActiveModelTrait, DatabaseConnection, DbErr, Set, TransactionTrait};

use crate::entity::payment::{self, PaymentKind, PaymentStatus};
use crate::gateway::{CheckoutRequest, GatewayError, GatewayStatus, Gateways};
use crate::history::Cause;
use crate::ledger::{self, LedgerError, PayableRef};
use crate::transition::apply_status;

/// `gateway.primary` / `gateway.fallback`: provider names such as `"midtrans"`, `"xendit"`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayConfig {
    /// Provider tried first, e.g. `"midtrans"`.
    pub primary: String,
    /// Provider tried when the primary is unreachable or fails with 5xx.
    pub fallback: Option<String>,
}

/// What the app wants to charge, for a payable registered with
/// [`ledger::create_payable`]; organization and unit come from the payable.
#[derive(Debug, Clone)]
pub struct NewCheckout {
    /// The payable this payment is for (created with [`ledger::create_payable`]).
    pub payable: PayableRef,
    /// Whole Rupiah, > 0, at most the payable's balance.
    pub amount: i64,
    /// Shown to the customer on the payment page.
    pub description: String,
    /// The customer's e-mail, passed to the gateway.
    pub payer_email: Option<String>,
    /// Where the gateway sends the customer after paying.
    pub success_url: Option<String>,
    /// Where the gateway sends the customer after a failure (where supported).
    pub failure_url: Option<String>,
    /// How long the customer has to pay.
    pub expires_in: Duration,
    /// The staff member who opened it for the customer (recorded as a MANUAL
    /// cause); `None` when the customer opened it (CHECKOUT cause).
    pub opened_by: Option<i64>,
}

/// A checkout opened by [`Checkouts::open`].
#[derive(Debug, Clone)]
pub struct OpenedCheckout {
    /// The PENDING payment, with `provider`, `provider_reference` and `checkout_url` set.
    pub payment: payment::Model,
    /// Where to send the customer.
    pub redirect_url: String,
    /// True when the primary failed and the fallback opened the checkout.
    pub used_fallback: bool,
}

/// Why a checkout could not be opened or closed.
#[derive(Debug)]
pub enum CheckoutError {
    /// `gateway.primary`/`gateway.fallback` name a gateway that is not configured,
    /// or fallback equals primary.
    Config(String),
    /// The amount is not above 0.
    InvalidAmount(i64),
    /// Unknown payable, or the amount exceeds its balance.
    Ledger(LedgerError),
    /// The gateway that was tried last failed; the payment (if created) is FAILED.
    Gateway {
        /// The gateway tried last.
        provider: String,
        /// Its error.
        error: GatewayError,
        /// The payment created for the checkout (now FAILED if it could not be opened).
        payment_id: i64,
    },
    /// A database error.
    Database(DbErr),
}

impl std::fmt::Display for CheckoutError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Config(e) => write!(f, "gateway configuration: {e}"),
            Self::InvalidAmount(a) => write!(f, "amount must be > 0, got {a}"),
            Self::Ledger(e) => e.fmt(f),
            Self::Gateway {
                provider, error, ..
            } => write!(f, "{provider}: {error}"),
            Self::Database(e) => write!(f, "database: {e}"),
        }
    }
}

impl std::error::Error for CheckoutError {}

impl From<DbErr> for CheckoutError {
    fn from(e: DbErr) -> Self {
        Self::Database(e)
    }
}

impl From<LedgerError> for CheckoutError {
    fn from(e: LedgerError) -> Self {
        match e {
            LedgerError::Database(e) => Self::Database(e),
            other => Self::Ledger(other),
        }
    }
}

/// Opens and closes checkouts at the configured gateways; see the module docs.
#[derive(Clone)]
pub struct Checkouts {
    db: DatabaseConnection,
    gateways: Gateways,
    config: GatewayConfig,
}

impl Checkouts {
    /// Checks that `config` names configured gateways.
    pub fn new(
        db: DatabaseConnection,
        gateways: Gateways,
        config: GatewayConfig,
    ) -> Result<Self, CheckoutError> {
        let known = |p: &str| gateways.get(p).is_some();
        if !known(&config.primary) {
            return Err(CheckoutError::Config(format!(
                "primary gateway {:?} is not configured",
                config.primary
            )));
        }
        if let Some(fb) = &config.fallback {
            if !known(fb) {
                return Err(CheckoutError::Config(format!(
                    "fallback gateway {fb:?} is not configured"
                )));
            }
            if *fb == config.primary {
                return Err(CheckoutError::Config(
                    "fallback must differ from primary".into(),
                ));
            }
        }
        Ok(Self {
            db,
            gateways,
            config,
        })
    }

    /// `gateway.primary` / `gateway.fallback` in use.
    pub fn config(&self) -> &GatewayConfig {
        &self.config
    }

    /// The gateways this service uses.
    pub fn gateways(&self) -> &Gateways {
        &self.gateways
    }

    /// Creates a PENDING payment and opens its checkout, valid for
    /// `new.expires_in`; see the module docs.
    pub async fn open(&self, new: NewCheckout) -> Result<OpenedCheckout, CheckoutError> {
        let expires_at = Utc::now()
            + chrono::Duration::from_std(new.expires_in).unwrap_or(chrono::Duration::hours(24));
        self.open_until(new, expires_at).await
    }

    /// [`open`](Self::open) with an explicit expiry (`new.expires_in` is ignored).
    pub async fn open_until(
        &self,
        new: NewCheckout,
        expires_at: chrono::DateTime<Utc>,
    ) -> Result<OpenedCheckout, CheckoutError> {
        let cause = match new.opened_by {
            Some(user_id) => Cause::Manual { user_id },
            None => Cause::Checkout,
        };
        self.open_with(new, expires_at, cause).await
    }

    /// [`open_until`](Self::open_until) recording `cause` for the new
    /// payment (and for its failure, if no gateway opens it).
    #[cfg_attr(not(feature = "subscription"), allow(dead_code))]
    pub(crate) async fn open_with(
        &self,
        new: NewCheckout,
        expires_at: chrono::DateTime<Utc>,
        cause: Cause,
    ) -> Result<OpenedCheckout, CheckoutError> {
        if new.amount <= 0 {
            return Err(CheckoutError::InvalidAmount(new.amount));
        }
        let payment = self.insert_payment(&new, expires_at, cause).await?;

        let request = CheckoutRequest {
            reference: payment.reference.clone(),
            amount: new.amount,
            description: new.description.clone(),
            payer_email: new.payer_email.clone(),
            success_url: new.success_url.clone(),
            failure_url: new.failure_url.clone(),
            expires_at,
        };

        let mut provider = self.config.primary.clone();
        let mut used_fallback = false;
        let session = match self.gateway(&provider).create_checkout(&request).await {
            Ok(s) => Ok(s),
            Err(e) if e.allows_fallback() && self.config.fallback.is_some() => {
                let fallback = self.config.fallback.clone().expect("checked");
                tracing::warn!(reference = %payment.reference, primary = %provider, %fallback, error = %e,
                    "primary gateway failed; using fallback");
                provider = fallback;
                used_fallback = true;
                self.gateway(&provider).create_checkout(&request).await
            }
            Err(e) => Err(e),
        };

        let session = match session {
            Ok(s) => s,
            Err(error) => {
                apply_status(&self.db, payment.id, PaymentStatus::Failed, cause).await?;
                return Err(CheckoutError::Gateway {
                    provider,
                    error,
                    payment_id: payment.id,
                });
            }
        };

        let mut row: payment::ActiveModel = payment.into();
        row.provider = Set(Some(provider));
        row.provider_reference = Set(Some(session.provider_reference));
        row.checkout_url = Set(Some(session.redirect_url.clone()));
        row.updated_at = Set(Utc::now());
        let payment = row.update(&self.db).await?;
        Ok(OpenedCheckout {
            payment,
            redirect_url: session.redirect_url,
            used_fallback,
        })
    }

    fn gateway(&self, provider: &str) -> &std::sync::Arc<dyn crate::gateway::Gateway> {
        self.gateways
            .get(provider)
            .expect("validated in Checkouts::new")
    }

    /// Inserts the PENDING row after checking the payable's balance, under its lock.
    async fn insert_payment(
        &self,
        new: &NewCheckout,
        expires_at: chrono::DateTime<Utc>,
        cause: Cause,
    ) -> Result<payment::Model, CheckoutError> {
        let txn = self.db.begin().await?;
        let payable = ledger::lock_payable(&txn, &new.payable).await?;
        let available = ledger::totals(&txn, &new.payable).await?.available;
        if new.amount > available {
            return Err(LedgerError::Overpayment {
                amount: new.amount,
                available,
            }
            .into());
        }
        let now = Utc::now();
        let payment = ledger::insert_payment(&txn, |reference| payment::ActiveModel {
            reference: Set(reference),
            payable_type: Set(payable.payable_type.clone()),
            payable_id: Set(payable.payable_id),
            kind: Set(PaymentKind::Gateway),
            provider: Set(Some(self.config.primary.clone())),
            amount: Set(new.amount),
            status: Set(PaymentStatus::Pending),
            expires_at: Set(Some(expires_at)),
            organization_id: Set(payable.organization_id),
            unit_id: Set(payable.unit_id),
            created_at: Set(now),
            updated_at: Set(now),
            status_cause_kind: Set(Some(cause.kind_str().to_owned())),
            status_cause_id: Set(cause.id()),
            ..Default::default()
        })
        .await?;
        txn.commit().await?;
        Ok(payment)
    }
}

/// How long after a checkout's expiry mild-pay waits before treating it as
/// closed without the gateway's word, to absorb clock differences.
pub const CLOSE_MARGIN: Duration = Duration::from_secs(10 * 60);

/// Result of [`close`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseOutcome {
    /// The gateway will no longer accept it; its reservation is released.
    Closed,
    /// It was paid (possibly just now); nothing was closed.
    Paid,
    /// Not an open checkout (already closed, never opened, or not a gateway payment).
    NotOpen,
}

/// True when the gateway has no open payment left for a checkout that
/// expired more than [`CLOSE_MARGIN`] ago.
pub(crate) fn expired_at_gateway(
    payment: &payment::Model,
    answer: &GatewayStatus,
    now: chrono::DateTime<Utc>,
) -> bool {
    let margin = chrono::Duration::from_std(CLOSE_MARGIN).expect("small");
    let past_expiry = payment.expires_at.is_some_and(|e| now >= e + margin);
    let still_open_there = matches!(
        answer,
        GatewayStatus::Known(
            PaymentStatus::Pending | PaymentStatus::Paid | PaymentStatus::Refunded
        )
    );
    past_expiry && !still_open_there
}

/// Closes the open checkout `payment_id` so it can no longer be paid, which
/// releases its reservation:
/// 1. asks the gateway first: if it was paid, that is applied and `Paid` returned;
/// 2. if it expired more than [`CLOSE_MARGIN`] ago and the gateway has nothing
///    pending, it is closed here;
/// 3. otherwise it is cancelled at the gateway; if that fails, the status is
///    checked again (the customer may have paid in that moment).
///
/// `now` is the current time (a parameter so schedules can be tested);
/// `cause` is recorded with any status change (who closed it, or the job).
pub async fn close(
    db: &DatabaseConnection,
    gateways: &Gateways,
    payment_id: i64,
    now: chrono::DateTime<Utc>,
    cause: Cause,
) -> Result<CloseOutcome, CheckoutError> {
    use sea_orm::EntityTrait;
    let Some(p) = payment::Entity::find_by_id(payment_id).one(db).await? else {
        return Ok(CloseOutcome::NotOpen);
    };
    // same rule as ledger::open_checkouts
    let open = p.kind == PaymentKind::Gateway
        && (p.status == PaymentStatus::Pending
            || (p.status == PaymentStatus::Failed && p.checkout_url.is_some()));
    if !open {
        return Ok(match p.status {
            PaymentStatus::Paid | PaymentStatus::Refunded => CloseOutcome::Paid,
            _ => CloseOutcome::NotOpen,
        });
    }
    let provider = p.provider.clone().unwrap_or_default();
    let gateway = gateways
        .get(&provider)
        .ok_or_else(|| CheckoutError::Config(format!("no gateway configured for {provider:?}")))?;
    let gateway_err = |error| CheckoutError::Gateway {
        provider: provider.clone(),
        error,
        payment_id,
    };

    let answer = gateway.status(&p).await.map_err(gateway_err)?;
    match answer {
        GatewayStatus::Known(s @ (PaymentStatus::Paid | PaymentStatus::Refunded)) => {
            apply_status(db, p.id, s, cause).await?;
            ledger::warn_if_overpaid(db, p.id).await?;
            return Ok(CloseOutcome::Paid);
        }
        GatewayStatus::Known(PaymentStatus::Expired) => {
            apply_status(db, p.id, PaymentStatus::Expired, cause).await?;
            return Ok(CloseOutcome::Closed);
        }
        _ => {}
    }
    if expired_at_gateway(&p, &answer, now) {
        apply_status(db, p.id, PaymentStatus::Expired, cause).await?;
        return Ok(CloseOutcome::Closed);
    }
    match gateway.cancel_checkout(&p).await {
        Ok(()) => {
            apply_status(db, p.id, PaymentStatus::Expired, cause).await?;
            tracing::info!(reference = %p.reference, %provider, "checkout closed at the gateway");
            Ok(CloseOutcome::Closed)
        }
        Err(error) => {
            if let Ok(GatewayStatus::Known(s @ (PaymentStatus::Paid | PaymentStatus::Refunded))) =
                gateway.status(&p).await
            {
                apply_status(db, p.id, s, cause).await?;
                ledger::warn_if_overpaid(db, p.id).await?;
                return Ok(CloseOutcome::Paid);
            }
            Err(gateway_err(error))
        }
    }
}

/// [`close`] for every open checkout of `payable`. Stops at the first one
/// that cannot be closed (it stays reserved) and returns that error.
pub async fn close_open(
    db: &DatabaseConnection,
    gateways: &Gateways,
    payable: &PayableRef,
    now: chrono::DateTime<Utc>,
    cause: Cause,
) -> Result<Vec<(i64, CloseOutcome)>, CheckoutError> {
    let mut out = Vec::new();
    for p in ledger::open_checkouts(db, payable).await? {
        out.push((p.id, close(db, gateways, p.id, now, cause).await?));
    }
    Ok(out)
}

impl Checkouts {
    /// [`close`] with this service's gateways, now, by staff member `closed_by`.
    pub async fn close(
        &self,
        payment_id: i64,
        closed_by: i64,
    ) -> Result<CloseOutcome, CheckoutError> {
        close(
            &self.db,
            &self.gateways,
            payment_id,
            Utc::now(),
            Cause::Manual { user_id: closed_by },
        )
        .await
    }
}
