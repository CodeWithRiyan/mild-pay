//! Subscriptions: renewal on the right day, dunning on days 1, 3 and 5, ending
//! after the grace period, all in the subscription's time zone.
//!
//! Every step runs at an explicit `now`, so the calendar is exact.

#![cfg(feature = "subscription")]

mod common;

use chrono::{DateTime, NaiveDate, Utc};
use common::mock_gateway::MockGateway;
use common::{is_check_violation, second_connection, test_db, test_db_with_url};
use mild_pay::checkout::{Checkouts, CloseOutcome, GatewayConfig};
use mild_pay::entity::payment::{self, PaymentStatus};
use mild_pay::entity::plan::PlanPeriod;
use mild_pay::entity::subscription::{self, SubscriptionStatus};
use mild_pay::entity::subscription_period;
use mild_pay::gateway::Gateways;
use mild_pay::ledger::{self, LedgerError, ManualMethod};
use mild_pay::subscription::{
    self as subs, NewPlan, NewSubscription, RunSummary, SubscriptionConfig, SubscriptionError,
    Subscriptions, current_checkout, period_payable,
};
use mild_pay::transition::apply_status;
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseConnection, EntityTrait, PaginatorTrait, QueryFilter,
    QueryOrder,
};

const SEC: chrono::Duration = chrono::Duration::seconds(1);

fn utc(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
}

fn date(s: &str) -> NaiveDate {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
}

fn service(db: &DatabaseConnection, gw: &MockGateway) -> Subscriptions {
    let checkouts = Checkouts::new(
        db.clone(),
        Gateways::new().with(gw.clone()),
        GatewayConfig {
            primary: gw.provider_name(),
            fallback: None,
        },
    )
    .unwrap();
    Subscriptions::new(db.clone(), checkouts, SubscriptionConfig::default()).unwrap()
}

async fn plan(db: &DatabaseConnection, code: &str, price: i64, period: PlanPeriod) {
    subs::create_plan(
        db,
        NewPlan {
            plan_code: code.into(),
            price,
            period,
        },
    )
    .await
    .unwrap();
}

async fn subscribe(
    s: &Subscriptions,
    org: i64,
    plan: &str,
    tz: &str,
    start: &str,
) -> subscription::Model {
    s.subscribe(NewSubscription {
        organization_id: org,
        plan_code: plan.into(),
        timezone: tz.into(),
        start_date: date(start),
    })
    .await
    .unwrap()
}

async fn reload(db: &DatabaseConnection, sub: &subscription::Model) -> subscription::Model {
    subscription::Entity::find_by_id(sub.id)
        .one(db)
        .await
        .unwrap()
        .unwrap()
}

async fn run(s: &Subscriptions, now: DateTime<Utc>) -> RunSummary {
    s.run_due(now).await.unwrap()
}

/// The customer pays the current checkout (what a webhook / reconcile applies).
async fn pay(db: &DatabaseConnection, sub: &subscription::Model) -> payment::Model {
    let p = current_checkout(db, sub.id)
        .await
        .unwrap()
        .expect("an open checkout");
    assert!(
        apply_status(db, p.id, PaymentStatus::Paid, common::TEST_CAUSE)
            .await
            .unwrap()
    );
    p
}

async fn period_payments(
    db: &DatabaseConnection,
    sub: &subscription::Model,
) -> Vec<payment::Model> {
    let sub = reload(db, sub).await;
    let period = subscription_period::Entity::find()
        .filter(subscription_period::Column::SubscriptionId.eq(sub.id))
        .filter(subscription_period::Column::PeriodNumber.eq(sub.period_number))
        .one(db)
        .await
        .unwrap()
        .unwrap();
    let r = period_payable(&period);
    payment::Entity::find()
        .filter(payment::Column::PayableType.eq(r.payable_type))
        .filter(payment::Column::PayableId.eq(r.payable_id))
        .order_by_asc(payment::Column::Id)
        .all(db)
        .await
        .unwrap()
}

fn quiet(s: &RunSummary) -> bool {
    s.renewed == 0
        && s.retried == 0
        && s.ended == 0
        && s.checkouts_opened == 0
        && s.reactivated == 0
        && s.errors == 0
}

// --- renewal -----------------------------------------------------------------------------

