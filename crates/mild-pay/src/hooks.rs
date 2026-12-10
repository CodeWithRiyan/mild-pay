//! Hooks: how the app learns what happened, without mild-pay depending on it.
//!
//! mild-pay owns the [`PayHooks`] trait; the app implements it (for example
//! to grant or revoke permissions by `plan_code`) and hands it to the
//! [`Outbox`](crate::outbox::Outbox) delivery loop.
//!
//! Every event is written to `pay_outbox` in the same database transaction as
//! the change it describes, so no event is lost and none is sent for a
//! change that was rolled back. Delivery is *at least once*: a hook that
//! fails is retried (1 s, 5 s, 30 s, 5 min, then hourly) and every attempt
//! carries the same [`event_id`](PaymentEvent::event_id). A successful event
//! is never delivered again, and two delivery loops never hand out the same
//! event at once. Only if a process dies between a hook succeeding and the
//! event being marked delivered can it come again: use `event_id` to ignore
//! repeats.
//!
//! Events of one subject (one payment, one subscription) are delivered in the
//! order they happened; a failing event holds back the later ones of the
//! same subject, not of others.
//!
//! ```no_run
//! use mild_pay::hooks::{HookError, PayHooks, SubscriptionEvent};
//!
//! struct Permissions; // the app's own system
//!
//! #[async_trait::async_trait]
//! impl PayHooks for Permissions {
//!     async fn on_subscription_active(&self, e: &SubscriptionEvent) -> Result<(), HookError> {
//!         // grant(e.organization_id, &e.plan_code), idempotent by e.event_id
//!         Ok(())
//!     }
//!     async fn on_subscription_ended(&self, e: &SubscriptionEvent) -> Result<(), HookError> {
//!         // revoke(e.organization_id, &e.plan_code)
//!         Ok(())
//!     }
//! }
//! ```

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::entity::payment;
#[cfg(feature = "subscription")]
use crate::entity::subscription;

/// A payment reached PAID (settled), or FAILED / EXPIRED (failed).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaymentEvent {
    /// Unique per event and the same on every delivery attempt.
    pub event_id: String,
    /// When the change happened.
    pub occurred_at: DateTime<Utc>,
    /// `pay_payments.id`.
    pub payment_id: i64,
    /// The payment's reference.
    pub reference: String,
    /// What was paid for: type …
    pub payable_type: String,
    /// … and id (e.g. `("order", 1001)`).
    pub payable_id: i64,
    /// The payable's organization.
    pub organization_id: i64,
    /// The payable's unit, if any.
    pub unit_id: Option<i64>,
    /// `GATEWAY` or `MANUAL`.
    pub kind: String,
    /// The gateway (`GATEWAY` payments).
    pub provider: Option<String>,
    /// How it was paid (`CASH`, `TRANSFER`, `EDC` or the gateway's method).
    pub method: Option<String>,
    /// Whole Rupiah.
    pub amount: i64,
    /// `PAID`, `FAILED` or `EXPIRED`.
    pub status: String,
}

/// A subscription became ACTIVE (new, or paid again after being past due) or ENDED.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubscriptionEvent {
    /// Unique per event and the same on every delivery attempt.
    pub event_id: String,
    /// When the change happened.
    pub occurred_at: DateTime<Utc>,
    /// `pay_subscriptions.id`.
    pub subscription_id: i64,
    /// The subscribing organization.
    pub organization_id: i64,
    /// The plan, e.g. `pro`: what to grant or revoke.
    pub plan_code: String,
    /// `ACTIVE` or `ENDED`.
    pub status: String,
    /// Start of the current period.
    pub current_period_start: DateTime<Utc>,
    /// End of the current period.
    pub current_period_end: DateTime<Utc>,
    /// When it ended (`subscription.ended`).
    pub ended_at: Option<DateTime<Utc>>,
}

/// A hook's failure; the event is retried later.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookError(pub String);

impl HookError {
    /// A failure with this message (it is scrubbed before it is stored or logged).
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl std::fmt::Display for HookError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Lets the app use `?` on its own errors inside a hook.
impl<E: std::error::Error> From<E> for HookError {
    fn from(e: E) -> Self {
        Self(e.to_string())
    }
}

/// Implemented by the app. Every method defaults to doing nothing, so only
/// the events the app cares about need an implementation. Return an error to
/// have the event retried.
#[async_trait::async_trait]
pub trait PayHooks: Send + Sync + 'static {
    /// A payment became PAID.
    async fn on_payment_settled(&self, _event: &PaymentEvent) -> Result<(), HookError> {
        Ok(())
    }
    /// A payment became FAILED or EXPIRED (see `event.status`).
    async fn on_payment_failed(&self, _event: &PaymentEvent) -> Result<(), HookError> {
        Ok(())
    }
    /// A subscription started, or was paid again after being past due.
    async fn on_subscription_active(&self, _event: &SubscriptionEvent) -> Result<(), HookError> {
        Ok(())
    }
    /// A subscription ended.
    async fn on_subscription_ended(&self, _event: &SubscriptionEvent) -> Result<(), HookError> {
        Ok(())
    }
}

