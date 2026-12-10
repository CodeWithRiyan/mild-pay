//! POST /webhooks/midtrans end to end (real HTTP server), on MILD_TEST_DATABASE_URL.
//!
//! The gateway (a mock standing in for Midtrans' status API) is the source of
//! truth: a notification only triggers a status check.

mod common;

use common::mock_gateway::{Answer, MockGateway};
use common::test_db;
use mild_pay::entity::payment::{self, PaymentKind, PaymentStatus};
use mild_pay::entity::webhook_event;
use mild_pay::gateway::{GatewayError, GatewayStatus, Gateways};
use mild_pay::midtrans::{MidtransConfig, signature};
use mild_pay::reference;
use mild_pay::webhook::{WebhookState, router};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, EntityTrait, PaginatorTrait, QueryFilter,
    Set,
};

const SERVER_KEY: &str = "SB-Mid-server-TEST_ONLY_KEY";
const AMOUNT: i64 = 150_000;

struct App {
    db: DatabaseConnection,
    /// Midtrans' view of every payment (the source of truth).
    gw: MockGateway,
    url: String,
    http: reqwest::Client,
}

impl App {
    async fn start() -> Self {
        let db = test_db().await;
        let gw = MockGateway::for_provider("midtrans");
        let app = router(WebhookState {
            db: db.clone(),
            gateways: Gateways::new().with(gw.clone()),
            midtrans: Some(MidtransConfig::new(SERVER_KEY)),
            xendit: None,
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/webhooks/midtrans",
            listener.local_addr().unwrap()
        );
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            db,
            gw,
            url,
            http: reqwest::Client::new(),
        }
    }

    async fn payment_for(&self, kind: PaymentKind, provider: &str) -> payment::Model {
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
            amount: Set(AMOUNT),
            verified_by: Set(verified_by),
            method: Set((kind == PaymentKind::Manual).then(|| "CASH".to_owned())),
            organization_id: Set(1),
            status_cause_kind: Set(Some("MANUAL".into())),
            status_cause_id: Set(Some(1)),
            ..Default::default()
        }
        .insert(&self.db)
        .await
        .unwrap()
    }

    async fn payment(&self) -> payment::Model {
        self.payment_for(PaymentKind::Gateway, "midtrans").await
    }

    async fn post(&self, body: &str) -> (u16, String) {
        let res = self
            .http
            .post(&self.url)
            .header("content-type", "application/json")
            .body(body.to_owned())
            .send()
            .await
            .unwrap();
        (res.status().as_u16(), res.text().await.unwrap())
    }

    /// Sends `body` on its own task, so several requests are in flight at once.
    fn spawn_post(&self, body: String) -> tokio::task::JoinHandle<(u16, String)> {
        let (http, url) = (self.http.clone(), self.url.clone());
        tokio::spawn(async move {
            let res = http
                .post(url)
                .header("content-type", "application/json")
                .body(body)
                .send()
                .await
                .unwrap();
            (res.status().as_u16(), res.text().await.unwrap())
        })
    }

    /// Everything a webhook could change: the payment row and the event log.
    async fn snapshot(
        &self,
        reference: &str,
    ) -> (Option<payment::Model>, Vec<webhook_event::Model>) {
        let p = payment::Entity::find()
            .filter(payment::Column::Reference.eq(reference))
            .one(&self.db)
            .await
            .unwrap();
        let events = webhook_event::Entity::find()
            .filter(webhook_event::Column::Reference.eq(reference))
            .all(&self.db)
            .await
            .unwrap();
        (p, events)
    }

    async fn status(&self, reference: &str) -> PaymentStatus {
        self.snapshot(reference).await.0.unwrap().status
    }

    async fn event_count(&self) -> u64 {
        webhook_event::Entity::find().count(&self.db).await.unwrap()
    }
}

/// A notification as Midtrans would send it.
#[derive(Clone)]
struct Note {
    order_id: String,
    transaction_id: String,
    transaction_status: &'static str,
    fraud_status: Option<&'static str>,
    status_code: &'static str,
    gross_amount: String,
    currency: &'static str,
    server_key: &'static str,
}

impl Note {
    fn new(order_id: &str, transaction_status: &'static str) -> Self {
        let (status_code, fraud_status) = match transaction_status {
            "pending" => ("201", None),
            "deny" => ("202", None),
            "expire" => ("407", None),
            "capture" | "settlement" => ("200", Some("accept")),
            _ => ("200", None),
        };
        Self {
            order_id: order_id.to_owned(),
            transaction_id: format!("tx-{order_id}"),
            transaction_status,
            fraud_status,
            status_code,
            gross_amount: format!("{AMOUNT}.00"),
            currency: "IDR",
            server_key: SERVER_KEY,
        }
    }

