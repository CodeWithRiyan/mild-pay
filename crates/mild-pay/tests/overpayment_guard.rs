//! The database itself refuses overpayment (PostgreSQL and SQLite), even for
//! writes that bypass mild-pay's code: raw SQL, other services, scripts.

mod common;

use std::time::Duration;

use common::mock_gateway::MockGateway;
use common::{database_error, second_connection, test_db, test_db_with_url};
use mild_pay::checkout::{Checkouts, GatewayConfig, NewCheckout};
use mild_pay::entity::payment::PaymentStatus;
use mild_pay::gateway::{Gateways, RefundState};
use mild_pay::ledger::{self, ManualMethod, NewPayable, PayableRef};
use mild_pay::transition::apply_status;
use sea_orm::{ConnectionTrait, DatabaseConnection, DbErr, TransactionTrait};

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

/// A cashier payment written by hand, bypassing mild-pay.
fn manual_sql(r: &PayableRef, amount: i64) -> String {
    format!(
        "INSERT INTO pay_payments (reference, payable_type, payable_id, kind, method, amount, status, verified_by, organization_id, status_cause_kind, status_cause_id) \
         VALUES ('{}', '{}', {}, 'MANUAL', 'CASH', {amount}, 'PAID', 7, 1, 'MANUAL', 1)",
        mild_pay::reference::generate(),
        r.payable_type,
        r.payable_id
    )
}

/// An online checkout written by hand.
fn pending_sql(r: &PayableRef, amount: i64) -> String {
    format!(
        "INSERT INTO pay_payments (reference, payable_type, payable_id, kind, provider, amount, status, organization_id, status_cause_kind, status_cause_id) \
         VALUES ('{}', '{}', {}, 'GATEWAY', 'mockpay', {amount}, 'PENDING', 1, 'MANUAL', 1)",
        mild_pay::reference::generate(),
        r.payable_type,
        r.payable_id
    )
}

fn refused_by_guard(err: &DbErr) -> bool {
    database_error(err).is_some_and(|e| e.message().contains("pay_overpayment_guard"))
}

fn message(err: &DbErr) -> String {
    database_error(err)
        .map(|e| e.message().to_owned())
        .unwrap_or_else(|| err.to_string())
}

#[tokio::test]
async fn new_payments_cannot_exceed_the_amount_due() {
    let db = test_db().await;
    let bill = payable(&db, 1_000_000).await;

    db.execute_unprepared(&manual_sql(&bill, 300_000))
        .await
        .unwrap();
    let err = db
        .execute_unprepared(&manual_sql(&bill, 700_001))
        .await
        .unwrap_err();
    assert!(refused_by_guard(&err), "{err}");
    // an open checkout counts too
    db.execute_unprepared(&pending_sql(&bill, 600_000))
        .await
        .unwrap();
    let err = db
        .execute_unprepared(&manual_sql(&bill, 100_001))
        .await
        .unwrap_err();
    assert!(refused_by_guard(&err), "{err}");
    let err = db
        .execute_unprepared(&pending_sql(&bill, 100_001))
        .await
        .unwrap_err();
    assert!(refused_by_guard(&err), "{err}");
    // exactly the rest is fine
    db.execute_unprepared(&manual_sql(&bill, 100_000))
        .await
        .unwrap();
    let t = ledger::totals(&db, &bill).await.unwrap();
    assert_eq!((t.paid, t.reserved, t.available), (400_000, 600_000, 0));

    // payments of a payable that does not exist are not checked (nothing is due)
    db.execute_unprepared(&manual_sql(&PayableRef::new("elsewhere", 1), 5))
        .await
        .unwrap();
}

#[tokio::test]
async fn changes_that_add_a_commitment_are_checked() {
    let db = test_db().await;
    let bill = payable(&db, 500_000).await;
    let p = ledger::record_manual(&db, &bill, ManualMethod::Cash, 400_000, 7)
        .await
        .unwrap();

    // a bigger amount
    let err = db
        .execute_unprepared(&format!(
            "UPDATE pay_payments SET amount = 500001 WHERE id = {}",
            p.id
        ))
        .await
        .unwrap_err();
    assert!(refused_by_guard(&err), "{err}");
    db.execute_unprepared(&format!(
        "UPDATE pay_payments SET amount = 500000 WHERE id = {}",
        p.id
    ))
    .await
    .unwrap();

    // a lower amount due
    let lower = |due: i64| {
        format!(
            "UPDATE pay_payables SET amount_due = {due} WHERE payable_type = '{}' AND payable_id = {}",
            bill.payable_type, bill.payable_id
        )
    };
    let err = db.execute_unprepared(&lower(499_999)).await.unwrap_err();
    assert!(refused_by_guard(&err), "{err}");
    db.execute_unprepared(&lower(600_000)).await.unwrap(); // raising is fine

    // moving a payment onto a payable that is already paid
    let full = payable(&db, 100_000).await;
    ledger::record_manual(&db, &full, ManualMethod::Cash, 100_000, 7)
        .await
        .unwrap();
    let err = db
        .execute_unprepared(&format!(
            "UPDATE pay_payments SET payable_id = {} WHERE id = {}",
            full.payable_id, p.id
        ))
        .await
        .unwrap_err();
    assert!(refused_by_guard(&err), "{err}");

    // a new payable is checked against payments already recorded for it
    let orphan = PayableRef::new("order", -42);
    db.execute_unprepared(&manual_sql(&orphan, 50_000))
        .await
        .unwrap();
    let err = ledger::create_payable(
        &db,
        NewPayable {
            payable: orphan,
            amount_due: 40_000,
            organization_id: 1,
            unit_id: None,
        },
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("pay_overpayment_guard"), "{err}");
}

