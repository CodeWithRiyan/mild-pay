//! MidtransGateway against a wiremock server serving fixture responses
//! (tests/fixtures/midtrans). No real Midtrans account is involved.

mod common;

use std::time::Duration;

use chrono::Utc;
use common::test_db;
use mild_pay::entity::payment::{self, PaymentKind, PaymentStatus};
use mild_pay::gateway::{Gateway, GatewayError, GatewayStatus, Gateways};
use mild_pay::midtrans::{MidtransConfig, MidtransGateway, signature};
use mild_pay::reconcile::{ReconcileConfig, Reconciler, RunOutcome};
use mild_pay::reference;
use mild_pay::webhook::{WebhookState, router};
use sea_orm::{ActiveModelTrait, DatabaseConnection, EntityTrait, Set};
use serde_json::Value;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const SERVER_KEY: &str = "SB-Mid-server-TEST_ONLY_KEY";
/// From coreutils: printf '%s' 'SB-Mid-server-TEST_ONLY_KEY:' | base64
const BASIC_AUTH: &str = "Basic U0ItTWlkLXNlcnZlci1URVNUX09OTFlfS0VZOg==";
const ORDER: &str = "PAY-20261121-7F3K8Q";

fn fixture(name: &str) -> Value {
    let text = match name {
        "settlement" => include_str!("fixtures/midtrans/status_settlement.json"),
        "pending" => include_str!("fixtures/midtrans/status_pending.json"),
        "expire" => include_str!("fixtures/midtrans/status_expire.json"),
        "capture_challenge" => include_str!("fixtures/midtrans/status_capture_challenge.json"),
        "refund" => include_str!("fixtures/midtrans/status_refund.json"),
        "not_found" => include_str!("fixtures/midtrans/status_not_found.json"),
        other => panic!("no fixture {other}"),
    };
    serde_json::from_str(text).unwrap()
}

fn fixture_for(name: &str, order_id: &str) -> Value {
    let mut v = fixture(name);
    if v.get("order_id").is_some() {
        v["order_id"] = order_id.into();
    }
    v
}

/// An unsaved payment row (the adapter only reads it).
fn model(reference: &str, amount: i64) -> payment::Model {
    let now = Utc::now();
    payment::Model {
        id: 1,
        reference: reference.to_owned(),
        payable_type: "subscription".into(),
        payable_id: 1,
        kind: PaymentKind::Gateway,
        provider: Some("midtrans".into()),
        method: None,
        amount,
        status: PaymentStatus::Pending,
        expires_at: None,
        verified_by: None,
        organization_id: 1,
        unit_id: None,
        created_at: now,
        updated_at: now,
        provider_reference: None,
        checkout_url: None,
        status_cause_kind: None,
        status_cause_id: None,
    }
}

async fn serve(order_id: &str, response: ResponseTemplate) -> (MockServer, MidtransGateway) {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("/v2/{order_id}/status")))
        .and(header("authorization", BASIC_AUTH))
        .respond_with(response)
        .mount(&server)
        .await;
    // anything else (e.g. a wrong server key) is refused, like the real API does
    Mock::given(wiremock::matchers::any())
        .respond_with(ResponseTemplate::new(401))
        .with_priority(10)
        .mount(&server)
        .await;
    let gw = MidtransGateway::new(
        &MidtransConfig::new(SERVER_KEY),
        &server.uri(),
        &server.uri(),
    )
    .unwrap();
    (server, gw)
}

fn json(v: &Value) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(v.to_string(), "application/json")
}

#[tokio::test]
async fn fixtures_map_to_payment_statuses() {
    let cases = [
        ("settlement", GatewayStatus::Known(PaymentStatus::Paid)),
        ("pending", GatewayStatus::Known(PaymentStatus::Pending)),
        ("expire", GatewayStatus::Known(PaymentStatus::Expired)),
        (
            "capture_challenge",
            GatewayStatus::Known(PaymentStatus::Pending),
        ),
        ("refund", GatewayStatus::Known(PaymentStatus::Refunded)),
        ("not_found", GatewayStatus::NotFound),
    ];
    for (name, expected) in cases {
        // the mock only answers with the right path and Basic auth header
        let (_server, gw) = serve(ORDER, json(&fixture(name))).await;
        assert_eq!(
            gw.status(&model(ORDER, 150_000)).await,
            Ok(expected),
            "{name}"
        );
    }
}

