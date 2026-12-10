//! Xendit test mode: invoice checkout, status by id and by reference, expire,
//! and auth errors.

use chrono::Utc;
use mild_pay::gateway::{CheckoutRequest, Gateway, GatewayError, GatewayStatus};
use mild_pay::status::PaymentStatus;
use mild_pay::xendit::XenditConfig;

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

#[tokio::test]
async fn an_invoice_is_pending_then_expired_on_request() {
    live_or_skip!();
    let gw = env::xendit();
    let reference = env::reference();
    let session = gw
        .create_checkout(&checkout(&reference))
        .await
        .expect("invoice");
    assert!(
        session.redirect_url.starts_with("https://"),
        "{}",
        session.redirect_url
    );
    assert!(!session.provider_reference.is_empty());

    // by invoice id, and by our reference when the id is not known
    let by_id = env::payment(
        &reference,
        "xendit",
        AMOUNT,
        Some(session.provider_reference.clone()),
    );
    let by_ref = env::payment(&reference, "xendit", AMOUNT, None);
    assert_eq!(
        gw.status(&by_id).await,
        Ok(GatewayStatus::Known(PaymentStatus::Pending))
    );
    assert_eq!(
        gw.status(&by_ref).await,
        Ok(GatewayStatus::Known(PaymentStatus::Pending))
    );
    // the amount is checked against ours
    let wrong = env::payment(
        &reference,
        "xendit",
        AMOUNT + 1,
        Some(session.provider_reference.clone()),
    );
    assert_eq!(
        gw.status(&wrong).await,
        Err(GatewayError::AmountMismatch {
            expected: AMOUNT + 1,
            reported: AMOUNT
        })
    );

    gw.cancel_checkout(&by_id)
        .await
        .expect("expire the invoice");
    assert_eq!(
        gw.status(&by_id).await,
        Ok(GatewayStatus::Known(PaymentStatus::Expired))
    );
    // expiring again: accepted or refused (gateways differ), but never un-expires it
    if let Err(again) = gw.cancel_checkout(&by_id).await {
        assert!(!again.may_have_succeeded(), "{again}");
    }
    assert_eq!(
        gw.status(&by_id).await,
        Ok(GatewayStatus::Known(PaymentStatus::Expired))
    );
}

#[tokio::test]
async fn an_unknown_invoice_is_not_found() {
    live_or_skip!();
    let gw = env::xendit();
    let p = env::payment(&env::reference(), "xendit", AMOUNT, None);
    assert_eq!(gw.status(&p).await, Ok(GatewayStatus::NotFound));
}

#[tokio::test]
async fn a_wrong_key_is_refused_and_never_falls_back() {
    live_or_skip!();
    let gw = env::xendit_with(&XenditConfig::new(
        "xnd_development_mildpaylivetestWRONG",
        "unused",
    ));
    let err = gw
        .create_checkout(&checkout(&env::reference()))
        .await
        .unwrap_err();
    assert!(
        matches!(err, GatewayError::Http { status: 401, .. }),
        "{err}"
    );
    assert!(!err.allows_fallback());
}
