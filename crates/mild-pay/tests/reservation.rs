//! Open checkouts reserve their amount, so a payable can never be paid twice
//! (once online, once at the counter) and its balance never goes negative.

mod common;

use std::time::Duration;

use chrono::Utc;
use common::mock_gateway::MockGateway;
use common::{second_connection, test_db, test_db_with_url};
use mild_pay::checkout::{
    self, CheckoutError, Checkouts, CloseOutcome, GatewayConfig, NewCheckout,
};
use mild_pay::entity::payment::{self, PaymentStatus};
use mild_pay::gateway::{GatewayError, Gateways};
use mild_pay::ledger::{
    self, LedgerError, ManualMethod, NewPayable, PayableRef, PayableTotals, record_manual,
};
use mild_pay::reconcile::{ReconcileConfig, Reconciler, RunOutcome};
use mild_pay::transition::apply_status;
use sea_orm::{ActiveModelTrait, DatabaseConnection, EntityTrait, Set};

const CASHIER: i64 = 11;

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

fn online(payable: &PayableRef, amount: i64) -> NewCheckout {
    NewCheckout {
        payable: payable.clone(),
        amount,
        description: "order".into(),
        payer_email: None,
        success_url: None,
        failure_url: None,
        expires_in: Duration::from_secs(3600),
        opened_by: None,
    }
}

async fn totals(db: &DatabaseConnection, r: &PayableRef) -> PayableTotals {
    ledger::totals(db, r).await.unwrap()
}

fn tr(due: i64, paid: i64, balance: i64, reserved: i64) -> PayableTotals {
    PayableTotals {
        due,
        paid,
        refunded: 0,
        balance,
        reserved,
        available: balance - reserved,
    }
}

async fn reload(db: &DatabaseConnection, p: &payment::Model) -> payment::Model {
    payment::Entity::find_by_id(p.id)
        .one(db)
        .await
        .unwrap()
        .unwrap()
}

/// Moves a payment's clock: created `age` ago, checkout expired `expired_ago` ago.
async fn age(
    db: &DatabaseConnection,
    p: &payment::Model,
    age: chrono::Duration,
    expired_ago: chrono::Duration,
) {
    let mut row: payment::ActiveModel = reload(db, p).await.into();
    row.created_at = Set(Utc::now() - age);
    row.expires_at = Set(Some(Utc::now() - expired_ago));
    row.update(db).await.unwrap();
}

#[tokio::test]
async fn an_open_checkout_blocks_the_counter_until_it_is_closed() {
    let db = test_db().await;
    let gw = MockGateway::new();
    let bill = payable(&db, 1_000_000).await;
    record_manual(&db, &bill, ManualMethod::Cash, 300_000, CASHIER)
        .await
        .unwrap();
    let link = checkouts(&db, &gw)
        .open(online(&bill, 700_000))
        .await
        .unwrap();
    assert_eq!(
        totals(&db, &bill).await,
        tr(1_000_000, 300_000, 700_000, 700_000)
    );

    // the customer could still pay the link: the cashier may not take the same money
    let err = record_manual(&db, &bill, ManualMethod::Cash, 700_000, CASHIER)
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            LedgerError::Overpayment {
                amount: 700_000,
                available: 0
            }
        ),
        "{err}"
    );
    let err = record_manual(&db, &bill, ManualMethod::Cash, 1, CASHIER)
        .await
        .unwrap_err();
    assert!(
        matches!(err, LedgerError::Overpayment { available: 0, .. }),
        "{err}"
    );
    // nor can a second link be opened
    let err = checkouts(&db, &gw)
        .open(online(&bill, 1))
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            CheckoutError::Ledger(LedgerError::Overpayment { available: 0, .. })
        ),
        "{err}"
    );

    // close the link at the gateway: the reservation is released
    assert_eq!(
        checkouts(&db, &gw).close(link.payment.id, 1).await.unwrap(),
        CloseOutcome::Closed
    );
    assert_eq!(gw.cancels(), vec![link.payment.reference.clone()]);
    assert_eq!(
        reload(&db, &link.payment).await.status,
        PaymentStatus::Expired
    );
    assert_eq!(totals(&db, &bill).await, tr(1_000_000, 300_000, 700_000, 0));

    record_manual(&db, &bill, ManualMethod::Cash, 700_000, CASHIER)
        .await
        .unwrap();
    let done = totals(&db, &bill).await;
    assert_eq!(done, tr(1_000_000, 1_000_000, 0, 0));
    assert!(done.is_settled() && !done.is_overpaid());
}

