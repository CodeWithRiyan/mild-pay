//! Every payment status change is traced to the webhook, reconciliation run,
//! person, subscription or checkout that caused it; the queries around it.

mod common;

use std::time::Duration;

#[cfg(feature = "subscription")]
use chrono::NaiveDate;
use chrono::Utc;
use common::mock_gateway::{Answer, MockGateway};
use common::{TEST_CAUSE, database_error, test_db};
use mild_pay::checkout::{Checkouts, CloseOutcome, GatewayConfig, NewCheckout};
use mild_pay::entity::payment::{self, PaymentKind, PaymentStatus};
#[cfg(feature = "subscription")]
use mild_pay::entity::plan::PlanPeriod;
use mild_pay::entity::status_history::{self, CauseKind};
use mild_pay::entity::webhook_event;
use mild_pay::gateway::{GatewayError, GatewayStatus, Gateways};
use mild_pay::history::Cause;
use mild_pay::ledger::{self, ManualMethod, NewPayable, PayableRef};
use mild_pay::query::{self, PaymentFilter, RunFilter, TracedCause};
use mild_pay::reconcile::{CheckError, ReconcileConfig, Reconciler, RunOutcome};
#[cfg(feature = "subscription")]
use mild_pay::subscription::{
    self as subs, NewPlan, NewSubscription, SubscriptionConfig, Subscriptions,
};
use mild_pay::transition::apply_status;
use mild_pay::webhook::{Incoming, Outcome, process};
use sea_orm::{
    ActiveModelTrait, ConnectionTrait, DatabaseConnection, EntityTrait, PaginatorTrait, Set,
    TransactionTrait,
};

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

fn online(r: &PayableRef, amount: i64, opened_by: Option<i64>) -> NewCheckout {
    NewCheckout {
        payable: r.clone(),
        amount,
        description: "order".into(),
        payer_email: None,
        success_url: None,
        failure_url: None,
        expires_in: Duration::from_secs(3600),
        opened_by,
    }
}

async fn reload(db: &DatabaseConnection, p: &payment::Model) -> payment::Model {
    payment::Entity::find_by_id(p.id)
        .one(db)
        .await
        .unwrap()
        .unwrap()
}

/// Makes a payment look older (reconcile only checks payments older than 10 minutes).
async fn age(db: &DatabaseConnection, p: &payment::Model) {
    let mut row: payment::ActiveModel = reload(db, p).await.into();
    row.created_at = Set(Utc::now() - chrono::Duration::hours(1));
    row.update(db).await.unwrap();
}

fn causes(
    trace: &[query::TracedChange],
) -> Vec<(Option<PaymentStatus>, PaymentStatus, CauseKind, Option<i64>)> {
    trace
        .iter()
        .map(|t| {
            (
                t.change.from_status,
                t.change.to_status,
                t.change.cause_kind,
                t.change.cause_id,
            )
        })
        .collect()
}