/// Jakarta (UTC+7), started Jan 31: renews at local midnight of Feb 28, Mar 31, Apr 30.
#[tokio::test]
async fn a_paid_subscription_renews_on_the_right_day() {
    let db = test_db().await;
    let gw = MockGateway::new();
    let s = service(&db, &gw);
    plan(&db, "pro", 150_000, PlanPeriod::Month).await;
    let sub = subscribe(&s, 1, "pro", "Asia/Jakarta", "2026-01-31").await;
    assert_eq!(
        (sub.status, sub.current_period_start, sub.current_period_end),
        (
            SubscriptionStatus::Active,
            utc("2026-01-30T17:00:00Z"),
            utc("2026-02-27T17:00:00Z")
        ),
        "2026-01-31 00:00 WIB .. 2026-02-28 00:00 WIB"
    );

    // the first period's payment
    let opened = run(&s, sub.current_period_start).await;
    assert_eq!(opened.checkouts_opened, 1);
    let first = pay(&db, &sub).await;
    assert_eq!(first.amount, 150_000);
    run(&s, sub.current_period_start + chrono::Duration::hours(1)).await;
    let sub = reload(&db, &sub).await;
    assert_eq!(
        (sub.status, sub.grace_until, sub.next_retry_at),
        (SubscriptionStatus::Active, None, None)
    );

    let expected = [
        ("2026-02-27T17:00:00Z", "2026-03-30T17:00:00Z"), // Feb 28 .. Mar 31 (WIB)
        ("2026-03-30T17:00:00Z", "2026-04-29T17:00:00Z"), // Mar 31 .. Apr 30
        ("2026-04-29T17:00:00Z", "2026-05-30T17:00:00Z"), // Apr 30 .. May 31
    ];
    for (n, (start, end)) in expected.iter().enumerate() {
        let boundary = utc(start);
        // one second before the boundary: nothing happens
        assert!(quiet(&run(&s, boundary - SEC).await));
        assert_eq!(reload(&db, &sub).await.period_number, n as i32);

        // at the boundary: the next period and its payment
        let step = run(&s, boundary).await;
        assert_eq!((step.renewed, step.checkouts_opened), (1, 1), "renewal {n}");
        let sub = reload(&db, &sub).await;
        assert_eq!(
            (
                sub.period_number,
                sub.status,
                sub.current_period_start,
                sub.current_period_end
            ),
            (
                (n + 1) as i32,
                SubscriptionStatus::Active,
                boundary,
                utc(end)
            )
        );
        let p = pay(&db, &sub).await;
        assert_eq!(p.amount, 150_000);
        run(&s, boundary + chrono::Duration::minutes(5)).await;
    }
    assert_eq!(
        subscription_period::Entity::find()
            .count(&db)
            .await
            .unwrap(),
        4
    );
}

#[tokio::test]
async fn yearly_from_feb_29_and_monthly_across_dst() {
    let db = test_db().await;
    let gw = MockGateway::new();
    let s = service(&db, &gw);
    plan(&db, "pro-annual", 1_500_000, PlanPeriod::Year).await;
    plan(&db, "team", 300_000, PlanPeriod::Month).await;

    // yearly, Berlin, from 2028-02-29: next on 2029-02-28, then 2030-02-28 (local midnight, CET)
    let yearly = subscribe(&s, 1, "pro-annual", "Europe/Berlin", "2028-02-29").await;
    assert_eq!(yearly.current_period_end, utc("2029-02-27T23:00:00Z"));
    run(&s, yearly.current_period_start).await;
    pay(&db, &yearly).await;
    run(&s, yearly.current_period_end - SEC).await;
    assert_eq!(reload(&db, &yearly).await.period_number, 0);
    run(&s, yearly.current_period_end).await;
    let y = reload(&db, &yearly).await;
    assert_eq!(
        (y.period_number, y.current_period_end),
        (1, utc("2030-02-27T23:00:00Z"))
    );

    // monthly across the switch to summer time: 2026-04-01 00:00 is CEST (+2)
    let monthly = subscribe(&s, 2, "team", "Europe/Berlin", "2026-03-01").await;
    assert_eq!(
        (monthly.current_period_start, monthly.current_period_end),
        (utc("2026-02-28T23:00:00Z"), utc("2026-03-31T22:00:00Z"))
    );
    run(&s, monthly.current_period_start).await;
    pay(&db, &monthly).await;
    run(&s, utc("2026-03-31T22:00:00Z")).await;
    let m = reload(&db, &monthly).await;
    assert_eq!(
        (m.period_number, m.current_period_end),
        (1, utc("2026-04-30T22:00:00Z"))
    );
}