#[tokio::test]
async fn bad_answers_are_errors_not_status_changes() {
    let p = model(ORDER, 150_000);

    let (_s, gw) = serve(ORDER, ResponseTemplate::new(404)).await;
    assert_eq!(gw.status(&p).await, Ok(GatewayStatus::NotFound));

    let (_s, gw) = serve(ORDER, ResponseTemplate::new(500)).await;
    assert_eq!(gw.status(&p).await, Err(GatewayError::http(500)));

    let (_s, gw) = serve(
        ORDER,
        ResponseTemplate::new(200).set_body_raw("<html>", "text/html"),
    )
    .await;
    assert!(matches!(
        gw.status(&p).await,
        Err(GatewayError::InvalidResponse(_))
    ));

    // another order's answer
    let (_s, gw) = serve(
        ORDER,
        json(&fixture_for("settlement", "PAY-20261121-AAAAAA")),
    )
    .await;
    assert!(matches!(
        gw.status(&p).await,
        Err(GatewayError::InvalidResponse(_))
    ));

    // different amount than we charged
    let mut v = fixture("settlement");
    v["gross_amount"] = "15000.00".into();
    let (_s, gw) = serve(ORDER, json(&v)).await;
    assert_eq!(
        gw.status(&p).await,
        Err(GatewayError::AmountMismatch {
            expected: 150_000,
            reported: 15_000
        })
    );

    // not a whole Rupiah amount
    v["gross_amount"] = "150000.50".into();
    let (_s, gw) = serve(ORDER, json(&v)).await;
    assert!(matches!(
        gw.status(&p).await,
        Err(GatewayError::InvalidResponse(_))
    ));

    // wrong server key: refused, reported as an error (not as "not found")
    let (_s, _ok) = serve(ORDER, json(&fixture("settlement"))).await;
    let wrong = MidtransGateway::new(
        &MidtransConfig::new("SB-Mid-server-WRONG"),
        &_s.uri(),
        &_s.uri(),
    )
    .unwrap();
    assert_eq!(wrong.status(&p).await, Err(GatewayError::http(401)));

    // unreachable gateway
    let gw = MidtransGateway::new(
        &MidtransConfig::new(SERVER_KEY),
        "http://127.0.0.1:9",
        "http://127.0.0.1:9",
    )
    .unwrap();
    assert!(matches!(
        gw.status(&p).await,
        Err(GatewayError::Transport(_))
    ));
}

async fn stale_midtrans_payment(db: &DatabaseConnection) -> payment::Model {
    let created = Utc::now() - chrono::Duration::minutes(15);
    payment::ActiveModel {
        reference: Set(reference::generate()),
        payable_type: Set("subscription".into()),
        payable_id: Set(1),
        kind: Set(PaymentKind::Gateway),
        provider: Set(Some("midtrans".into())),
        amount: Set(150_000),
        organization_id: Set(1),
        created_at: Set(created),
        updated_at: Set(created),
        status_cause_kind: Set(Some("MANUAL".into())),
        status_cause_id: Set(Some(1)),
        ..Default::default()
    }
    .insert(db)
    .await
    .unwrap()
}

