//! [`Gateway`] adapter for Xendit invoices, plain reqwest:
//! - checkout: `POST {api}/v2/invoices` -> `invoice_url`;
//! - status: `GET {api}/v2/invoices/{invoice_id}` (or `?external_id=` when
//!   the invoice id is not known).
//!
//! HTTP Basic auth with the secret API key as user name and an empty password.

use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::{PROVIDER, XenditConfig, map_status};
use crate::entity::payment;
use crate::gateway::{
    CheckoutRequest, CheckoutSession, Gateway, GatewayError, GatewayStatus, RefundRequest,
    RefundResult, RefundState, http_error, transport,
};
use crate::midtrans::parse_gross_amount;
use crate::midtrans::{join, parse_url};

/// Xendit's API host (the same for test and live keys).
pub const API_URL: &str = "https://api.xendit.co";

#[derive(Debug, Serialize)]
struct CreateInvoice<'a> {
    external_id: &'a str,
    amount: i64,
    description: &'a str,
    currency: &'static str,
    /// seconds
    invoice_duration: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    payer_email: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    success_redirect_url: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    failure_redirect_url: Option<&'a str>,
}

/// Fields of an invoice that are needed here.
#[derive(Debug, Deserialize)]
struct Invoice {
    id: String,
    external_id: String,
    status: String,
    amount: serde_json::Number,
    #[serde(default)]
    currency: Option<String>,
    #[serde(default)]
    invoice_url: Option<String>,
    /// ISO-8601; used to pick the newest invoice for an external_id
    #[serde(default)]
    created: Option<String>,
}

#[derive(Debug, Serialize)]
struct CreateRefund<'a> {
    invoice_id: &'a str,
    reference_id: &'a str,
    amount: i64,
    currency: &'static str,
    /// Xendit accepts a fixed set of reasons; the free text goes into metadata.
    reason: &'static str,
    metadata: serde_json::Value,
}

#[derive(Debug, Deserialize)]
struct RefundResponse {
    id: String,
    status: String,
    amount: serde_json::Number,
    #[serde(default)]
    failure_code: Option<String>,
}

/// The Xendit [`Gateway`]; see the module docs.
#[derive(Clone)]
pub struct XenditGateway {
    http: reqwest::Client,
    api_url: reqwest::Url,
    secret_key: String,
}

impl XenditGateway {
    /// `api_url`: [`API_URL`] (Xendit uses one host for test and live keys) or a test server.
    pub fn new(config: &XenditConfig, api_url: &str) -> Result<Self, GatewayError> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .build()
            .map_err(transport)?;
        Ok(Self {
            http,
            api_url: parse_url(api_url)?,
            secret_key: config.secret_key.clone(),
        })
    }

    async fn get(&self, url: reqwest::Url) -> Result<Option<axum::body::Bytes>, GatewayError> {
        let res = self
            .http
            .get(url)
            .basic_auth(&self.secret_key, Some(""))
            .header("accept", "application/json")
            .send()
            .await
            .map_err(transport)?;
        if res.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !res.status().is_success() {
            return Err(http_error(res).await);
        }
        res.bytes().await.map(Some).map_err(transport)
    }

    /// The invoice of `payment`: by id when we have it, else the best match by external_id.
    async fn find_invoice(
        &self,
        payment: &payment::Model,
    ) -> Result<Option<Invoice>, GatewayError> {
        let invalid = |e: serde_json::Error| GatewayError::InvalidResponse(e.to_string());
        if let Some(id) = payment.provider_reference.as_deref() {
            let Some(body) = self
                .get(join(&self.api_url, &["v2", "invoices", id]))
                .await?
            else {
                return Ok(None);
            };
            return serde_json::from_slice(&body).map(Some).map_err(invalid);
        }
        let mut url = join(&self.api_url, &["v2", "invoices"]);
        url.query_pairs_mut()
            .append_pair("external_id", &payment.reference);
        let Some(body) = self.get(url).await? else {
            return Ok(None);
        };
        let invoices: Vec<Invoice> = serde_json::from_slice(&body).map_err(invalid)?;
        // A paid invoice wins; otherwise the newest one.
        let paid = |i: &Invoice| matches!(i.status.as_str(), "PAID" | "SETTLED");
        Ok(invoices
            .into_iter()
            .max_by(|a, b| (paid(a), &a.created).cmp(&(paid(b), &b.created))))
    }
}

impl std::fmt::Debug for XenditGateway {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("XenditGateway")
            .field("api_url", &self.api_url.as_str())
            .finish()
    }
}

/// A JSON number that must be a whole Rupiah amount (`150000` or `150000.0`).
pub(crate) fn whole_rupiah(n: &serde_json::Number) -> Result<i64, GatewayError> {
    parse_gross_amount(&n.to_string())
        .map_err(|e| GatewayError::InvalidResponse(format!("{e}: {n}")))
}

#[async_trait::async_trait]
impl Gateway for XenditGateway {
    fn provider(&self) -> &str {
        PROVIDER
    }

