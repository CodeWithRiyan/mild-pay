//! POST /webhooks/xendit end to end: x-callback-token check, then the gateway's
//! status (single source of truth) through the same state machine.

mod common;

use common::mock_gateway::MockGateway;
use common::test_db;
use mild_pay::entity::payment::{self, PaymentKind, PaymentStatus};
use mild_pay::entity::webhook_event;
use mild_pay::gateway::Gateways;
use mild_pay::reference;
use mild_pay::webhook::{WebhookState, router};
use mild_pay::xendit::{XenditConfig, XenditGateway};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, EntityTrait, PaginatorTrait, QueryFilter,
    Set,
};
use serde_json::Value;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const TOKEN: &str = "xnd-callback-TEST_ONLY_TOKEN";

struct App {
    db: DatabaseConnection,
    url: String,
    http: reqwest::Client,
}

async fn start(db: DatabaseConnection, gateways: Gateways) -> App {
    let app = router(WebhookState {
        db: db.clone(),
        gateways,
        midtrans: None,
        xendit: Some(XenditConfig::new("xnd_development_TEST_ONLY_KEY", TOKEN)),
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/webhooks/xendit", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    App {
        db,
        url,
        http: reqwest::Client::new(),
    }
}

impl App {
    async fn post(&self, token: Option<&str>, body: &Value) -> (u16, String) {
        let mut req = self
            .http
            .post(&self.url)
            .header("content-type", "application/json")
            .body(body.to_string());
        if let Some(t) = token {
            req = req.header("x-callback-token", t);
        }
        let res = req.send().await.unwrap();
        (res.status().as_u16(), res.text().await.unwrap())
    }

    async fn snapshot(&self, p: &payment::Model) -> (payment::Model, u64) {
        let row = payment::Entity::find_by_id(p.id)
            .one(&self.db)
            .await
            .unwrap()
            .unwrap();
        let events = webhook_event::Entity::find()
            .filter(webhook_event::Column::Reference.eq(&p.reference))
            .count(&self.db)
            .await
            .unwrap();
        (row, events)
    }
}

async fn payment(db: &DatabaseConnection, kind: PaymentKind, provider: &str) -> payment::Model {
    let (provider, verified_by) = match kind {
        PaymentKind::Gateway => (Some(provider.to_owned()), None),
        PaymentKind::Manual => (None, Some(1)),
    };
    payment::ActiveModel {
        reference: Set(reference::generate()),
        payable_type: Set("subscription".into()),
        payable_id: Set(1),
        kind: Set(kind),
        provider: Set(provider),
        amount: Set(150_000),
        verified_by: Set(verified_by),
        method: Set((kind == PaymentKind::Manual).then(|| "CASH".to_owned())),
        organization_id: Set(1),
        provider_reference: Set(Some("6745a1b2c3d4e5f601234567".into())),
        status_cause_kind: Set(Some("MANUAL".into())),
        status_cause_id: Set(Some(1)),
        ..Default::default()
    }
    .insert(db)
    .await
    .unwrap()
}

/// The fixture callback, for `reference`, claiming `status`.
fn callback(reference: &str, status: &str) -> Value {
    let mut v: Value =
        serde_json::from_str(include_str!("fixtures/xendit/callback_paid.json")).unwrap();
    v["external_id"] = reference.into();
    v["status"] = status.into();
    // every invoice has its own id; keep the fixture's for the fixture order
    if reference != "PAY-20261121-7F3K8Q" {
        v["id"] = format!("inv-{reference}").into();
    }
    v
}

fn label(body: &str) -> String {
    let v: Value = serde_json::from_str(body).unwrap();
    v["status"]
        .as_str()
        .or(v["error"].as_str())
        .unwrap_or_default()
        .to_owned()
}

#[tokio::test]
async fn callback_token_is_required_and_checked() {
    let db = test_db().await;
    let gw = MockGateway::for_provider("xendit");
    let app = start(db.clone(), Gateways::new().with(gw.clone())).await;
    let p = payment(&db, PaymentKind::Gateway, "xendit").await;
    gw.known(&p.reference, PaymentStatus::Paid);
    let before = app.snapshot(&p).await;
    let body = callback(&p.reference, "PAID");

    for token in [
        None,
        Some(""),
        Some("wrong"),
        Some(&TOKEN[..TOKEN.len() - 1]),
        Some("XND-CALLBACK-TEST_ONLY_TOKEN"),
    ] {
        let (code, resp) = app.post(token, &body).await;
        assert_eq!(code, 401, "{token:?}: {resp}");
    }
    assert_eq!(app.snapshot(&p).await, before, "nothing changed");
    assert!(
        gw.calls().is_empty(),
        "unauthenticated callbacks never reach the gateway"
    );

    let (code, resp) = app.post(Some(TOKEN), &body).await;
    assert_eq!((code, label(&resp).as_str()), (200, "applied"), "{resp}");
    assert_eq!(app.snapshot(&p).await.0.status, PaymentStatus::Paid);
}

#[tokio::test]
async fn callback_claim_is_not_trusted_only_the_gateway_status() {
    let db = test_db().await;
    let gw = MockGateway::for_provider("xendit");
    let app = start(db.clone(), Gateways::new().with(gw.clone())).await;
    let p = payment(&db, PaymentKind::Gateway, "xendit").await;
    gw.known(&p.reference, PaymentStatus::Pending);

    // says PAID, Xendit says PENDING
    let (code, resp) = app.post(Some(TOKEN), &callback(&p.reference, "PAID")).await;
    assert_eq!((code, label(&resp).as_str()), (200, "unchanged"), "{resp}");
    assert_eq!(app.snapshot(&p).await.0.status, PaymentStatus::Pending);

    // later really paid: the next callback applies it; a replay is a duplicate
    gw.known(&p.reference, PaymentStatus::Paid);
    let settled = callback(&p.reference, "SETTLED");
    assert_eq!(label(&app.post(Some(TOKEN), &settled).await.1), "applied");
    let after = app.snapshot(&p).await;
    assert_eq!(label(&app.post(Some(TOKEN), &settled).await.1), "duplicate");
    assert_eq!(app.snapshot(&p).await, after);

    // a late EXPIRED callback cannot undo PAID
    assert_eq!(
        label(
            &app.post(Some(TOKEN), &callback(&p.reference, "EXPIRED"))
                .await
                .1
        ),
        "unchanged"
    );
    assert_eq!(app.snapshot(&p).await.0.status, PaymentStatus::Paid);
}

#[tokio::test]
async fn amounts_currency_and_foreign_payments() {
    let db = test_db().await;
    let gw = MockGateway::for_provider("xendit");
    let app = start(db.clone(), Gateways::new().with(gw.clone())).await;
    let p = payment(&db, PaymentKind::Gateway, "xendit").await;
    gw.known(&p.reference, PaymentStatus::Paid);
    let before = app.snapshot(&p).await;

    for amount in [
        serde_json::json!(150000.5),
        serde_json::json!(-150000),
        serde_json::json!(100000),
    ] {
        let mut body = callback(&p.reference, "PAID");
        body["amount"] = amount.clone();
        assert_eq!(app.post(Some(TOKEN), &body).await.0, 422, "{amount}");
    }
    let mut body = callback(&p.reference, "PAID");
    body["currency"] = "PHP".into();
    assert_eq!(app.post(Some(TOKEN), &body).await.0, 422);
    assert_eq!(app.snapshot(&p).await, before);

    // Midtrans and MANUAL payments are never changed by a Xendit callback
    for other in [
        payment(&db, PaymentKind::Gateway, "midtrans").await,
        payment(&db, PaymentKind::Manual, "").await,
    ] {
        let (code, resp) = app
            .post(Some(TOKEN), &callback(&other.reference, "PAID"))
            .await;
        assert_eq!((code, label(&resp).as_str()), (200, "ignored_not_gateway"));
        assert_eq!(app.snapshot(&other).await.0, other);
    }
    assert!(gw.calls().is_empty());

    assert_eq!(
        app.post(Some(TOKEN), &callback("PAY-20261121-ZZZZZZ", "PAID"))
            .await
            .0,
        404
    );
    assert_eq!(
        app.post(Some(TOKEN), &serde_json::json!({"id": 1})).await.0,
        400
    );
}

/// Real adapter, fixture-backed Xendit: the callback is confirmed with
/// GET /v2/invoices/{id} before anything changes.
#[tokio::test]
async fn end_to_end_with_the_xendit_adapter() {
    let db = test_db().await;
    let p = payment(&db, PaymentKind::Gateway, "xendit").await;
    let server = MockServer::start().await;
    let mut invoice: Value =
        serde_json::from_str(include_str!("fixtures/xendit/invoice_paid.json")).unwrap();
    invoice["external_id"] = p.reference.clone().into();
    Mock::given(method("GET"))
        .and(path("/v2/invoices/6745a1b2c3d4e5f601234567"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(invoice.to_string(), "application/json"),
        )
        .expect(1)
        .mount(&server)
        .await;
    let gw = XenditGateway::new(
        &XenditConfig::new("xnd_development_TEST_ONLY_KEY", TOKEN),
        &server.uri(),
    )
    .unwrap();
    let app = start(db.clone(), Gateways::new().with(gw)).await;

    let (code, resp) = app.post(Some(TOKEN), &callback(&p.reference, "PAID")).await;
    assert_eq!((code, label(&resp).as_str()), (200, "applied"), "{resp}");
    assert_eq!(app.snapshot(&p).await.0.status, PaymentStatus::Paid);
}
