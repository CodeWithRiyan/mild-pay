//! Reconciliation: stale PENDING payments are settled from the gateway, under a
//! single lease, through the same state machine as webhooks.

mod common;

use std::time::Duration;

use chrono::Utc;
use common::mock_gateway::{self, Answer, MockGateway};
use common::{second_connection, test_db, test_db_with_url};
use mild_pay::entity::payment::{self, PaymentKind, PaymentStatus};
use mild_pay::entity::{reconcile_lease, reconcile_run};
use mild_pay::gateway::{GatewayError, GatewayStatus, Gateways};
use mild_pay::reconcile::{ReconcileConfig, Reconciler, RunOutcome, RunReport, lease};
use mild_pay::reference;
use mild_pay::transition::apply_status;
use sea_orm::{
    ActiveModelTrait, ConnectionTrait, DatabaseConnection, EntityTrait, QueryOrder, Set,
};

/// Creates a payment `age_minutes` old.
async fn payment(
    db: &DatabaseConnection,
    kind: PaymentKind,
    provider: &str,
    status: PaymentStatus,
    age_minutes: i64,
) -> payment::Model {
    let (provider, verified_by) = match kind {
        PaymentKind::Gateway => (Some(provider.to_owned()), None),
        PaymentKind::Manual => (None, Some(1)),
    };
    let created = Utc::now() - chrono::Duration::minutes(age_minutes);
    payment::ActiveModel {
        reference: Set(reference::generate()),
        payable_type: Set("subscription".into()),
        payable_id: Set(1),
        kind: Set(kind),
        provider: Set(provider),
        amount: Set(150_000),
        status: Set(status),
        verified_by: Set(verified_by),
        method: Set((kind == PaymentKind::Manual).then(|| "CASH".to_owned())),
        organization_id: Set(1),
        created_at: Set(created),
        updated_at: Set(created),
        status_cause_kind: Set(Some("MANUAL".into())),
        status_cause_id: Set(Some(1)),
        ..Default::default()
    }
    .insert(db)
    .await
    .unwrap()
}

async fn stale_pending(db: &DatabaseConnection) -> payment::Model {
    payment(
        db,
        PaymentKind::Gateway,
        mock_gateway::PROVIDER,
        PaymentStatus::Pending,
        11,
    )
    .await
}

async fn reload(db: &DatabaseConnection, p: &payment::Model) -> payment::Model {
    payment::Entity::find_by_id(p.id)
        .one(db)
        .await
        .unwrap()
        .unwrap()
}

fn reconciler(db: &DatabaseConnection, gw: &MockGateway, config: ReconcileConfig) -> Reconciler {
    Reconciler::new(db.clone(), Gateways::new().with(gw.clone()), config)
}

fn completed(outcome: RunOutcome) -> RunReport {
    match outcome {
        RunOutcome::Completed(r) => r,
        RunOutcome::Skipped => panic!("run was skipped"),
    }
}

async fn runs(db: &DatabaseConnection) -> Vec<reconcile_run::Model> {
    reconcile_run::Entity::find()
        .order_by_asc(reconcile_run::Column::Id)
        .all(db)
        .await
        .unwrap()
}

// --- the dropped-webhook case ---------------------------------------------------

#[tokio::test]
async fn payment_whose_webhook_was_dropped_is_settled_by_the_next_run() {
    let db = test_db().await;
    let p = stale_pending(&db).await;
    // the gateway has settled it, but our webhook never arrived
    let gw = MockGateway::new();
    gw.known(&p.reference, PaymentStatus::Paid);
    let r = reconciler(&db, &gw, ReconcileConfig::default());

    let report = completed(r.run_once().await.unwrap());
    assert_eq!(
        (
            report.payments_checked,
            report.payments_changed,
            report.errors,
            report.lease_lost
        ),
        (1, 1, 0, false)
    );
    assert_eq!(reload(&db, &p).await.status, PaymentStatus::Paid);

    let run = runs(&db).await.pop().unwrap();
    assert_eq!(run.id, report.run_id);
    assert_eq!(run.holder, r.holder());
    assert!(run.finished_at.unwrap() >= run.started_at);
    assert_eq!(
        (run.payments_checked, run.payments_changed, run.errors),
        (1, 1, 0)
    );
    assert_eq!(run.last_error, None);

    // settled payments are not checked again; the lease was released
    let again = completed(r.run_once().await.unwrap());
    assert_eq!((again.payments_checked, again.payments_changed), (0, 0));
    let l = reconcile_lease::Entity::find_by_id(1)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((l.holder, l.expires_at), (None, None));
}

