//! PayHooks through pay_outbox: events are written with the change (or not at
//! all), a failing hook is retried with backoff, and no event fires twice.

mod common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[cfg(feature = "subscription")]
use chrono::NaiveDate;
use chrono::{DateTime, SubsecRound, Utc};
use common::mock_gateway::MockGateway;
use common::{second_connection, test_db, test_db_with_url};
use mild_pay::checkout::{Checkouts, GatewayConfig, NewCheckout};
use mild_pay::entity::outbox;
use mild_pay::entity::payment::PaymentStatus;
#[cfg(feature = "subscription")]
use mild_pay::entity::plan::PlanPeriod;
use mild_pay::gateway::{GatewayError, Gateways};
use mild_pay::hooks::{HookError, PayHooks, PaymentEvent, SubscriptionEvent};
use mild_pay::ledger::{self, ManualMethod, NewPayable, PayableRef};
use mild_pay::outbox::{Outbox, OutboxConfig};
#[cfg(feature = "subscription")]
use mild_pay::subscription::{
    self as subs, NewPlan, NewSubscription, SubscriptionConfig, Subscriptions,
};
use mild_pay::transition::apply_status;
use sea_orm::{DatabaseConnection, EntityTrait, PaginatorTrait, QueryOrder, TransactionTrait};

/// The app's side: records every call; can be told to fail, panic or hang.
#[derive(Default)]
struct Recorder {
    /// (event_id, event type, detail, succeeded)
    calls: Mutex<Vec<(String, &'static str, String, bool)>>,
    /// Fail the next N calls of an event type.
    fail: Mutex<HashMap<&'static str, u32>>,
    panic_next: Mutex<bool>,
    hang_next: Mutex<Option<Duration>>,
    delay: Mutex<Duration>,
}

impl Recorder {
    fn fail(&self, event_type: &'static str, times: u32) {
        self.fail.lock().unwrap().insert(event_type, times);
    }

    async fn handle(&self, id: &str, ty: &'static str, detail: String) -> Result<(), HookError> {
        let delay = *self.delay.lock().unwrap();
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        let hang = self.hang_next.lock().unwrap().take();
        if let Some(d) = hang {
            tokio::time::sleep(d).await;
        }
        if std::mem::take(&mut *self.panic_next.lock().unwrap()) {
            panic!("the app's hook panicked");
        }
        let failing = {
            let mut f = self.fail.lock().unwrap();
            match f.get_mut(ty) {
                Some(n) if *n > 0 => {
                    *n -= 1;
                    true
                }
                _ => false,
            }
        };
        self.calls
            .lock()
            .unwrap()
            .push((id.to_owned(), ty, detail, !failing));
        if failing {
            Err(HookError::new("permission service unavailable"))
        } else {
            Ok(())
        }
    }

    fn calls(&self) -> Vec<(String, &'static str, String, bool)> {
        self.calls.lock().unwrap().clone()
    }

