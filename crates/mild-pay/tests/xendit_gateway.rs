//! XenditGateway against a wiremock server serving fixtures
//! (tests/fixtures/xendit). No real Xendit account is involved.

use chrono::Utc;
use mild_pay::entity::payment::{self, PaymentKind, PaymentStatus};
use mild_pay::gateway::{CheckoutRequest, Gateway, GatewayError, GatewayStatus};
use mild_pay::xendit::{XenditConfig, XenditGateway};
use serde_json::{Value, json};
use wiremock::matchers::{any, body_partial_json, header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const SECRET: &str = "xnd_development_TEST_ONLY_KEY";
/// From coreutils: printf '%s' 'xnd_development_TEST_ONLY_KEY:' | base64
const BASIC_AUTH: &str = "Basic eG5kX2RldmVsb3BtZW50X1RFU1RfT05MWV9LRVk6";
const ORDER: &str = "PAY-20261121-7F3K8Q";
const INVOICE: &str = "6745a1b2c3d4e5f601234567";

fn fixture(name: &str) -> Value {
    let text = match name {
        "created" => include_str!("fixtures/xendit/invoice_created.json"),
        "paid" => include_str!("fixtures/xendit/invoice_paid.json"),
        "settled" => include_str!("fixtures/xendit/invoice_settled.json"),
        "expired" => include_str!("fixtures/xendit/invoice_expired.json"),
        "not_found" => include_str!("fixtures/xendit/invoice_not_found.json"),
        other => panic!("no fixture {other}"),
    };
    serde_json::from_str(text).unwrap()
}

fn json_body(status: u16, v: &Value) -> ResponseTemplate {
    ResponseTemplate::new(status).set_body_raw(v.to_string(), "application/json")
}

fn gateway(server: &MockServer) -> XenditGateway {
    XenditGateway::new(&XenditConfig::new(SECRET, "unused"), &server.uri()).unwrap()
}

/// Requests without the right Basic auth get 401, like the real API.
async fn refuse_others(server: &MockServer) {
    Mock::given(any())
        .respond_with(ResponseTemplate::new(401).set_body_raw(
            r#"{"error_code":"INVALID_API_KEY","message":"API key is not authorized for this API service"}"#,
            "application/json",
        ))
        .with_priority(10)
        .mount(server)
        .await;
}

fn model(provider_reference: Option<&str>) -> payment::Model {
    let now = Utc::now();
    payment::Model {
        id: 1,
        reference: ORDER.into(),
        payable_type: "subscription".into(),
        payable_id: 1,
        kind: PaymentKind::Gateway,
        provider: Some("xendit".into()),
        method: None,
        amount: 150_000,
        status: PaymentStatus::Pending,
        expires_at: None,
        verified_by: None,
        organization_id: 1,
        unit_id: None,
        created_at: now,
        updated_at: now,
        provider_reference: provider_reference.map(str::to_owned),
        checkout_url: None,
        status_cause_kind: None,
        status_cause_id: None,
    }
}

fn checkout_request() -> CheckoutRequest {
    CheckoutRequest {
        reference: ORDER.into(),
        amount: 150_000,
        description: "Subscription Pro, 1 month".into(),
        payer_email: Some("owner@example.test".into()),
        success_url: Some("https://mild.test/paid".into()),
        failure_url: Some("https://mild.test/failed".into()),
        expires_at: Utc::now() + chrono::Duration::minutes(30),
    }
}

#[tokio::test]
async fn invoice_creation_request_and_response() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v2/invoices"))
        .and(header("authorization", BASIC_AUTH))
        .and(body_partial_json(json!({
            "external_id": ORDER,
            "amount": 150000,
            "currency": "IDR",
            "description": "Subscription Pro, 1 month",
            "payer_email": "owner@example.test",
            "success_redirect_url": "https://mild.test/paid",
            "failure_redirect_url": "https://mild.test/failed"
        })))
        .respond_with(json_body(200, &fixture("created")))
        .expect(1)
        .mount(&server)
        .await;
    refuse_others(&server).await;

    let session = gateway(&server)
        .create_checkout(&checkout_request())
        .await
        .unwrap();
    assert_eq!(session.provider_reference, INVOICE);
    assert_eq!(
        session.redirect_url,
        format!("https://checkout-staging.xendit.co/web/{INVOICE}")
    );

    // invoice_duration is the time left, in seconds (30 minutes here)
    let sent: Value =
        serde_json::from_slice(&server.received_requests().await.unwrap()[0].body).unwrap();
    let secs = sent["invoice_duration"].as_i64().unwrap();
    assert!((1790..=1800).contains(&secs), "{secs}");
}

