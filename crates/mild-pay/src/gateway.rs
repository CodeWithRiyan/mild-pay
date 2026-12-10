//! Payment gateways behind one trait, so mild-pay does not depend on a
//! particular provider (Midtrans, Xendit, …).
//!
//! A gateway does four things:
//! - [`Gateway::create_checkout`] opens a hosted payment page for a payment;
//! - [`Gateway::cancel_checkout`] closes it so it can no longer be paid;
//! - [`Gateway::refund`] returns (part of) a paid payment;
//! - [`Gateway::status`] reports the payment's current status. This is the
//!   **only** source of truth for status changes: webhooks and reconciliation
//!   both apply what `status` returns, never what a notification claims.

use std::collections::HashMap;
use std::sync::Arc;

use chrono::{DateTime, Utc};

use crate::entity::payment;
use crate::status::PaymentStatus;

/// What a gateway reports for one payment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GatewayStatus {
    /// The gateway's status, already mapped to ours.
    Known(PaymentStatus),
    /// The gateway has no transaction for this payment (e.g. the customer
    /// never opened the payment page). Nothing to apply.
    NotFound,
    /// A status the adapter cannot map; nothing is applied.
    Unrecognized(String),
}

/// Why a gateway call failed. Nothing is changed on our side.
///
/// `Display` and `Debug` scrub the texts (gateway bodies, parser messages)
/// with [`crate::redact::scrub`], so an error can be logged or stored safely.
#[derive(Clone, PartialEq, Eq)]
pub enum GatewayError {
    /// Could not reach the gateway (connect error, timeout, broken connection).
    Transport(String),
    /// The gateway answered with a non-success HTTP status.
    Http {
        /// The HTTP status code.
        status: u16,
        /// The response body, truncated (scrubbed when displayed).
        message: String,
    },
    /// The response could not be understood or does not belong to this payment.
    InvalidResponse(String),
    /// The gateway reports a different amount than the payment row.
    AmountMismatch {
        /// Our payment's amount.
        expected: i64,
        /// The gateway's amount.
        reported: i64,
    },
    /// The gateway processed the request and declined it (e.g. a refund it
    /// will not make). Definite: nothing happened.
    Rejected(String),
}

impl GatewayError {
    /// `Http` error with an empty message (handy in tests).
    pub fn http(status: u16) -> Self {
        Self::Http {
            status,
            message: String::new(),
        }
    }

    /// True for failures where another gateway may succeed: the gateway was
    /// unreachable or failed itself (5xx). A 4xx means *our request* was
    /// refused (bad key, invalid data, duplicate order), which another gateway
    /// would not fix, so it never falls back.
    pub fn allows_fallback(&self) -> bool {
        match self {
            Self::Transport(_) => true,
            Self::Http { status, .. } => (500..=599).contains(status),
            Self::InvalidResponse(_) | Self::AmountMismatch { .. } | Self::Rejected(_) => false,
        }
    }

    /// True when the request may have been carried out even though we got an
    /// error (no answer, or the gateway failed with 5xx). A refund in that
    /// state must stay reserved until it is confirmed by a retry with the same key.
    pub fn may_have_succeeded(&self) -> bool {
        match self {
            Self::Transport(_) => true,
            Self::Http { status, .. } => (500..=599).contains(status),
            _ => false,
        }
    }
}

impl std::fmt::Display for GatewayError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use crate::redact::scrub;
        match self {
            Self::Transport(e) => write!(f, "gateway unreachable: {}", scrub(e)),
            Self::Http { status, message } if message.is_empty() => {
                write!(f, "gateway returned HTTP {status}")
            }
            Self::Http { status, message } => {
                write!(f, "gateway returned HTTP {status}: {}", scrub(message))
            }
            Self::InvalidResponse(e) => write!(f, "invalid gateway response: {}", scrub(e)),
            Self::AmountMismatch { expected, reported } => {
                write!(
                    f,
                    "gateway amount {reported} does not match payment amount {expected}"
                )
            }
            Self::Rejected(e) => write!(f, "gateway declined: {}", scrub(e)),
        }
    }
}

impl std::fmt::Debug for GatewayError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use crate::redact::scrub;
        match self {
            Self::Transport(e) => f.debug_tuple("Transport").field(&scrub(e)).finish(),
            Self::Http { status, message } => f
                .debug_struct("Http")
                .field("status", status)
                .field("message", &scrub(message))
                .finish(),
            Self::InvalidResponse(e) => f.debug_tuple("InvalidResponse").field(&scrub(e)).finish(),
            Self::AmountMismatch { expected, reported } => f
                .debug_struct("AmountMismatch")
                .field("expected", expected)
                .field("reported", reported)
                .finish(),
            Self::Rejected(e) => f.debug_tuple("Rejected").field(&scrub(e)).finish(),
        }
    }
}

impl std::error::Error for GatewayError {}

/// Turns a reqwest error into [`GatewayError::Transport`].
pub(crate) fn transport(e: reqwest::Error) -> GatewayError {
    GatewayError::Transport(e.to_string())
}

