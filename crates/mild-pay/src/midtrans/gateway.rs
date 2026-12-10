//! [`Gateway`] adapter for Midtrans, plain reqwest:
//! - checkout: Snap, `POST {snap}/snap/v1/transactions` -> `redirect_url`;
//! - status: `GET {api}/v2/{order_id}/status`.
//!
//! Both use HTTP Basic auth with the server key as user name and an empty password.

use std::time::Duration;

use serde::Deserialize;

use super::{MidtransConfig, PROVIDER, map_status, parse_gross_amount};
use crate::entity::payment;
use crate::gateway::{
    CheckoutRequest, CheckoutSession, Gateway, GatewayError, GatewayStatus, RefundRequest,
    RefundResult, RefundState, http_error, transport,
};

/// Midtrans sandbox Core API host.
pub const SANDBOX_URL: &str = "https://api.sandbox.midtrans.com";
/// Midtrans production Core API host.
pub const PRODUCTION_URL: &str = "https://api.midtrans.com";
/// Midtrans sandbox Snap host.
pub const SANDBOX_SNAP_URL: &str = "https://app.sandbox.midtrans.com";
/// Midtrans production Snap host.
pub const PRODUCTION_SNAP_URL: &str = "https://app.midtrans.com";

/// Fields of the status response that are needed here.
#[derive(Debug, Deserialize)]
struct StatusResponse {
    status_code: String,
    #[serde(default)]
    status_message: Option<String>,
    #[serde(default)]
    order_id: Option<String>,
    #[serde(default)]
    transaction_status: Option<String>,
    #[serde(default)]
    fraud_status: Option<String>,
    #[serde(default)]
    gross_amount: Option<String>,
}

#[derive(Debug, serde::Serialize)]
struct SnapRequest<'a> {
    transaction_details: SnapTransaction<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    customer_details: Option<SnapCustomer<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    callbacks: Option<SnapCallbacks<'a>>,
    expiry: SnapExpiry,
}

#[derive(Debug, serde::Serialize)]
struct SnapTransaction<'a> {
    order_id: &'a str,
    gross_amount: i64,
}

#[derive(Debug, serde::Serialize)]
struct SnapCustomer<'a> {
    email: &'a str,
}

#[derive(Debug, serde::Serialize)]
struct SnapCallbacks<'a> {
    finish: &'a str,
}

#[derive(Debug, serde::Serialize)]
struct SnapExpiry {
    unit: &'static str,
    duration: i64,
}

#[derive(Debug, Deserialize)]
struct SnapResponse {
    token: String,
    redirect_url: String,
}

#[derive(Debug, serde::Serialize)]
struct RefundBody<'a> {
    refund_key: &'a str,
    amount: i64,
    reason: &'a str,
}

#[derive(Debug, Deserialize)]
struct RefundResponse {
    status_code: String,
    #[serde(default)]
    status_message: Option<String>,
    #[serde(default)]
    refund_amount: Option<String>,
    #[serde(default)]
    refund_key: Option<String>,
    #[serde(default)]
    refund_chargeback_id: Option<serde_json::Value>,
}

/// The Midtrans [`Gateway`]; see the module docs.
#[derive(Clone)]
pub struct MidtransGateway {
    http: reqwest::Client,
    api_url: reqwest::Url,
    snap_url: reqwest::Url,
    server_key: String,
}

impl MidtransGateway {
    /// `api_url`: [`SANDBOX_URL`] / [`PRODUCTION_URL`]; `snap_url`:
    /// [`SANDBOX_SNAP_URL`] / [`PRODUCTION_SNAP_URL`]; or test servers.
    pub fn new(
        config: &MidtransConfig,
        api_url: &str,
        snap_url: &str,
    ) -> Result<Self, GatewayError> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .build()
            .map_err(transport)?;
        Ok(Self {
            http,
            api_url: parse_url(api_url)?,
            snap_url: parse_url(snap_url)?,
            server_key: config.server_key.clone(),
        })
    }

    /// On the sandbox hosts.
    pub fn sandbox(config: &MidtransConfig) -> Result<Self, GatewayError> {
        Self::new(config, SANDBOX_URL, SANDBOX_SNAP_URL)
    }

    /// On the production hosts.
    pub fn production(config: &MidtransConfig) -> Result<Self, GatewayError> {
        Self::new(config, PRODUCTION_URL, PRODUCTION_SNAP_URL)
    }

    fn status_url(&self, order_id: &str) -> reqwest::Url {
        join(&self.api_url, &["v2", order_id, "status"])
    }
}

