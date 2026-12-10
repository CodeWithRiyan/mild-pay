//! Payment webhooks: `POST /webhooks/midtrans` and `POST /webhooks/xendit`.
//!
//! A webhook is only a *signal* that a payment may have changed. Its claimed
//! status is never applied. After authenticating it, we ask the payment's
//! gateway ([`Gateway::status`](crate::gateway::Gateway::status)) and apply
//! that answer, the single source of truth shared with reconciliation.
//! A forged or edited notification therefore cannot change a payment.
//!
//! Per provider, before anything is read or written:
//! - Midtrans: body parses (400), `signature_key` matches in constant time (401),
//!   `gross_amount` is whole Rupiah (422), currency is IDR (422);
//! - Xendit: `x-callback-token` matches in constant time (401), body parses
//!   (400), `amount` is whole Rupiah (422), currency is IDR (422).
//!
//! Then, shared by both:
//! 1. the order must exist (404; nothing recorded, so the provider retries);
//! 2. a MANUAL payment, or one of another provider, is recorded and ignored;
//! 3. an amount different from the payment's is rejected (422);
//! 4. an event already in `pay_webhook_events` is acknowledged and ignored;
//! 5. the gateway is asked for the status, outside any transaction; if it
//!    fails or does not know the payment: 503, nothing recorded, the provider retries;
//! 6. in one transaction: record the event and apply the status through
//!    [`apply_status`] (forward-only state machine).

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use chrono::Utc;
use sea_orm::sea_query::OnConflict;
use sea_orm::{
    ColumnTrait, DatabaseConnection, DbErr, EntityTrait, PaginatorTrait, QueryFilter, Set,
    TransactionTrait,
};
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::entity::payment::{self, PaymentKind};
use crate::entity::webhook_event;
use crate::gateway::{GatewayError, GatewayStatus, Gateways};
use crate::hex::hex;
use crate::history::Cause;
use crate::midtrans::{self, AmountError, MidtransConfig, Notification, parse_gross_amount};
use crate::status::PaymentStatus;
use crate::transition::apply_status;
use crate::xendit::{self, XenditConfig};

/// What happened to an accepted (HTTP 200) notification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The gateway reported a newer status; the payment moved `from` -> `to`.
    Applied {
        /// The status before.
        from: PaymentStatus,
        /// The status now.
        to: PaymentStatus,
    },
    /// Recorded; the gateway's status is not ahead of ours.
    Unchanged {
        /// The payment's status, which stays.
        status: PaymentStatus,
    },
    /// This provider event was processed before; nothing was done.
    Duplicate,
    /// Recorded, but the payment is MANUAL or belongs to another provider.
    NotGateway,
    /// Recorded, but the gateway reported a status we cannot map.
    UnknownStatus,
}

impl Outcome {
    /// Short name used in the HTTP response (`applied`, `duplicate`, …).
    pub fn label(&self) -> &'static str {
        match self {
            Self::Applied { .. } => "applied",
            Self::Unchanged { .. } => "unchanged",
            Self::Duplicate => "duplicate",
            Self::NotGateway => "ignored_not_gateway",
            Self::UnknownStatus => "ignored_unknown_status",
        }
    }
}

/// Why a notification was rejected. Nothing is written in any of these cases.
#[derive(Debug)]
pub enum WebhookError {
    /// The body is not a notification.
    Malformed(String),
    /// Midtrans signature or Xendit callback token did not match.
    Unauthenticated,
    /// The amount is not whole Rupiah.
    InvalidAmount(AmountError),
    /// The currency is not IDR.
    UnsupportedCurrency(String),
    /// No payment with that reference.
    UnknownOrder,
    /// The amount differs from the payment's.
    AmountMismatch {
        /// The payment's amount.
        expected: i64,
        /// The notification's amount.
        received: i64,
    },
    /// No gateway configured for the payment's provider.
    GatewayMissing(String),
    /// The gateway could not be asked; the provider should retry.
    Gateway(GatewayError),
    /// The gateway does not know the payment (yet); the provider should retry.
    GatewayNotFound,
    /// A database error.
    Database(DbErr),
}