#[tokio::test]
async fn only_stale_pending_gateway_payments_are_checked() {
    let db = test_db().await;
    let stale = stale_pending(&db).await;
    let young = payment(
        &db,
        PaymentKind::Gateway,
        mock_gateway::PROVIDER,
        PaymentStatus::Pending,
        5,
    )
    .await;
    let paid = payment(
        &db,
        PaymentKind::Gateway,
        mock_gateway::PROVIDER,
        PaymentStatus::Paid,
        60,
    )
    .await;
    let failed = payment(
        &db,
        PaymentKind::Gateway,
        mock_gateway::PROVIDER,
        PaymentStatus::Failed,
        60,
    )
    .await;
    let manual = payment(&db, PaymentKind::Manual, "", PaymentStatus::Pending, 60).await;
    let gw = MockGateway::new();
    for p in [&stale, &young, &paid, &failed, &manual] {
        gw.known(&p.reference, PaymentStatus::Paid);
    }

    completed(
        reconciler(&db, &gw, ReconcileConfig::default())
            .run_once()
            .await
            .unwrap(),
    );
    assert_eq!(gw.calls(), vec![stale.reference.clone()]);
    assert_eq!(reload(&db, &young).await.status, PaymentStatus::Pending);
    assert_eq!(reload(&db, &failed).await.status, PaymentStatus::Failed);
    assert_eq!(reload(&db, &manual).await, manual);

    // the threshold is configurable: with 3 minutes the 5-minute-old one is due too
    let config = ReconcileConfig {
        pending_after: Duration::from_secs(3 * 60),
        ..Default::default()
    };
    let report = completed(reconciler(&db, &gw, config).run_once().await.unwrap());
    assert_eq!(report.payments_checked, 1);
    assert_eq!(reload(&db, &young).await.status, PaymentStatus::Paid);
}

// --- same state machine as webhooks ------------------------------------------------

#[tokio::test]
async fn results_go_through_the_forward_only_state_machine() {
    let db = test_db().await;
    let still_pending = stale_pending(&db).await;
    let expired = stale_pending(&db).await;
    let not_found = stale_pending(&db).await;
    let unknown = stale_pending(&db).await;
    let gw = MockGateway::new();
    gw.known(&still_pending.reference, PaymentStatus::Pending)
        .known(&expired.reference, PaymentStatus::Expired)
        .answer(
            &unknown.reference,
            Answer::Status(GatewayStatus::Unrecognized("weird".into())),
        );

    let report = completed(
        reconciler(&db, &gw, ReconcileConfig::default())
            .run_once()
            .await
            .unwrap(),
    );
    assert_eq!(
        (
            report.payments_checked,
            report.payments_changed,
            report.errors
        ),
        (4, 1, 0)
    );
    assert_eq!(
        reload(&db, &still_pending).await,
        still_pending,
        "PENDING -> PENDING changes nothing"
    );
    assert_eq!(reload(&db, &expired).await.status, PaymentStatus::Expired);
    assert_eq!(reload(&db, &not_found).await, not_found);
    assert_eq!(reload(&db, &unknown).await, unknown);
}

/// The webhook lands while the reconciler is waiting on the gateway; the
/// gateway's older answer must not overwrite it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn webhook_during_run_wins_over_an_older_gateway_answer() {
    let db = test_db().await;
    let p = stale_pending(&db).await;
    let gw = MockGateway::new();
    gw.known(&p.reference, PaymentStatus::Expired).gated();
    let r = reconciler(&db, &gw, ReconcileConfig::default());

    let run = tokio::spawn(async move { r.run_once().await.unwrap() });
    gw.wait_in_flight(1).await;
    assert!(
        apply_status(&db, p.id, PaymentStatus::Paid, common::TEST_CAUSE)
            .await
            .unwrap(),
        "webhook applies"
    );
    gw.release(1);

    let report = completed(run.await.unwrap());
    assert_eq!((report.payments_checked, report.payments_changed), (1, 0));
    assert_eq!(reload(&db, &p).await.status, PaymentStatus::Paid);
}