/// The customer pays the link in the same moment the cashier closes it.
#[tokio::test]
async fn a_link_paid_while_closing_counts_and_the_counter_stays_blocked() {
    let db = test_db().await;
    let gw = MockGateway::new();
    let bill = payable(&db, 500_000).await;
    let link = checkouts(&db, &gw)
        .open(online(&bill, 500_000))
        .await
        .unwrap();

    // (a) already paid when we ask: nothing is cancelled
    gw.known(&link.payment.reference, PaymentStatus::Paid);
    assert_eq!(
        checkouts(&db, &gw).close(link.payment.id, 1).await.unwrap(),
        CloseOutcome::Paid
    );
    assert!(gw.cancels().is_empty());
    assert_eq!(totals(&db, &bill).await, tr(500_000, 500_000, 0, 0));
    let err = record_manual(&db, &bill, ManualMethod::Cash, 500_000, CASHIER)
        .await
        .unwrap_err();
    assert!(
        matches!(err, LedgerError::Overpayment { available: 0, .. }),
        "{err}"
    );

    // (b) paid between our status check and the cancel: the cancel is refused,
    //     the second look finds it paid
    let bill = payable(&db, 500_000).await;
    let link = checkouts(&db, &gw)
        .open(online(&bill, 500_000))
        .await
        .unwrap();
    gw.known(&link.payment.reference, PaymentStatus::Pending);
    gw.paid_during_cancel(&link.payment.reference);
    assert_eq!(
        checkouts(&db, &gw).close(link.payment.id, 1).await.unwrap(),
        CloseOutcome::Paid
    );
    assert_eq!(
        gw.cancels().last(),
        Some(&link.payment.reference),
        "a cancel was attempted"
    );
    let t = totals(&db, &bill).await;
    assert_eq!(t, tr(500_000, 500_000, 0, 0));
    assert!(!t.is_overpaid());
    assert!(
        record_manual(&db, &bill, ManualMethod::Cash, 500_000, CASHIER)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn a_snap_page_that_cannot_be_revoked_stays_reserved_until_it_expires() {
    let db = test_db().await;
    let gw = MockGateway::new();
    let bill = payable(&db, 200_000).await;
    let link = checkouts(&db, &gw)
        .open(online(&bill, 200_000))
        .await
        .unwrap();

    // Midtrans: the customer never picked a method, so there is nothing to expire yet
    gw.next_cancel(Err(GatewayError::Rejected(
        "404: Snap page open until it expires".into(),
    )));
    let err = checkout::close(
        &db,
        &Gateways::new().with(gw.clone()),
        link.payment.id,
        Utc::now(),
        common::TEST_CAUSE,
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CheckoutError::Gateway { .. }), "{err}");
    assert_eq!(totals(&db, &bill).await.reserved, 200_000, "still reserved");

    // once it expired (plus the margin) and the gateway has nothing pending, it is closed here
    let just_after = link.payment.expires_at.unwrap() + chrono::Duration::minutes(1);
    gw.next_cancel(Err(GatewayError::Rejected("404".into())));
    assert!(
        checkout::close(
            &db,
            &Gateways::new().with(gw.clone()),
            link.payment.id,
            just_after,
            common::TEST_CAUSE
        )
        .await
        .is_err(),
        "within the margin it is not closed on our own"
    );
    let later = link.payment.expires_at.unwrap()
        + chrono::Duration::from_std(checkout::CLOSE_MARGIN).unwrap();
    let cancels_before = gw.cancels().len();
    assert_eq!(
        checkout::close(
            &db,
            &Gateways::new().with(gw.clone()),
            link.payment.id,
            later,
            common::TEST_CAUSE
        )
        .await
        .unwrap(),
        CloseOutcome::Closed
    );
    assert_eq!(
        gw.cancels().len(),
        cancels_before,
        "closed without asking the gateway to cancel"
    );
    assert_eq!(totals(&db, &bill).await.reserved, 0);

    // but never while the gateway still shows it pending
    let bill = payable(&db, 200_000).await;
    let link = checkouts(&db, &gw)
        .open(online(&bill, 200_000))
        .await
        .unwrap();
    gw.known(&link.payment.reference, PaymentStatus::Pending);
    gw.next_cancel(Err(GatewayError::http(503)));
    let later = link.payment.expires_at.unwrap() + chrono::Duration::hours(1);
    assert!(
        checkout::close(
            &db,
            &Gateways::new().with(gw.clone()),
            link.payment.id,
            later,
            common::TEST_CAUSE
        )
        .await
        .is_err()
    );
    assert_eq!(totals(&db, &bill).await.reserved, 200_000);
}

/// A declined card does not close a Snap page: the customer can still pay by transfer.
#[tokio::test]
async fn a_declined_checkout_stays_reserved() {
    let db = test_db().await;
    let gw = MockGateway::new();
    let bill = payable(&db, 300_000).await;
    let link = checkouts(&db, &gw)
        .open(online(&bill, 300_000))
        .await
        .unwrap();
    assert!(
        apply_status(
            &db,
            link.payment.id,
            PaymentStatus::Failed,
            common::TEST_CAUSE
        )
        .await
        .unwrap()
    );

    assert_eq!(totals(&db, &bill).await, tr(300_000, 0, 300_000, 300_000));
    assert!(
        record_manual(&db, &bill, ManualMethod::Cash, 300_000, CASHIER)
            .await
            .is_err()
    );

    // the customer pays by transfer on the same page
    assert!(
        apply_status(
            &db,
            link.payment.id,
            PaymentStatus::Paid,
            common::TEST_CAUSE
        )
        .await
        .unwrap()
    );
    let t = totals(&db, &bill).await;
    assert_eq!(t, tr(300_000, 300_000, 0, 0));
    assert!(t.is_settled() && !t.is_overpaid());
}

#[tokio::test]
async fn reconcile_releases_checkouts_that_expired_at_the_gateway() {
    let db = test_db().await;
    let gw = MockGateway::new();
    let bill = payable(&db, 900_000).await;
    let c = checkouts(&db, &gw);
    let never_opened = c.open(online(&bill, 300_000)).await.unwrap().payment; // gateway: not found
    let declined = c.open(online(&bill, 300_000)).await.unwrap().payment;
    let still_live = c.open(online(&bill, 300_000)).await.unwrap().payment;
    apply_status(&db, declined.id, PaymentStatus::Failed, common::TEST_CAUSE)
        .await
        .unwrap();
    gw.known(&declined.reference, PaymentStatus::Failed);
    gw.known(&still_live.reference, PaymentStatus::Pending);
    let old = chrono::Duration::hours(3);
    for p in [&never_opened, &declined, &still_live] {
        age(&db, p, old, chrono::Duration::hours(1)).await;
    }
    assert_eq!(totals(&db, &bill).await.reserved, 900_000);

    let r = Reconciler::new(
        db.clone(),
        Gateways::new().with(gw.clone()),
        ReconcileConfig::default(),
    );
    let RunOutcome::Completed(report) = r.run_once().await.unwrap() else {
        panic!("skipped")
    };
    assert_eq!(
        (
            report.payments_checked,
            report.payments_changed,
            report.errors
        ),
        (3, 2, 0)
    );
    assert_eq!(
        reload(&db, &never_opened).await.status,
        PaymentStatus::Expired
    );
    assert_eq!(reload(&db, &declined).await.status, PaymentStatus::Expired);
    assert_eq!(
        reload(&db, &still_live).await.status,
        PaymentStatus::Pending,
        "pending at the gateway: kept"
    );
    assert_eq!(totals(&db, &bill).await, tr(900_000, 0, 900_000, 300_000));
}

/// Cashier and online checkout race for the full amount: exactly one wins.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn counter_and_checkout_cannot_both_take_the_balance() {
    let (db, url) = test_db_with_url().await;
    let gw = MockGateway::new();
    for _ in 0..10 {
        let bill = payable(&db, 400_000).await;
        let start = std::sync::Arc::new(tokio::sync::Barrier::new(2));
        let (a_db, b_db) = (
            second_connection(&db, &url).await,
            second_connection(&db, &url).await,
        );
        let (a_bill, b_bill, a_start, b_start) =
            (bill.clone(), bill.clone(), start.clone(), start.clone());
        let cashier = tokio::spawn(async move {
            a_start.wait().await;
            record_manual(&a_db, &a_bill, ManualMethod::Cash, 400_000, CASHIER)
                .await
                .is_ok()
        });
        let gw2 = gw.clone();
        let online_task = tokio::spawn(async move {
            b_start.wait().await;
            checkouts(&b_db, &gw2)
                .open(online(&b_bill, 400_000))
                .await
                .is_ok()
        });
        let (a, b) = (cashier.await.unwrap(), online_task.await.unwrap());
        assert!(a ^ b, "exactly one may take it (cashier {a}, checkout {b})");
        let t = totals(&db, &bill).await;
        assert_eq!(t.available, 0, "{t:?}");
        assert!(!t.is_overpaid());
    }
}