#[tokio::test]
async fn invoice_creation_errors() {
    // 4xx: our request was refused; never a fallback
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(json_body(
            400,
            &json!({"error_code":"DUPLICATE_ERROR","message":"external_id already used"}),
        ))
        .mount(&server)
        .await;
    let err = gateway(&server)
        .create_checkout(&checkout_request())
        .await
        .unwrap_err();
    assert!(
        matches!(&err, GatewayError::Http { status: 400, message } if message.contains("DUPLICATE_ERROR")),
        "{err:?}"
    );
    assert!(!err.allows_fallback());

    // wrong key -> 401, not a fallback either
    let server = MockServer::start().await;
    refuse_others(&server).await;
    let wrong = XenditGateway::new(
        &XenditConfig::new("xnd_development_WRONG", "t"),
        &server.uri(),
    )
    .unwrap();
    let err = wrong
        .create_checkout(&checkout_request())
        .await
        .unwrap_err();
    assert!(matches!(err, GatewayError::Http { status: 401, .. }) && !err.allows_fallback());

    // 5xx and unreachable: fallback allowed
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(502))
        .mount(&server)
        .await;
    let err = gateway(&server)
        .create_checkout(&checkout_request())
        .await
        .unwrap_err();
    assert!(err.allows_fallback(), "{err:?}");
    let down = XenditGateway::new(&XenditConfig::new(SECRET, "t"), "http://127.0.0.1:9").unwrap();
    let err = down.create_checkout(&checkout_request()).await.unwrap_err();
    assert!(matches!(err, GatewayError::Transport(_)) && err.allows_fallback());

    // a response for another order is not accepted
    let server = MockServer::start().await;
    let mut other = fixture("created");
    other["external_id"] = "PAY-20261121-AAAAAA".into();
    Mock::given(method("POST"))
        .respond_with(json_body(200, &other))
        .mount(&server)
        .await;
    let err = gateway(&server)
        .create_checkout(&checkout_request())
        .await
        .unwrap_err();
    assert!(matches!(err, GatewayError::InvalidResponse(_)));
}

#[tokio::test]
async fn invoice_status_by_id() {
    let cases = [
        ("created", GatewayStatus::Known(PaymentStatus::Pending)),
        ("paid", GatewayStatus::Known(PaymentStatus::Paid)),
        ("settled", GatewayStatus::Known(PaymentStatus::Paid)),
        ("expired", GatewayStatus::Known(PaymentStatus::Expired)),
    ];
    for (name, expected) in cases {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(format!("/v2/invoices/{INVOICE}")))
            .and(header("authorization", BASIC_AUTH))
            .respond_with(json_body(200, &fixture(name)))
            .mount(&server)
            .await;
        refuse_others(&server).await;
        assert_eq!(
            gateway(&server).status(&model(Some(INVOICE))).await,
            Ok(expected),
            "{name}"
        );
    }

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(json_body(404, &fixture("not_found")))
        .mount(&server)
        .await;
    assert_eq!(
        gateway(&server).status(&model(Some(INVOICE))).await,
        Ok(GatewayStatus::NotFound)
    );
}

#[tokio::test]
async fn invoice_status_by_external_id_prefers_a_paid_invoice() {
    let server = MockServer::start().await;
    let mut expired_newer = fixture("expired");
    expired_newer["id"] = "newer".into();
    expired_newer["created"] = "2026-11-21T11:00:00.000Z".into();
    Mock::given(method("GET"))
        .and(path("/v2/invoices"))
        .and(query_param("external_id", ORDER))
        .and(header("authorization", BASIC_AUTH))
        .respond_with(json_body(200, &json!([fixture("paid"), expired_newer])))
        .mount(&server)
        .await;
    refuse_others(&server).await;
    assert_eq!(
        gateway(&server).status(&model(None)).await,
        Ok(GatewayStatus::Known(PaymentStatus::Paid))
    );

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v2/invoices"))
        .respond_with(json_body(200, &json!([])))
        .mount(&server)
        .await;
    assert_eq!(
        gateway(&server).status(&model(None)).await,
        Ok(GatewayStatus::NotFound)
    );
}

