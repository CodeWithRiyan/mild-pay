# mild-pay guide

How to use every part of mild-pay, with examples. Each Rust example below is a
complete program and is run as a test (`cargo test -p mild-pay --doc`), so it
works as written. They use SQLite in memory and
`mild_pay::testing::InMemoryGateway`, so they need no account or network;
swap in a real database URL and `MidtransGateway` / `XenditGateway` for
production.

1. [Concepts](#1-concepts)
2. [Database setup](#2-database-setup)
3. [Payables and cashier payments](#3-payables-and-cashier-payments)
4. [Gateways](#4-gateways)
5. [Online checkout](#5-online-checkout)
6. [Webhooks](#6-webhooks)
7. [Reconciliation](#7-reconciliation)
8. [Refunds](#8-refunds)
9. [Subscriptions](#9-subscriptions)
10. [Hooks and the outbox](#10-hooks-and-the-outbox)
11. [Audit trail and queries](#11-audit-trail-and-queries)
12. [Security](#12-security)
13. [Configuration](#configuration)
14. [Command line](#14-command-line)
15. [Testing your app](#15-testing-your-app)

## 1. Concepts

**Payable.** One thing in your app that is paid for, named by a type and an id:
`PayableRef::new("order", 1001)`, `("subscription_period", 7)`, … It holds the
amount due. Every payment belongs to one payable, and mild-pay computes its
totals.

**Payment.** Either a `GATEWAY` payment (a checkout at Midtrans, Xendit, …) or
a `MANUAL` payment (taken by a cashier: `CASH`, `TRANSFER` or `EDC`, always with
the id of the staff member who checked it).

**Status.** `PENDING`, `FAILED`, `EXPIRED`, `PAID`, `REFUNDED`, in that order.
A status only ever moves to a later one (`PAID` never goes back to `PENDING`),
so the result of a set of notifications does not depend on the order they
arrive in. A `FAILED` payment can still become `PAID`: with Snap a customer
whose card was declined can pay by transfer on the same page.

**Amounts** are whole Rupiah in an `i64`. Gateway amounts such as
`"150000.00"` are parsed exactly; anything that is not a whole Rupiah amount is
rejected.

**Reference.** Each payment gets a reference like `PAY-20261121-7F3K8Q`
(UTC date and 6 characters without look-alikes). It is the order id sent to the
gateway.

**Cause.** Every status change records what caused it: a webhook, a
reconciliation run, a staff member, the subscription job, or the customer's
own checkout. See [section 11](#11-audit-trail-and-queries).

## 2. Database setup

mild-pay works on PostgreSQL and SQLite. Connect, then apply the migrations
(they are idempotent; the CLI does the same with `mild-pay migrate`):

```rust
use mild_pay::migration::{Migrator, MigratorTrait};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // "postgres://user:password@host/db" or "sqlite://path/file.db?mode=rwc"
    let db = mild_pay::db::connect("sqlite::memory:").await?;
    Migrator::up(&db, None).await?;
    assert!(Migrator::get_pending_migrations(&db).await?.is_empty());
    Ok(())
}
```

- `db::connect(url)` turns on, for SQLite, WAL mode, a 5-second busy timeout
  and foreign keys. An in-memory SQLite database lives on one connection that
  is never closed.
- `db::connect_from_env()` uses `DATABASE_URL` when it is set and not empty;
  otherwise it uses the SQLite file `./mild_pay.db` (created if missing) and
  logs one warning naming the file.
- All tables start with `pay_`; the list is in [architecture](architecture.md#database).

## 3. Payables and cashier payments

```rust
use mild_pay::ledger::{self, LedgerError, ManualMethod, NewPayable, PayableRef};
use mild_pay::migration::{Migrator, MigratorTrait};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let db = mild_pay::db::connect("sqlite::memory:").await?;
    Migrator::up(&db, None).await?;

    let order = PayableRef::new("order", 1001);
    ledger::create_payable(
        &db,
        NewPayable { payable: order.clone(), amount_due: 1_000_000, organization_id: 1, unit_id: None },
    )
    .await?;

    // record_manual(payable, method, amount, verified_by)
    let dp = ledger::record_manual(&db, &order, ManualMethod::Cash, 300_000, 11).await?;
    assert_eq!(dp.verified_by, Some(11));

    // more than the balance is refused; nothing is written
    let err = ledger::record_manual(&db, &order, ManualMethod::Edc, 700_001, 11).await.unwrap_err();
    assert!(matches!(err, LedgerError::Overpayment { amount: 700_001, available: 700_000 }));

    ledger::record_manual(&db, &order, ManualMethod::Transfer, 700_000, 12).await?;
    let t = ledger::totals(&db, &order).await?;
    assert_eq!((t.due, t.paid, t.refunded, t.balance, t.reserved, t.available), (1_000_000, 1_000_000, 0, 0, 0, 0));
    assert!(t.is_settled());
    Ok(())
}
```

`ledger::totals` returns, in whole Rupiah:

| Field | Meaning |
|---|---|
| `due` | the payable's amount due |
| `paid` | sum of payments that were paid (`PAID` or `REFUNDED`) |
| `refunded` | sum of refunds that did not fail (pending ones included) |
| `balance` | `due − paid + refunded`: what is still to pay |
| `reserved` | open checkouts (could still be paid at a gateway) + refunds not confirmed yet |
| `available` | `balance − reserved`: the most a new payment may be |

A new payment, at the counter or online, may not exceed `available`. Two
cashiers taking the last payment at the same moment cannot both succeed:
writes for one payable are serialised, and the database refuses an overpayment
too (triggers on PostgreSQL and SQLite). If a gateway ever accepts money it
should not have, the payment is still recorded and `ledger::overpaid_payables`
lists the payable for a manual refund.

## 4. Gateways

A gateway is anything that implements `mild_pay::gateway::Gateway`: open a
checkout, cancel it, report a payment's status, refund it. mild-pay ships:

| Gateway | Construct | Provider name |
|---|---|---|
| Midtrans (Snap checkout, Core API status/refund) | `MidtransGateway::sandbox(&cfg)` / `::production(&cfg)` | `midtrans` |
| Xendit (invoices) | `XenditGateway::new(&cfg, xendit::API_URL)` | `xendit` |
| In memory, for tests and demos | `InMemoryGateway::new("demo")` | what you choose |

Register them in a `Gateways` set; a payment's `provider` column picks its gateway.

Errors tell whether another gateway may help (`allows_fallback`: connection
errors and 5xx, never 4xx) and whether the request may have gone through even
though it failed (`may_have_succeeded`: no answer, or a 5xx).

Your own gateway (a bank, a local aggregator) is one trait away:

```rust
use mild_pay::entity::payment;
use mild_pay::gateway::{
    CheckoutRequest, CheckoutSession, Gateway, GatewayError, GatewayStatus, Gateways, RefundRequest, RefundResult,
};

struct MyBank;

#[async_trait::async_trait]
impl Gateway for MyBank {
    fn provider(&self) -> &str {
        "mybank" // stored in pay_payments.provider
    }
    async fn create_checkout(&self, req: &CheckoutRequest) -> Result<CheckoutSession, GatewayError> {
        // call the bank's API with req.reference, req.amount, req.expires_at, …
        Ok(CheckoutSession {
            provider_reference: format!("bank-{}", req.reference),
            redirect_url: format!("https://bank.example/pay/{}", req.reference),
        })
    }
    async fn cancel_checkout(&self, _payment: &payment::Model) -> Result<(), GatewayError> {
        Err(GatewayError::Rejected("this bank cannot cancel".into()))
    }
    async fn status(&self, _payment: &payment::Model) -> Result<GatewayStatus, GatewayError> {
        Ok(GatewayStatus::NotFound)
    }
    async fn refund(&self, _payment: &payment::Model, _req: &RefundRequest) -> Result<RefundResult, GatewayError> {
        Err(GatewayError::Rejected("refunds are done at the branch".into()))
    }
}

fn main() {
    let gateways = Gateways::new().with(MyBank);
    assert!(gateways.get("mybank").is_some());
}
```

The starter's `FakeGateway` (in this repository, `starter/src/fake.rs`) is a
complete example with a local pay page and signed webhooks.

## 5. Online checkout

```rust
use std::time::Duration;

use mild_pay::checkout::{CheckoutError, Checkouts, CloseOutcome, GatewayConfig, NewCheckout};
use mild_pay::gateway::Gateways;
use mild_pay::ledger::{self, LedgerError, ManualMethod, NewPayable, PayableRef};
use mild_pay::migration::{Migrator, MigratorTrait};
use mild_pay::status::PaymentStatus;
use mild_pay::testing::InMemoryGateway;

fn link(order: &PayableRef, amount: i64) -> NewCheckout {
    NewCheckout {
        payable: order.clone(),
        amount,
        description: "Order 1001".into(),
        payer_email: None,
        success_url: None,
        failure_url: None,
        expires_in: Duration::from_secs(30 * 60),
        opened_by: None,
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let db = mild_pay::db::connect("sqlite::memory:").await?;
    Migrator::up(&db, None).await?;
    let checkouts = Checkouts::new(
        db.clone(),
        Gateways::new().with(InMemoryGateway::new("demo")),
        GatewayConfig { primary: "demo".into(), fallback: None },
    )?;
    let order = PayableRef::new("order", 1001);
    ledger::create_payable(&db, NewPayable { payable: order.clone(), amount_due: 200_000, organization_id: 1, unit_id: None })
        .await?;

    let opened = checkouts.open(link(&order, 200_000)).await?;
    assert_eq!(opened.payment.status, PaymentStatus::Pending);
    assert_eq!(opened.payment.checkout_url.as_deref(), Some(opened.redirect_url.as_str()));

    // the open link reserves the amount: the counter cannot take it too
    let t = ledger::totals(&db, &order).await?;
    assert_eq!((t.reserved, t.available), (200_000, 0));
    let err = ledger::record_manual(&db, &order, ManualMethod::Cash, 200_000, 3).await.unwrap_err();
    assert!(matches!(err, LedgerError::Overpayment { .. }));
    assert!(matches!(checkouts.open(link(&order, 1)).await, Err(CheckoutError::Ledger(_))));

    // staff member 3 closes the link (the gateway is asked to cancel it)
    assert_eq!(checkouts.close(opened.payment.id, 3).await?, CloseOutcome::Closed);
    ledger::record_manual(&db, &order, ManualMethod::Cash, 200_000, 3).await?;
    assert!(ledger::totals(&db, &order).await?.is_settled());
    Ok(())
}
```

What to know:

- **The payable must exist**, and the amount may not exceed its `available`.
  The organization and unit come from the payable.
- **The payment row is written before the gateway is called**, so a fast
  webhook always finds it. If no gateway opens the checkout, the payment
  becomes `FAILED` and the error says which gateway failed and why.
- **Fallback:** with `GatewayConfig { primary, fallback: Some(..) }`, the
  fallback is tried only when the primary is unreachable or answers 5xx. A 4xx
  means the request itself was refused; another gateway would not fix it.
- **`opened_by`:** `None` when the customer opened the checkout, `Some(staff_id)`
  when staff opened it for them; it is recorded as the cause.
- **Closing a link** (`Checkouts::close(payment_id, staff_id)`) first asks the
  gateway (if the customer just paid, you get `CloseOutcome::Paid`), then
  cancels it there. A Midtrans Snap page whose customer has not picked a
  method yet cannot be cancelled; it stays reserved until it expires (plus
  `checkout::CLOSE_MARGIN`, 10 minutes), then reconciliation closes it.

## 6. Webhooks

`webhook::router(WebhookState)` gives `POST /webhooks/midtrans` and
`POST /webhooks/xendit` (each only when its config is set); mount it in your
axum app (see the README). For each notification:

1. it is authenticated: the Midtrans `signature_key` (SHA-512 of
   `order_id + status_code + gross_amount + server_key`) or the Xendit
   `x-callback-token`, compared in constant time;
2. the amount must be whole Rupiah and match the payment; the currency must be IDR;
3. an event already processed is acknowledged and ignored (`pay_webhook_events`);
4. **the gateway is asked for the status**, and that answer is applied. The
   notification's own status is never trusted;
5. the event and the status change are written in one transaction.

| HTTP | When |
|---|---|
| 200 | `applied`, `unchanged`, `duplicate`, `ignored_not_gateway`, `ignored_unknown_status` |
| 400 | the body is not a notification |
| 401 | wrong signature or callback token |
| 404 | no payment with that reference (not recorded: the gateway retries) |
| 422 | amount not whole Rupiah, different from the payment's, or not IDR |
| 503 | the gateway could not be asked or does not know the payment yet (not recorded: it retries) |
| 500 | database error |

Other providers (your own gateway, the starter's fake) authenticate their
request themselves and then call the same processing:

```rust
use std::time::Duration;

use mild_pay::checkout::{Checkouts, GatewayConfig, NewCheckout};
use mild_pay::gateway::Gateways;
use mild_pay::ledger::{self, NewPayable, PayableRef};
use mild_pay::migration::{Migrator, MigratorTrait};
use mild_pay::status::PaymentStatus;
use mild_pay::testing::InMemoryGateway;
use mild_pay::webhook::{Incoming, process};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let db = mild_pay::db::connect("sqlite::memory:").await?;
    Migrator::up(&db, None).await?;
    let gateway = InMemoryGateway::new("demo");
    let gateways = Gateways::new().with(gateway.clone());
    let checkouts = Checkouts::new(db.clone(), gateways.clone(), GatewayConfig { primary: "demo".into(), fallback: None })?;
    let order = PayableRef::new("order", 5);
    ledger::create_payable(&db, NewPayable { payable: order.clone(), amount_due: 90_000, organization_id: 1, unit_id: None })
        .await?;
    let payment = checkouts
        .open(NewCheckout {
            payable: order,
            amount: 90_000,
            description: "Order 5".into(),
            payer_email: None,
            success_url: None,
            failure_url: None,
            expires_in: Duration::from_secs(600),
            opened_by: None,
        })
        .await?
        .payment;

    // your handler has checked the request's signature; now:
    let incoming = Incoming {
        provider: "demo",
        reference: payment.reference.clone(),
        event_id: "evt-123".into(),             // unique per event at the provider
        amount: 90_000,                         // the amount the notification claims
        payload_hash: "0".repeat(64),           // SHA-256 of the raw body, hex
    };
    // the customer has not paid yet: the gateway says PENDING, nothing changes
    assert_eq!(process(&db, &gateways, &incoming).await?.label(), "unchanged");

    gateway.pay(&payment.reference);
    let second = Incoming { event_id: "evt-124".into(), ..incoming };
    assert_eq!(process(&db, &gateways, &second).await?.label(), "applied");
    let row = mild_pay::query::payment_by_reference(&db, &payment.reference).await?.unwrap();
    assert_eq!(row.status, PaymentStatus::Paid);
    Ok(())
}
```

## 7. Reconciliation

Webhooks get lost. `Reconciler::run_once` asks the gateway about every
gateway payment still `PENDING` (and open checkouts that `FAILED`) after
`pending_after` (10 minutes by default), and applies the answer like a
webhook would. Only one process reconciles at a time: it takes a lease
(`pay_reconcile_lease`, 60 seconds, renewed before each payment); another
process gets `RunOutcome::Skipped`. Every run is recorded in
`pay_reconcile_runs` with the counts and the last error.

`Reconciler::check_now(payment_id, requested_by)` checks one payment right away,
whatever its age, records it as its own run, and returns what happened:

```rust
use std::time::Duration;

use mild_pay::checkout::{Checkouts, GatewayConfig, NewCheckout};
use mild_pay::gateway::{GatewayStatus, Gateways};
use mild_pay::ledger::{self, NewPayable, PayableRef};
use mild_pay::migration::{Migrator, MigratorTrait};
use mild_pay::reconcile::{ReconcileConfig, Reconciler, RunOutcome};
use mild_pay::status::PaymentStatus;
use mild_pay::testing::InMemoryGateway;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let db = mild_pay::db::connect("sqlite::memory:").await?;
    Migrator::up(&db, None).await?;
    let gateway = InMemoryGateway::new("demo");
    let gateways = Gateways::new().with(gateway.clone());
    let checkouts = Checkouts::new(db.clone(), gateways.clone(), GatewayConfig { primary: "demo".into(), fallback: None })?;
    let order = PayableRef::new("order", 9);
    ledger::create_payable(&db, NewPayable { payable: order.clone(), amount_due: 10_000, organization_id: 1, unit_id: None })
        .await?;
    let payment = checkouts
        .open(NewCheckout {
            payable: order,
            amount: 10_000,
            description: "Order 9".into(),
            payer_email: None,
            success_url: None,
            failure_url: None,
            expires_in: Duration::from_secs(600),
            opened_by: None,
        })
        .await?
        .payment;
    gateway.pay(&payment.reference); // ... and its webhook never arrives

    let reconciler = Reconciler::new(db.clone(), gateways, ReconcileConfig::default());
    let checked = reconciler.check_now(payment.id, Some(7)).await?; // staff member 7 asked
    assert!(checked.changed);
    assert_eq!(checked.answer, GatewayStatus::Known(PaymentStatus::Paid));
    assert_eq!(checked.payment.status, PaymentStatus::Paid);

    // the scheduled kind: younger than 10 minutes, so nothing to check yet
    let RunOutcome::Completed(report) = reconciler.run_once().await? else { unreachable!() };
    assert_eq!(report.payments_checked, 0);
    Ok(())
}
```

In production `mild-pay serve` (or `mild-pay reconcile`) runs it every
`RECONCILE_INTERVAL_SECS`; in your own process use
`mild_pay::reconcile::run_every(&reconciler, interval, shutdown)`.

## 8. Refunds

Full or partial; never more than what is left of the payment (checked in code
and by a database trigger). Gateway payments are refunded through their
gateway, cashier payments by a cashier:

```rust
use std::time::Duration;

use mild_pay::checkout::{Checkouts, GatewayConfig, NewCheckout};
use mild_pay::entity::refund::RefundStatus;
use mild_pay::gateway::Gateways;
use mild_pay::history::Cause;
use mild_pay::ledger::{self, LedgerError, ManualMethod, NewPayable, PayableRef};
use mild_pay::migration::{Migrator, MigratorTrait};
use mild_pay::status::PaymentStatus;
use mild_pay::testing::InMemoryGateway;
use mild_pay::transition::apply_status;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let db = mild_pay::db::connect("sqlite::memory:").await?;
    Migrator::up(&db, None).await?;
    let gateway = InMemoryGateway::new("demo");
    let gateways = Gateways::new().with(gateway.clone());
    let checkouts = Checkouts::new(db.clone(), gateways.clone(), GatewayConfig { primary: "demo".into(), fallback: None })?;
    let order = PayableRef::new("order", 11);
    ledger::create_payable(&db, NewPayable { payable: order.clone(), amount_due: 1_000_000, organization_id: 1, unit_id: None })
        .await?;
    let cash = ledger::record_manual(&db, &order, ManualMethod::Cash, 300_000, 11).await?;
    let online = checkouts
        .open(NewCheckout {
            payable: order.clone(),
            amount: 700_000,
            description: "Order 11, rest".into(),
            payer_email: None,
            success_url: None,
            failure_url: None,
            expires_in: Duration::from_secs(600),
            opened_by: None,
        })
        .await?
        .payment;
    gateway.pay(&online.reference);
    // (normally a webhook or reconciliation does this)
    apply_status(&db, online.id, PaymentStatus::Paid, Cause::Manual { user_id: 1 }).await?;

    // 250000 back through the gateway, requested by staff member 7
    let r = ledger::refund_gateway_payment(&db, &gateways, online.id, 250_000, "one item returned", 7).await?;
    assert_eq!(r.status, RefundStatus::Succeeded);
    // 100000 of the cash back, handed over by cashier 12
    ledger::record_manual_refund(&db, cash.id, ManualMethod::Cash, 100_000, 12, "discount").await?;

    let t = ledger::totals(&db, &order).await?;
    assert_eq!((t.paid, t.refunded, t.balance), (1_000_000, 350_000, 350_000));

    // never more than what was paid
    let err = ledger::refund_gateway_payment(&db, &gateways, online.id, 450_001, "", 7).await.unwrap_err();
    assert!(matches!(err, LedgerError::ExceedsRefundable { refundable: 450_000, .. }));
    Ok(())
}
```

- A refund the gateway declines is `FAILED` and counts for nothing
  (`LedgerError::Gateway`).
- A refund without a clear answer (timeout, 5xx) stays `PENDING` and keeps its
  amount reserved (`LedgerError::RefundUncertain { refund_id, .. }`). Resend it
  with `ledger::retry_gateway_refund(db, gateways, refund_id, staff_id)`: the
  same idempotency key is sent, so it is never refunded twice.
- A payment becomes `REFUNDED` once refunds cover all of it. A `SUCCEEDED`
  refund is final: the database refuses to change or delete it.

## 9. Subscriptions

Requires the `subscription` feature (on by default).

- **Plans** (`pay_plans`): a `plan_code` that is a lowercase slug (`pro`,
  `team-annual`), a price, and a period (`PlanPeriod::Month` or `Year`).
- **Subscriptions** (`pay_subscriptions`): one live subscription per
  organization; `ACTIVE`, `PAST_DUE` or `ENDED`.
- Each **period** is a payable `("subscription_period", id)`, so it is paid
  with a checkout link or at the counter like anything else.

`Subscriptions::run_due(now)` moves every live subscription along; run it
every minute (`mild-pay serve` and `mild-pay subscriptions` do):

| Situation | What happens |
|---|---|
| the period is paid and ends | next period, its payable and a checkout link; stays `ACTIVE` |
| the period is unpaid and a retry is due (days 1, 3, 5) | the old link is closed, a new one opened; `PAST_DUE` |
| the period is paid while `PAST_DUE` | `ACTIVE` again; the billing day does not move |
| the period is unpaid at the end of grace (day 7) | `ENDED`, `ended_at` exactly then, open links closed |

Days are calendar days in the subscription's time zone, and boundaries are
local midnight. Period `n` starts at `start_date + n` months, counted from the
start, so there is no drift (31 Jan → 28 Feb → 31 Mar). A run that comes late
catches up in one go. Change the schedule with
`SubscriptionConfig { retry_days: [1, 3, 5], grace_days: 7 }` (grace must be
after the last retry and under 28 days).

```rust
use chrono::{DateTime, NaiveDate, Utc};
use mild_pay::checkout::{Checkouts, GatewayConfig};
use mild_pay::entity::plan::PlanPeriod;
use mild_pay::entity::subscription::{Entity as Subscription, SubscriptionStatus};
use mild_pay::gateway::Gateways;
use mild_pay::migration::{Migrator, MigratorTrait};
use mild_pay::subscription::{self, NewPlan, NewSubscription, SubscriptionConfig, Subscriptions};
use mild_pay::testing::InMemoryGateway;
use sea_orm::EntityTrait;

fn utc(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
}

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
            start_date: NaiveDate::from_ymd_opt(2026, 3, 31).unwrap(),
        })
        .await?;
    // 2026-03-31 00:00 WIB is 2026-03-30 17:00 UTC
    assert_eq!(sub.current_period_start, utc("2026-03-30T17:00:00Z"));

    subscriptions.run_due(sub.current_period_start).await?; // opens the first link
    let link = subscription::current_checkout(&db, sub.id).await?.expect("an open link");
    println!("pay at {}", link.checkout_url.unwrap());

    // never paid: retries on 1, 3 and 5 April, ends on 7 April 00:00 WIB
    for retry in ["2026-03-31T17:00:00Z", "2026-04-02T17:00:00Z", "2026-04-04T17:00:00Z"] {
        assert_eq!(subscriptions.run_due(utc(retry)).await?.retried, 1);
    }
    assert_eq!(subscriptions.run_due(utc("2026-04-06T16:59:59Z")).await?.ended, 0);
    assert_eq!(subscriptions.run_due(utc("2026-04-06T17:00:00Z")).await?.ended, 1);
    let ended = Subscription::find_by_id(sub.id).one(&db).await?.unwrap();
    assert_eq!((ended.status, ended.ended_at), (SubscriptionStatus::Ended, Some(utc("2026-04-06T17:00:00Z"))));
    Ok(())
}
```

Your app learns about `subscription.active` and `subscription.ended` through
hooks (next section), for example to grant and revoke a plan's permissions.
A subscription is `ACTIVE` from the start; its first period is collected like
a renewal, so an unpaid first period also ends after the grace period.

## 10. Hooks and the outbox

mild-pay owns the trait `hooks::PayHooks`; your app implements it. Four events:

| Method | When | Payload |
|---|---|---|
| `on_payment_settled` | a payment became `PAID` | `PaymentEvent` |
| `on_payment_failed` | a payment became `FAILED` or `EXPIRED` (its `status` says which) | `PaymentEvent` |
| `on_subscription_active` | a subscription started, or was paid again after being past due | `SubscriptionEvent` (with `plan_code`) |
| `on_subscription_ended` | a subscription ended | `SubscriptionEvent` |

Events are written to `pay_outbox` **in the same transaction** as the change:
no event is lost, and none is sent for a change that was rolled back.
`outbox::Outbox` delivers them:

- A hook that returns an error (or panics, or takes longer than 30 seconds)
  is retried after 1 s, 5 s, 30 s, 5 min, then every hour.
- A delivered event is never delivered again, and two delivery loops never
  hand out the same event at once (each claims it first).
- Events of one payment or subscription arrive in order: if `active` keeps
  failing, `ended` waits, so a revoke never overtakes a grant.
- If a process dies between your hook succeeding and the event being marked
  delivered, that event can come once more: keep the `event_id`s you have
  handled and ignore a repeat.

```rust
use std::sync::{Arc, Mutex};

use mild_pay::hooks::{HookError, PayHooks, PaymentEvent};
use mild_pay::ledger::{self, ManualMethod, NewPayable, PayableRef};
use mild_pay::migration::{Migrator, MigratorTrait};
use mild_pay::outbox::{Outbox, OutboxConfig};

#[derive(Default)]
struct App {
    handled: Mutex<Vec<String>>, // event ids already handled
}

#[async_trait::async_trait]
impl PayHooks for App {
    async fn on_payment_settled(&self, e: &PaymentEvent) -> Result<(), HookError> {
        let mut handled = self.handled.lock().unwrap();
        if handled.contains(&e.event_id) {
            return Ok(()); // a repeat
        }
        // ... mark the order paid in your app ...
        handled.push(e.event_id.clone());
        Ok(())
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let db = mild_pay::db::connect("sqlite::memory:").await?;
    Migrator::up(&db, None).await?;
    let order = PayableRef::new("order", 21);
    ledger::create_payable(&db, NewPayable { payable: order.clone(), amount_due: 5_000, organization_id: 1, unit_id: None })
        .await?;
    ledger::record_manual(&db, &order, ManualMethod::Cash, 5_000, 11).await?;

    let app = Arc::new(App::default());
    let outbox = Outbox::new(db.clone(), app.clone(), OutboxConfig::default());
    let later = chrono::Utc::now() + chrono::Duration::seconds(1);
    assert_eq!(outbox.deliver_due(later).await?.delivered, 1);
    assert_eq!(outbox.deliver_due(later).await?.delivered, 0); // never twice
    assert_eq!(app.handled.lock().unwrap().len(), 1);
    Ok(())
}
```

In your app, run `outbox.run_every(Duration::from_secs(1), shutdown).await`
in a task. Delivered rows stay in `pay_outbox` (there is no cleanup job yet).

## 11. Audit trail and queries

Every payment status change, including the creation of a payment, is written
to `pay_status_history` **by the database**: the statement that changes a
status must name its cause (`pay_payments.status_cause_kind` /
`status_cause_id`); a trigger refuses it otherwise, records the history row
and clears the cause. So nothing, not even raw SQL, changes a status without a
trace.

| Cause | `cause_id` | Recorded by |
|---|---|---|
| `WEBHOOK` | `pay_webhook_events.id` | webhooks |
| `RECONCILE` | `pay_reconcile_runs.id` | scheduled runs and `check_now` |
| `MANUAL` | the staff member's user id | cashier payments and refunds, closing links, gateway refunds, staff-opened checkouts |
| `SUBSCRIPTION` | `pay_subscriptions.id` | renewal links and dunning |
| `CHECKOUT` | none | a checkout the customer opened (and its failure to open) |

In code, pass a `history::Cause` to `transition::apply_status` when you change
a status yourself.

Queries in `mild_pay::query`:

| Function | Returns |
|---|---|
| `find_payments(db, &PaymentFilter)` | payments by reference, payable, statuses, created date range; newest first, paged |
| `payment_by_reference(db, "PAY-…")` | one payment |
| `webhook_events_for_payment(db, id)` | the notifications received for it |
| `reconcile_runs(db, &RunFilter)` | runs (scheduled and `check_now`) with the changes each made |
| `status_history(db, id)` | its status changes |
| `trace(db, id)` | its status changes, each resolved to its webhook event, run, staff member, subscription or checkout |

```rust
use mild_pay::ledger::{self, ManualMethod, NewPayable, PayableRef};
use mild_pay::migration::{Migrator, MigratorTrait};
use mild_pay::query::{self, PaymentFilter, TracedCause};
use mild_pay::status::PaymentStatus;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let db = mild_pay::db::connect("sqlite::memory:").await?;
    Migrator::up(&db, None).await?;
    let order = PayableRef::new("order", 31);
    ledger::create_payable(&db, NewPayable { payable: order.clone(), amount_due: 100_000, organization_id: 1, unit_id: None })
        .await?;
    let p = ledger::record_manual(&db, &order, ManualMethod::Edc, 100_000, 11).await?;

    let paid = query::find_payments(
        &db,
        &PaymentFilter { payable: Some(order), statuses: vec![PaymentStatus::Paid], ..Default::default() },
    )
    .await?;
    assert_eq!(paid.len(), 1);

    let trace = query::trace(&db, p.id).await?;
    assert_eq!(trace.len(), 1); // created as PAID ...
    assert_eq!(trace[0].cause, TracedCause::Manual { user_id: 11 }); // ... by staff member 11
    Ok(())
}
```

## 12. Security

- **Keys** are read from the environment, never from code; `Debug` of every
  config and gateway hides them.
- **Webhooks** are authenticated in constant time before anything is read or
  written, and never trusted for the status (see [section 6](#6-webhooks)).
- **Nothing secret reaches logs or stored errors.** Gateway errors, hook
  errors and rejected webhooks pass through `redact::scrub`, which removes
  gateway keys, `Basic`/`Bearer` credentials, signatures, sensitive fields
  (`signature_key`, `card_number`, `va_number`, …) and cuts card and account
  numbers to their last four digits. Webhook events store only a hash of the body.
- **Money rules live in the database too:** no overpayment, no refund above the
  payment, `SUCCEEDED` refunds are final, every cashier payment names who
  checked it, every status change names its cause.

```rust
use mild_pay::redact::scrub;

fn main() {
    let leaked = r#"declined: card 4811111111111114, "server_key":"SB-Mid-server-abc123""#;
    assert_eq!(scrub(leaked), r#"declined: card ************1114, "server_key":"[redacted]""#);
}
```

## Configuration

`config::AppConfig::from_env()` (used by the CLI) reads:

| Variable | Meaning | Default |
|---|---|---|
| `DATABASE_URL` | `postgres://…` or `sqlite:…` | `./mild_pay.db` (SQLite) |
| `GATEWAY_PRIMARY` | `gateway.primary`: `midtrans` or `xendit` | none: no checkouts, no subscriptions |
| `GATEWAY_FALLBACK` | `gateway.fallback` (different from the primary) | none |
| `MIDTRANS_SERVER_KEY` | enables Midtrans | |
| `MIDTRANS_PRODUCTION` | `true` for the live Midtrans hosts | `false` (sandbox) |
| `MIDTRANS_API_URL`, `MIDTRANS_SNAP_URL` | other hosts (tests, proxies) | the sandbox or production hosts |
| `XENDIT_SECRET_KEY`, `XENDIT_CALLBACK_TOKEN` | enable Xendit (both are needed) | |
| `XENDIT_API_URL` | another host | `https://api.xendit.co` |
| `RECONCILE_PENDING_AFTER_SECS` | check `PENDING` payments older than this | `600` |
| `RECONCILE_INTERVAL_SECS` | pause between reconcile runs | `60` |
| `SUBSCRIPTIONS_INTERVAL_SECS` | pause between subscription runs | `60` |
| `SUBSCRIPTION_RETRY_DAYS` | dunning retries, local days after a period starts | `1,3,5` |
| `SUBSCRIPTION_GRACE_DAYS` | an unpaid period ends the subscription after | `7` |
| `BIND_ADDR` | where `serve` listens | `127.0.0.1:8080` |
| `RUST_LOG` | log filter | `info,sqlx::postgres::notice=warn` |

The CLI also loads `./.env`, without overriding variables that are already
set. Keep keys out of files that are committed.

```rust
use mild_pay::config::AppConfig;

fn main() {
    let vars = [("MIDTRANS_SERVER_KEY", "SB-Mid-server-x"), ("GATEWAY_PRIMARY", "midtrans")];
    let config = AppConfig::from_lookup(|k| vars.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string()))
        .expect("valid");
    assert_eq!(config.gateway.unwrap().primary, "midtrans");
    assert_eq!(config.bind.to_string(), "127.0.0.1:8080");

    // an unknown or unconfigured gateway is an error, not a surprise later
    assert!(AppConfig::from_lookup(|k| (k == "GATEWAY_PRIMARY").then(|| "stripe".to_string())).is_err());
}
```

## 14. Command line

```text
mild-pay migrate                  apply pending migrations; prints "migrations applied: N"
mild-pay reconcile                reconcile every RECONCILE_INTERVAL_SECS until stopped
mild-pay reconcile --once         one run; prints "completed run_id=… checked=… changed=… errors=…" or "skipped: …"
mild-pay subscriptions            renew / retry / end every SUBSCRIPTIONS_INTERVAL_SECS
mild-pay subscriptions --once     one pass; prints the counts
mild-pay serve                    webhooks on BIND_ADDR, plus the reconcile and subscription loops
```

- `reconcile`, `subscriptions` and `serve` refuse to start while migrations
  are pending.
- `subscriptions` needs `GATEWAY_PRIMARY` (renewals open checkouts); `serve`
  without it serves webhooks and reconciles, and logs that subscriptions are
  not processed.
- Ctrl-C or SIGTERM stops `serve` and the loops cleanly.
- Two processes may run `reconcile` at once; only one works at a time (the lease).
- Hook delivery is not in the binary: your app owns the hooks and runs the outbox.

## 15. Testing your app

- Use SQLite in memory (`"sqlite::memory:"`) and run the migrations: each
  connection is a fresh, empty database.
- Use `testing::InMemoryGateway` and play the customer with `pay(reference)` /
  `decline(reference)`.
- Feed webhooks with `webhook::process` (section 6), or check payments with
  `Reconciler::check_now` (section 7).
- Time-dependent steps take `now` as a parameter (`Subscriptions::run_due`,
  `Outbox::deliver_due`, `checkout::close`), so schedules can be tested without
  waiting.