#[tokio::test]
async fn money_a_gateway_already_took_is_recorded_not_refused() {
    let db = test_db().await;
    let gw = MockGateway::new();
    let bill = payable(&db, 100_000).await;
    let checkouts = Checkouts::new(
        db.clone(),
        Gateways::new().with(gw.clone()),
        GatewayConfig {
            primary: gw.provider_name(),
            fallback: None,
        },
    )
    .unwrap();
    let link = checkouts
        .open(NewCheckout {
            payable: bill.clone(),
            amount: 100_000,
            description: "x".into(),
            payer_email: None,
            success_url: None,
            failure_url: None,
            expires_in: Duration::from_secs(60),
            opened_by: None,
        })
        .await
        .unwrap();
    checkouts.close(link.payment.id, 1).await.unwrap();
    ledger::record_manual(&db, &bill, ManualMethod::Cash, 100_000, 7)
        .await
        .unwrap();

    // the gateway reports the closed link paid: recorded, and reported as overpaid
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
    assert_eq!(ledger::totals(&db, &bill).await.unwrap().balance, -100_000);
    assert!(
        ledger::overpaid_payables(&db)
            .await
            .unwrap()
            .iter()
            .any(|(r, _)| *r == bill)
    );
}

#[tokio::test]
async fn succeeded_refunds_are_final() {
    let db = test_db().await;
    let bill = payable(&db, 100_000).await;
    let p = ledger::record_manual(&db, &bill, ManualMethod::Cash, 100_000, 7)
        .await
        .unwrap();
    let r = ledger::record_manual_refund(&db, p.id, ManualMethod::Cash, 30_000, 8, "")
        .await
        .unwrap();

    for sql in [
        format!("UPDATE pay_refunds SET amount = 1 WHERE id = {}", r.id),
        format!(
            "UPDATE pay_refunds SET status = 'FAILED' WHERE id = {}",
            r.id
        ),
        format!("DELETE FROM pay_refunds WHERE id = {}", r.id),
    ] {
        let err = db.execute_unprepared(&sql).await.unwrap_err();
        assert!(message(&err).contains("pay_refunds_final"), "{sql}: {err}");
    }
    // otherwise the 30000 refunded could be paid again and then "un-refunded"
    ledger::record_manual(&db, &bill, ManualMethod::Cash, 30_000, 7)
        .await
        .unwrap();
    assert!(ledger::totals(&db, &bill).await.unwrap().is_settled());

    // a pending gateway refund may still fail (it never freed anything)
    let gw = MockGateway::new();
    let online_bill = payable(&db, 50_000).await;
    db.execute_unprepared(&pending_sql(&online_bill, 50_000))
        .await
        .unwrap();
    let pid: i64 = db
        .query_one(sea_orm::Statement::from_string(
            db.get_database_backend(),
            format!(
                "SELECT id FROM pay_payments WHERE payable_id = {}",
                online_bill.payable_id
            ),
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get_by_index(0)
        .unwrap();
    apply_status(&db, pid, PaymentStatus::Paid, common::TEST_CAUSE)
        .await
        .unwrap();
    gw.next_refund(Ok(RefundState::Pending));
    let pending =
        ledger::refund_gateway_payment(&db, &Gateways::new().with(gw), pid, 10_000, "", 1)
            .await
            .unwrap();
    db.execute_unprepared(&format!(
        "UPDATE pay_refunds SET status = 'FAILED' WHERE id = {}",
        pending.id
    ))
    .await
    .unwrap();
}

/// Two writers that bypass mild-pay's own lock race for the last 700000:
/// the trigger's lock on the payable lets exactly one through.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_raw_writes_cannot_both_take_the_balance() {
    let (db, url) = test_db_with_url().await;
    let bill = payable(&db, 1_000_000).await;
    db.execute_unprepared(&manual_sql(&bill, 300_000))
        .await
        .unwrap();

    let a = second_connection(&db, &url).await;
    let b = second_connection(&db, &url).await;
    let txn_a = a.begin().await.unwrap();
    txn_a
        .execute_unprepared(&manual_sql(&bill, 700_000))
        .await
        .unwrap();

    let b_sql = manual_sql(&bill, 700_000);
    let writer_b = tokio::spawn(async move { b.execute_unprepared(&b_sql).await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!writer_b.is_finished(), "B must wait for A");
    txn_a.commit().await.unwrap();

    let res = tokio::time::timeout(Duration::from_secs(10), writer_b)
        .await
        .unwrap()
        .unwrap();
    let err = res.expect_err("B must be refused once A committed");
    assert!(refused_by_guard(&err), "{err}");
    let t = ledger::totals(&db, &bill).await.unwrap();
    assert_eq!((t.paid, t.balance), (1_000_000, 0));
}
