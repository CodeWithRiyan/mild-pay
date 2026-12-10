//! Midtrans sandbox: Snap checkout, status, expire, and auth errors.

use chrono::Utc;
use mild_pay::gateway::{CheckoutRequest, Gateway, GatewayError, GatewayStatus};
use mild_pay::midtrans::MidtransConfig;
use mild_pay::status::PaymentStatus;

use crate::env::{self, live_or_skip};

const AMOUNT: i64 = 10_000;

fn checkout(reference: &str) -> CheckoutRequest {
    CheckoutRequest {
        reference: reference.to_owned(),
        amount: AMOUNT,
        description: "mild-pay live test".into(),
        payer_email: None,
        success_url: None,
        failure_url: None,
        expires_at: Utc::now() + chrono::Duration::minutes(30),
    }
}

/// Creates a pending BCA virtual-account transaction with the Core API (what
/// happens when a customer picks "bank transfer" on the Snap page).
async fn charge_bank_transfer(reference: &str) {
    let config = env::midtrans_config();
    let body = serde_json::json!({
        "payment_type": "bank_transfer",
        "transaction_details": { "order_id": reference, "gross_amount": AMOUNT },
        "bank_transfer": { "bank": "bca" }
    });
    let res = reqwest::Client::new()
        .post(format!(
            "{}/v2/charge",
            env::midtrans_api_url().trim_end_matches('/')
        ))
        .basic_auth(&config.server_key, Some(""))
        .header("accept", "application/json")
        .header("content-type", "application/json")
        .body(body.to_string())
        .send()
        .await
        .expect("reach the Midtrans sandbox");
    let http = res.status().as_u16();
    let v: serde_json::Value = res.json_or_empty().await;
    assert!(
        http == 200 || http == 201,
        "charge failed: HTTP {http}, status_code {:?}, {:?}",
        v["status_code"],
        v["status_message"]
    );
    assert_eq!(
        v["transaction_status"], "pending",
        "status_code {:?}: {:?}",
        v["status_code"], v["status_message"]
    );
}

trait JsonOrEmpty {
    async fn json_or_empty(self) -> serde_json::Value;
}

impl JsonOrEmpty for reqwest::Response {
    async fn json_or_empty(self) -> serde_json::Value {
        let bytes = self.bytes().await.unwrap_or_default();
        serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null)
    }
}

#[tokio::test]
async fn snap_checkout_opens_a_sandbox_page_that_cannot_be_revoked() {
    live_or_skip!();
    let gw = env::midtrans();
    let reference = env::reference();
    let session = gw
        .create_checkout(&checkout(&reference))
        .await
        .expect("Snap checkout");
    assert!(!session.provider_reference.is_empty());
    assert!(
        session.redirect_url.starts_with("https://"),
        "{}",
        session.redirect_url
    );
    assert!(
        session.redirect_url.contains("/snap/"),
        "{}",
        session.redirect_url
    );

    // the customer has not picked a method yet: no transaction at Midtrans
    let p = env::payment(
        &reference,
        "midtrans",
        AMOUNT,
        Some(session.provider_reference),
    );
    assert_eq!(gw.status(&p).await, Ok(GatewayStatus::NotFound));
    // and a Snap page cannot be expired: it stays payable until its own expiry
    let err = gw.cancel_checkout(&p).await.unwrap_err();
    assert!(
        matches!(&err, GatewayError::Rejected(m) if m.starts_with("404"))
            || matches!(err, GatewayError::Http { status: 404, .. }),
        "{err}"
    );
    assert!(!err.may_have_succeeded());
}

#[tokio::test]
async fn a_bank_transfer_is_pending_then_expired_on_request() {
    live_or_skip!();
    let gw = env::midtrans();
    let reference = env::reference();
    charge_bank_transfer(&reference).await;

    let p = env::payment(&reference, "midtrans", AMOUNT, None);
    assert_eq!(
        gw.status(&p).await,
        Ok(GatewayStatus::Known(PaymentStatus::Pending))
    );
    // the amount is checked against ours
    let wrong = env::payment(&reference, "midtrans", AMOUNT + 1, None);
    assert_eq!(
        gw.status(&wrong).await,
        Err(GatewayError::AmountMismatch {
            expected: AMOUNT + 1,
            reported: AMOUNT
        })
    );

    gw.cancel_checkout(&p)
        .await
        .expect("expire a pending transaction");
    assert_eq!(
        gw.status(&p).await,
        Ok(GatewayStatus::Known(PaymentStatus::Expired))
    );
    // expiring again: accepted or refused (gateways differ), but never un-expires it
    if let Err(again) = gw.cancel_checkout(&p).await {
        assert!(!again.may_have_succeeded(), "{again}");
    }
    assert_eq!(
        gw.status(&p).await,
        Ok(GatewayStatus::Known(PaymentStatus::Expired))
    );
}

#[tokio::test]
async fn a_wrong_key_is_refused_and_never_falls_back() {
    live_or_skip!();
    let gw = env::midtrans_with(&MidtransConfig::new(
        "SB-Mid-server-mild-pay-live-test-WRONG",
    ));
    let err = gw
        .create_checkout(&checkout(&env::reference()))
        .await
        .unwrap_err();
    assert!(
        matches!(err, GatewayError::Http { status: 401, .. }),
        "{err}"
    );
    assert!(
        !err.allows_fallback(),
        "a refused key must not fall back to another gateway"
    );
}
