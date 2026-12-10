//! The mild-pay starter: a small shop on SQLite with plain HTML pages
//! (checkout, payment status, cashier entry, refund) and a [`FakeGateway`]
//! that shows a local pay page and sends signed webhooks back.
//!
//! ```text
//! cargo run -p starter          # then open the printed http://localhost:<port>
//! ```
//!
//! Environment (all optional; nothing is read from files):
//!
//! | variable | default |
//! |---|---|
//! | `STARTER_DATABASE_URL` | `sqlite://starter.db?mode=rwc` (in the current folder) |
//! | `STARTER_PORT` | `3000`, or any free port if it is taken |
//! | `GATEWAY_PRIMARY` | `fake`; `midtrans` / `xendit` if their sandbox keys are set |
//! | `MIDTRANS_SERVER_KEY`, `XENDIT_SECRET_KEY` + `XENDIT_CALLBACK_TOKEN` | add the real sandbox gateways |
//!
//! It is a demo: there is no login; staff ids are typed into the forms.

pub mod fake;
mod html;
mod pages;

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use mild_pay::checkout::{Checkouts, GatewayConfig};
use mild_pay::gateway::Gateways;
use mild_pay::hooks::{HookError, PayHooks, PaymentEvent, SubscriptionEvent};
use mild_pay::midtrans::{MidtransConfig, MidtransGateway};
use mild_pay::migration::{Migrator, MigratorTrait};
use mild_pay::outbox::{Outbox, OutboxConfig};
use mild_pay::reconcile::{ReconcileConfig, Reconciler, run_every};
use mild_pay::webhook::{Incoming, WebhookState};
use mild_pay::xendit::{self, XenditConfig, XenditGateway};
use sea_orm::DatabaseConnection;
use sha2::{Digest, Sha256};

pub use fake::FakeGateway;

/// How the starter is wired.
#[derive(Debug, Clone)]
pub struct Config {
    pub database_url: String,
    /// Where browsers reach the starter, e.g. `http://localhost:3000`.
    pub public_url: String,
    /// Where the starter reaches itself (the fake gateway's webhooks).
    pub internal_url: String,
    /// `fake`, `midtrans` or `xendit`.
    pub primary: String,
}

impl Config {
    /// From the environment (see the crate docs); never from a file.
    pub fn from_env(port: u16) -> Self {
        let get = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
        Self {
            database_url: get("STARTER_DATABASE_URL")
                .unwrap_or_else(|| "sqlite://starter.db?mode=rwc".into()),
            public_url: format!("http://localhost:{port}"),
            internal_url: format!("http://127.0.0.1:{port}"),
            primary: get("GATEWAY_PRIMARY").unwrap_or_else(|| fake::PROVIDER.into()),
        }
    }
}

/// What the app's hooks received, newest first (shown on the home page).
pub type EventLog = Arc<Mutex<VecDeque<String>>>;

#[derive(Clone)]
pub struct AppState {
    pub db: DatabaseConnection,
    pub gateways: Gateways,
    pub checkouts: Checkouts,
    pub reconciler: Arc<Reconciler>,
    pub fake: FakeGateway,
    pub events: EventLog,
    midtrans: Option<MidtransConfig>,
    xendit: Option<XenditConfig>,
}

/// Connects, migrates and wires the gateways.
pub async fn build(config: &Config) -> Result<AppState, String> {
    let db = mild_pay::db::connect(&config.database_url)
        .await
        .map_err(|e| format!("database: {e}"))?;
    Migrator::up(&db, None)
        .await
        .map_err(|e| format!("migrations: {e}"))?;

    let fake = FakeGateway::new(
        &config.public_url,
        &format!("{}/webhooks/fake", config.internal_url),
    );
    let mut gateways = Gateways::new().with(fake.clone());
    // real sandbox gateways, only if their keys are in the environment
    let midtrans = MidtransConfig::from_env();
    if let Some(m) = &midtrans {
        gateways = gateways.with(MidtransGateway::sandbox(m).map_err(|e| e.to_string())?);
    }
    let xendit_cfg = XenditConfig::from_env();
    if let Some(x) = &xendit_cfg {
        gateways =
            gateways.with(XenditGateway::new(x, xendit::API_URL).map_err(|e| e.to_string())?);
    }
    let checkouts = Checkouts::new(
        db.clone(),
        gateways.clone(),
        GatewayConfig {
            primary: config.primary.clone(),
            fallback: None,
        },
    )
    .map_err(|e| e.to_string())?;
    let reconciler = Arc::new(Reconciler::new(
        db.clone(),
        gateways.clone(),
        ReconcileConfig::default(),
    ));
    Ok(AppState {
        db,
        gateways,
        checkouts,
        reconciler,
        fake,
        events: Arc::new(Mutex::new(VecDeque::new())),
        midtrans,
        xendit: xendit_cfg,
    })
}