impl WebhookError {
    /// The HTTP status to answer with.
    pub fn status_code(&self) -> StatusCode {
        match self {
            Self::Malformed(_) => StatusCode::BAD_REQUEST,
            Self::Unauthenticated => StatusCode::UNAUTHORIZED,
            Self::InvalidAmount(_) | Self::UnsupportedCurrency(_) | Self::AmountMismatch { .. } => {
                StatusCode::UNPROCESSABLE_ENTITY
            }
            Self::UnknownOrder => StatusCode::NOT_FOUND,
            Self::Gateway(_) | Self::GatewayNotFound => StatusCode::SERVICE_UNAVAILABLE,
            Self::GatewayMissing(_) | Self::Database(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

impl std::fmt::Display for WebhookError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            // parser messages can quote the offending input
            Self::Malformed(e) => write!(f, "malformed notification: {}", crate::redact::scrub(e)),
            Self::Unauthenticated => f.write_str("invalid signature or callback token"),
            Self::InvalidAmount(e) => e.fmt(f),
            Self::UnsupportedCurrency(c) => write!(f, "unsupported currency {c:?}, expected IDR"),
            Self::UnknownOrder => f.write_str("unknown order"),
            Self::AmountMismatch { expected, received } => {
                write!(
                    f,
                    "amount {received} does not match payment amount {expected}"
                )
            }
            Self::GatewayMissing(_) | Self::Database(_) => f.write_str("internal error"),
            Self::Gateway(_) | Self::GatewayNotFound => {
                f.write_str("could not confirm the payment with the gateway; retry later")
            }
        }
    }
}

impl std::error::Error for WebhookError {}

impl From<DbErr> for WebhookError {
    fn from(e: DbErr) -> Self {
        Self::Database(e)
    }
}

/// An authenticated, parsed notification, independent of the provider.
#[derive(Debug, Clone)]
pub struct Incoming {
    /// The provider, e.g. `"midtrans"`.
    pub provider: &'static str,
    /// Our payment reference (Midtrans `order_id`, Xendit `external_id`).
    pub reference: String,
    /// Provider event id, unique per provider (de-duplication key).
    pub event_id: String,
    /// Amount the notification claims, already checked to be whole Rupiah.
    pub amount: i64,
    /// Lower-case hex SHA-256 of the raw body.
    pub payload_hash: String,
}

fn sha256_hex(body: &[u8]) -> String {
    hex(&Sha256::digest(body))
}

fn check_currency(currency: Option<&str>) -> Result<(), WebhookError> {
    match currency {
        Some(c) if c != "IDR" => Err(WebhookError::UnsupportedCurrency(c.to_owned())),
        _ => Ok(()),
    }
}

/// Authenticates and parses a Midtrans notification.
pub fn parse_midtrans(config: &MidtransConfig, body: &[u8]) -> Result<Incoming, WebhookError> {
    let n: Notification = serde_json::from_slice(body)
        .map_err(|e| WebhookError::Malformed(crate::redact::scrub(&e.to_string())))?;
    if !midtrans::verify_signature(
        &n.signature_key,
        &n.order_id,
        &n.status_code,
        &n.gross_amount,
        &config.server_key,
    ) {
        return Err(WebhookError::Unauthenticated);
    }
    let amount = parse_gross_amount(&n.gross_amount).map_err(WebhookError::InvalidAmount)?;
    check_currency(n.currency.as_deref())?;
    Ok(Incoming {
        provider: midtrans::PROVIDER,
        event_id: n.event_id(),
        reference: n.order_id,
        amount,
        payload_hash: sha256_hex(body),
    })
}

/// Authenticates and parses a Xendit invoice callback.
pub fn parse_xendit(
    config: &XenditConfig,
    callback_token: Option<&str>,
    body: &[u8],
) -> Result<Incoming, WebhookError> {
    if !xendit::verify_callback_token(callback_token, &config.callback_token) {
        return Err(WebhookError::Unauthenticated);
    }
    let c: xendit::Callback = serde_json::from_slice(body)
        .map_err(|e| WebhookError::Malformed(crate::redact::scrub(&e.to_string())))?;
    let amount = parse_gross_amount(&c.amount.to_string()).map_err(WebhookError::InvalidAmount)?;
    check_currency(c.currency.as_deref())?;
    Ok(Incoming {
        provider: xendit::PROVIDER,
        event_id: c.event_id(),
        reference: c.external_id,
        amount,
        payload_hash: sha256_hex(body),
    })
}

/// Records `incoming` in `pay_webhook_events`; its id, or `None` if it was already there.
async fn record_event<C: sea_orm::ConnectionTrait>(
    db: &C,
    incoming: &Incoming,
) -> Result<Option<i64>, DbErr> {
    let event = webhook_event::ActiveModel {
        provider: Set(incoming.provider.to_owned()),
        provider_event_id: Set(incoming.event_id.clone()),
        reference: Set(incoming.reference.clone()),
        payload_hash: Set(incoming.payload_hash.clone()),
        received_at: Set(Utc::now()),
        ..Default::default()
    };
    let inserted = webhook_event::Entity::insert(event)
        .on_conflict(
            OnConflict::columns([
                webhook_event::Column::Provider,
                webhook_event::Column::ProviderEventId,
            ])
            .do_nothing()
            .to_owned(),
        )
        .exec_without_returning(db)
        .await?;
    if inserted == 0 {
        return Ok(None);
    }
    let row = webhook_event::Entity::find()
        .filter(webhook_event::Column::Provider.eq(incoming.provider))
        .filter(webhook_event::Column::ProviderEventId.eq(&incoming.event_id))
        .one(db)
        .await?
        .ok_or_else(|| DbErr::RecordNotFound("webhook event just recorded".into()))?;
    Ok(Some(row.id))
}

/// Steps 1-6 of the module docs for an authenticated notification.
pub async fn process(
    db: &DatabaseConnection,
    gateways: &Gateways,
    incoming: &Incoming,
) -> Result<Outcome, WebhookError> {
    let payment = payment::Entity::find()
        .filter(payment::Column::Reference.eq(&incoming.reference))
        .one(db)
        .await?
        .ok_or(WebhookError::UnknownOrder)?;

    let ours = payment.kind == PaymentKind::Gateway
        && payment.provider.as_deref() == Some(incoming.provider);
    if !ours {
        return Ok(if record_event(db, incoming).await?.is_some() {
            Outcome::NotGateway
        } else {
            Outcome::Duplicate
        });
    }
    if payment.amount != incoming.amount {
        return Err(WebhookError::AmountMismatch {
            expected: payment.amount,
            received: incoming.amount,
        });
    }

    let seen = webhook_event::Entity::find()
        .filter(webhook_event::Column::Provider.eq(incoming.provider))
        .filter(webhook_event::Column::ProviderEventId.eq(&incoming.event_id))
        .count(db)
        .await?;
    if seen > 0 {
        return Ok(Outcome::Duplicate);
    }

    let gateway = gateways
        .get(incoming.provider)
        .ok_or_else(|| WebhookError::GatewayMissing(incoming.provider.to_owned()))?;
    let confirmed = match gateway
        .status(&payment)
        .await
        .map_err(WebhookError::Gateway)?
    {
        GatewayStatus::Known(s) => Some(s),
        GatewayStatus::NotFound => return Err(WebhookError::GatewayNotFound),
        GatewayStatus::Unrecognized(_) => None,
    };

    let txn = db.begin().await?;
    let Some(event_row) = record_event(&txn, incoming).await? else {
        return Ok(Outcome::Duplicate); // a concurrent delivery won; rolled back on drop
    };
    let Some(status) = confirmed else {
        txn.commit().await?;
        return Ok(Outcome::UnknownStatus);
    };
    let changed = apply_status(
        &txn,
        payment.id,
        status,
        Cause::Webhook {
            event_id: event_row,
        },
    )
    .await?;
    txn.commit().await?;
    if changed && status == PaymentStatus::Paid {
        crate::ledger::warn_if_overpaid(db, payment.id).await.ok();
    }

    Ok(if changed {
        Outcome::Applied {
            from: payment.status,
            to: status,
        }
    } else {
        Outcome::Unchanged {
            status: payment.status,
        }
    })
}

/// Everything the webhook routes need.
#[derive(Clone)]
pub struct WebhookState {
    /// The database.
    pub db: DatabaseConnection,
    /// The gateways, asked for the real status.
    pub gateways: Gateways,
    /// `None` disables `/webhooks/midtrans`.
    pub midtrans: Option<MidtransConfig>,
    /// `None` disables `/webhooks/xendit`.
    pub xendit: Option<XenditConfig>,
}

/// `POST /webhooks/midtrans` and `POST /webhooks/xendit` (each only when configured).
pub fn router(state: WebhookState) -> Router {
    let mut r = Router::new();
    if state.midtrans.is_some() {
        r = r.route("/webhooks/midtrans", post(midtrans_notification));
    }
    if state.xendit.is_some() {
        r = r.route("/webhooks/xendit", post(xendit_callback));
    }
    r.with_state(state)
}

async fn midtrans_notification(State(state): State<WebhookState>, body: Bytes) -> Response {
    let config = state
        .midtrans
        .as_ref()
        .expect("route only mounted when configured");
    let result = match parse_midtrans(config, &body) {
        Ok(incoming) => process(&state.db, &state.gateways, &incoming).await,
        Err(e) => Err(e),
    };
    respond("midtrans", result)
}

async fn xendit_callback(
    State(state): State<WebhookState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let config = state
        .xendit
        .as_ref()
        .expect("route only mounted when configured");
    let token = headers
        .get("x-callback-token")
        .and_then(|v| v.to_str().ok());
    let result = match parse_xendit(config, token, &body) {
        Ok(incoming) => process(&state.db, &state.gateways, &incoming).await,
        Err(e) => Err(e),
    };
    respond("xendit", result)
}

fn respond(provider: &str, result: Result<Outcome, WebhookError>) -> Response {
    match result {
        Ok(outcome) => {
            tracing::info!(provider, ?outcome, "webhook accepted");
            (StatusCode::OK, Json(json!({ "status": outcome.label() }))).into_response()
        }
        Err(err) => {
            match &err {
                WebhookError::Database(e) => {
                    tracing::error!(provider, error = %e, "webhook failed")
                }
                WebhookError::GatewayMissing(p) => {
                    tracing::error!(provider, gateway = %p, "webhook failed: gateway not configured")
                }
                WebhookError::Gateway(e) => {
                    tracing::warn!(provider, error = %e, "webhook: gateway check failed")
                }
                other => tracing::warn!(provider, error = %other, "webhook rejected"),
            }
            (err.status_code(), Json(json!({ "error": err.to_string() }))).into_response()
        }
    }
}