// --- dunning and ending --------------------------------------------------------------------

/// An unpaid period started 2026-03-31 00:00 WIB: retries at local midnight of
/// Apr 1, 3 and 5; ends at Apr 7 00:00 WIB, not a second earlier.
#[tokio::test]
async fn an_unpaid_subscription_is_retried_on_days_1_3_5_and_ends_on_the_right_day() {
    let db = test_db().await;
    let gw = MockGateway::new();
    let s = service(&db, &gw);
    plan(&db, "pro", 150_000, PlanPeriod::Month).await;
    let sub = subscribe(&s, 1, "pro", "Asia/Jakarta", "2026-03-31").await;
    let start = utc("2026-03-30T17:00:00Z");
    assert_eq!(sub.current_period_start, start);
    assert_eq!(
        sub.grace_until,
        Some(utc("2026-04-06T17:00:00Z")),
        "Apr 7 00:00 WIB"
    );

    assert_eq!(run(&s, start).await.checkouts_opened, 1);
    assert!(quiet(&run(&s, utc("2026-03-31T17:00:00Z") - SEC).await));
    assert_eq!(reload(&db, &sub).await.status, SubscriptionStatus::Active);

    let retries = [
        (1, "2026-03-31T17:00:00Z", Some("2026-04-02T17:00:00Z")), // Apr 1 00:00 WIB
        (2, "2026-04-02T17:00:00Z", Some("2026-04-04T17:00:00Z")), // Apr 3
        (3, "2026-04-04T17:00:00Z", None),                         // Apr 5
    ];
    for (step, at, next) in retries {
        let at = utc(at);
        let before = period_payments(&db, &sub).await;
        let r = run(&s, at).await;
        assert_eq!((r.retried, r.checkouts_opened), (1, 1), "retry {step}");
        let now_sub = reload(&db, &sub).await;
        assert_eq!(
            (now_sub.status, now_sub.dunning_step, now_sub.next_retry_at),
            (SubscriptionStatus::PastDue, step, next.map(utc))
        );
        let after = period_payments(&db, &sub).await;
        assert_eq!(
            after.len(),
            before.len() + 1,
            "a new payment for retry {step}"
        );
        // the previous checkout was closed (it expired just before the retry)
        let prev = after
            .iter()
            .find(|p| p.id == before.last().unwrap().id)
            .unwrap();
        assert_eq!(prev.status, PaymentStatus::Expired);
        assert_eq!(after.last().unwrap().status, PaymentStatus::Pending);
        // nothing happens between retries
        assert!(quiet(&run(&s, at + chrono::Duration::hours(12)).await));
    }
    assert!(
        gw.cancels().is_empty(),
        "expired checkouts are closed without cancelling"
    );

    // still past due one second before the end of grace
    assert!(quiet(&run(&s, utc("2026-04-06T17:00:00Z") - SEC).await));
    assert_eq!(reload(&db, &sub).await.status, SubscriptionStatus::PastDue);

    // ends exactly at Apr 7 00:00 WIB
    let end = run(&s, utc("2026-04-06T17:00:00Z")).await;
    assert_eq!(end.ended, 1);
    let ended = reload(&db, &sub).await;
    assert_eq!(
        (ended.status, ended.ended_at),
        (SubscriptionStatus::Ended, Some(utc("2026-04-06T17:00:00Z")))
    );
    let payments = period_payments(&db, &sub).await;
    assert_eq!(payments.len(), 4, "the renewal and three retries");
    assert!(
        payments.iter().all(|p| p.status == PaymentStatus::Expired),
        "{payments:?}"
    );
    let totals = ledger::totals(&db, &period_payable(&current_period(&db, &ended).await))
        .await
        .unwrap();
    assert_eq!((totals.paid, totals.reserved), (0, 0));

    // nothing more happens to an ended subscription
    assert_eq!(
        run(&s, utc("2026-05-30T17:00:00Z")).await,
        RunSummary::default()
    );
}