pub(crate) fn parse_url(u: &str) -> Result<reqwest::Url, GatewayError> {
    reqwest::Url::parse(u).map_err(|e| GatewayError::InvalidResponse(format!("bad url {u:?}: {e}")))
}

/// `base` + path segments (each one percent-encoded).
pub(crate) fn join(base: &reqwest::Url, segments: &[&str]) -> reqwest::Url {
    let mut url = base.clone();
    url.path_segments_mut()
        .expect("http(s) base url")
        .pop_if_empty()
        .extend(segments);
    url
}

impl std::fmt::Debug for MidtransGateway {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MidtransGateway")
            .field("api_url", &self.api_url.as_str())
            .field("snap_url", &self.snap_url.as_str())
            .finish()
    }
}

#[async_trait::async_trait]
impl Gateway for MidtransGateway {
    fn provider(&self) -> &str {
        PROVIDER
    }

    async fn create_checkout(
        &self,
        req: &CheckoutRequest,
    ) -> Result<CheckoutSession, GatewayError> {
        let secs_left = (req.expires_at - chrono::Utc::now()).num_seconds().max(1);
        let minutes_left = (secs_left + 59) / 60; // round up, at least 1
        let body = SnapRequest {
            transaction_details: SnapTransaction {
                order_id: &req.reference,
                gross_amount: req.amount,
            },
            customer_details: req
                .payer_email
                .as_deref()
                .map(|email| SnapCustomer { email }),
            callbacks: req
                .success_url
                .as_deref()
                .map(|finish| SnapCallbacks { finish }),
            expiry: SnapExpiry {
                unit: "minutes",
                duration: minutes_left,
            },
        };
        let res = self
            .http
            .post(join(&self.snap_url, &["snap", "v1", "transactions"]))
            .basic_auth(&self.server_key, Some(""))
            .header("accept", "application/json")
            .header("content-type", "application/json")
            .body(serde_json::to_vec(&body).expect("serialisable"))
            .send()
            .await
            .map_err(transport)?;
        if !res.status().is_success() {
            return Err(http_error(res).await);
        }
        let bytes = res.bytes().await.map_err(transport)?;
        let snap: SnapResponse = serde_json::from_slice(&bytes)
            .map_err(|e| GatewayError::InvalidResponse(e.to_string()))?;
        Ok(CheckoutSession {
            provider_reference: snap.token,
            redirect_url: snap.redirect_url,
        })
    }

    async fn cancel_checkout(&self, payment: &payment::Model) -> Result<(), GatewayError> {
        // "expire" works for any transaction that is not final yet
        let res = self
            .http
            .post(join(&self.api_url, &["v2", &payment.reference, "expire"]))
            .basic_auth(&self.server_key, Some(""))
            .header("accept", "application/json")
            .send()
            .await
            .map_err(transport)?;
        if !res.status().is_success() {
            return Err(http_error(res).await);
        }
        let bytes = res.bytes().await.map_err(transport)?;
        let r: StatusResponse = serde_json::from_slice(&bytes)
            .map_err(|e| GatewayError::InvalidResponse(e.to_string()))?;
        let message = r.status_message.unwrap_or_default();
        match r.status_code.as_str() {
            "407" => Ok(()),
            // no transaction yet: the customer has not picked a method, and a
            // Snap page cannot be revoked; it stays payable until it expires
            "404" => Err(GatewayError::Rejected(format!(
                "404: {message} (Snap page open until it expires)"
            ))),
            code => Err(match code.parse::<u16>() {
                Ok(c @ 500..=599) => GatewayError::Http { status: c, message },
                Ok(c) => GatewayError::Rejected(format!("{c}: {message}")),
                Err(_) => GatewayError::InvalidResponse(format!("status_code {code:?}")),
            }),
        }
    }