/// The whole chain of a payment: created with its first status, each change
/// starts where the previous ended, ends at the current status, and every
/// cause resolves to its record.
async fn assert_fully_traced(db: &DatabaseConnection, p: &payment::Model) {
    let trace = query::trace(db, p.id).await.unwrap();
    assert!(!trace.is_empty(), "payment {} has no history", p.reference);
    assert_eq!(
        trace[0].change.from_status, None,
        "{}: first entry is the creation",
        p.reference
    );
    for w in trace.windows(2) {
        assert_eq!(
            w[1].change.from_status,
            Some(w[0].change.to_status),
            "{}: gap in the chain",
            p.reference
        );
    }
    assert_eq!(
        trace.last().unwrap().change.to_status,
        p.status,
        "{}: ends at its status",
        p.reference
    );
    for t in &trace {
        match &t.cause {
            TracedCause::Missing { kind, id } => {
                panic!("{}: cause {kind:?} {id:?} not found", p.reference)
            }
            TracedCause::Webhook(e) => {
                assert_eq!(e.reference, p.reference, "webhook of another payment")
            }
            TracedCause::Reconcile(run) => {
                let runs = query::reconcile_runs(
                    db,
                    &RunFilter {
                        limit: 1000,
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
                let listed = runs
                    .iter()
                    .find(|r| r.run.id == run.id)
                    .expect("run listed");
                assert!(
                    listed.changes.iter().any(|c| c.id == t.change.id),
                    "run lists its change"
                );
            }
            TracedCause::Subscription(s) => {
                assert_eq!(p.payable_type, "subscription_period", "{s:?}")
            }
            TracedCause::Manual { user_id } => assert!(*user_id > 0),
            TracedCause::Checkout => assert_eq!(p.kind, PaymentKind::Gateway),
        }
    }
    // the write-only cause columns are empty at rest
    assert_eq!(
        (p.status_cause_kind.as_deref(), p.status_cause_id),
        (None, None)
    );
}

/// Done: every status change, whoever made it, traces to its cause.
#[tokio::test]
async fn every_status_change_is_traced_to_what_caused_it() {
    let db = test_db().await;
    let gw = MockGateway::for_provider("midtrans");
    let gateways = Gateways::new().with(gw.clone());
    let reconciler = Reconciler::new(db.clone(), gateways.clone(), ReconcileConfig::default());

    // 1. a customer checkout, settled by a webhook
    let a_bill = payable(&db, 100_000).await;
    let a = checkouts(&db, &gw)
        .open(online(&a_bill, 100_000, None))
        .await
        .unwrap()
        .payment;
    gw.known(&a.reference, PaymentStatus::Paid);
    let incoming = Incoming {
        provider: "midtrans",
        reference: a.reference.clone(),
        event_id: "tx-a:settlement:accept".into(),
        amount: 100_000,
        payload_hash: "0".repeat(64),
    };
    assert!(matches!(
        process(&db, &gateways, &incoming).await.unwrap(),
        Outcome::Applied { .. }
    ));
    let event = webhook_event::Entity::find()
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        causes(&query::trace(&db, a.id).await.unwrap()),
        [
            (None, PaymentStatus::Pending, CauseKind::Checkout, None),
            (
                Some(PaymentStatus::Pending),
                PaymentStatus::Paid,
                CauseKind::Webhook,
                Some(event.id)
            ),
        ]
    );

    // 2. a payment whose webhook was lost, settled by a reconciliation run
    let b_bill = payable(&db, 50_000).await;
    let b = checkouts(&db, &gw)
        .open(online(&b_bill, 50_000, None))
        .await
        .unwrap()
        .payment;
    age(&db, &b).await;
    gw.known(&b.reference, PaymentStatus::Paid);
    let RunOutcome::Completed(run) = reconciler.run_once().await.unwrap() else {
        panic!()
    };
    let b_trace = query::trace(&db, b.id).await.unwrap();
    assert_eq!(b_trace[1].change.cause_kind, CauseKind::Reconcile);
    assert_eq!(b_trace[1].change.cause_id, Some(run.run_id));

    // 3. checked on demand by a staff member
    let c_bill = payable(&db, 70_000).await;
    let c = checkouts(&db, &gw)
        .open(online(&c_bill, 70_000, None))
        .await
        .unwrap()
        .payment;
    gw.known(&c.reference, PaymentStatus::Paid);
    let checked = reconciler.check_now(c.id, Some(9)).await.unwrap();
    assert!(checked.changed);
    let c_trace = query::trace(&db, c.id).await.unwrap();
    let TracedCause::Reconcile(c_run) = &c_trace[1].cause else {
        panic!("{c_trace:?}")
    };
    assert_eq!(
        (c_run.id, c_run.holder.as_str()),
        (checked.run_id, "check_now by user 9")
    );

    // 4. cashier payment and cashier refund
    let d_bill = payable(&db, 30_000).await;
    let d = ledger::record_manual(&db, &d_bill, ManualMethod::Cash, 30_000, 11)
        .await
        .unwrap();
    ledger::record_manual_refund(&db, d.id, ManualMethod::Cash, 30_000, 12, "returned")
        .await
        .unwrap();
    assert_eq!(
        causes(&query::trace(&db, d.id).await.unwrap()),
        [
            (None, PaymentStatus::Paid, CauseKind::Manual, Some(11)),
            (
                Some(PaymentStatus::Paid),
                PaymentStatus::Refunded,
                CauseKind::Manual,
                Some(12)
            ),
        ]
    );

    // 5. a gateway refund requested by staff member 13
    ledger::refund_gateway_payment(&db, &gateways, a.id, 100_000, "cancelled", 13)
        .await
        .unwrap();
    let a_trace = query::trace(&db, a.id).await.unwrap();
    assert_eq!(
        causes(&a_trace)[2],
        (
            Some(PaymentStatus::Paid),
            PaymentStatus::Refunded,
            CauseKind::Manual,
            Some(13)
        )
    );

    // 6. a link opened at the counter by 14, closed by cashier 15
    let e_bill = payable(&db, 20_000).await;
    let e = checkouts(&db, &gw)
        .open(online(&e_bill, 20_000, Some(14)))
        .await
        .unwrap()
        .payment;
    assert_eq!(
        checkouts(&db, &gw).close(e.id, 15).await.unwrap(),
        CloseOutcome::Closed
    );
    assert_eq!(
        causes(&query::trace(&db, e.id).await.unwrap()),
        [
            (None, PaymentStatus::Pending, CauseKind::Manual, Some(14)),
            (
                Some(PaymentStatus::Pending),
                PaymentStatus::Expired,
                CauseKind::Manual,
                Some(15)
            ),
        ]
    );

    // 7. a checkout that could not be opened
    let f_bill = payable(&db, 10_000).await;
    gw.fail_checkout(GatewayError::http(400));
    let err = checkouts(&db, &gw)
        .open(online(&f_bill, 10_000, None))
        .await
        .unwrap_err();
    let mild_pay::checkout::CheckoutError::Gateway { payment_id, .. } = err else {
        panic!("{err}")
    };
    let f_trace = query::trace(&db, payment_id).await.unwrap();
    assert_eq!(
        causes(&f_trace)[1],
        (
            Some(PaymentStatus::Pending),
            PaymentStatus::Failed,
            CauseKind::Checkout,
            None
        )
    );

    // 8. a subscription: renewal link, dunning closes it
    #[cfg(feature = "subscription")]
    {
        let sgw = MockGateway::new();
        let subscriptions = Subscriptions::new(
            db.clone(),
            checkouts(&db, &sgw),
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
        let sub = subscriptions
            .subscribe(NewSubscription {
                organization_id: 5,
                plan_code: "pro".into(),
                timezone: "Asia/Jakarta".into(),
                start_date: NaiveDate::from_ymd_opt(2026, 3, 31).unwrap(),
            })
            .await
            .unwrap();
        subscriptions
            .run_due(sub.current_period_start)
            .await
            .unwrap();
        subscriptions
            .run_due(sub.next_retry_at.unwrap())
            .await
            .unwrap(); // retry 1 closes the first link
        let sub_payments = query::find_payments(
            &db,
            &PaymentFilter {
                statuses: vec![PaymentStatus::Expired],
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .into_iter()
        .filter(|p| p.payable_type == subs::PERIOD_PAYABLE)
        .collect::<Vec<_>>();
        assert_eq!(sub_payments.len(), 1);
        assert_eq!(
            causes(&query::trace(&db, sub_payments[0].id).await.unwrap()),
            [
                (
                    None,
                    PaymentStatus::Pending,
                    CauseKind::Subscription,
                    Some(sub.id)
                ),
                (
                    Some(PaymentStatus::Pending),
                    PaymentStatus::Expired,
                    CauseKind::Subscription,
                    Some(sub.id)
                ),
            ]
        );
    }

    // and for every payment there is: an unbroken chain, every cause resolved
    let all = payment::Entity::find().all(&db).await.unwrap();
    let expected_payments = if cfg!(feature = "subscription") { 8 } else { 6 };
    assert_eq!(
        all.len(),
        expected_payments,
        "a, b, c, d, e, f (and two subscription links)"
    );
    for p in &all {
        assert_fully_traced(&db, p).await;
    }
    // nothing else wrote history
    let history_rows = status_history::Entity::find().count(&db).await.unwrap();
    let mut expected = 0;
    for p in &all {
        expected += query::status_history(&db, p.id).await.unwrap().len() as u64;
    }
    assert_eq!(history_rows, expected);
}

#[tokio::test]
async fn a_status_cannot_change_without_a_cause() {
    let db = test_db().await;
    let gw = MockGateway::new();
    let bill = payable(&db, 100_000).await;
    let p = checkouts(&db, &gw)
        .open(online(&bill, 100_000, None))
        .await
        .unwrap()
        .payment;
    let message = |e: &sea_orm::DbErr| {
        database_error(e)
            .map(|d| d.message().to_owned())
            .unwrap_or_default()
    };

    // raw SQL without a cause is refused
    let err = db
        .execute_unprepared(&format!(
            "UPDATE pay_payments SET status = 'PAID' WHERE id = {}",
            p.id
        ))
        .await
        .unwrap_err();
    assert!(message(&err).contains("pay_status_history"), "{err}");
    let err = db
        .execute_unprepared(&format!(
            "INSERT INTO pay_payments (reference, payable_type, payable_id, kind, method, amount, status, verified_by, organization_id) \
             VALUES ('{}', 'order', 1, 'MANUAL', 'CASH', 1, 'PAID', 7, 1)",
            mild_pay::reference::generate()
        ))
        .await
        .unwrap_err();
    assert!(message(&err).contains("pay_status_history"), "{err}");

    // with a cause it is recorded, and the cause does not stay on the row
    db.execute_unprepared(&format!(
        "UPDATE pay_payments SET status = 'FAILED', status_cause_kind = 'MANUAL', status_cause_id = 77 WHERE id = {}",
        p.id
    ))
    .await
    .unwrap();
    let after = reload(&db, &p).await;
    assert_eq!(
        (after.status, after.status_cause_kind, after.status_cause_id),
        (PaymentStatus::Failed, None, None)
    );
    // so the next change needs its own cause
    let err = db
        .execute_unprepared(&format!(
            "UPDATE pay_payments SET status = 'PAID' WHERE id = {}",
            p.id
        ))
        .await
        .unwrap_err();
    assert!(message(&err).contains("pay_status_history"), "{err}");

    // a cause has to name its record (except a customer's own checkout)
    let err = db
        .execute_unprepared(&format!(
            "UPDATE pay_payments SET status = 'PAID', status_cause_kind = 'WEBHOOK' WHERE id = {}",
            p.id
        ))
        .await
        .unwrap_err();
    assert!(common::is_check_violation(&err), "{err}");
    // changes that do not touch the status need no cause
    db.execute_unprepared(&format!(
        "UPDATE pay_payments SET method = 'qris' WHERE id = {}",
        p.id
    ))
    .await
    .unwrap();
    assert_eq!(query::status_history(&db, p.id).await.unwrap().len(), 2);
}

#[tokio::test]
async fn history_rolls_back_with_the_change() {
    let db = test_db().await;
    let gw = MockGateway::new();
    let bill = payable(&db, 100_000).await;
    let p = checkouts(&db, &gw)
        .open(online(&bill, 100_000, None))
        .await
        .unwrap()
        .payment;
    let txn = db.begin().await.unwrap();
    assert!(
        apply_status(
            &txn,
            p.id,
            PaymentStatus::Paid,
            Cause::Manual { user_id: 3 }
        )
        .await
        .unwrap()
    );
    assert_eq!(query::status_history(&txn, p.id).await.unwrap().len(), 2);
    txn.rollback().await.unwrap();
    assert_eq!(query::status_history(&db, p.id).await.unwrap().len(), 1);
    assert_eq!(reload(&db, &p).await.status, PaymentStatus::Pending);
}

// --- check_now -------------------------------------------------------------------------------

#[tokio::test]
async fn check_now_reconciles_one_payment_and_reports_it() {
    let db = test_db().await;
    let gw = MockGateway::new();
    let r = Reconciler::new(
        db.clone(),
        Gateways::new().with(gw.clone()),
        ReconcileConfig::default(),
    );
    let bill = payable(&db, 100_000).await;
    let p = checkouts(&db, &gw)
        .open(online(&bill, 100_000, None))
        .await
        .unwrap()
        .payment;

    // young and pending: a scheduled run would skip it, check_now does not
    gw.known(&p.reference, PaymentStatus::Pending);
    let first = r.check_now(p.id, None).await.unwrap();
    assert_eq!(
        (first.changed, first.answer.clone()),
        (false, GatewayStatus::Known(PaymentStatus::Pending))
    );
    gw.known(&p.reference, PaymentStatus::Paid);
    let second = r.check_now(p.id, Some(4)).await.unwrap();
    assert!(second.changed);
    assert_eq!(second.payment.status, PaymentStatus::Paid);
    let again = r.check_now(p.id, Some(4)).await.unwrap();
    assert!(!again.changed, "nothing new");

    let runs = query::reconcile_runs(&db, &RunFilter::default())
        .await
        .unwrap();
    let run = runs.iter().find(|x| x.run.id == second.run_id).unwrap();
    assert_eq!(
        (
            run.run.payments_checked,
            run.run.payments_changed,
            run.run.errors
        ),
        (1, 1, 0)
    );
    assert_eq!(run.changes.len(), 1);
    assert_eq!(run.changes[0].to_status, PaymentStatus::Paid);
    let changed_only = query::reconcile_runs(
        &db,
        &RunFilter {
            with_changes_only: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(
        changed_only.iter().map(|x| x.run.id).collect::<Vec<_>>(),
        [second.run_id]
    );

    // a gateway error is recorded on the run and nothing changes
    let q_bill = payable(&db, 100).await;
    let q = checkouts(&db, &gw)
        .open(online(&q_bill, 100, None))
        .await
        .unwrap()
        .payment;
    gw.answer(&q.reference, Answer::Error(GatewayError::http(502)));
    let err = r.check_now(q.id, None).await.unwrap_err();
    let CheckError::Gateway { run_id, .. } = err else {
        panic!("{err}")
    };
    let failed = mild_pay::entity::reconcile_run::Entity::find_by_id(run_id)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((failed.errors, failed.payments_changed), (1, 0));
    assert!(failed.last_error.unwrap().contains("502"));
    assert_eq!(reload(&db, &q).await.status, PaymentStatus::Pending);

    // cashier payments have no gateway; unknown ids are reported
    let cash = ledger::record_manual(&db, &payable(&db, 10).await, ManualMethod::Cash, 10, 7)
        .await
        .unwrap();
    assert!(matches!(
        r.check_now(cash.id, None).await,
        Err(CheckError::NotGateway(_))
    ));
    assert!(matches!(
        r.check_now(-1, None).await,
        Err(CheckError::UnknownPayment(-1))
    ));
}

// --- queries -------------------------------------------------------------------------------------

#[tokio::test]
async fn payments_by_reference_payable_status_and_date() {
    let db = test_db().await;
    let gw = MockGateway::new();
    let one = payable(&db, 1_000).await;
    let two = payable(&db, 1_000).await;
    let a = ledger::record_manual(&db, &one, ManualMethod::Cash, 400, 7)
        .await
        .unwrap();
    let b = checkouts(&db, &gw)
        .open(online(&one, 600, None))
        .await
        .unwrap()
        .payment;
    let c = ledger::record_manual(&db, &two, ManualMethod::Edc, 1_000, 7)
        .await
        .unwrap();
    let ids = |v: Vec<payment::Model>| v.into_iter().map(|p| p.id).collect::<Vec<_>>();

    assert_eq!(
        query::payment_by_reference(&db, &b.reference)
            .await
            .unwrap()
            .map(|p| p.id),
        Some(b.id)
    );
    assert_eq!(
        query::payment_by_reference(&db, "PAY-19990101-000000")
            .await
            .unwrap(),
        None
    );
    let f = |filter: PaymentFilter| {
        let db = db.clone();
        async move { ids(query::find_payments(&db, &filter).await.unwrap()) }
    };
    assert_eq!(
        f(PaymentFilter {
            reference: Some(a.reference.clone()),
            ..Default::default()
        })
        .await,
        [a.id]
    );
    assert_eq!(
        f(PaymentFilter {
            payable: Some(one.clone()),
            ..Default::default()
        })
        .await,
        [b.id, a.id],
        "newest first"
    );
    assert_eq!(
        f(PaymentFilter {
            payable: Some(one.clone()),
            statuses: vec![PaymentStatus::Pending],
            ..Default::default()
        })
        .await,
        [b.id]
    );
    assert_eq!(
        f(PaymentFilter {
            statuses: vec![PaymentStatus::Paid],
            ..Default::default()
        })
        .await,
        [c.id, a.id]
    );

    // by date: move `a` to last year
    let mut old: payment::ActiveModel = reload(&db, &a).await.into();
    old.created_at = Set(Utc::now() - chrono::Duration::days(365));
    old.update(&db).await.unwrap();
    let month_ago = Utc::now() - chrono::Duration::days(30);
    assert_eq!(
        f(PaymentFilter {
            payable: Some(one.clone()),
            created_from: Some(month_ago),
            ..Default::default()
        })
        .await,
        [b.id]
    );
    assert_eq!(
        f(PaymentFilter {
            payable: Some(one.clone()),
            created_before: Some(month_ago),
            ..Default::default()
        })
        .await,
        [a.id]
    );
    assert_eq!(
        f(PaymentFilter {
            limit: 1,
            offset: 1,
            ..Default::default()
        })
        .await
        .len(),
        1
    );
}

#[tokio::test]
async fn webhook_events_of_a_payment() {
    let db = test_db().await;
    let gw = MockGateway::for_provider("midtrans");
    let gateways = Gateways::new().with(gw.clone());
    let bill = payable(&db, 100).await;
    let p = checkouts(&db, &gw)
        .open(online(&bill, 100, None))
        .await
        .unwrap()
        .payment;
    gw.known(&p.reference, PaymentStatus::Pending);
    for (i, status) in ["pending", "settlement"].iter().enumerate() {
        if i == 1 {
            gw.known(&p.reference, PaymentStatus::Paid);
        }
        let incoming = Incoming {
            provider: "midtrans",
            reference: p.reference.clone(),
            event_id: format!("tx:{status}:-"),
            amount: 100,
            payload_hash: format!("{i:064}"),
        };
        process(&db, &gateways, &incoming).await.unwrap();
    }
    let events = query::webhook_events_for_payment(&db, p.id).await.unwrap();
    assert_eq!(
        events
            .iter()
            .map(|e| e.provider_event_id.as_str())
            .collect::<Vec<_>>(),
        ["tx:pending:-", "tx:settlement:-"]
    );
    // the second one is the cause of PAID
    let trace = query::trace(&db, p.id).await.unwrap();
    assert_eq!(
        trace.last().unwrap().cause,
        TracedCause::Webhook(events[1].clone())
    );
    assert!(
        query::webhook_events_for_payment(&db, -1)
            .await
            .unwrap()
            .is_empty()
    );
    let _ = TEST_CAUSE;
}