/// End to end: the settlement webhook was lost; the next reconcile run asks
/// Midtrans (fixture) and settles the payment. When the webhook finally
/// arrives it changes nothing.
#[tokio::test]
async fn dropped_midtrans_webhook_is_settled_by_reconcile_and_late_webhook_changes_nothing() {
    let db = test_db().await;
    let p = stale_midtrans_payment(&db).await;
    let (_server, gw) = serve(&p.reference, json(&fixture_for("settlement", &p.reference))).await;

    let gw_for_webhook = gw.clone();

    let r = Reconciler::new(
        db.clone(),
        Gateways::new().with(gw),
        ReconcileConfig::default(),
    );
    let RunOutcome::Completed(report) = r.run_once().await.unwrap() else {
        panic!("skipped")
    };
    assert_eq!(
        (
            report.payments_checked,
            report.payments_changed,
            report.errors
        ),
        (1, 1, 0)
    );
    let settled = payment::Entity::find_by_id(p.id)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(settled.status, PaymentStatus::Paid);

    // the lost webhook shows up late
    let app = router(WebhookState {
        db: db.clone(),
        gateways: Gateways::new().with(gw_for_webhook),
        midtrans: Some(MidtransConfig::new(SERVER_KEY)),
        xendit: None,
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "http://{}/webhooks/midtrans",
        listener.local_addr().unwrap()
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut note = fixture_for("settlement", &p.reference);
    note["signature_key"] = signature(&p.reference, "200", "150000.00", SERVER_KEY).into();
    let res = reqwest::Client::new()
        .post(&url)
        .header("content-type", "application/json")
        .body(note.to_string())
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status().as_u16(), 200);
    assert!(res.text().await.unwrap().contains("unchanged"));
    assert_eq!(
        payment::Entity::find_by_id(p.id)
            .one(&db)
            .await
            .unwrap()
            .unwrap(),
        settled
    );
}

fn checkout_request(reference: &str) -> mild_pay::gateway::CheckoutRequest {
    mild_pay::gateway::CheckoutRequest {
        reference: reference.to_owned(),
        amount: 150_000,
        description: "Subscription Pro, 1 month".into(),
        payer_email: Some("owner@example.test".into()),
        success_url: Some("https://mild.test/paid".into()),
        failure_url: Some("https://mild.test/failed".into()),
        expires_at: Utc::now() + chrono::Duration::minutes(30),
    }
}

#[tokio::test]
async fn snap_checkout_request_and_response() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/snap/v1/transactions"))
        .and(header("authorization", BASIC_AUTH))
        .and(wiremock::matchers::body_partial_json(serde_json::json!({
            "transaction_details": { "order_id": ORDER, "gross_amount": 150000 },
            "customer_details": { "email": "owner@example.test" },
            "callbacks": { "finish": "https://mild.test/paid" },
            "expiry": { "unit": "minutes", "duration": 30 }
        })))
        .respond_with(ResponseTemplate::new(201).set_body_raw(
            r#"{"token":"66e4fa55-fdac-4ef9-91b5-733b97d1b862","redirect_url":"https://app.sandbox.midtrans.com/snap/v4/redirection/66e4fa55-fdac-4ef9-91b5-733b97d1b862"}"#,
            "application/json",
        ))
        .expect(1)
        .mount(&server)
        .await;
    let gw = MidtransGateway::new(
        &MidtransConfig::new(SERVER_KEY),
        &server.uri(),
        &server.uri(),
    )
    .unwrap();

    let session = gw.create_checkout(&checkout_request(ORDER)).await.unwrap();
    assert_eq!(
        session.provider_reference,
        "66e4fa55-fdac-4ef9-91b5-733b97d1b862"
    );
    assert!(
        session
            .redirect_url
            .starts_with("https://app.sandbox.midtrans.com/snap/")
    );
}

#[tokio::test]
async fn snap_errors_keep_status_and_message() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/snap/v1/transactions"))
        .respond_with(ResponseTemplate::new(400).set_body_raw(
            r#"{"error_messages":["transaction_details.order_id sudah digunakan"]}"#,
            "application/json",
        ))
        .mount(&server)
        .await;
    let gw = MidtransGateway::new(
        &MidtransConfig::new(SERVER_KEY),
        &server.uri(),
        &server.uri(),
    )
    .unwrap();
    let err = gw
        .create_checkout(&checkout_request(ORDER))
        .await
        .unwrap_err();
    assert!(
        matches!(&err, GatewayError::Http { status: 400, message } if message.contains("sudah digunakan")),
        "{err:?}"
    );
    assert!(!err.allows_fallback(), "4xx never falls back");

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;
    let gw = MidtransGateway::new(
        &MidtransConfig::new(SERVER_KEY),
        &server.uri(),
        &server.uri(),
    )
    .unwrap();
    let err = gw
        .create_checkout(&checkout_request(ORDER))
        .await
        .unwrap_err();
    assert_eq!(err, GatewayError::http(503));
    assert!(err.allows_fallback());

    let gw = MidtransGateway::new(
        &MidtransConfig::new(SERVER_KEY),
        "http://127.0.0.1:9",
        "http://127.0.0.1:9",
    )
    .unwrap();
    let err = gw
        .create_checkout(&checkout_request(ORDER))
        .await
        .unwrap_err();
    assert!(
        matches!(err, GatewayError::Transport(_)) && err.allows_fallback(),
        "{err:?}"
    );
}

