//! The JSON body Midtrans POSTs to the notification URL.

use serde::Deserialize;

/// Fields mild-pay uses; anything else in the body is ignored (but hashed).
/// `Debug` hides `signature_key`.
#[derive(Clone, Deserialize)]
pub struct Notification {
    /// Our payment reference (`pay_payments.reference`).
    pub order_id: String,
    /// Midtrans' status code, part of the signature.
    pub status_code: String,
    /// Exact decimal string, e.g. `"150000.00"`; signed as-is.
    pub gross_amount: String,
    /// SHA-512 signature; see [`crate::midtrans::verify_signature`].
    #[serde(default)]
    pub signature_key: String,
    /// What Midtrans claims (never applied: the status API is asked).
    pub transaction_status: String,
    /// Midtrans transaction id; together with the status it identifies one event.
    pub transaction_id: String,
    /// Card fraud check result.
    #[serde(default)]
    pub fraud_status: Option<String>,
    /// E.g. `bank_transfer`, `credit_card`.
    #[serde(default)]
    pub payment_type: Option<String>,
    /// Must be `IDR` when present.
    #[serde(default)]
    pub currency: Option<String>,
}

impl Notification {
    /// Provider event id used for de-duplication: one per status change of a
    /// transaction (`capture` is split by fraud status: challenge, then accept).
    pub fn event_id(&self) -> String {
        format!(
            "{}:{}:{}",
            self.transaction_id,
            self.transaction_status,
            self.fraud_status.as_deref().unwrap_or("-")
        )
    }
}

impl std::fmt::Debug for Notification {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Notification")
            .field("order_id", &self.order_id)
            .field("status_code", &self.status_code)
            .field("gross_amount", &self.gross_amount)
            .field("signature_key", &"[redacted]")
            .field("transaction_status", &self.transaction_status)
            .field("transaction_id", &self.transaction_id)
            .field("fraud_status", &self.fraud_status)
            .field("payment_type", &self.payment_type)
            .field("currency", &self.currency)
            .finish()
    }
}
