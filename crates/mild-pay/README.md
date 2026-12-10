# mild-pay

Payments for Indonesian apps, as a Rust library and a small command-line tool.
mild-pay takes online payments through **Midtrans** and **Xendit**, records
cashier payments (cash, bank transfer, card terminal), refunds, runs
**subscriptions** with dunning, and keeps an audit trail of every status
change. It works on **PostgreSQL** and **SQLite**, and amounts are whole Rupiah
(`i64`), never floating point.

It is built to be hard to get wrong with money:

- **The gateway is the source of truth.** A webhook is only a signal: mild-pay
  asks the gateway for the real status before it changes anything, so a forged
  or replayed notification cannot mark a payment paid.
- **Statuses only move forward** (`PENDING → FAILED → EXPIRED → PAID → REFUNDED`),
  so late or reordered notifications change nothing.
- **No overpayment, no over-refund.** Open checkouts reserve their amount, and
  the database itself (triggers on both PostgreSQL and SQLite) refuses a
  payment above what is due or a refund above what was paid.
- **Every status change is traced** to the webhook, reconciliation run, staff
  member, subscription job or checkout that caused it; the database refuses a
  change without a cause.
- **Lost webhooks are found** by a reconciler that asks the gateway about
  stale payments (one process at a time, through a lease).
- **Your app hears about everything** through `PayHooks`: events are written
  in the same transaction as the change and delivered with retries.
- **Secrets are scrubbed before logging or storage:** gateway keys,
  signatures, tokens and card/account numbers are removed from gateway and
  hook error messages by known patterns and field names.

mild-pay depends on no other module of your app. You plug it in: call its
functions, mount its webhook router, implement its hooks.

## Contents