/// If a gateway accepts money after all (e.g. it ignored an expiry), the
/// payable shows as overpaid and is listed for a manual refund.
#[tokio::test]
async fn an_overpayment_by_a_misbehaving_gateway_is_surfaced() {
    let db = test_db().await;
    let gw = MockGateway::new();
    let bill = payable(&db, 100_000).await;
    let link = checkouts(&db, &gw)
        .open(online(&bill, 100_000))
        .await
        .unwrap();
    assert_eq!(
        checkouts(&db, &gw).close(link.payment.id, 1).await.unwrap(),
        CloseOutcome::Closed
    );
    record_manual(&db, &bill, ManualMethod::Cash, 100_000, CASHIER)
        .await
        .unwrap();
    assert!(
        ledger::overpaid_payables(&db)
            .await
            .unwrap()
            .iter()
            .all(|(r, _)| *r != bill)
    );

    // the gateway reports the closed link as paid anyway (forward-only allows EXPIRED -> PAID)
    assert!(
        apply_status(
            &db,
            link.payment.id,
            PaymentStatus::Paid,
            common::TEST_CAUSE
        )
        .await
        .unwrap()
    );
    let t = totals(&db, &bill).await;
    assert!(t.is_overpaid());
    assert_eq!(t.balance, -100_000);
    let listed = ledger::overpaid_payables(&db).await.unwrap();
    assert!(
        listed
            .iter()
            .any(|(r, t)| *r == bill && t.balance == -100_000),
        "{listed:?}"
    );
}