#[tokio::test]
async fn gateway_errors_are_counted_and_the_run_continues() {
    let db = test_db().await;
    let broken = stale_pending(&db).await;
    let slow = stale_pending(&db).await;
    let orphan = payment(
        &db,
        PaymentKind::Gateway,
        "nobody",
        PaymentStatus::Pending,
        30,
    )
    .await;
    let ok = stale_pending(&db).await;
    let gw = MockGateway::new();
    gw.answer(&broken.reference, Answer::Error(GatewayError::http(503)))
        .answer(
            &slow.reference,
            Answer::Slow(
                Duration::from_secs(5),
                GatewayStatus::Known(PaymentStatus::Paid),
            ),
        )
        .known(&ok.reference, PaymentStatus::Paid);
    let config = ReconcileConfig {
        gateway_timeout: Duration::from_millis(200),
        lease_ttl: Duration::from_secs(5),
        ..Default::default()
    };

    let report = completed(reconciler(&db, &gw, config).run_once().await.unwrap());
    assert_eq!(
        (
            report.payments_checked,
            report.payments_changed,
            report.errors
        ),
        (4, 1, 3)
    );
    assert_eq!(reload(&db, &broken).await, broken);
    assert_eq!(reload(&db, &slow).await, slow);
    assert_eq!(reload(&db, &orphan).await, orphan);
    assert_eq!(reload(&db, &ok).await.status, PaymentStatus::Paid);

    let run = runs(&db).await.pop().unwrap();
    assert_eq!(
        (run.payments_checked, run.payments_changed, run.errors),
        (4, 1, 3)
    );
    assert!(run.last_error.is_some());
}

// --- one reconciler at a time --------------------------------------------------------

#[tokio::test]
async fn lease_basics() {
    let db = test_db().await;
    let ttl = Duration::from_secs(30);
    assert!(lease::try_acquire(&db, "a", ttl).await.unwrap());
    assert!(
        !lease::try_acquire(&db, "b", ttl).await.unwrap(),
        "held by a"
    );
    assert!(
        !lease::try_acquire(&db, "a", ttl).await.unwrap(),
        "not re-entrant"
    );
    assert!(
        !lease::renew(&db, "b", ttl).await.unwrap(),
        "only the holder renews"
    );
    assert!(lease::renew(&db, "a", ttl).await.unwrap());
    assert!(
        !lease::release(&db, "b",).await.unwrap(),
        "only the holder releases"
    );
    assert!(lease::release(&db, "a").await.unwrap());
    assert!(
        lease::try_acquire(&db, "b", ttl).await.unwrap(),
        "free again"
    );

    // exactly one lease row, enforced by the database
    let second_row = db
        .execute_unprepared("INSERT INTO pay_reconcile_lease (id) VALUES (2)")
        .await;
    assert!(second_row.is_err(), "a second lease row must be rejected");
    assert_eq!(
        reconcile_lease::Entity::find()
            .all(&db)
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn second_process_is_skipped_while_the_first_is_running() {
    let (db_a, url) = test_db_with_url().await;
    let db_b = second_connection(&db_a, &url).await; // what another process would use
    let p = stale_pending(&db_a).await;
    let gw = MockGateway::new();
    gw.known(&p.reference, PaymentStatus::Paid).gated();
    let a = reconciler(&db_a, &gw, ReconcileConfig::default());
    let b = reconciler(&db_b, &gw, ReconcileConfig::default());
    assert_ne!(a.holder(), b.holder());

    let run_a = tokio::spawn(async move { a.run_once().await.unwrap() });
    gw.wait_in_flight(1).await; // A holds the lease and is talking to the gateway

    assert_eq!(b.run_once().await.unwrap(), RunOutcome::Skipped);
    assert_eq!(b.run_once().await.unwrap(), RunOutcome::Skipped);
    assert_eq!(runs(&db_a).await.len(), 1, "B must not even start a run");

    gw.release(1);
    assert_eq!(completed(run_a.await.unwrap()).payments_changed, 1);
    // A released the lease: B can run now
    assert_eq!(completed(b.run_once().await.unwrap()).payments_checked, 0);
    assert_eq!(gw.max_in_flight(), 1);
}

#[tokio::test]
async fn lease_of_a_crashed_process_expires() {
    let db = test_db().await;
    // a process took the lease and died without releasing it
    assert!(
        lease::try_acquire(&db, "crashed", Duration::from_millis(600))
            .await
            .unwrap()
    );
    let gw = MockGateway::new();
    let r = reconciler(&db, &gw, ReconcileConfig::default());

    assert_eq!(r.run_once().await.unwrap(), RunOutcome::Skipped);
    tokio::time::sleep(Duration::from_millis(900)).await;
    completed(r.run_once().await.unwrap());
}

/// If the lease is taken over while a run waits on the gateway, the run stops
/// before writing anything.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_that_lost_its_lease_stops_without_writing() {
    let db = test_db().await;
    let first = stale_pending(&db).await;
    let second = stale_pending(&db).await;
    let gw = MockGateway::new();
    gw.known(&first.reference, PaymentStatus::Paid)
        .known(&second.reference, PaymentStatus::Paid)
        .gated();
    let r = reconciler(&db, &gw, ReconcileConfig::default());

    let run = tokio::spawn(async move { r.run_once().await.unwrap() });
    gw.wait_in_flight(1).await;
    // another process takes the lease over (as if ours had expired)
    db.execute_unprepared(
        "UPDATE pay_reconcile_lease SET holder = 'intruder', expires_at = '2999-01-01T00:00:00Z' WHERE id = 1",
    )
    .await
    .unwrap();
    gw.release(10);

    let report = completed(run.await.unwrap());
    assert!(report.lease_lost);
    assert_eq!((report.payments_checked, report.payments_changed), (1, 0));
    assert_eq!(
        gw.calls().len(),
        1,
        "no gateway call after losing the lease"
    );
    assert_eq!(reload(&db, &first).await, first);
    assert_eq!(reload(&db, &second).await, second);
    let l = reconcile_lease::Entity::find_by_id(1)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        l.holder.as_deref(),
        Some("intruder"),
        "the loser must not release someone else's lease"
    );
}

