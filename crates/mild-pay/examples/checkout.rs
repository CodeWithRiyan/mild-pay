//! Online checkout with a gateway (the in-memory one, so it runs anywhere):
//! the customer pays, the webhook confirms it; a second payment's webhook is
//! lost and `check_now` finds it; then a partial refund and the audit trace.
//!
//! ```text
//! cargo run -p mild-pay --example checkout
//! ```

use std::time::Duration;

use mild_pay::checkout::{Checkouts, GatewayConfig, NewCheckout};
use mild_pay::gateway::Gateways;
use mild_pay::ledger::{self, NewPayable, PayableRef};
use mild_pay::migration::{Migrator, MigratorTrait};
use mild_pay::query::{self, TracedCause};
use mild_pay::reconcile::{ReconcileConfig, Reconciler};
use mild_pay::testing::InMemoryGateway;
use mild_pay::webhook::{Incoming, Outcome, process};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let db = mild_pay::db::connect("sqlite::memory:").await?;
    Migrator::up(&db, None).await?;

    // a gateway called "demo"; in production: MidtransGateway / XenditGateway
    let gateway = InMemoryGateway::new("demo");
    let gateways = Gateways::new().with(gateway.clone());
    let checkouts = Checkouts::new(
        db.clone(),
        gateways.clone(),
        GatewayConfig {
            primary: "demo".into(),
            fallback: None,
        },
    )?;

    let order = PayableRef::new("order", 2001);
    ledger::create_payable(
        &db,
        NewPayable {
            payable: order.clone(),
            amount_due: 150_000,
            organization_id: 1,
            unit_id: None,
        },
    )
    .await?;

    // 1. open a checkout; the customer is sent to `redirect_url`
    let opened = checkouts
        .open(NewCheckout {
            payable: order.clone(),
            amount: 150_000,
            description: "Subscription Pro, 1 month".into(),
            payer_email: Some("owner@example.com".into()),
            success_url: None,
            failure_url: None,
            expires_in: Duration::from_secs(30 * 60),
            opened_by: None, // the customer opened it
        })
        .await?;
    let payment = opened.payment;
    let t = ledger::totals(&db, &order).await?;
    println!(
        "checkout opened: status {}, reserved {}, available {}",
        payment.status.as_str(),
        t.reserved,
        t.available
    );

    // 2. the customer pays at the gateway, which then notifies us
    gateway.pay(&payment.reference);
    let notification = Incoming {
        provider: "demo",
        reference: payment.reference.clone(),
        event_id: "demo-event-1".into(),
        amount: 150_000,
        payload_hash: "0".repeat(64),
    };
    // mild-pay asks the gateway for the status before it believes the notification
    let outcome = process(&db, &gateways, &notification).await?;
    println!("webhook: {}", outcome.label());
    assert!(matches!(outcome, Outcome::Applied { .. }));
    // the same notification again changes nothing
    println!(
        "same webhook again: {}",
        process(&db, &gateways, &notification).await?.label()
    );
    println!(
        "order settled: {}",
        ledger::totals(&db, &order).await?.is_settled()
    );

    // 3. 50000 back to the customer through the gateway, requested by staff member 7
    ledger::refund_gateway_payment(&db, &gateways, payment.id, 50_000, "one item returned", 7)
        .await?;
    let t = ledger::totals(&db, &order).await?;
    println!(
        "after refund: paid {}, refunded {}, balance {}",
        t.paid, t.refunded, t.balance
    );

    // 4. a second order whose webhook never arrives: check it now
    let second = PayableRef::new("order", 2002);
    ledger::create_payable(
        &db,
        NewPayable {
            payable: second.clone(),
            amount_due: 75_000,
            organization_id: 1,
            unit_id: None,
        },
    )
    .await?;
    let lost = checkouts
        .open(NewCheckout {
            payable: second,
            amount: 75_000,
            description: "Add-on".into(),
            payer_email: None,
            success_url: None,
            failure_url: None,
            expires_in: Duration::from_secs(30 * 60),
            opened_by: None,
        })
        .await?
        .payment;
    gateway.pay(&lost.reference);
    let reconciler = Reconciler::new(db.clone(), gateways.clone(), ReconcileConfig::default());
    let checked = reconciler.check_now(lost.id, Some(7)).await?;
    println!(
        "lost webhook, checked now: {} (changed: {})",
        checked.payment.status.as_str(),
        checked.changed
    );

    // 5. every status change, with what caused it
    println!("history of the first payment:");
    for step in query::trace(&db, payment.id).await? {
        let cause = match step.cause {
            TracedCause::Webhook(e) => format!("webhook {}", e.provider_event_id),
            TracedCause::Reconcile(run) => format!("reconciliation run {}", run.id),
            TracedCause::Manual { user_id } => format!("staff #{user_id}"),
            TracedCause::Checkout => "customer checkout".into(),
            other => format!("{other:?}"),
        };
        let from = step
            .change
            .from_status
            .map(|s| s.as_str())
            .unwrap_or("created");
        println!("  {from} -> {}: {cause}", step.change.to_status.as_str());
    }
    Ok(())
}