    async fn create_checkout(
        &self,
        req: &CheckoutRequest,
    ) -> Result<CheckoutSession, GatewayError> {
        let secs_left = (req.expires_at - chrono::Utc::now()).num_seconds().max(1);
        let body = CreateInvoice {
            external_id: &req.reference,
            amount: req.amount,
            description: &req.description,
            currency: "IDR",
            invoice_duration: secs_left,
            payer_email: req.payer_email.as_deref(),
            success_redirect_url: req.success_url.as_deref(),
            failure_redirect_url: req.failure_url.as_deref(),
        };
        let res = self
            .http
            .post(join(&self.api_url, &["v2", "invoices"]))
            .basic_auth(&self.secret_key, Some(""))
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
        let invoice: Invoice = serde_json::from_slice(&bytes)
            .map_err(|e| GatewayError::InvalidResponse(e.to_string()))?;
        if invoice.external_id != req.reference {
            return Err(GatewayError::InvalidResponse(format!(
                "invoice for {:?}, expected {}",
                invoice.external_id, req.reference
            )));
        }
        let redirect_url = invoice
            .invoice_url
            .ok_or_else(|| GatewayError::InvalidResponse("missing invoice_url".into()))?;
        Ok(CheckoutSession {
            provider_reference: invoice.id,
            redirect_url,
        })
    }

    async fn cancel_checkout(&self, payment: &payment::Model) -> Result<(), GatewayError> {
        let invoice_id = match payment.provider_reference.clone() {
            Some(id) => id,
            None => {
                self.find_invoice(payment)
                    .await?
                    .ok_or_else(|| {
                        GatewayError::Rejected("no Xendit invoice for this payment".into())
                    })?
                    .id
            }
        };
        let res = self
            .http
            .post(join(&self.api_url, &["invoices", &invoice_id, "expire!"]))
            .basic_auth(&self.secret_key, Some(""))
            .header("accept", "application/json")
            .send()
            .await
            .map_err(transport)?;
        if !res.status().is_success() {
            return Err(http_error(res).await);
        }
        let bytes = res.bytes().await.map_err(transport)?;
        let inv: Invoice = serde_json::from_slice(&bytes)
            .map_err(|e| GatewayError::InvalidResponse(e.to_string()))?;
        match inv.status.as_str() {
            "EXPIRED" => Ok(()),
            other => Err(GatewayError::Rejected(format!(
                "invoice is {other}, not expired"
            ))),
        }
    }

    async fn status(&self, payment: &payment::Model) -> Result<GatewayStatus, GatewayError> {
        let Some(inv) = self.find_invoice(payment).await? else {
            return Ok(GatewayStatus::NotFound);
        };
        if inv.external_id != payment.reference {
            return Err(GatewayError::InvalidResponse(format!(
                "invoice for {:?}, expected {}",
                inv.external_id, payment.reference
            )));
        }
        if let Some(c) = inv.currency.as_deref().filter(|c| *c != "IDR") {
            return Err(GatewayError::InvalidResponse(format!(
                "currency {c}, expected IDR"
            )));
        }
        let reported = whole_rupiah(&inv.amount)?;
        if reported != payment.amount {
            return Err(GatewayError::AmountMismatch {
                expected: payment.amount,
                reported,
            });
        }
        Ok(match map_status(&inv.status) {
            Some(s) => GatewayStatus::Known(s),
            None => GatewayStatus::Unrecognized(inv.status),
        })
    }

    async fn refund(
        &self,
        payment: &payment::Model,
        req: &RefundRequest,
    ) -> Result<RefundResult, GatewayError> {
        let invoice_id = match payment.provider_reference.clone() {
            Some(id) => id,
            None => {
                self.find_invoice(payment)
                    .await?
                    .ok_or_else(|| {
                        GatewayError::Rejected("no Xendit invoice for this payment".into())
                    })?
                    .id
            }
        };
        let body = CreateRefund {
            invoice_id: &invoice_id,
            reference_id: &req.refund_key,
            amount: req.amount,
            currency: "IDR",
            reason: "OTHERS",
            metadata: serde_json::json!({ "note": req.reason, "payment_reference": payment.reference }),
        };
        let res = self
            .http
            .post(join(&self.api_url, &["refunds"]))
            .basic_auth(&self.secret_key, Some(""))
            .header("idempotency-key", &req.refund_key)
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
        let reported = whole_rupiah(&r.amount)?;
        if reported != req.amount {
            return Err(GatewayError::AmountMismatch {
                expected: req.amount,
                reported,
            });
        }
        let state = match r.status.as_str() {
            "SUCCEEDED" => RefundState::Succeeded,
            "PENDING" => RefundState::Pending,
            "FAILED" => {
                return Err(GatewayError::Rejected(
                    r.failure_code.unwrap_or_else(|| "FAILED".into()),
                ));
            }
            other => {
                return Err(GatewayError::InvalidResponse(format!(
                    "refund status {other:?}"
                )));
            }
        };
        Ok(RefundResult {
            provider_refund_id: r.id,
            state,
        })
    }
}