fn refund_request(amount: i64) -> mild_pay::gateway::RefundRequest {
    mild_pay::gateway::RefundRequest {
        refund_key: "RFD-0123456789ABCDEF".into(),
        amount,
        reason: "one item returned".into(),
    }
}

async fn refund_server(response: ResponseTemplate) -> (MockServer, MidtransGateway) {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(format!("/v2/{ORDER}/refund")))
        .and(header("authorization", BASIC_AUTH))
        .and(wiremock::matchers::body_json(serde_json::json!({
            "refund_key": "RFD-0123456789ABCDEF",
            "amount": 50000,
            "reason": "one item returned"
        })))
        .respond_with(response)
        .mount(&server)
        .await;
    let gw = MidtransGateway::new(
        &MidtransConfig::new(SERVER_KEY),
        &server.uri(),
        &server.uri(),
    )
    .unwrap();
    (server, gw)
}

fn raw(name: &str) -> &'static str {
    match name {
        "refund_success" => include_str!("fixtures/midtrans/refund_success.json"),
        "refund_denied" => include_str!("fixtures/midtrans/refund_denied.json"),
        other => panic!("no fixture {other}"),
    }
}

#[tokio::test]
async fn midtrans_refund() {
    use mild_pay::gateway::{RefundResult, RefundState};
    let p = model(ORDER, 150_000);

    let (_s, gw) = refund_server(
        ResponseTemplate::new(200).set_body_raw(raw("refund_success"), "application/json"),
    )
    .await;
    assert_eq!(
        gw.refund(&p, &refund_request(50_000)).await,
        Ok(RefundResult {
            provider_refund_id: "4711".into(),
            state: RefundState::Succeeded
        })
    );

    // refused with HTTP 200 + status_code 412: definite, nothing refunded
    let (_s, gw) = refund_server(
        ResponseTemplate::new(200).set_body_raw(raw("refund_denied"), "application/json"),
    )
    .await;
    let err = gw.refund(&p, &refund_request(50_000)).await.unwrap_err();
    assert!(
        matches!(&err, GatewayError::Rejected(m) if m.contains("412")),
        "{err:?}"
    );
    assert!(!err.may_have_succeeded());

    // 5xx: maybe refunded, keep it reserved
    let (_s, gw) = refund_server(ResponseTemplate::new(503)).await;
    let err = gw.refund(&p, &refund_request(50_000)).await.unwrap_err();
    assert!(err.may_have_succeeded(), "{err:?}");

    // the gateway reports a different amount
    let mut v: serde_json::Value = serde_json::from_str(raw("refund_success")).unwrap();
    v["refund_amount"] = "5000.00".into();
    let (_s, gw) = refund_server(json(&v)).await;
    assert_eq!(
        gw.refund(&p, &refund_request(50_000)).await,
        Err(GatewayError::AmountMismatch {
            expected: 50_000,
            reported: 5_000
        })
    );
}

#[tokio::test]
async fn midtrans_cancel_checkout() {
    let p = model(ORDER, 150_000);
    let serve = |body: &'static str| async move {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(format!("/v2/{ORDER}/expire")))
            .and(header("authorization", BASIC_AUTH))
            .respond_with(ResponseTemplate::new(200).set_body_raw(body, "application/json"))
            .mount(&server)
            .await;
        let gw = MidtransGateway::new(
            &MidtransConfig::new(SERVER_KEY),
            &server.uri(),
            &server.uri(),
        )
        .unwrap();
        (server, gw)
    };
    let (_s, gw) = serve(r#"{"status_code":"407","status_message":"Success, transaction is expired","transaction_status":"expire"}"#).await;
    assert_eq!(gw.cancel_checkout(&p).await, Ok(()));

    // the customer has not picked a method yet: the Snap page cannot be revoked
    let (_s, gw) =
        serve(r#"{"status_code":"404","status_message":"Transaction doesn't exist."}"#).await;
    let err = gw.cancel_checkout(&p).await.unwrap_err();
    assert!(
        matches!(&err, GatewayError::Rejected(m) if m.contains("404")),
        "{err:?}"
    );

    // already settled
    let (_s, gw) = serve(r#"{"status_code":"412","status_message":"Merchant cannot modify the status of the transaction"}"#).await;
    assert!(matches!(
        gw.cancel_checkout(&p).await,
        Err(GatewayError::Rejected(_))
    ));
}
