//! Nothing mild-pay logs or stores contains keys, signatures, tokens or full
//! card / account numbers, even when gateways and hooks echo them back.
//!
//! The only test in its binary: it installs a global subscriber that captures
//! every log line (TRACE, all crates but the wiremock test server).

mod common;

use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::Utc;
use common::test_db;
use mild_pay::checkout::{Checkouts, GatewayConfig, NewCheckout};
use mild_pay::entity::payment::{self, PaymentStatus};
use mild_pay::entity::{outbox, reconcile_run, refund, status_history, webhook_event};
use mild_pay::gateway::Gateways;
use mild_pay::hooks::{HookError, PayHooks, PaymentEvent};
use mild_pay::ledger::{self, ManualMethod, NewPayable, PayableRef};
use mild_pay::midtrans::{MidtransConfig, MidtransGateway, signature};
use mild_pay::outbox::{Outbox, OutboxConfig};
use mild_pay::reconcile::{ReconcileConfig, Reconciler};
use mild_pay::webhook::{WebhookState, router};
use mild_pay::xendit::{XenditConfig, XenditGateway};
use sea_orm::{ActiveModelTrait, DatabaseConnection, EntityTrait, Set};
use wiremock::matchers::{method, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

const SERVER_KEY: &str = "SB-Mid-server-TEST_ONLY_KEY";
const BASIC_AUTH: &str = "U0ItTWlkLXNlcnZlci1URVNUX09OTFlfS0VZOg==";
const XENDIT_SECRET: &str = "xnd_development_TEST_ONLY_KEY";
const CALLBACK_TOKEN: &str = "xnd-callback-TEST_ONLY_TOKEN";
const PAN: &str = "4811111111111114";
const PAN_SPACED: &str = "4811 1111 1111 1114";
const VA: &str = "88081234567890";

#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<u8>>>);

impl Write for Capture {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A gateway error body that echoes every kind of secret.
fn leaky_body() -> String {
    format!(
        r#"{{"status_code":"500","status_message":"card {PAN} / {PAN_SPACED} va {VA} failed","server_key":"{SERVER_KEY}","authorization":"Basic {BASIC_AUTH}","va_numbers":[{{"bank":"bca","va_number":"{VA}"}}],"card_number":"{PAN}"}}"#
    )
}

/// The app's hook fails with a message full of secrets.
struct LeakyHooks;

#[async_trait::async_trait]
impl PayHooks for LeakyHooks {
    async fn on_payment_settled(&self, _: &PaymentEvent) -> Result<(), HookError> {
        Err(HookError::new(format!(
            "crm rejected card {PAN} for account {VA} with token Bearer abc.def.ghi and key {XENDIT_SECRET}"
        )))
    }
}

async fn payable(db: &DatabaseConnection, due: i64) -> PayableRef {
    use std::sync::atomic::{AtomicI64, Ordering};
    static NEXT: AtomicI64 = AtomicI64::new(1);
    let r = PayableRef::new("order", NEXT.fetch_add(1, Ordering::Relaxed));
    ledger::create_payable(
        db,
        NewPayable {
            payable: r.clone(),
            amount_due: due,
            organization_id: 1,
            unit_id: None,
        },
    )
    .await
    .unwrap();
    r
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_secret_is_logged_or_stored() {
    let logs = Capture::default();
    let writer = logs.clone();
    tracing::subscriber::set_global_default(
        tracing_subscriber::fmt()
            .with_env_filter("trace,wiremock=off")
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish(),
    )
    .unwrap();

    let db = test_db().await;

    // a gateway that fails with leaky bodies, for everything
    let leaky = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path_regex(r"^/v2/.+/refund$"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            format!(r#"{{"status_code":"412","status_message":"cannot refund card {PAN} of account {VA}"}}"#),
            "application/json",
        ))
        .mount(&leaky)
        .await;
    // a status answer whose amount is a card number: the parser error quotes it
    Mock::given(method("GET"))
        .and(path_regex(r"^/v2/PAY-.*-PARSE/status$"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            format!(r#"{{"status_code":"200","order_id":"x","gross_amount":{PAN},"transaction_status":"settlement"}}"#),
            "application/json",
        ))
        .mount(&leaky)
        .await;
    Mock::given(wiremock::matchers::any())
        .respond_with(ResponseTemplate::new(500).set_body_raw(leaky_body(), "application/json"))
        .with_priority(10)
        .mount(&leaky)
        .await;
    let midtrans =
        MidtransGateway::new(&MidtransConfig::new(SERVER_KEY), &leaky.uri(), &leaky.uri()).unwrap();
    let xendit = XenditGateway::new(
        &XenditConfig::new(XENDIT_SECRET, CALLBACK_TOKEN),
        &leaky.uri(),
    )
    .unwrap();
    let gateways = Gateways::new().with(midtrans).with(xendit);

    // 1. checkout refused with a leaky body; the app logs the error both ways
    let bill = payable(&db, 150_000).await;
    let checkouts = Checkouts::new(
        db.clone(),
        gateways.clone(),
        GatewayConfig {
            primary: "midtrans".into(),
            fallback: None,
        },
    )
    .unwrap();
    let err = checkouts
        .open(NewCheckout {
            payable: bill.clone(),
            amount: 150_000,
            description: "x".into(),
            payer_email: None,
            success_url: None,
            failure_url: None,
            expires_in: Duration::from_secs(600),
            opened_by: None,
        })
        .await
        .unwrap_err();
    tracing::error!(%err, debug = ?err, "the app logs a checkout error");

    // a pending midtrans payment to notify, reconcile and check
    let insert = |reference: String, provider: &str, status: PaymentStatus| {
        let db = db.clone();
        let provider = provider.to_owned();
        async move {
            payment::ActiveModel {
                reference: Set(reference),
                payable_type: Set("order".into()),
                payable_id: Set(999),
                kind: Set(payment::PaymentKind::Gateway),
                provider: Set(Some(provider)),
                amount: Set(150_000),
                status: Set(status),
                organization_id: Set(1),
                created_at: Set(Utc::now() - chrono::Duration::hours(1)),
                updated_at: Set(Utc::now()),
                provider_reference: Set(Some("inv-1".into())),
                status_cause_kind: Set(Some("MANUAL".into())),
                status_cause_id: Set(Some(1)),
                ..Default::default()
            }
            .insert(&db)
            .await
            .unwrap()
        }
    };
    let p = insert(
        mild_pay::reference::generate(),
        "midtrans",
        PaymentStatus::Pending,
    )
    .await;
    let parse = insert(
        "PAY-20261121-PARSE".to_string(),
        "midtrans",
        PaymentStatus::Pending,
    )
    .await;
    let x = insert(
        mild_pay::reference::generate(),
        "xendit",
        PaymentStatus::Pending,
    )
    .await;

    // 2. webhooks: signed notification full of card data; gateway fails leakily
    let app = router(WebhookState {
        db: db.clone(),
        gateways: gateways.clone(),
        midtrans: Some(MidtransConfig::new(SERVER_KEY)),
        xendit: Some(XenditConfig::new(XENDIT_SECRET, CALLBACK_TOKEN)),
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let http = reqwest::Client::new();
    let sig = signature(&p.reference, "200", "150000.00", SERVER_KEY);
    let note = serde_json::json!({
        "order_id": p.reference, "status_code": "200", "gross_amount": "150000.00", "signature_key": sig,
        "transaction_status": "settlement", "transaction_id": "tx-1", "fraud_status": "accept",
        "payment_type": "credit_card", "masked_card": "481111-1114", "card_number": PAN,
        "va_numbers": [{"bank": "bca", "va_number": VA}], "currency": "IDR"
    });
    for body in [note.clone(), {
        let mut n = note.clone();
        n["signature_key"] = "0".repeat(128).into();
        n
    }] {
        let res = http
            .post(format!("{base}/webhooks/midtrans"))
            .body(body.to_string())
            .send()
            .await
            .unwrap();
        assert!(matches!(res.status().as_u16(), 503 | 401));
    }
    // a malformed body quoting a card number
    http.post(format!("{base}/webhooks/midtrans"))
        .body(format!(r#"{{"order_id": {PAN}}}"#))
        .send()
        .await
        .unwrap();
    for token in ["wrong-token", CALLBACK_TOKEN] {
        let cb = serde_json::json!({"id": "inv-1", "external_id": x.reference, "status": "PAID", "amount": 150000, "currency": "IDR"});
        http.post(format!("{base}/webhooks/xendit"))
            .header("x-callback-token", token)
            .body(cb.to_string())
            .send()
            .await
            .unwrap();
    }

    // 3. reconcile and check_now store the gateway's error
    let r = Reconciler::new(db.clone(), gateways.clone(), ReconcileConfig::default());
    r.run_once().await.unwrap();
    let _ = r.check_now(p.id, Some(5)).await;
    let _ = r.check_now(parse.id, Some(5)).await;

    // 4. refunds refused with leaky messages
    let paid = insert(
        mild_pay::reference::generate(),
        "midtrans",
        PaymentStatus::Paid,
    )
    .await;
    let e = ledger::refund_gateway_payment(&db, &gateways, paid.id, 1_000, "customer asked", 6)
        .await
        .unwrap_err();
    tracing::warn!(%e, debug = ?e, "the app logs a refund error");

    // 5. a hook that fails with secrets in its message
    let cash_bill = payable(&db, 10_000).await;
    ledger::record_manual(&db, &cash_bill, ManualMethod::Cash, 10_000, 7)
        .await
        .unwrap();
    let out = Outbox::new(db.clone(), Arc::new(LeakyHooks), OutboxConfig::default());
    out.deliver_due(Utc::now() + chrono::Duration::seconds(5))
        .await
        .unwrap();

    // 6. a notification's Debug
    let parsed: mild_pay::midtrans::Notification = serde_json::from_value(note).unwrap();
    tracing::debug!(notification = ?parsed, "the app logs a notification");

    // --- everything that was logged or stored
    let mut text = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    for row in reconcile_run::Entity::find().all(&db).await.unwrap() {
        text.push_str(&format!("{row:?}\n"));
    }
    for row in refund::Entity::find().all(&db).await.unwrap() {
        text.push_str(&format!("{row:?}\n"));
    }
    for row in outbox::Entity::find().all(&db).await.unwrap() {
        text.push_str(&format!("{row:?}\n"));
    }
    for row in webhook_event::Entity::find().all(&db).await.unwrap() {
        text.push_str(&format!("{row:?}\n"));
    }
    for row in status_history::Entity::find().all(&db).await.unwrap() {
        text.push_str(&format!("{row:?}\n"));
    }

    for secret in [
        SERVER_KEY,
        "TEST_ONLY_KEY",
        BASIC_AUTH,
        XENDIT_SECRET,
        CALLBACK_TOKEN,
        &sig,
        PAN,
        PAN_SPACED,
        VA,
        "abc.def.ghi",
    ] {
        if let Some(at) = text.find(secret) {
            let from = text[..at].rfind('\n').map(|i| i + 1).unwrap_or(0);
            let to = text[at..].find('\n').map(|i| at + i).unwrap_or(text.len());
            panic!("{secret:?} found in:\n{}", &text[from..to]);
        }
    }
    // the secrets did pass through (and were masked), so the check above means something
    assert!(
        text.contains("************1114"),
        "masked card number expected in the output"
    );
    assert!(
        text.contains("Mid-server-[redacted]")
            || text.contains("server_key\\\":\\\"[redacted]")
            || text.contains("[redacted]")
    );
    assert!(text.contains("gateway returned HTTP 500"));
    assert!(text.contains("crm rejected card"));
}