    fn value(&self) -> serde_json::Value {
        let sig = signature(
            &self.order_id,
            self.status_code,
            &self.gross_amount,
            self.server_key,
        );
        serde_json::json!({
            "transaction_time": "2026-11-21 10:00:00",
            "transaction_status": self.transaction_status,
            "transaction_id": self.transaction_id,
            "status_message": "midtrans payment notification",
            "status_code": self.status_code,
            "signature_key": sig,
            "payment_type": "bank_transfer",
            "order_id": self.order_id,
            "merchant_id": "G000000000",
            "gross_amount": self.gross_amount,
            "fraud_status": self.fraud_status,
            "currency": self.currency,
        })
    }

    fn json(&self) -> String {
        self.value().to_string()
    }
}

fn label(body: &str) -> String {
    let v: serde_json::Value = serde_json::from_str(body).unwrap();
    v["status"]
        .as_str()
        .or(v["error"].as_str())
        .unwrap_or_default()
        .to_owned()
}

#[tokio::test]
async fn settlement_confirmed_by_gateway_marks_payment_paid() {
    let app = App::start().await;
    let p = app.payment().await;
    app.gw.known(&p.reference, PaymentStatus::Paid);

    let (code, body) = app
        .post(&Note::new(&p.reference, "settlement").json())
        .await;
    assert_eq!((code, label(&body).as_str()), (200, "applied"), "{body}");

    let (row, events) = app.snapshot(&p.reference).await;
    assert_eq!(row.unwrap().status, PaymentStatus::Paid);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].provider, "midtrans");
    assert_eq!(
        events[0].provider_event_id,
        format!("tx-{}:settlement:accept", p.reference)
    );
    assert_eq!(events[0].payload_hash.len(), 64);
    assert_eq!(
        app.gw.calls(),
        vec![p.reference.clone()],
        "status confirmed with the gateway"
    );
}

/// The gap: Midtrans does not sign `transaction_status`. A genuinely signed
/// notification with an edited status must not change anything.
#[tokio::test]
async fn forged_transaction_status_cannot_change_a_payment() {
    let app = App::start().await;

    // a signed "pending" notification, edited to claim "settlement"
    let pending = app.payment().await;
    app.gw.known(&pending.reference, PaymentStatus::Pending);
    let mut forged = Note::new(&pending.reference, "pending").value();
    forged["transaction_status"] = "settlement".into();
    forged["fraud_status"] = "accept".into();
    let (code, body) = app.post(&forged.to_string()).await;
    assert_eq!((code, label(&body).as_str()), (200, "unchanged"), "{body}");
    assert_eq!(app.status(&pending.reference).await, PaymentStatus::Pending);

    // a signed "settlement" notification, edited to claim "refund"
    let paid = app.payment().await;
    app.gw.known(&paid.reference, PaymentStatus::Paid);
    assert_eq!(
        label(
            &app.post(&Note::new(&paid.reference, "settlement").json())
                .await
                .1
        ),
        "applied"
    );
    let before = app.snapshot(&paid.reference).await.0;
    let mut forged = Note::new(&paid.reference, "settlement").value();
    forged["transaction_status"] = "refund".into();
    forged["transaction_id"] = "attacker-chosen".into(); // bypass de-duplication too
    let (code, body) = app.post(&forged.to_string()).await;
    assert_eq!((code, label(&body).as_str()), (200, "unchanged"), "{body}");
    assert_eq!(app.snapshot(&paid.reference).await.0, before);
}

#[tokio::test]
async fn wrong_signature_is_401_changes_nothing_and_never_reaches_the_gateway() {
    let app = App::start().await;
    let p = app.payment().await;
    app.gw.known(&p.reference, PaymentStatus::Paid);
    let before = app.snapshot(&p.reference).await;

    let wrong_key = Note {
        server_key: "SB-Mid-server-WRONG",
        ..Note::new(&p.reference, "settlement")
    };
    let mut tampered = Note::new(&p.reference, "settlement").value();
    tampered["gross_amount"] = "15000.00".into();
    let mut missing = tampered.clone();
    missing.as_object_mut().unwrap().remove("signature_key");

    for body in [wrong_key.json(), tampered.to_string(), missing.to_string()] {
        let (code, resp) = app.post(&body).await;
        assert_eq!(code, 401, "{resp}");
        assert_eq!(app.snapshot(&p.reference).await, before);
    }
    assert_eq!(app.event_count().await, 0);
    assert!(
        app.gw.calls().is_empty(),
        "unauthenticated requests must not trigger gateway calls"
    );
}