/// One event, as stored in `pay_outbox`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// `payment.settled`
    PaymentSettled(PaymentEvent),
    /// `payment.failed`
    PaymentFailed(PaymentEvent),
    /// `subscription.active`
    SubscriptionActive(SubscriptionEvent),
    /// `subscription.ended`
    SubscriptionEnded(SubscriptionEvent),
}

impl Event {
    /// `payment.settled`, `payment.failed`, `subscription.active` or `subscription.ended`.
    pub fn event_type(&self) -> &'static str {
        match self {
            Self::PaymentSettled(_) => "payment.settled",
            Self::PaymentFailed(_) => "payment.failed",
            Self::SubscriptionActive(_) => "subscription.active",
            Self::SubscriptionEnded(_) => "subscription.ended",
        }
    }

    /// The event's id, stable across delivery attempts.
    pub fn event_id(&self) -> &str {
        match self {
            Self::PaymentSettled(e) | Self::PaymentFailed(e) => &e.event_id,
            Self::SubscriptionActive(e) | Self::SubscriptionEnded(e) => &e.event_id,
        }
    }

    /// What the event is about; events of one subject are delivered in order.
    pub fn subject(&self) -> String {
        match self {
            Self::PaymentSettled(e) | Self::PaymentFailed(e) => format!("payment:{}", e.payment_id),
            Self::SubscriptionActive(e) | Self::SubscriptionEnded(e) => {
                format!("subscription:{}", e.subscription_id)
            }
        }
    }

    pub(crate) fn payload(&self) -> String {
        match self {
            Self::PaymentSettled(e) | Self::PaymentFailed(e) => serde_json::to_string(e),
            Self::SubscriptionActive(e) | Self::SubscriptionEnded(e) => serde_json::to_string(e),
        }
        .expect("events serialise")
    }

    pub(crate) fn decode(event_type: &str, payload: &str) -> Result<Self, String> {
        let bad = |e: serde_json::Error| format!("undecodable {event_type} payload: {e}");
        Ok(match event_type {
            "payment.settled" => Self::PaymentSettled(serde_json::from_str(payload).map_err(bad)?),
            "payment.failed" => Self::PaymentFailed(serde_json::from_str(payload).map_err(bad)?),
            "subscription.active" => {
                Self::SubscriptionActive(serde_json::from_str(payload).map_err(bad)?)
            }
            "subscription.ended" => {
                Self::SubscriptionEnded(serde_json::from_str(payload).map_err(bad)?)
            }
            other => return Err(format!("unknown event type {other:?}")),
        })
    }

    /// Calls the matching hook.
    pub(crate) async fn dispatch(&self, hooks: &dyn PayHooks) -> Result<(), HookError> {
        match self {
            Self::PaymentSettled(e) => hooks.on_payment_settled(e).await,
            Self::PaymentFailed(e) => hooks.on_payment_failed(e).await,
            Self::SubscriptionActive(e) => hooks.on_subscription_active(e).await,
            Self::SubscriptionEnded(e) => hooks.on_subscription_ended(e).await,
        }
    }
}

/// `evt_` + 32 hex characters (128 random bits).
pub(crate) fn new_event_id() -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("operating system random source is unavailable");
    format!("evt_{}", crate::hex::hex(&bytes))
}

pub(crate) fn payment_event(p: &payment::Model) -> PaymentEvent {
    PaymentEvent {
        event_id: new_event_id(),
        occurred_at: Utc::now(),
        payment_id: p.id,
        reference: p.reference.clone(),
        payable_type: p.payable_type.clone(),
        payable_id: p.payable_id,
        organization_id: p.organization_id,
        unit_id: p.unit_id,
        kind: match p.kind {
            payment::PaymentKind::Gateway => "GATEWAY",
            payment::PaymentKind::Manual => "MANUAL",
        }
        .to_owned(),
        provider: p.provider.clone(),
        method: p.method.clone(),
        amount: p.amount,
        status: p.status.as_str().to_owned(),
    }
}

#[cfg(feature = "subscription")]
pub(crate) fn subscription_event(s: &subscription::Model) -> SubscriptionEvent {
    SubscriptionEvent {
        event_id: new_event_id(),
        occurred_at: Utc::now(),
        subscription_id: s.id,
        organization_id: s.organization_id,
        plan_code: s.plan_code.clone(),
        status: match s.status {
            subscription::SubscriptionStatus::Active => "ACTIVE",
            subscription::SubscriptionStatus::PastDue => "PAST_DUE",
            subscription::SubscriptionStatus::Ended => "ENDED",
        }
        .to_owned(),
        current_period_start: s.current_period_start,
        current_period_end: s.current_period_end,
        ended_at: s.ended_at,
    }
}