/// Several "processes" (separate pools when the database allows it) hammer
/// run_once; the gateway never sees two reconcilers at once and the recorded
/// runs never overlap in time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_reconcilers_never_overlap() {
    let (db, url) = test_db_with_url().await;
    let gw = MockGateway::new();
    gw.with_delay(Duration::from_millis(3));
    for _ in 0..3 {
        let p = stale_pending(&db).await;
        gw.known(&p.reference, PaymentStatus::Pending); // stays pending: every run has work
    }

    let mut tasks = Vec::new();
    for _ in 0..4 {
        let conn = second_connection(&db, &url).await;
        let r = reconciler(&conn, &gw, ReconcileConfig::default());
        tasks.push(tokio::spawn(async move {
            let mut outcomes = Vec::new();
            for i in 0..12u64 {
                let o = r.run_once().await.unwrap();
                // like a real scheduler: back off after a run, retry soon after a skip
                let pause = match o {
                    RunOutcome::Completed(_) => 20,
                    RunOutcome::Skipped => 1 + i % 3,
                };
                outcomes.push(o);
                tokio::time::sleep(Duration::from_millis(pause)).await;
            }
            outcomes
        }));
    }
    let mut completed_runs = 0;
    let mut skipped = 0;
    for t in tasks {
        for o in t.await.unwrap() {
            match o {
                RunOutcome::Completed(r) => {
                    completed_runs += 1;
                    assert_eq!((r.errors, r.lease_lost), (0, false), "{r:?}");
                }
                RunOutcome::Skipped => skipped += 1,
            }
        }
    }

    assert_eq!(
        gw.max_in_flight(),
        1,
        "two reconcilers talked to the gateway at once"
    );
    let rows = runs(&db).await;
    assert_eq!(rows.len(), completed_runs);
    assert!(skipped > 0, "the test never produced contention");
    // (that the lease passes between reconcilers is shown deterministically by
    // second_process_is_skipped_while_the_first_is_running; who wins here
    // depends on load, so it is not asserted)
    let mut spans: Vec<_> = rows
        .iter()
        .map(|r| (r.started_at, r.finished_at.unwrap()))
        .collect();
    spans.sort();
    for w in spans.windows(2) {
        assert!(w[0].1 <= w[1].0, "runs overlap: {:?} and {:?}", w[0], w[1]);
    }
}