#[tokio::test]
async fn replayed_notification_is_acknowledged_and_changes_nothing() {
    let app = App::start().await;
    let p = app.payment().await;
    app.gw.known(&p.reference, PaymentStatus::Paid);
    let settlement = Note::new(&p.reference, "settlement").json();

    assert_eq!(label(&app.post(&settlement).await.1), "applied");
    let after_first = app.snapshot(&p.reference).await;

    for _ in 0..3 {
        let (code, body) = app.post(&settlement).await;
        assert_eq!((code, label(&body).as_str()), (200, "duplicate"));
        assert_eq!(
            app.snapshot(&p.reference).await,
            after_first,
            "replay changed something"
        );
    }
    assert_eq!(app.gw.calls().len(), 1, "duplicates are not re-checked");
}

#[tokio::test]
async fn late_or_reordered_notification_does_not_change_a_paid_payment() {
    let app = App::start().await;
    let p = app.payment().await;
    app.gw.known(&p.reference, PaymentStatus::Paid);
    assert_eq!(
        label(
            &app.post(&Note::new(&p.reference, "settlement").json())
                .await
                .1
        ),
        "applied"
    );
    let paid = app.snapshot(&p.reference).await.0;

    for status in ["pending", "expire", "deny", "cancel", "failure"] {
        let (code, body) = app.post(&Note::new(&p.reference, status).json()).await;
        assert_eq!(
            (code, label(&body).as_str()),
            (200, "unchanged"),
            "{status}: {body}"
        );
        assert_eq!(
            app.snapshot(&p.reference).await.0,
            paid,
            "{status} changed the payment"
        );
    }
}

/// Even if the gateway's answers went backwards (stale replica, clock skew),
/// the forward-only state machine keeps PAID.
#[tokio::test]
async fn gateway_answer_going_backwards_is_ignored() {
    let app = App::start().await;
    let p = app.payment().await;
    app.gw.known(&p.reference, PaymentStatus::Paid);
    assert_eq!(
        label(
            &app.post(&Note::new(&p.reference, "settlement").json())
                .await
                .1
        ),
        "applied"
    );
    app.gw.known(&p.reference, PaymentStatus::Pending);
    assert_eq!(
        label(&app.post(&Note::new(&p.reference, "pending").json()).await.1),
        "unchanged"
    );
    assert_eq!(app.status(&p.reference).await, PaymentStatus::Paid);
}

fn permutations<T: Clone>(items: &[T]) -> Vec<Vec<T>> {
    if items.len() <= 1 {
        return vec![items.to_vec()];
    }
    let mut out = Vec::new();
    for i in 0..items.len() {
        let mut rest = items.to_vec();
        let first = rest.remove(i);
        for mut p in permutations(&rest) {
            p.insert(0, first.clone());
            out.push(p);
        }
    }
    out
}

