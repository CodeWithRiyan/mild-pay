//! FakeGateway: a payment gateway that runs inside the starter.
//!
//! - `create_checkout` returns a local page, `/fake-gateway/pay/{token}`,
//!   with three buttons: pay, decline, cancel;
//! - pressing one changes the fake's own status (its "truth") and sends a
//!   webhook, signed with HMAC-SHA256 (`x-fake-signature`), to
//!   `/webhooks/fake`, exactly like a real gateway would;
//! - `status`, `cancel_checkout` and `refund` answer from that state, so
//!   reconciliation, closing links and refunds all work as with a real gateway.
//!
//! Sessions live in memory: they are gone when the starter restarts. The
//! signing key is random per run.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Form;
use axum::extract::{Path, State};
use axum::response::{Html, IntoResponse, Redirect, Response};
use chrono::{DateTime, Utc};
use hmac::{Hmac, KeyInit, Mac};
use mild_pay::entity::payment;
use mild_pay::gateway::{
    CheckoutRequest, CheckoutSession, Gateway, GatewayError, GatewayStatus, RefundRequest,
    RefundResult, RefundState,
};
use mild_pay::status::PaymentStatus;
use serde::{Deserialize, Serialize};
use sha2::Sha256;

use crate::html::{esc, page, rupiah};

pub const PROVIDER: &str = "fake";
/// Header carrying the hex HMAC-SHA256 of the webhook body.
pub const SIGNATURE_HEADER: &str = "x-fake-signature";

#[derive(Debug, Clone)]
struct Session {
    reference: String,
    amount: i64,
    description: String,
    status: PaymentStatus,
    refunded: i64,
    expires_at: DateTime<Utc>,
}

struct Inner {
    /// Where the customer's browser reaches the starter (for the pay page link).
    public_url: String,
    /// Where the fake sends its webhooks.
    webhook_url: String,
    secret: [u8; 32],
    http: reqwest::Client,
    /// By token.
    sessions: Mutex<HashMap<String, Session>>,
}

/// The webhook body the fake sends.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FakeNotification {
    pub event_id: String,
    pub reference: String,
    pub status: String,
    pub amount: i64,
}

#[derive(Clone)]
pub struct FakeGateway(Arc<Inner>);

