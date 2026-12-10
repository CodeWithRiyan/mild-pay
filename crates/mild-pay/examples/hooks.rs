//! Hooks: the app learns about settled payments through `PayHooks`. A hook
//! that fails is retried with backoff, always with the same event id, and
//! never fires again once it succeeded.
//!
//! ```text
//! cargo run -p mild-pay --example hooks
//! ```

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use chrono::{SubsecRound, Utc};
use mild_pay::hooks::{HookError, PayHooks, PaymentEvent};
use mild_pay::ledger::{self, ManualMethod, NewPayable, PayableRef};
use mild_pay::migration::{Migrator, MigratorTrait};
use mild_pay::outbox::{Outbox, OutboxConfig};

/// The app's side. Its first call fails, as if its own service were down.
#[derive(Default)]
struct App {
    calls: AtomicU32,
    first_event_id: std::sync::Mutex<Option<String>>,
}

#[async_trait::async_trait]
impl PayHooks for App {
    async fn on_payment_settled(&self, e: &PaymentEvent) -> Result<(), HookError> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        // the app would store event ids it handled, to ignore a repeat
        let first = self
            .first_event_id
            .lock()
            .unwrap()
            .get_or_insert_with(|| e.event_id.clone())
            .clone();
        let same_id = first == e.event_id;
        if n == 1 {
            println!(
                "  call {n}: {} settled, {} rupiah -> app is down, fails",
                e.kind, e.amount
            );
            return Err(HookError::new("permission service unavailable"));
        }
        println!(
            "  call {n}: {} settled, {} rupiah -> done (event id stable: {same_id})",
            e.kind, e.amount
        );
        Ok(())
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let db = mild_pay::db::connect("sqlite::memory:").await?;
    Migrator::up(&db, None).await?;
    let order = PayableRef::new("order", 3001);
    ledger::create_payable(
        &db,
        NewPayable {
            payable: order.clone(),
            amount_due: 50_000,
            organization_id: 1,
            unit_id: None,
        },
    )
    .await?;
    // the payment and its event are written in one transaction
    ledger::record_manual(&db, &order, ManualMethod::Cash, 50_000, 11).await?;

    let app = Arc::new(App::default());
    let outbox = Outbox::new(db.clone(), app.clone(), OutboxConfig::default());
    // in production: outbox.run_every(Duration::from_secs(1), shutdown).await
    let t0 = (Utc::now() + chrono::Duration::seconds(1)).trunc_subsecs(6);
    for (label, at) in [
        ("now", t0),
        ("+0.5 s", t0 + chrono::Duration::milliseconds(500)),
        ("+1 s", t0 + chrono::Duration::seconds(1)),
        ("+1 h", t0 + chrono::Duration::hours(1)),
    ] {
        let d = outbox.deliver_due(at).await?;
        println!(
            "deliver at {label:<6}: delivered {}, failed {}",
            d.delivered, d.failed
        );
    }
    assert_eq!(
        app.calls.load(Ordering::SeqCst),
        2,
        "failed once, delivered once, never again"
    );
    Ok(())
}