/// Reads a non-success response into [`GatewayError::Http`] (body truncated).
pub(crate) async fn http_error(res: reqwest::Response) -> GatewayError {
    let status = res.status().as_u16();
    let mut message = res.text().await.unwrap_or_default();
    if message.len() > 500 {
        let mut cut = 500;
        while !message.is_char_boundary(cut) {
            cut -= 1;
        }
        message.truncate(cut);
    }
    GatewayError::Http { status, message }
}

/// What we ask a gateway to collect. The same request can be opened at any
/// gateway; `reference` becomes Midtrans' `order_id` / Xendit's `external_id`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckoutRequest {
    /// Our payment reference (Midtrans `order_id`, Xendit `external_id`).
    pub reference: String,
    /// Whole Rupiah.
    pub amount: i64,
    /// Shown to the customer.
    pub description: String,
    /// The customer's e-mail, if known.
    pub payer_email: Option<String>,
    /// Where to send the customer after paying.
    pub success_url: Option<String>,
    /// Where to send the customer after a failure.
    pub failure_url: Option<String>,
    /// When the payment page stops accepting payments.
    pub expires_at: DateTime<Utc>,
}

/// A hosted payment page opened at a gateway.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckoutSession {
    /// The gateway's id for it (Snap token, Xendit invoice id).
    pub provider_reference: String,
    /// Where to send the customer.
    pub redirect_url: String,
}

/// A refund to make at the gateway.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefundRequest {
    /// Idempotency key: sending the same key again never refunds twice.
    pub refund_key: String,
    /// Whole Rupiah, > 0, at most what is still refundable.
    pub amount: i64,
    /// Why the money is returned (free text).
    pub reason: String,
}

/// Where a refund stands at the gateway.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefundState {
    /// The money is on its way back.
    Succeeded,
    /// Accepted; the gateway finishes it later.
    Pending,
}

/// What the gateway said about a refund.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefundResult {
    /// The gateway's id for the refund.
    pub provider_refund_id: String,
    /// Done or still being processed.
    pub state: RefundState,
}

/// A payment provider.
#[async_trait::async_trait]
pub trait Gateway: Send + Sync {
    /// Value of `pay_payments.provider` this gateway handles, e.g. `"midtrans"`.
    fn provider(&self) -> &str;

    /// Opens a hosted payment page for `request`.
    async fn create_checkout(
        &self,
        request: &CheckoutRequest,
    ) -> Result<CheckoutSession, GatewayError>;

    /// Closes `payment`'s checkout so the customer can no longer pay it.
    /// `Ok` means the gateway will not accept it any more. An error (for
    /// example because it was just paid) leaves it open.
    async fn cancel_checkout(&self, payment: &payment::Model) -> Result<(), GatewayError>;

    /// Current status of `payment` at the gateway.
    async fn status(&self, payment: &payment::Model) -> Result<GatewayStatus, GatewayError>;

    /// Refunds `request.amount` of the (paid) `payment`.
    async fn refund(
        &self,
        payment: &payment::Model,
        request: &RefundRequest,
    ) -> Result<RefundResult, GatewayError>;
}

/// Gateways by provider name.
#[derive(Clone, Default)]
pub struct Gateways(HashMap<String, Arc<dyn Gateway>>);

impl Gateways {
    /// An empty set.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds (or replaces) the gateway for `gateway.provider()`.
    pub fn with(mut self, gateway: impl Gateway + 'static) -> Self {
        self.0
            .insert(gateway.provider().to_owned(), Arc::new(gateway));
        self
    }

    /// The gateway for `provider`, if registered.
    pub fn get(&self, provider: &str) -> Option<&Arc<dyn Gateway>> {
        self.0.get(provider)
    }

    /// The registered provider names.
    pub fn providers(&self) -> impl Iterator<Item = &str> {
        self.0.keys().map(String::as_str)
    }
}

impl std::fmt::Debug for Gateways {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.0.keys()).finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallback_only_on_connection_errors_and_5xx() {
        assert!(GatewayError::Transport("refused".into()).allows_fallback());
        for s in [500, 502, 503, 504, 599] {
            assert!(GatewayError::http(s).allows_fallback(), "{s}");
        }
        for s in [400, 401, 403, 404, 409, 422, 429, 499] {
            assert!(!GatewayError::http(s).allows_fallback(), "{s}");
        }
        assert!(!GatewayError::InvalidResponse("x".into()).allows_fallback());
        assert!(
            !GatewayError::AmountMismatch {
                expected: 1,
                reported: 2
            }
            .allows_fallback()
        );
    }

    #[test]
    fn only_no_answer_or_5xx_may_have_succeeded() {
        assert!(GatewayError::Transport("timeout".into()).may_have_succeeded());
        assert!(GatewayError::http(502).may_have_succeeded());
        assert!(!GatewayError::http(400).may_have_succeeded());
        assert!(!GatewayError::Rejected("no".into()).may_have_succeeded());
        assert!(!GatewayError::InvalidResponse("x".into()).may_have_succeeded());
        assert!(!GatewayError::Rejected("no".into()).allows_fallback());
    }
}