/// Every route: the shop's pages, the fake gateway's pay page and the webhooks.
pub fn router(state: AppState) -> Router {
    let webhooks = mild_pay::webhook::router(WebhookState {
        db: state.db.clone(),
        gateways: state.gateways.clone(),
        midtrans: state.midtrans.clone(),
        xendit: state.xendit.clone(),
    });
    let fake_pages = Router::new()
        .route(
            "/fake-gateway/pay/{token}",
            get(fake::pay_page).post(fake::pay_action),
        )
        .with_state(state.fake.clone());
    Router::new()
        .route("/", get(pages::home))
        .route(
            "/checkout",
            get(pages::checkout_form).post(pages::checkout_submit),
        )
        .route("/payments/{reference}", get(pages::payment_page))
        .route("/payments/{reference}/check", post(pages::payment_check))
        .route("/payments/{reference}/close", post(pages::payment_close))
        .route("/orders/{id}", get(pages::order_page))
        .route("/orders/{id}/checkout", post(pages::order_checkout))
        .route(
            "/cashier",
            get(pages::cashier_page).post(pages::cashier_pay),
        )
        .route("/cashier/orders", post(pages::cashier_new_order))
        .route(
            "/refund",
            get(pages::refund_page).post(pages::refund_submit),
        )
        .route("/webhooks/fake", post(fake_webhook))
        .with_state(state)
        .merge(fake_pages)
        .merge(webhooks)
}

/// `POST /webhooks/fake`: signature first (constant time), then the same
/// processing as every gateway: the fake's own status decides.
async fn fake_webhook(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    let sig = headers
        .get(fake::SIGNATURE_HEADER)
        .and_then(|v| v.to_str().ok());
    if !state.fake.verify(&body, sig) {
        tracing::warn!("fake webhook: bad signature");
        return (StatusCode::UNAUTHORIZED, "invalid signature").into_response();
    }
    let Ok(note) = serde_json::from_slice::<fake::FakeNotification>(&body) else {
        return (StatusCode::BAD_REQUEST, "malformed notification").into_response();
    };
    let incoming = Incoming {
        provider: fake::PROVIDER,
        reference: note.reference,
        event_id: note.event_id,
        amount: note.amount,
        payload_hash: Sha256::digest(&body)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect(),
    };
    match mild_pay::webhook::process(&state.db, &state.gateways, &incoming).await {
        Ok(outcome) => (
            StatusCode::OK,
            Json(serde_json::json!({ "status": outcome.label() })),
        )
            .into_response(),
        Err(e) => (e.status_code(), e.to_string()).into_response(),
    }
}

/// The shop's hooks: it just writes what happened into the event log.
struct ShopHooks(EventLog);

impl ShopHooks {
    fn log(&self, line: String) {
        tracing::info!(event = %line, "hook");
        let mut log = self.0.lock().unwrap();
        log.push_front(line);
        log.truncate(50);
    }
}

#[async_trait::async_trait]
impl PayHooks for ShopHooks {
    async fn on_payment_settled(&self, e: &PaymentEvent) -> Result<(), HookError> {
        self.log(format!(
            "payment.settled {} {} ({})",
            e.reference,
            html::rupiah(e.amount),
            e.event_id
        ));
        Ok(())
    }
    async fn on_payment_failed(&self, e: &PaymentEvent) -> Result<(), HookError> {
        self.log(format!(
            "payment.failed {} {} ({})",
            e.reference, e.status, e.event_id
        ));
        Ok(())
    }
    async fn on_subscription_active(&self, e: &SubscriptionEvent) -> Result<(), HookError> {
        self.log(format!(
            "subscription.active org {} {}",
            e.organization_id, e.plan_code
        ));
        Ok(())
    }
    async fn on_subscription_ended(&self, e: &SubscriptionEvent) -> Result<(), HookError> {
        self.log(format!(
            "subscription.ended org {} {}",
            e.organization_id, e.plan_code
        ));
        Ok(())
    }
}

/// Hook delivery every second, reconciliation every 30 s, until `shutdown`.
pub fn spawn_background(
    state: &AppState,
    shutdown: tokio::sync::watch::Receiver<bool>,
) -> Vec<tokio::task::JoinHandle<()>> {
    let wait = |mut rx: tokio::sync::watch::Receiver<bool>| async move {
        let _ = rx.wait_for(|stop| *stop).await;
    };
    let outbox = Outbox::new(
        state.db.clone(),
        Arc::new(ShopHooks(state.events.clone())),
        OutboxConfig::default(),
    );
    let reconciler = state.reconciler.clone();
    let (a, b) = (shutdown.clone(), shutdown);
    vec![
        tokio::spawn(async move { outbox.run_every(Duration::from_secs(1), wait(a)).await }),
        tokio::spawn(async move { run_every(&reconciler, Duration::from_secs(30), wait(b)).await }),
    ]
}