#[tokio::test]
async fn invoice_status_rejects_answers_that_do_not_fit_the_payment() {
    let p = model(Some(INVOICE));
    let serve = |v: Value| async move {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(json_body(200, &v))
            .mount(&server)
            .await;
        server
    };

    let mut v = fixture("paid");
    v["amount"] = 15000.into();
    let s = serve(v).await;
    assert_eq!(
        gateway(&s).status(&p).await,
        Err(GatewayError::AmountMismatch {
            expected: 150_000,
            reported: 15_000
        })
    );

    let mut v = fixture("paid");
    v["amount"] = json!(150000.5);
    let s = serve(v).await;
    assert!(matches!(
        gateway(&s).status(&p).await,
        Err(GatewayError::InvalidResponse(_))
    ));

    let mut v = fixture("paid");
    v["amount"] = json!(150000.0); // whole, written as a float: fine
    let s = serve(v).await;
    assert_eq!(
        gateway(&s).status(&p).await,
        Ok(GatewayStatus::Known(PaymentStatus::Paid))
    );

    let mut v = fixture("paid");
    v["currency"] = "PHP".into();
    let s = serve(v).await;
    assert!(matches!(
        gateway(&s).status(&p).await,
        Err(GatewayError::InvalidResponse(_))
    ));

    let mut v = fixture("paid");
    v["external_id"] = "PAY-20261121-AAAAAA".into();
    let s = serve(v).await;
    assert!(matches!(
        gateway(&s).status(&p).await,
        Err(GatewayError::InvalidResponse(_))
    ));

    let mut v = fixture("paid");
    v["status"] = "SOMETHING_NEW".into();
    let s = serve(v).await;
    assert_eq!(
        gateway(&s).status(&p).await,
        Ok(GatewayStatus::Unrecognized("SOMETHING_NEW".into()))
    );
}

fn refund_fixture(name: &str) -> Value {
    let text = match name {
        "succeeded" => include_str!("fixtures/xendit/refund_succeeded.json"),
        "pending" => include_str!("fixtures/xendit/refund_pending.json"),
        "failed" => include_str!("fixtures/xendit/refund_failed.json"),
        other => panic!("no fixture {other}"),
    };
    serde_json::from_str(text).unwrap()
}

fn refund_request() -> mild_pay::gateway::RefundRequest {
    mild_pay::gateway::RefundRequest {
        refund_key: "RFD-0123456789ABCDEF".into(),
        amount: 50_000,
        reason: "one item returned".into(),
    }
}

#[tokio::test]
async fn xendit_refund() {
    use mild_pay::gateway::{RefundResult, RefundState};
    let p = model(Some(INVOICE));
    for (name, expected) in [
        ("succeeded", Ok(RefundState::Succeeded)),
        ("pending", Ok(RefundState::Pending)),
        ("failed", Err(())),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/refunds"))
            .and(header("authorization", BASIC_AUTH))
            .and(header("idempotency-key", "RFD-0123456789ABCDEF"))
            .and(body_partial_json(json!({
                "invoice_id": INVOICE,
                "reference_id": "RFD-0123456789ABCDEF",
                "amount": 50000,
                "currency": "IDR",
                "metadata": { "note": "one item returned" }
            })))
            .respond_with(json_body(200, &refund_fixture(name)))
            .mount(&server)
            .await;
        refuse_others(&server).await;
        let got = gateway(&server).refund(&p, &refund_request()).await;
        match expected {
            Ok(state) => assert_eq!(
                got,
                Ok(RefundResult {
                    provider_refund_id: "rfd-6745b2c3d4e5f60123456789".into(),
                    state
                }),
                "{name}"
            ),
            Err(()) => {
                let err = got.unwrap_err();
                assert!(
                    matches!(&err, GatewayError::Rejected(c) if c == "INSUFFICIENT_BALANCE"),
                    "{err:?}"
                );
                assert!(!err.may_have_succeeded());
            }
        }
    }

    // 4xx is definite; 5xx may have gone through
    for (status, maybe) in [(400, false), (500, true)] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(status))
            .mount(&server)
            .await;
        let err = gateway(&server)
            .refund(&p, &refund_request())
            .await
            .unwrap_err();
        assert_eq!(err.may_have_succeeded(), maybe, "{status}");
    }
}

#[tokio::test]
async fn xendit_cancel_checkout() {
    let p = model(Some(INVOICE));
    let serve = |status: u16, body: Value| async move {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(format!("/invoices/{INVOICE}/expire!")))
            .and(header("authorization", BASIC_AUTH))
            .respond_with(json_body(status, &body))
            .mount(&server)
            .await;
        refuse_others(&server).await;
        server
    };
    let s = serve(200, fixture("expired")).await;
    assert_eq!(gateway(&s).cancel_checkout(&p).await, Ok(()));

    let s = serve(200, fixture("paid")).await;
    assert!(matches!(
        gateway(&s).cancel_checkout(&p).await,
        Err(GatewayError::Rejected(_))
    ));

    let s = serve(404, fixture("not_found")).await;
    let err = gateway(&s).cancel_checkout(&p).await.unwrap_err();
    assert!(matches!(err, GatewayError::Http { status: 404, .. }) && !err.allows_fallback());
}