    fn successes(&self) -> Vec<(String, &'static str, String)> {
        self.calls()
            .into_iter()
            .filter(|c| c.3)
            .map(|c| (c.0, c.1, c.2))
            .collect()
    }
}

#[async_trait::async_trait]
impl PayHooks for Recorder {
    async fn on_payment_settled(&self, e: &PaymentEvent) -> Result<(), HookError> {
        self.handle(
            &e.event_id,
            "payment.settled",
            format!("{} {}", e.reference, e.amount),
        )
        .await
    }
    async fn on_payment_failed(&self, e: &PaymentEvent) -> Result<(), HookError> {
        self.handle(
            &e.event_id,
            "payment.failed",
            format!("{} {}", e.reference, e.status),
        )
        .await
    }
    async fn on_subscription_active(&self, e: &SubscriptionEvent) -> Result<(), HookError> {
        self.handle(
            &e.event_id,
            "subscription.active",
            format!("org {} {}", e.organization_id, e.plan_code),
        )
        .await
    }
    async fn on_subscription_ended(&self, e: &SubscriptionEvent) -> Result<(), HookError> {
        self.handle(
            &e.event_id,
            "subscription.ended",
            format!("org {} {}", e.organization_id, e.plan_code),
        )
        .await
    }
}

fn outbox_for(db: &DatabaseConnection, hooks: &Arc<Recorder>) -> Outbox {
    Outbox::new(db.clone(), hooks.clone(), OutboxConfig::default())
}

async fn payable(db: &DatabaseConnection, due: i64) -> PayableRef {
    use std::sync::atomic::{AtomicI64, Ordering};
    static NEXT: AtomicI64 = AtomicI64::new(0);
    let base = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_micros() as i64;
    let r = PayableRef::new("order", base + NEXT.fetch_add(1, Ordering::Relaxed));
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

fn checkouts(db: &DatabaseConnection, gw: &MockGateway) -> Checkouts {
    Checkouts::new(
        db.clone(),
        Gateways::new().with(gw.clone()),
        GatewayConfig {
            primary: gw.provider_name(),
            fallback: None,
        },
    )
    .unwrap()
}

fn online(r: &PayableRef, amount: i64) -> NewCheckout {
    NewCheckout {
        payable: r.clone(),
        amount,
        description: "order".into(),
        payer_email: None,
        success_url: None,
        failure_url: None,
        expires_in: Duration::from_secs(3600),
        opened_by: None,
    }
}

async fn events(db: &DatabaseConnection) -> Vec<outbox::Model> {
    outbox::Entity::find()
        .order_by_asc(outbox::Column::Id)
        .all(db)
        .await
        .unwrap()
}

fn secs(s: i64) -> chrono::Duration {
    chrono::Duration::seconds(s)
}

// --- written with the change ----------------------------------------------------------------

#[tokio::test]
async fn events_are_written_with_the_change_or_not_at_all() {
    let db = test_db().await;
    let gw = MockGateway::new();
    let bill = payable(&db, 1_000_000).await;
    let link = checkouts(&db, &gw)
        .open(online(&bill, 400_000))
        .await
        .unwrap()
        .payment;
    assert!(
        events(&db).await.is_empty(),
        "opening a checkout is not an event"
    );

    // a status change that is rolled back leaves no event behind
    let txn = db.begin().await.unwrap();
    assert!(
        apply_status(&txn, link.id, PaymentStatus::Paid, common::TEST_CAUSE)
            .await
            .unwrap()
    );
    assert_eq!(
        outbox::Entity::find().count(&txn).await.unwrap(),
        1,
        "written inside the transaction"
    );
    txn.rollback().await.unwrap();
    assert!(events(&db).await.is_empty(), "rolled back: no event");

    // committed: exactly one event; repeating the change adds none
    assert!(
        apply_status(&db, link.id, PaymentStatus::Paid, common::TEST_CAUSE)
            .await
            .unwrap()
    );
    assert!(
        !apply_status(&db, link.id, PaymentStatus::Paid, common::TEST_CAUSE)
            .await
            .unwrap()
    );
    let ev = events(&db).await;
    assert_eq!(ev.len(), 1);
    assert_eq!(
        (ev[0].event_type.as_str(), ev[0].subject.clone()),
        ("payment.settled", format!("payment:{}", link.id))
    );
    assert!(ev[0].event_id.starts_with("evt_") && ev[0].event_id.len() == 36);

    // a cashier payment is settled at once; a refused one writes nothing
    ledger::record_manual(&db, &bill, ManualMethod::Cash, 600_000, 7)
        .await
        .unwrap();
    assert!(
        ledger::record_manual(&db, &bill, ManualMethod::Cash, 1, 7)
            .await
            .is_err()
    );
    // a checkout that could not be opened is a failed payment
    let other = payable(&db, 10_000).await;
    gw.fail_checkout(GatewayError::http(400));
    assert!(
        checkouts(&db, &gw)
            .open(online(&other, 10_000))
            .await
            .is_err()
    );

    let types: Vec<String> = events(&db)
        .await
        .into_iter()
        .map(|e| e.event_type)
        .collect();
    assert_eq!(
        types,
        ["payment.settled", "payment.settled", "payment.failed"]
    );
}

// --- retries, exactly once ---------------------------------------------------------------------

/// The hook fails three times: retried after 1 s, 5 s and 30 s, delivered on
/// the 4th attempt with the same event id, and never again.
#[tokio::test]
async fn a_failing_hook_is_retried_with_backoff_and_never_fires_twice() {
    let db = test_db().await;
    let hooks = Arc::new(Recorder::default());
    let out = outbox_for(&db, &hooks);
    let bill = payable(&db, 100_000).await;
    ledger::record_manual(&db, &bill, ManualMethod::Cash, 100_000, 7)
        .await
        .unwrap();
    hooks.fail("payment.settled", 3);

    // microseconds: PostgreSQL stores timestamps at that precision
    let t0: DateTime<Utc> = (Utc::now() + secs(1)).trunc_subsecs(6);
    let schedule = [
        (t0, 1, "1st attempt fails"),
        (
            t0 + chrono::Duration::milliseconds(999),
            0,
            "not due yet (1 s backoff)",
        ),
        (t0 + secs(1), 1, "2nd attempt fails"),
        (t0 + secs(5), 0, "not due yet (5 s backoff)"),
        (t0 + secs(6), 1, "3rd attempt fails"),
        (t0 + secs(35), 0, "not due yet (30 s backoff)"),
        (t0 + secs(36), 1, "4th attempt succeeds"),
        (t0 + secs(37), 0, "delivered: never again"),
        (t0 + secs(86_400), 0, "not even a day later"),
    ];
    for (at, calls, what) in schedule {
        let before = hooks.calls().len();
        out.deliver_due(at).await.unwrap();
        assert_eq!(hooks.calls().len() - before, calls, "{what}");
    }

    let calls = hooks.calls();
    assert_eq!(
        calls.iter().map(|c| c.3).collect::<Vec<_>>(),
        [false, false, false, true]
    );
    assert!(
        calls.iter().all(|c| c.0 == calls[0].0),
        "the same event id on every attempt"
    );
    let row = &events(&db).await[0];
    assert_eq!((row.attempts, row.delivered_at), (3, Some(t0 + secs(36))));
    assert_eq!(
        row.last_error.as_deref(),
        Some("permission service unavailable")
    );
    assert_eq!(row.claimed_by, None);
}

#[tokio::test]
async fn backoff_goes_on_hourly() {
    let db = test_db().await;
    let hooks = Arc::new(Recorder::default());
    let out = outbox_for(&db, &hooks);
    let bill = payable(&db, 100).await;
    ledger::record_manual(&db, &bill, ManualMethod::Cash, 100, 7)
        .await
        .unwrap();
    hooks.fail("payment.settled", 100);

    let mut at = (Utc::now() + secs(1)).trunc_subsecs(6);
    let mut waits = Vec::new();
    for _ in 0..7 {
        out.deliver_due(at).await.unwrap();
        let next = events(&db).await[0].next_attempt_at;
        waits.push((next - at).num_seconds());
        at = next;
    }
    assert_eq!(waits, [1, 5, 30, 300, 3600, 3600, 3600]);
    assert_eq!(hooks.calls().len(), 7);
}

/// Four delivery loops (separate pools) run at the same time over the same
/// events: every event reaches the hook exactly once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_delivery_loops_never_deliver_an_event_twice() {
    let (db, url) = test_db_with_url().await;
    let hooks = Arc::new(Recorder::default());
    *hooks.delay.lock().unwrap() = Duration::from_millis(5);
    for _ in 0..30 {
        let bill = payable(&db, 1_000).await;
        ledger::record_manual(&db, &bill, ManualMethod::Cash, 1_000, 7)
            .await
            .unwrap();
    }

    let mut loops = Vec::new();
    for _ in 0..4 {
        let conn = second_connection(&db, &url).await;
        let out = Outbox::new(conn, hooks.clone(), OutboxConfig::default());
        loops.push(tokio::spawn(async move {
            for _ in 0..10 {
                out.deliver_due(Utc::now() + secs(1)).await.unwrap();
            }
        }));
    }
    for l in loops {
        l.await.unwrap();
    }
    let calls = hooks.calls();
    let mut ids: Vec<&String> = calls.iter().map(|c| &c.0).collect();
    ids.sort();
    ids.dedup();
    assert_eq!(
        (calls.len(), ids.len()),
        (30, 30),
        "each of the 30 events exactly once"
    );
    assert!(events(&db).await.iter().all(|e| e.delivered_at.is_some()));
}

/// A loop that died mid-delivery holds its claim; another takes over only
/// after the claim expired, and delivers once.
#[tokio::test]
async fn a_dead_loops_claim_is_taken_over_after_it_expires() {
    use sea_orm::ConnectionTrait;
    let db = test_db().await;
    let hooks = Arc::new(Recorder::default());
    let out = outbox_for(&db, &hooks);
    let bill = payable(&db, 100).await;
    ledger::record_manual(&db, &bill, ManualMethod::Cash, 100, 7)
        .await
        .unwrap();

    let now = (Utc::now() + secs(1)).trunc_subsecs(6);
    let claimed_until = now + secs(120);
    let backend = db.get_database_backend();
    db.execute(sea_orm::Statement::from_sql_and_values(
        backend,
        match backend {
            sea_orm::DbBackend::Postgres => "UPDATE pay_outbox SET claimed_by = 'dead', claimed_until = $1, claim_version = claim_version + 1",
            _ => "UPDATE pay_outbox SET claimed_by = 'dead', claimed_until = ?, claim_version = claim_version + 1",
        },
        [claimed_until.into()],
    ))
    .await
    .unwrap();

    assert_eq!(out.deliver_due(now).await.unwrap().skipped, 1);
    assert_eq!(
        out.deliver_due(claimed_until - secs(1))
            .await
            .unwrap()
            .skipped,
        1
    );
    assert!(hooks.calls().is_empty(), "not while the claim holds");
    assert_eq!(out.deliver_due(claimed_until).await.unwrap().delivered, 1);
    assert_eq!(
        out.deliver_due(claimed_until + secs(60))
            .await
            .unwrap()
            .delivered,
        0
    );
    assert_eq!(hooks.calls().len(), 1);
}

#[tokio::test]
async fn a_panicking_or_hanging_hook_is_a_failure_and_retried() {
    let db = test_db().await;
    let hooks = Arc::new(Recorder::default());
    let out = Outbox::new(
        db.clone(),
        hooks.clone(),
        OutboxConfig {
            hook_timeout: Duration::from_millis(200),
            ..OutboxConfig::default()
        },
    );
    let bill = payable(&db, 100).await;
    ledger::record_manual(&db, &bill, ManualMethod::Cash, 100, 7)
        .await
        .unwrap();
    let t0 = Utc::now() + secs(1);

    *hooks.panic_next.lock().unwrap() = true;
    assert_eq!(out.deliver_due(t0).await.unwrap().failed, 1);
    assert_eq!(
        events(&db).await[0].last_error.as_deref(),
        Some("hook panicked")
    );

    *hooks.hang_next.lock().unwrap() = Some(Duration::from_secs(5));
    assert_eq!(out.deliver_due(t0 + secs(1)).await.unwrap().failed, 1);
    assert!(
        events(&db).await[0]
            .last_error
            .as_deref()
            .unwrap()
            .contains("timed out")
    );

    assert_eq!(out.deliver_due(t0 + secs(6)).await.unwrap().delivered, 1);
    assert_eq!(hooks.successes().len(), 1);
}

// --- subscriptions, in order -------------------------------------------------------------------

#[cfg(feature = "subscription")]
fn utc(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
}

#[cfg(feature = "subscription")]
/// The app grants on `active` and revokes on `ended`. If `active` keeps
/// failing, `ended` waits for it: the app never sees them in the wrong order.
#[tokio::test]
async fn subscription_events_reach_the_app_in_order() {
    let db = test_db().await;
    let gw = MockGateway::new();
    let hooks = Arc::new(Recorder::default());
    let out = outbox_for(&db, &hooks);
    let s = Subscriptions::new(
        db.clone(),
        checkouts(&db, &gw),
        SubscriptionConfig::default(),
    )
    .unwrap();
    subs::create_plan(
        &db,
        NewPlan {
            plan_code: "pro".into(),
            price: 150_000,
            period: PlanPeriod::Month,
        },
    )
    .await
    .unwrap();
    let sub = s
        .subscribe(NewSubscription {
            organization_id: 42,
            plan_code: "pro".into(),
            timezone: "Asia/Jakarta".into(),
            start_date: NaiveDate::from_ymd_opt(2026, 3, 31).unwrap(),
        })
        .await
        .unwrap();
    hooks.fail("subscription.active", 2);

    // never paid: ends at Apr 7 00:00 WIB; its links expire (payment.failed)
    for at in [
        "2026-03-30T17:00:00Z",
        "2026-03-31T17:00:00Z",
        "2026-04-02T17:00:00Z",
        "2026-04-04T17:00:00Z",
        "2026-04-06T17:00:00Z",
    ] {
        s.run_due(utc(at)).await.unwrap();
    }
    let types: Vec<String> = events(&db)
        .await
        .into_iter()
        .filter(|e| e.subject == format!("subscription:{}", sub.id))
        .map(|e| e.event_type)
        .collect();
    assert_eq!(types, ["subscription.active", "subscription.ended"]);

    // delivery: `active` fails twice; `ended` is held back meanwhile
    let t0 = Utc::now() + secs(1);
    out.deliver_due(t0).await.unwrap();
    out.deliver_due(t0 + secs(1)).await.unwrap();
    let sub_calls: Vec<(&'static str, bool)> = hooks
        .calls()
        .iter()
        .filter(|c| c.1.starts_with("subscription"))
        .map(|c| (c.1, c.3))
        .collect();
    assert_eq!(
        sub_calls,
        [
            ("subscription.active", false),
            ("subscription.active", false)
        ]
    );
    // payment events of other subjects were not held back
    assert!(hooks.successes().iter().any(|c| c.1 == "payment.failed"));

    out.deliver_due(t0 + secs(6)).await.unwrap();
    let sub_ok: Vec<(&'static str, String)> = hooks
        .successes()
        .into_iter()
        .filter(|c| c.1.starts_with("subscription"))
        .map(|c| (c.1, c.2))
        .collect();
    assert_eq!(
        sub_ok,
        [
            ("subscription.active", "org 42 pro".to_owned()),
            ("subscription.ended", "org 42 pro".to_owned())
        ]
    );
    assert!(events(&db).await.iter().all(|e| e.delivered_at.is_some()));
}

#[cfg(feature = "subscription")]
#[tokio::test]
async fn paying_late_fires_active_again() {
    let db = test_db().await;
    let gw = MockGateway::new();
    let s = Subscriptions::new(
        db.clone(),
        checkouts(&db, &gw),
        SubscriptionConfig::default(),
    )
    .unwrap();
    subs::create_plan(
        &db,
        NewPlan {
            plan_code: "pro".into(),
            price: 150_000,
            period: PlanPeriod::Month,
        },
    )
    .await
    .unwrap();
    let sub = s
        .subscribe(NewSubscription {
            organization_id: 1,
            plan_code: "pro".into(),
            timezone: "Asia/Jakarta".into(),
            start_date: NaiveDate::from_ymd_opt(2026, 3, 31).unwrap(),
        })
        .await
        .unwrap();
    s.run_due(utc("2026-03-30T17:00:00Z")).await.unwrap();
    s.run_due(utc("2026-03-31T17:00:00Z")).await.unwrap(); // past due
    let link = subs::current_checkout(&db, sub.id).await.unwrap().unwrap();
    apply_status(&db, link.id, PaymentStatus::Paid, common::TEST_CAUSE)
        .await
        .unwrap();
    s.run_due(utc("2026-04-01T03:00:00Z")).await.unwrap(); // active again
    // renewing does not fire `active` again (nothing changed for the app)
    s.run_due(utc("2026-04-29T17:00:00Z")).await.unwrap();

    let sub_events: Vec<String> = events(&db)
        .await
        .into_iter()
        .filter(|e| e.subject == format!("subscription:{}", sub.id))
        .map(|e| e.event_type)
        .collect();
    assert_eq!(sub_events, ["subscription.active", "subscription.active"]);
    let settled = events(&db)
        .await
        .into_iter()
        .filter(|e| e.event_type == "payment.settled")
        .count();
    assert_eq!(settled, 1);
}