    async fn status(&self, payment: &payment::Model) -> Result<GatewayStatus, GatewayError> {
        let res = self
            .http
            .get(self.status_url(&payment.reference))
            .basic_auth(&self.server_key, Some(""))
            .header("accept", "application/json")
            .send()
            .await
            .map_err(transport)?;

        if res.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(GatewayStatus::NotFound);
        }
        if !res.status().is_success() {
            return Err(http_error(res).await);
        }
        let body = res.bytes().await.map_err(transport)?;
        let r: StatusResponse = serde_json::from_slice(&body)
            .map_err(|e| GatewayError::InvalidResponse(e.to_string()))?;

        // Midtrans reports some errors with HTTP 200 and the code in the body.
        match r.status_code.as_str() {
            "404" => return Ok(GatewayStatus::NotFound),
            "200" | "201" | "202" | "407" => {}
            other => {
                return Err(GatewayError::InvalidResponse(format!(
                    "status_code {other}: {}",
                    r.status_message.unwrap_or_default()
                )));
            }
        }

        if r.order_id.as_deref() != Some(payment.reference.as_str()) {
            return Err(GatewayError::InvalidResponse(format!(
                "order_id {:?} does not match {}",
                r.order_id, payment.reference
            )));
        }
        let gross = r
            .gross_amount
            .as_deref()
            .ok_or_else(|| GatewayError::InvalidResponse("missing gross_amount".into()))?;
        let reported = parse_gross_amount(gross)
            .map_err(|e| GatewayError::InvalidResponse(format!("{e}: {gross:?}")))?;
        if reported != payment.amount {
            return Err(GatewayError::AmountMismatch {
                expected: payment.amount,
                reported,
            });
        }

        let ts = r
            .transaction_status
            .ok_or_else(|| GatewayError::InvalidResponse("missing transaction_status".into()))?;
        Ok(match map_status(&ts, r.fraud_status.as_deref()) {
            Some(status) => GatewayStatus::Known(status),
            None => GatewayStatus::Unrecognized(ts),
        })
    }

    async fn refund(
        &self,
        payment: &payment::Model,
        req: &RefundRequest,
    ) -> Result<RefundResult, GatewayError> {
        let body = RefundBody {
            refund_key: &req.refund_key,
            amount: req.amount,
            reason: &req.reason,
        };
        let res = self
            .http
            .post(join(&self.api_url, &["v2", &payment.reference, "refund"]))
            .basic_auth(&self.server_key, Some(""))
            .header("accept", "application/json")
            .header("content-type", "application/json")
            .body(serde_json::to_vec(&body).expect("serialisable"))
            .send()
            .await
            .map_err(transport)?;
        if !res.status().is_success() {
            return Err(http_error(res).await);
        }
        let bytes = res.bytes().await.map_err(transport)?;
        let r: RefundResponse = serde_json::from_slice(&bytes)
            .map_err(|e| GatewayError::InvalidResponse(e.to_string()))?;

        // Midtrans answers HTTP 200 and puts the outcome in status_code.
        let message = r.status_message.clone().unwrap_or_default();
        let state = match r.status_code.as_str() {
            "200" => RefundState::Succeeded,
            "201" => RefundState::Pending,
            code => {
                return Err(match code.parse::<u16>() {
                    Ok(c @ 500..=599) => GatewayError::Http { status: c, message },
                    Ok(c) => GatewayError::Rejected(format!("{c}: {message}")),
                    Err(_) => GatewayError::InvalidResponse(format!("status_code {code:?}")),
                });
            }
        };
        if let Some(amount) = r.refund_amount.as_deref() {
            let reported = parse_gross_amount(amount).map_err(|e| {
                GatewayError::InvalidResponse(format!("refund_amount {amount:?}: {e}"))
            })?;
            if reported != req.amount {
                return Err(GatewayError::AmountMismatch {
                    expected: req.amount,
                    reported,
                });
            }
        }
        if r.refund_key.as_deref().is_some_and(|k| k != req.refund_key) {
            return Err(GatewayError::InvalidResponse(
                "refund_key does not match".into(),
            ));
        }
        let provider_refund_id = match r.refund_chargeback_id {
            Some(serde_json::Value::Number(n)) => n.to_string(),
            Some(serde_json::Value::String(s)) => s,
            _ => req.refund_key.clone(),
        };
        Ok(RefundResult {
            provider_refund_id,
            state,
        })
    }
}