fn random_hex(n: usize) -> String {
    let mut bytes = vec![0u8; n];
    getrandom::fill(&mut bytes).expect("random source");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

impl FakeGateway {
    pub fn new(public_url: &str, webhook_url: &str) -> Self {
        let mut secret = [0u8; 32];
        getrandom::fill(&mut secret).expect("random source");
        Self(Arc::new(Inner {
            public_url: public_url.trim_end_matches('/').to_owned(),
            webhook_url: webhook_url.to_owned(),
            secret,
            http: reqwest::Client::new(),
            sessions: Mutex::new(HashMap::new()),
        }))
    }

    fn mac(&self) -> Hmac<Sha256> {
        <Hmac<Sha256> as KeyInit>::new_from_slice(&self.0.secret).expect("any key length")
    }

    /// Hex HMAC-SHA256 of `body` with this run's key.
    pub fn sign(&self, body: &[u8]) -> String {
        let mut mac = self.mac();
        mac.update(body);
        mac.finalize()
            .into_bytes()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    /// Constant-time check of a webhook signature.
    pub fn verify(&self, body: &[u8], signature_hex: Option<&str>) -> bool {
        let Some(sig) = signature_hex.and_then(decode_hex) else {
            return false;
        };
        let mut mac = self.mac();
        mac.update(body);
        mac.verify_slice(&sig).is_ok()
    }

    fn session_by_reference(&self, reference: &str) -> Option<(String, Session)> {
        self.0
            .sessions
            .lock()
            .unwrap()
            .iter()
            .find(|(_, s)| s.reference == reference)
            .map(|(t, s)| (t.clone(), s.clone()))
    }

    fn current_status(s: &Session) -> PaymentStatus {
        if s.status == PaymentStatus::Pending && Utc::now() > s.expires_at {
            PaymentStatus::Expired
        } else {
            s.status
        }
    }

    /// The customer pressed a button on the pay page.
    async fn act(&self, token: &str, action: &str) -> Result<String, String> {
        let (reference, amount, status) = {
            let mut sessions = self.0.sessions.lock().unwrap();
            let s = sessions.get_mut(token).ok_or("unknown payment page")?;
            if Self::current_status(s) != PaymentStatus::Pending {
                return Err(format!(
                    "this payment is already {}",
                    Self::current_status(s).as_str()
                ));
            }
            s.status = match action {
                "pay" => PaymentStatus::Paid,
                "decline" => PaymentStatus::Failed,
                "cancel" => PaymentStatus::Expired,
                other => return Err(format!("unknown action {other:?}")),
            };
            (s.reference.clone(), s.amount, s.status)
        };
        self.notify(&reference, amount, status).await;
        Ok(reference)
    }

    /// Sends the signed webhook; a failure is only logged (reconciliation
    /// will pick the payment up, as with a real gateway).
    async fn notify(&self, reference: &str, amount: i64, status: PaymentStatus) {
        let note = FakeNotification {
            event_id: format!("fake-evt-{}", random_hex(8)),
            reference: reference.to_owned(),
            status: status.as_str().to_owned(),
            amount,
        };
        let body = serde_json::to_vec(&note).expect("serialisable");
        let res = self
            .0
            .http
            .post(&self.0.webhook_url)
            .header("content-type", "application/json")
            .header(SIGNATURE_HEADER, self.sign(&body))
            .body(body)
            .send()
            .await;
        match res {
            Ok(r) => tracing::info!(%reference, status = %r.status(), "fake gateway: webhook sent"),
            Err(e) => tracing::warn!(%reference, error = %e, "fake gateway: webhook failed"),
        }
    }
}

fn decode_hex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

#[async_trait]
impl Gateway for FakeGateway {
    fn provider(&self) -> &str {
        PROVIDER
    }

    async fn create_checkout(
        &self,
        req: &CheckoutRequest,
    ) -> Result<CheckoutSession, GatewayError> {
        let token = random_hex(16);
        self.0.sessions.lock().unwrap().insert(
            token.clone(),
            Session {
                reference: req.reference.clone(),
                amount: req.amount,
                description: req.description.clone(),
                status: PaymentStatus::Pending,
                refunded: 0,
                expires_at: req.expires_at,
            },
        );
        Ok(CheckoutSession {
            provider_reference: token.clone(),
            redirect_url: format!("{}/fake-gateway/pay/{token}", self.0.public_url),
        })
    }

    async fn cancel_checkout(&self, p: &payment::Model) -> Result<(), GatewayError> {
        let mut sessions = self.0.sessions.lock().unwrap();
        let Some(s) = sessions.values_mut().find(|s| s.reference == p.reference) else {
            return Err(GatewayError::Rejected(
                "no such payment at the fake gateway".into(),
            ));
        };
        match Self::current_status(s) {
            PaymentStatus::Pending | PaymentStatus::Failed | PaymentStatus::Expired => {
                s.status = PaymentStatus::Expired;
                Ok(())
            }
            other => Err(GatewayError::Rejected(format!(
                "payment is {}",
                other.as_str()
            ))),
        }
    }

    async fn status(&self, p: &payment::Model) -> Result<GatewayStatus, GatewayError> {
        Ok(match self.session_by_reference(&p.reference) {
            Some((_, s)) => GatewayStatus::Known(Self::current_status(&s)),
            None => GatewayStatus::NotFound,
        })
    }

    async fn refund(
        &self,
        p: &payment::Model,
        req: &RefundRequest,
    ) -> Result<RefundResult, GatewayError> {
        let mut sessions = self.0.sessions.lock().unwrap();
        let Some(s) = sessions.values_mut().find(|s| s.reference == p.reference) else {
            return Err(GatewayError::Rejected(
                "no such payment at the fake gateway".into(),
            ));
        };
        if !matches!(s.status, PaymentStatus::Paid | PaymentStatus::Refunded)
            || s.refunded + req.amount > s.amount
        {
            return Err(GatewayError::Rejected("nothing left to refund".into()));
        }
        s.refunded += req.amount;
        if s.refunded == s.amount {
            s.status = PaymentStatus::Refunded;
        }
        Ok(RefundResult {
            provider_refund_id: format!("fake-rfd-{}", random_hex(6)),
            state: RefundState::Succeeded,
        })
    }
}

// --- the pay page -----------------------------------------------------------------------------

pub async fn pay_page(State(fake): State<FakeGateway>, Path(token): Path<String>) -> Response {
    let session = fake.0.sessions.lock().unwrap().get(&token).cloned();
    let Some(s) = session else {
        return page("Fake gateway", "<p class=err>Unknown payment page.</p>").into_response();
    };
    let status = FakeGateway::current_status(&s);
    let body = if status == PaymentStatus::Pending {
        format!(
            r#"<div class=gateway>
  <p class=muted>FAKE GATEWAY · test payments only, no money moves</p>
  <h2>{amount}</h2>
  <p>{desc}<br><span class=muted>order {reference}</span></p>
  <form method=post><input type=hidden name=action value=pay><button class=primary>Pay {amount}</button></form>
  <form method=post><input type=hidden name=action value=decline><button>Decline (card refused)</button></form>
  <form method=post><input type=hidden name=action value=cancel><button>Cancel</button></form>
</div>"#,
            amount = rupiah(s.amount),
            desc = esc(&s.description),
            reference = esc(&s.reference),
        )
    } else {
        format!(
            "<p>This payment is <b>{}</b>.</p><p><a href=\"/payments/{}\">Back to the shop</a></p>",
            status.as_str(),
            esc(&s.reference)
        )
    };
    page("Fake gateway", &body).into_response()
}

#[derive(Deserialize)]
pub struct PayAction {
    action: String,
}

pub async fn pay_action(
    State(fake): State<FakeGateway>,
    Path(token): Path<String>,
    Form(form): Form<PayAction>,
) -> Response {
    match fake.act(&token, &form.action).await {
        // back to the shop, like a real gateway's "finish" redirect
        Ok(reference) => Redirect::to(&format!("/payments/{reference}")).into_response(),
        Err(e) => (
            axum::http::StatusCode::CONFLICT,
            Html(page("Fake gateway", &format!("<p class=err>{}</p>", esc(&e))).0),
        )
            .into_response(),
    }
}