/// Every arrival order ends in the gateway's status; replaying everything
/// afterwards changes nothing.
#[tokio::test]
async fn any_arrival_order_gives_the_same_result() {
    let app = App::start().await;
    let scenarios: [(&[&'static str], PaymentStatus); 3] = [
        (&["pending", "settlement", "expire"], PaymentStatus::Paid),
        (
            &["pending", "deny", "settlement", "expire"],
            PaymentStatus::Paid,
        ),
        (
            &["pending", "settlement", "refund"],
            PaymentStatus::Refunded,
        ),
    ];
    for (statuses, truth) in scenarios {
        for order in permutations(statuses) {
            let p = app.payment().await;
            app.gw.known(&p.reference, truth);
            let notes: Vec<String> = order
                .iter()
                .map(|s| Note::new(&p.reference, s).json())
                .collect();
            for n in &notes {
                assert_eq!(app.post(n).await.0, 200);
            }
            assert_eq!(app.status(&p.reference).await, truth, "order {order:?}");

            let settled = app.snapshot(&p.reference).await;
            for n in notes.iter().rev() {
                assert_eq!(label(&app.post(n).await.1), "duplicate");
            }
            assert_eq!(
                app.snapshot(&p.reference).await,
                settled,
                "replay of {order:?} changed something"
            );
        }
    }
}

#[tokio::test]
async fn gateway_unavailable_is_503_records_nothing_and_the_retry_succeeds() {
    let app = App::start().await;
    let p = app.payment().await;
    let note = Note::new(&p.reference, "settlement").json();
    let before = app.snapshot(&p.reference).await;

    app.gw.answer(
        &p.reference,
        Answer::Error(GatewayError::Transport("connection refused".into())),
    );
    assert_eq!(app.post(&note).await.0, 503);
    app.gw
        .answer(&p.reference, Answer::Error(GatewayError::http(500)));
    assert_eq!(app.post(&note).await.0, 503);
    app.gw
        .answer(&p.reference, Answer::Status(GatewayStatus::NotFound));
    assert_eq!(app.post(&note).await.0, 503);
    assert_eq!(
        app.snapshot(&p.reference).await,
        before,
        "nothing recorded, so the retry is not a duplicate"
    );

    // Midtrans retries once the gateway is back
    app.gw.known(&p.reference, PaymentStatus::Paid);
    assert_eq!(label(&app.post(&note).await.1), "applied");
    assert_eq!(app.status(&p.reference).await, PaymentStatus::Paid);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_duplicates_apply_once() {
    let app = App::start().await;
    let p = app.payment().await;
    app.gw.known(&p.reference, PaymentStatus::Paid);
    let body = Note::new(&p.reference, "settlement").json();

    let handles = (0..8).map(|_| app.spawn_post(body.clone())).collect();
    let results = join_all(handles).await;
    let labels: Vec<String> = results
        .iter()
        .map(|(c, b)| format!("{c} {}", label(b)))
        .collect();
    assert_eq!(
        labels.iter().filter(|l| *l == "200 applied").count(),
        1,
        "{labels:?}"
    );
    assert_eq!(
        labels.iter().filter(|l| *l == "200 duplicate").count(),
        7,
        "{labels:?}"
    );
    let (row, events) = app.snapshot(&p.reference).await;
    assert_eq!(row.unwrap().status, PaymentStatus::Paid);
    assert_eq!(events.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_conflicting_notifications_end_at_the_gateway_status() {
    let app = App::start().await;
    let p = app.payment().await;
    app.gw.known(&p.reference, PaymentStatus::Paid);
    let handles = ["expire", "pending", "settlement", "deny"]
        .iter()
        .map(|s| app.spawn_post(Note::new(&p.reference, s).json()))
        .collect();
    let results = join_all(handles).await;
    assert!(results.iter().all(|(c, _)| *c == 200), "{results:?}");
    assert_eq!(app.status(&p.reference).await, PaymentStatus::Paid);
}

async fn join_all(handles: Vec<tokio::task::JoinHandle<(u16, String)>>) -> Vec<(u16, String)> {
    let mut out = Vec::with_capacity(handles.len());
    for h in handles {
        out.push(h.await.unwrap());
    }
    out
}

#[tokio::test]
async fn fractional_or_wrong_amount_is_rejected_and_changes_nothing() {
    let app = App::start().await;
    let p = app.payment().await;
    app.gw.known(&p.reference, PaymentStatus::Paid);
    let before = app.snapshot(&p.reference).await;

    for gross in ["150000.50", "150000.5", "1.5e5", "-150000.00", "100000.00"] {
        let note = Note {
            gross_amount: gross.to_owned(),
            ..Note::new(&p.reference, "settlement")
        };
        let (got, body) = app.post(&note.json()).await;
        assert_eq!(got, 422, "{gross}: {body}");
        assert_eq!(
            app.snapshot(&p.reference).await,
            before,
            "{gross} changed something"
        );
    }
    let usd = Note {
        currency: "USD",
        ..Note::new(&p.reference, "settlement")
    };
    assert_eq!(app.post(&usd.json()).await.0, 422);
    assert_eq!(app.snapshot(&p.reference).await, before);
    assert_eq!(app.event_count().await, 0);
    assert!(app.gw.calls().is_empty());
}

#[tokio::test]
async fn only_midtrans_gateway_payments_are_changed() {
    let app = App::start().await;
    let manual = app.payment_for(PaymentKind::Manual, "").await;
    let xendit = app.payment_for(PaymentKind::Gateway, "xendit").await;
    for p in [&manual, &xendit] {
        app.gw.known(&p.reference, PaymentStatus::Paid);
        let before = app.snapshot(&p.reference).await.0;
        for status in ["settlement", "expire", "refund"] {
            let (code, body) = app.post(&Note::new(&p.reference, status).json()).await;
            assert_eq!(
                (code, label(&body).as_str()),
                (200, "ignored_not_gateway"),
                "{body}"
            );
        }
        assert_eq!(app.snapshot(&p.reference).await.0, before);
    }
    assert!(
        app.gw.calls().is_empty(),
        "never asks a gateway about payments that are not its own"
    );
}

#[tokio::test]
async fn unknown_order_malformed_body_and_unrecognized_gateway_status() {
    let app = App::start().await;

    let (code, _) = app
        .post(&Note::new("PAY-20261121-ZZZZZZ", "settlement").json())
        .await;
    assert_eq!(code, 404);
    for body in ["", "not json", "{}", r#"{"order_id": 1}"#] {
        assert_eq!(app.post(body).await.0, 400, "{body:?}");
    }
    assert_eq!(app.event_count().await, 0);

    let p = app.payment().await;
    app.gw.answer(
        &p.reference,
        Answer::Status(GatewayStatus::Unrecognized("something_new".into())),
    );
    let before = app.snapshot(&p.reference).await.0;
    let (code, body) = app
        .post(&Note::new(&p.reference, "settlement").json())
        .await;
    assert_eq!(
        (code, label(&body).as_str()),
        (200, "ignored_unknown_status")
    );
    assert_eq!(app.snapshot(&p.reference).await.0, before);
}