async fn current_period(
    db: &DatabaseConnection,
    sub: &subscription::Model,
) -> subscription_period::Model {
    subscription_period::Entity::find()
        .filter(subscription_period::Column::SubscriptionId.eq(sub.id))
        .filter(subscription_period::Column::PeriodNumber.eq(sub.period_number))
        .one(db)
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn paying_during_dunning_reactivates_and_keeps_the_billing_day() {
    let db = test_db().await;
    let gw = MockGateway::new();
    let s = service(&db, &gw);
    plan(&db, "pro", 150_000, PlanPeriod::Month).await;
    let sub = subscribe(&s, 1, "pro", "Asia/Jakarta", "2026-01-31").await;
    run(&s, sub.current_period_start).await;
    run(&s, utc("2026-01-31T17:00:00Z")).await; // retry 1 (Feb 1 WIB)
    run(&s, utc("2026-02-02T17:00:00Z")).await; // retry 2 (Feb 3 WIB)
    assert_eq!(reload(&db, &sub).await.status, SubscriptionStatus::PastDue);

    pay(&db, &sub).await;
    let r = run(&s, utc("2026-02-03T09:00:00Z")).await;
    assert_eq!(r.reactivated, 1);
    let sub = reload(&db, &sub).await;
    assert_eq!(
        (
            sub.status,
            sub.grace_until,
            sub.next_retry_at,
            sub.dunning_step
        ),
        (SubscriptionStatus::Active, None, None, 0)
    );
    // the late payment does not move the billing day: still renews Feb 28 00:00 WIB
    assert!(quiet(&run(&s, utc("2026-02-27T17:00:00Z") - SEC).await));
    assert_eq!(run(&s, utc("2026-02-27T17:00:00Z")).await.renewed, 1);
}

#[tokio::test]
async fn a_cashier_can_pay_a_period_after_closing_its_link() {
    let db = test_db().await;
    let gw = MockGateway::new();
    let s = service(&db, &gw);
    plan(&db, "pro", 150_000, PlanPeriod::Month).await;
    let sub = subscribe(&s, 1, "pro", "Asia/Jakarta", "2026-01-31").await;
    run(&s, sub.current_period_start).await;
    let period = period_payable(&current_period(&db, &sub).await);

    // the open link reserves the period: the counter must close it first
    let err = ledger::record_manual(&db, &period, ManualMethod::Cash, 150_000, 7)
        .await
        .unwrap_err();
    assert!(
        matches!(err, LedgerError::Overpayment { available: 0, .. }),
        "{err}"
    );
    let link = current_checkout(&db, sub.id).await.unwrap().unwrap();
    let checkouts = Checkouts::new(
        db.clone(),
        Gateways::new().with(gw.clone()),
        GatewayConfig {
            primary: gw.provider_name(),
            fallback: None,
        },
    )
    .unwrap();
    assert_eq!(
        checkouts.close(link.id, 1).await.unwrap(),
        CloseOutcome::Closed
    );
    ledger::record_manual(&db, &period, ManualMethod::Cash, 150_000, 7)
        .await
        .unwrap();

    run(&s, sub.current_period_start + chrono::Duration::hours(2)).await;
    let sub = reload(&db, &sub).await;
    assert_eq!(
        (sub.status, sub.grace_until),
        (SubscriptionStatus::Active, None)
    );
    assert!(
        current_checkout(&db, sub.id).await.unwrap().is_none(),
        "no new link for a paid period"
    );
}

// --- robustness --------------------------------------------------------------------------------

#[tokio::test]
async fn running_twice_at_the_same_time_changes_nothing_more() {
    let db = test_db().await;
    let gw = MockGateway::new();
    let s = service(&db, &gw);
    plan(&db, "pro", 150_000, PlanPeriod::Month).await;
    let sub = subscribe(&s, 1, "pro", "Asia/Jakarta", "2026-01-31").await;
    for at in [
        sub.current_period_start,
        utc("2026-01-31T17:00:00Z"),
        utc("2026-02-06T17:00:00Z"),
    ] {
        run(&s, at).await;
        let snapshot = (
            reload(&db, &sub).await,
            period_payments(&db, &sub).await.len(),
        );
        assert!(quiet(&run(&s, at).await), "second run at {at}");
        assert_eq!(
            (
                reload(&db, &sub).await,
                period_payments(&db, &sub).await.len()
            ),
            snapshot
        );
    }
    assert_eq!(reload(&db, &sub).await.status, SubscriptionStatus::Ended);
}

/// Two workers process the same renewal at the same moment: one period, one link.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_workers_renew_once() {
    let (db, url) = test_db_with_url().await;
    let gw = MockGateway::new();
    let s = service(&db, &gw);
    plan(&db, "pro", 150_000, PlanPeriod::Month).await;
    let sub = subscribe(&s, 1, "pro", "Asia/Jakarta", "2026-01-31").await;
    run(&s, sub.current_period_start).await;
    pay(&db, &sub).await;

    let end = sub.current_period_end;
    let (a, b) = (
        second_connection(&db, &url).await,
        second_connection(&db, &url).await,
    );
    let (sa, sb) = (service(&a, &gw), service(&b, &gw));
    let (ra, rb) = tokio::join!(sa.run_due(end), sb.run_due(end));
    let (ra, rb) = (ra.unwrap(), rb.unwrap());
    assert_eq!(ra.renewed + rb.renewed, 1, "{ra:?} {rb:?}");
    assert_eq!(ra.errors + rb.errors, 0, "{ra:?} {rb:?}");
    assert_eq!(
        subscription_period::Entity::find()
            .count(&db)
            .await
            .unwrap(),
        2
    );
    let open = period_payments(&db, &sub).await;
    assert_eq!(open.len(), 1, "one link for the new period: {open:?}");
}