- [Install](#install)
- [Features](#features)
- [Quick start: cashier payments](#quick-start-cashier-payments)
- [Online checkout](#online-checkout)
- [Receiving webhooks](#receiving-webhooks)
- [Subscriptions](#subscriptions)
- [Hooks: hearing about payments](#hooks-hearing-about-payments)
- [Command line](#command-line)
- [Examples](#examples)
- [More documentation](#more-documentation)

## Install

```toml
[dependencies]
mild-pay = "0.1"
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

or `cargo add mild-pay`. The command-line tool: `cargo install mild-pay`.

mild-pay needs Rust 1.91.1 or newer. SQLite is built in (no system library needed);
PostgreSQL 16 is what it is tested with.

## Features

| Feature | Default | What it adds |
|---|---|---|
| `subscription` | yes | Plans, subscriptions, renewal, dunning (`mild_pay::subscription`) and the `mild-pay subscriptions` command. Pulls in `chrono-tz` for local calendars. |
| `live` | no | For maintainers of mild-pay only: builds the live tests against the gateways' sandboxes. It adds nothing to the library. |

Without subscriptions (smaller build, no time-zone database):

```toml
[dependencies]
mild-pay = { version = "0.1", default-features = false }
```

The database schema is the same with or without a feature, so you can turn
`subscription` on later without a migration of your own.

## Quick start: cashier payments

Every payment belongs to a *payable*: one thing in your app that is paid for,
such as `("order", 1001)`, with the amount due.

```rust
use mild_pay::ledger::{self, ManualMethod, NewPayable, PayableRef};
use mild_pay::migration::{Migrator, MigratorTrait};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // any "postgres://…" or "sqlite:…" URL; here SQLite in memory
    let db = mild_pay::db::connect("sqlite::memory:").await?;
    Migrator::up(&db, None).await?;

    let order = PayableRef::new("order", 1001);
    ledger::create_payable(
        &db,
        NewPayable { payable: order.clone(), amount_due: 1_000_000, organization_id: 1, unit_id: None },
    )
    .await?;

    // a down payment in cash, checked by staff member 11, then the rest by transfer
    ledger::record_manual(&db, &order, ManualMethod::Cash, 300_000, 11).await?;
    ledger::record_manual(&db, &order, ManualMethod::Transfer, 700_000, 12).await?;

    let totals = ledger::totals(&db, &order).await?;
    assert_eq!((totals.due, totals.paid, totals.balance), (1_000_000, 1_000_000, 0));
    assert!(totals.is_settled());

    // paying more than what is due is refused
    assert!(ledger::record_manual(&db, &order, ManualMethod::Cash, 1, 11).await.is_err());
    Ok(())
}
```

## Online checkout

`Checkouts` opens a hosted payment page at the configured gateway and records
a `PENDING` payment. `gateway.primary` is used first; `gateway.fallback` only
when the primary is unreachable or fails with a 5xx, never on a 4xx.

```rust,no_run
use std::time::Duration;

use mild_pay::checkout::{Checkouts, GatewayConfig, NewCheckout};
use mild_pay::gateway::Gateways;
use mild_pay::ledger::PayableRef;
use mild_pay::midtrans::{MidtransConfig, MidtransGateway};
use mild_pay::xendit::{XenditConfig, XenditGateway};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let db = mild_pay::db::connect_from_env().await?; // DATABASE_URL, or ./mild_pay.db

    // keys come from the environment, never from a file in your repository
    let midtrans = MidtransConfig::new(std::env::var("MIDTRANS_SERVER_KEY")?);
    let xendit = XenditConfig::new(std::env::var("XENDIT_SECRET_KEY")?, std::env::var("XENDIT_CALLBACK_TOKEN")?);
    let gateways = Gateways::new()
        .with(MidtransGateway::sandbox(&midtrans)?)
        .with(XenditGateway::new(&xendit, mild_pay::xendit::API_URL)?);

    let checkouts = Checkouts::new(
        db,
        gateways,
        GatewayConfig { primary: "midtrans".into(), fallback: Some("xendit".into()) },
    )?;
    let opened = checkouts
        .open(NewCheckout {
            payable: PayableRef::new("order", 1001), // created with ledger::create_payable
            amount: 150_000,
            description: "Subscription Pro, 1 month".into(),
            payer_email: Some("owner@example.com".into()),
            success_url: Some("https://app.example.com/paid".into()),
            failure_url: None,
            expires_in: Duration::from_secs(30 * 60),
            opened_by: None, // the customer; Some(staff_id) when staff opens it
        })
        .await?;
    println!("send the customer to {}", opened.redirect_url);
    Ok(())
}
```

The whole flow, runnable without any account (it uses
`mild_pay::testing::InMemoryGateway`), is in
[`examples/checkout.rs`](examples/checkout.rs).

## Receiving webhooks

Mount the router in your axum app. It authenticates Midtrans notifications
(SHA-512 signature) and Xendit callbacks (`x-callback-token`), both compared in
constant time, then confirms the status with the gateway.

```rust,no_run
use mild_pay::gateway::Gateways;
use mild_pay::midtrans::{MidtransConfig, MidtransGateway};
use mild_pay::webhook::{WebhookState, router};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let db = mild_pay::db::connect_from_env().await?;
    let midtrans = MidtransConfig::new(std::env::var("MIDTRANS_SERVER_KEY")?);
    let state = WebhookState {
        db,
        gateways: Gateways::new().with(MidtransGateway::sandbox(&midtrans)?),
        midtrans: Some(midtrans), // POST /webhooks/midtrans
        xendit: None,             // POST /webhooks/xendit when configured
    };
    let app = axum::Router::new().merge(router(state)); // next to your own routes
    let listener = tokio::net::TcpListener::bind("127.0.0.1:8080").await?;
    axum::serve(listener, app).await?;
    Ok(())
}
```

Set the notification URL in the Midtrans dashboard to
`https://your-app/webhooks/midtrans` and in Xendit to `https://your-app/webhooks/xendit`.

## Subscriptions

With the `subscription` feature: plans (`pro`, monthly or yearly), renewal at
local midnight in the subscription's time zone, retries 1, 3 and 5 days after an
unpaid period starts, and the end after 7 days. Periods count from the first
day, so a subscription started on 31 January renews on 28 February, 31 March,
30 April.

```rust
use chrono::NaiveDate;
use mild_pay::checkout::{Checkouts, GatewayConfig};
use mild_pay::entity::plan::PlanPeriod;
use mild_pay::gateway::Gateways;
use mild_pay::migration::{Migrator, MigratorTrait};
use mild_pay::subscription::{self, NewPlan, NewSubscription, SubscriptionConfig, Subscriptions};
use mild_pay::testing::InMemoryGateway;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let db = mild_pay::db::connect("sqlite::memory:").await?;
    Migrator::up(&db, None).await?;
    let checkouts = Checkouts::new(
        db.clone(),
        Gateways::new().with(InMemoryGateway::new("demo")),
        GatewayConfig { primary: "demo".into(), fallback: None },
    )?;
    let subscriptions = Subscriptions::new(db.clone(), checkouts, SubscriptionConfig::default())?;

    subscription::create_plan(&db, NewPlan { plan_code: "pro".into(), price: 150_000, period: PlanPeriod::Month })
        .await?;
    let sub = subscriptions
        .subscribe(NewSubscription {
            organization_id: 42,
            plan_code: "pro".into(),
            timezone: "Asia/Jakarta".into(),
            start_date: NaiveDate::from_ymd_opt(2026, 1, 31).unwrap(),
        })
        .await?;

    let wib = |t: chrono::DateTime<chrono::Utc>| t.with_timezone(&chrono_tz::Asia::Jakarta).date_naive();
    assert_eq!(wib(sub.current_period_end), NaiveDate::from_ymd_opt(2026, 2, 28).unwrap());

    // call this every minute (`mild-pay serve` does): renews, retries, ends
    let summary = subscriptions.run_due(chrono::Utc::now()).await?;
    println!("{summary:?}");
    Ok(())
}
```

The full timeline (renewals, retries, end) is in
[`examples/subscription.rs`](examples/subscription.rs).

## Hooks: hearing about payments

Implement the methods you need; the others do nothing. Every event carries an
`event_id` that stays the same across retries, for idempotency.

```rust
use std::sync::Arc;

use mild_pay::hooks::{HookError, PayHooks, PaymentEvent, SubscriptionEvent};
use mild_pay::ledger::{self, ManualMethod, NewPayable, PayableRef};
use mild_pay::migration::{Migrator, MigratorTrait};
use mild_pay::outbox::{Outbox, OutboxConfig};

struct MyApp;

#[async_trait::async_trait]
impl PayHooks for MyApp {
    async fn on_payment_settled(&self, e: &PaymentEvent) -> Result<(), HookError> {
        println!("{} {} paid: {} rupiah", e.payable_type, e.payable_id, e.amount);
        Ok(()) // an Err is retried after 1 s, 5 s, 30 s, 5 min, then hourly
    }
    async fn on_subscription_active(&self, e: &SubscriptionEvent) -> Result<(), HookError> {
        println!("grant {} to organization {}", e.plan_code, e.organization_id);
        Ok(())
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let db = mild_pay::db::connect("sqlite::memory:").await?;
    Migrator::up(&db, None).await?;
    let order = PayableRef::new("order", 7);
    ledger::create_payable(&db, NewPayable { payable: order.clone(), amount_due: 50_000, organization_id: 1, unit_id: None })
        .await?;
    ledger::record_manual(&db, &order, ManualMethod::Cash, 50_000, 11).await?;

    let outbox = Outbox::new(db, Arc::new(MyApp), OutboxConfig::default());
    // one pass here; in your app: outbox.run_every(Duration::from_secs(1), shutdown).await
    let delivered = outbox.deliver_due(chrono::Utc::now() + chrono::Duration::seconds(1)).await?;
    assert_eq!(delivered.delivered, 1);
    Ok(())
}
```

`async-trait` is needed in your `Cargo.toml` to implement `PayHooks`.

## Command line

```text
mild-pay migrate                   apply the database migrations
mild-pay reconcile [--once]        ask the gateways about stale payments (every RECONCILE_INTERVAL_SECS)
mild-pay subscriptions [--once]    renew, retry and end subscriptions (needs GATEWAY_PRIMARY)
mild-pay serve                     webhooks on BIND_ADDR + the reconcile and subscription loops
```

Settings come from the environment (and `./.env`); the main ones:

| Variable | Meaning |
|---|---|
| `DATABASE_URL` | `postgres://…` or `sqlite:…`; unset: `./mild_pay.db` |
| `GATEWAY_PRIMARY`, `GATEWAY_FALLBACK` | `midtrans` or `xendit` |
| `MIDTRANS_SERVER_KEY` | enables Midtrans (`MIDTRANS_PRODUCTION=true` for live hosts) |
| `XENDIT_SECRET_KEY`, `XENDIT_CALLBACK_TOKEN` | enable Xendit |
| `BIND_ADDR` | where `serve` listens, default `127.0.0.1:8080` |

All of them, with defaults, are in the [guide](docs/guide.md#configuration).

## Examples

Each runs without accounts or network:

```text
cargo run -p mild-pay --example cashier        # down payment, final payment, refund
cargo run -p mild-pay --example checkout       # gateway checkout, webhook, lost webhook, audit trail
cargo run -p mild-pay --example subscription   # renewals, dunning, end, in Jakarta time
cargo run -p mild-pay --example hooks          # a failing hook retried, delivered once
```

## More documentation

- [Guide](docs/guide.md): every feature, how to use it, with examples.
- [Architecture](docs/architecture.md): how the code and the database are organised, and where each guarantee is enforced.
- API reference: `cargo doc -p mild-pay --open`, or docs.rs once published.

## License

Licensed under either of the Apache License, Version 2.0 (`LICENSE-APACHE`)
or the MIT license (`LICENSE-MIT`), at your option.