#[tokio::test]
async fn plans_and_subscriptions_are_validated() {
    let db = test_db().await;
    let gw = MockGateway::new();
    let s = service(&db, &gw);
    plan(&db, "pro", 150_000, PlanPeriod::Month).await;

    for bad in ["Pro", "pro plan", "2x", "-pro", ""] {
        let err = subs::create_plan(
            &db,
            NewPlan {
                plan_code: bad.into(),
                price: 1,
                period: PlanPeriod::Month,
            },
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, SubscriptionError::InvalidPlanCode(_)),
            "{bad}: {err}"
        );
    }
    let err = subs::create_plan(
        &db,
        NewPlan {
            plan_code: "free".into(),
            price: 0,
            period: PlanPeriod::Month,
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(err, SubscriptionError::InvalidPrice(0)));
    let err = subs::create_plan(
        &db,
        NewPlan {
            plan_code: "pro".into(),
            price: 1,
            period: PlanPeriod::Year,
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(err, SubscriptionError::PlanExists(_)), "{err}");

    // the database refuses what the code refuses
    for (code, price, period) in [
        ("Pro", 1, "MONTH"),
        ("pro plan", 1, "MONTH"),
        ("x", 0, "MONTH"),
        ("y", 1, "WEEK"),
    ] {
        let sql = format!(
            "INSERT INTO pay_plans (plan_code, price, period) VALUES ('{code}', {price}, '{period}')"
        );
        let err = db.execute_unprepared(&sql).await.unwrap_err();
        assert!(is_check_violation(&err), "{code} {price} {period}: {err}");
    }

    let new = |org, plan: &str, tz: &str| NewSubscription {
        organization_id: org,
        plan_code: plan.into(),
        timezone: tz.into(),
        start_date: date("2026-01-31"),
    };
    assert!(matches!(
        s.subscribe(new(1, "gold", "Asia/Jakarta")).await,
        Err(SubscriptionError::UnknownPlan(_))
    ));
    assert!(matches!(
        s.subscribe(new(1, "pro", "Asia/Atlantis")).await,
        Err(SubscriptionError::UnknownTimezone(_))
    ));

    // one live subscription per organization; a new one once it ended
    let first = s.subscribe(new(1, "pro", "Asia/Jakarta")).await.unwrap();
    assert!(matches!(
        s.subscribe(new(1, "pro", "Asia/Jakarta")).await,
        Err(SubscriptionError::AlreadySubscribed {
            organization_id: 1,
            ..
        })
    ));
    run(&s, first.current_period_start + chrono::Duration::days(30)).await; // unpaid -> ended
    assert_eq!(reload(&db, &first).await.status, SubscriptionStatus::Ended);
    s.subscribe(new(1, "pro", "Asia/Jakarta")).await.unwrap();
}

/// Berlin, across the switch to summer time (2026-03-29): the days are local
/// calendar days, so the end is 7 days at local midnight, i.e. 7×24 h − 1 h.
#[tokio::test]
async fn dunning_days_are_local_days_across_dst() {
    let db = test_db().await;
    let gw = MockGateway::new();
    let s = service(&db, &gw);
    plan(&db, "team", 300_000, PlanPeriod::Month).await;
    let sub = subscribe(&s, 1, "team", "Europe/Berlin", "2026-03-27").await;
    assert_eq!(sub.current_period_start, utc("2026-03-26T23:00:00Z")); // 00:00 CET
    assert_eq!(sub.next_retry_at, Some(utc("2026-03-27T23:00:00Z"))); // Mar 28 00:00 CET
    assert_eq!(sub.grace_until, Some(utc("2026-04-02T22:00:00Z"))); // Apr 3 00:00 CEST

    run(&s, sub.current_period_start).await;
    run(&s, utc("2026-03-27T23:00:00Z")).await; // retry 1
    let r2 = reload(&db, &sub).await.next_retry_at;
    assert_eq!(r2, Some(utc("2026-03-29T22:00:00Z")), "Mar 30 00:00 CEST"); // after the switch
    run(&s, utc("2026-03-29T22:00:00Z")).await; // retry 2
    run(&s, utc("2026-03-31T22:00:00Z")).await; // retry 3 (Apr 1 00:00 CEST)
    assert_eq!(reload(&db, &sub).await.dunning_step, 3);

    // 7×24 h after the start would be 23:00 UTC; local midnight is 22:00 UTC
    assert!(quiet(&run(&s, utc("2026-04-02T22:00:00Z") - SEC).await));
    assert_eq!(run(&s, utc("2026-04-02T22:00:00Z")).await.ended, 1);
    assert_eq!(
        reload(&db, &sub).await.ended_at,
        Some(utc("2026-04-02T22:00:00Z"))
    );
}

/// A run that comes late (the job was down) catches up in one pass, on the
/// schedule of the period, not of the late run.
#[tokio::test]
async fn a_late_run_catches_up_on_the_period_schedule() {
    let db = test_db().await;
    let gw = MockGateway::new();
    let s = service(&db, &gw);
    plan(&db, "pro", 150_000, PlanPeriod::Month).await;

    // two days late: renewed and retry 1 already due
    let a = subscribe(&s, 1, "pro", "Asia/Jakarta", "2026-01-31").await;
    run(&s, a.current_period_start).await;
    pay(&db, &a).await;
    let late = run(&s, utc("2026-03-01T17:00:00Z")).await; // period 1 started Feb 28 00:00 WIB
    assert_eq!(
        (late.renewed, late.retried, late.checkouts_opened),
        (1, 1, 1),
        "{late:?}"
    );
    let a = reload(&db, &a).await;
    assert_eq!(
        (a.status, a.period_number, a.dunning_step, a.next_retry_at),
        (
            SubscriptionStatus::PastDue,
            1,
            1,
            Some(utc("2026-03-02T17:00:00Z"))
        ) // Mar 3 00:00 WIB
    );

    // nine days late: renewed, retried and ended at the right instant
    let b = subscribe(&s, 2, "pro", "Asia/Jakarta", "2026-01-31").await;
    run(&s, b.current_period_start).await;
    pay(&db, &b).await;
    let very_late = run(&s, utc("2026-03-08T17:00:00Z")).await;
    // b renews and, already past its grace, ends at once (no retries left to make);
    // a (still unpaid from above) ends on its own day too
    assert_eq!(
        (very_late.renewed, very_late.retried, very_late.ended),
        (1, 0, 2),
        "{very_late:?}"
    );
    assert_eq!(
        reload(&db, &a).await.ended_at,
        Some(utc("2026-03-06T17:00:00Z"))
    );
    let b = reload(&db, &b).await;
    assert_eq!(
        (b.status, b.ended_at),
        (SubscriptionStatus::Ended, Some(utc("2026-03-06T17:00:00Z")))
    ); // Mar 7 WIB
}
