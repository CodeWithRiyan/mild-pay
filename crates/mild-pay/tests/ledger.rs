//! Payables, cashier payments, totals and refunds, on MILD_TEST_DATABASE_URL.

mod common;

use std::time::Duration;

use common::mock_gateway::MockGateway;
use common::{database_error, is_check_violation, second_connection, test_db, test_db_with_url};
use mild_pay::checkout::{CheckoutError, Checkouts, GatewayConfig, NewCheckout};
use mild_pay::entity::payment::{self, PaymentKind, PaymentStatus};
use mild_pay::entity::refund::{self, RefundStatus};
use mild_pay::gateway::{GatewayError, Gateways, RefundState};
use mild_pay::ledger::{
    self, LedgerError, ManualMethod, NewPayable, PayableRef, PayableTotals, record_manual,
    record_manual_refund, refund_gateway_payment, retry_gateway_refund,
};
use mild_pay::transition::apply_status;
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseConnection, EntityTrait, PaginatorTrait, QueryFilter,
};

const CASHIER: i64 = 11;
const SUPERVISOR: i64 = 12;

/// Registers a payable with `due` (unique id per call).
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

async fn totals(db: &DatabaseConnection, r: &PayableRef) -> PayableTotals {
    ledger::totals(db, r).await.unwrap()
}

/// Totals with nothing reserved by open checkouts.
fn t(due: i64, paid: i64, refunded: i64, balance: i64) -> PayableTotals {
    PayableTotals {
        due,
        paid,
        refunded,
        balance,
        reserved: 0,
        available: balance,
    }
}

/// Totals with `reserved` held by open checkouts.
fn tr(due: i64, paid: i64, refunded: i64, balance: i64, reserved: i64) -> PayableTotals {
    PayableTotals {
        due,
        paid,
        refunded,
        balance,
        reserved,
        available: balance - reserved,
    }
}

/// A gateway payment for `r`, opened through checkout and confirmed by the
/// gateway (what a webhook or reconcile run does).
async fn gateway_payment(
    db: &DatabaseConnection,
    gw: &MockGateway,
    r: &PayableRef,
    amount: i64,
) -> payment::Model {
    let checkouts = Checkouts::new(
        db.clone(),
        Gateways::new().with(gw.clone()),
        GatewayConfig {
            primary: gw.provider_name(),
            fallback: None,
        },
    )
    .unwrap();
    let opened = checkouts
        .open(NewCheckout {
            payable: r.clone(),
            amount,
            description: "order".into(),
            payer_email: None,
            success_url: None,
            failure_url: None,
            expires_in: Duration::from_secs(3600),
            opened_by: None,
        })
        .await
        .unwrap();
    assert!(
        apply_status(
            db,
            opened.payment.id,
            PaymentStatus::Paid,
            common::TEST_CAUSE
        )
        .await
        .unwrap()
    );
    reload(db, &opened.payment).await
}

async fn reload(db: &DatabaseConnection, p: &payment::Model) -> payment::Model {
    payment::Entity::find_by_id(p.id)
        .one(db)
        .await
        .unwrap()
        .unwrap()
}

async fn refunds_of(db: &DatabaseConnection, p: &payment::Model) -> Vec<refund::Model> {
    refund::Entity::find()
        .filter(refund::Column::PaymentId.eq(p.id))
        .all(db)
        .await
        .unwrap()
}

/// balance = due − paid + refunded, and paid − refunded = Σ per-payment nets.
async fn assert_exact(db: &DatabaseConnection, r: &PayableRef) {
    let tot = totals(db, r).await;
    assert_eq!(tot.balance, tot.due - tot.paid + tot.refunded, "{tot:?}");
    let payments = payment::Entity::find()
        .filter(payment::Column::PayableType.eq(&r.payable_type))
        .filter(payment::Column::PayableId.eq(r.payable_id))
        .filter(payment::Column::Status.is_in([PaymentStatus::Paid, PaymentStatus::Refunded]))
        .all(db)
        .await
        .unwrap();
    let mut net = 0i64;
    for p in &payments {
        let back: i64 = refunds_of(db, p)
            .await
            .iter()
            .filter(|x| x.status != RefundStatus::Failed)
            .map(|x| x.amount)
            .sum();
        assert!(
            back <= p.amount,
            "payment {} refunded {back} > {}",
            p.id,
            p.amount
        );
        net += p.amount - back;
    }
    assert_eq!(net, tot.paid - tot.refunded, "{tot:?}");
}

// --- payments ------------------------------------------------------------------------

#[tokio::test]
async fn down_payment_plus_final_payment_settles_the_payable() {
    let db = test_db().await;
    let order = payable(&db, 1_000_000).await;
    assert_eq!(totals(&db, &order).await, t(1_000_000, 0, 0, 1_000_000));

    let dp = record_manual(&db, &order, ManualMethod::Cash, 300_000, CASHIER)
        .await
        .unwrap();
    assert_eq!(
        (
            dp.kind,
            dp.status,
            dp.method.as_deref(),
            dp.verified_by,
            dp.provider.as_deref()
        ),
        (
            PaymentKind::Manual,
            PaymentStatus::Paid,
            Some("CASH"),
            Some(CASHIER),
            None
        )
    );
    let after_dp = totals(&db, &order).await;
    assert_eq!(after_dp, t(1_000_000, 300_000, 0, 700_000));
    assert!(!after_dp.is_settled());

    let last = record_manual(&db, &order, ManualMethod::Transfer, 700_000, SUPERVISOR)
        .await
        .unwrap();
    assert_eq!(
        (last.method.as_deref(), last.verified_by),
        (Some("TRANSFER"), Some(SUPERVISOR))
    );
    let settled = totals(&db, &order).await;
    assert_eq!(settled, t(1_000_000, 1_000_000, 0, 0));
    assert!(settled.is_settled());
    assert_exact(&db, &order).await;
}

#[tokio::test]
async fn cash_down_payment_plus_online_final_payment_settles_the_payable() {
    let db = test_db().await;
    let gw = MockGateway::new();
    let order = payable(&db, 1_000_000).await;

    record_manual(&db, &order, ManualMethod::Edc, 400_000, CASHIER)
        .await
        .unwrap();
    // an open (pending) checkout does not count as paid yet
    let checkouts = Checkouts::new(
        db.clone(),
        Gateways::new().with(gw.clone()),
        GatewayConfig {
            primary: gw.provider_name(),
            fallback: None,
        },
    )
    .unwrap();
    let opened = checkouts
        .open(NewCheckout {
            payable: order.clone(),
            amount: 600_000,
            description: "final payment".into(),
            payer_email: None,
            success_url: None,
            failure_url: None,
            expires_in: Duration::from_secs(3600),
            opened_by: None,
        })
        .await
        .unwrap();
    assert_eq!(
        totals(&db, &order).await,
        tr(1_000_000, 400_000, 0, 600_000, 600_000)
    );

    // the gateway confirms it (webhook / reconcile)
    assert!(
        apply_status(
            &db,
            opened.payment.id,
            PaymentStatus::Paid,
            common::TEST_CAUSE
        )
        .await
        .unwrap()
    );
    assert_eq!(totals(&db, &order).await, t(1_000_000, 1_000_000, 0, 0));
    assert_exact(&db, &order).await;
}

#[tokio::test]
async fn overpayment_is_rejected_and_changes_nothing() {
    let db = test_db().await;
    let order = payable(&db, 1_000_000).await;
    record_manual(&db, &order, ManualMethod::Cash, 300_000, CASHIER)
        .await
        .unwrap();
    let count = || async { payment::Entity::find().count(&db).await.unwrap() };
    let before = (totals(&db, &order).await, count().await);

    let err = record_manual(&db, &order, ManualMethod::Cash, 700_001, CASHIER)
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            LedgerError::Overpayment {
                amount: 700_001,
                available: 700_000
            }
        ),
        "{err}"
    );
    assert_eq!((totals(&db, &order).await, count().await), before);

    record_manual(&db, &order, ManualMethod::Cash, 700_000, CASHIER)
        .await
        .unwrap();
    let err = record_manual(&db, &order, ManualMethod::Cash, 1, CASHIER)
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            LedgerError::Overpayment {
                amount: 1,
                available: 0
            }
        ),
        "{err}"
    );

    for amount in [0, -5] {
        let err = record_manual(&db, &order, ManualMethod::Cash, amount, CASHIER)
            .await
            .unwrap_err();
        assert!(matches!(err, LedgerError::InvalidAmount(_)), "{err}");
    }
    let err = record_manual(&db, &order, ManualMethod::Cash, 1, 0)
        .await
        .unwrap_err();
    assert!(matches!(err, LedgerError::InvalidVerifier(0)), "{err}");
    let err = record_manual(
        &db,
        &PayableRef::new("order", -1),
        ManualMethod::Cash,
        1,
        CASHIER,
    )
    .await
    .unwrap_err();
    assert!(matches!(err, LedgerError::UnknownPayable(_)), "{err}");
    assert_eq!(totals(&db, &order).await, t(1_000_000, 1_000_000, 0, 0));
}

#[tokio::test]
async fn payables_are_unique_and_positive() {
    let db = test_db().await;
    let order = payable(&db, 10).await;
    let again = ledger::create_payable(
        &db,
        NewPayable {
            payable: order.clone(),
            amount_due: 10,
            organization_id: 1,
            unit_id: None,
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(again, LedgerError::PayableExists(_)), "{again}");
    let zero = ledger::create_payable(
        &db,
        NewPayable {
            payable: PayableRef::new("order", -7),
            amount_due: 0,
            organization_id: 1,
            unit_id: None,
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(zero, LedgerError::InvalidAmount(0)));
    let sql = "INSERT INTO pay_payables (payable_type, payable_id, amount_due, organization_id) VALUES ('order', -8, 0, 1)";
    assert!(is_check_violation(
        &db.execute_unprepared(sql).await.unwrap_err()
    ));
}

// --- refunds ---------------------------------------------------------------------------

#[tokio::test]
async fn partial_refund_keeps_the_totals_exact() {
    let db = test_db().await;
    let gw = MockGateway::new();
    let gateways = Gateways::new().with(gw.clone());
    let order = payable(&db, 1_000_000).await;
    let dp = record_manual(&db, &order, ManualMethod::Cash, 300_000, CASHIER)
        .await
        .unwrap();
    let online = gateway_payment(&db, &gw, &order, 700_000).await;
    assert_eq!(totals(&db, &order).await, t(1_000_000, 1_000_000, 0, 0));

    // partial refund of the online payment, through Gateway::refund
    let r1 = refund_gateway_payment(&db, &gateways, online.id, 250_000, "one item returned", 1)
        .await
        .unwrap();
    assert_eq!(
        (r1.status, r1.amount, r1.kind),
        (RefundStatus::Succeeded, 250_000, PaymentKind::Gateway)
    );
    assert_eq!(gw.refunds().len(), 1);
    assert_eq!(
        (gw.refunds()[0].amount, gw.refunds()[0].refund_key.clone()),
        (250_000, r1.refund_key.clone())
    );
    assert_eq!(
        totals(&db, &order).await,
        t(1_000_000, 1_000_000, 250_000, 250_000)
    );
    assert_eq!(
        reload(&db, &online).await.status,
        PaymentStatus::Paid,
        "partially refunded stays PAID"
    );
    assert_exact(&db, &order).await;

    // partial refund of the cash down payment, by a cashier
    let r2 = record_manual_refund(
        &db,
        dp.id,
        ManualMethod::Cash,
        100_000,
        SUPERVISOR,
        "discount",
    )
    .await
    .unwrap();
    assert_eq!(
        (r2.status, r2.kind, r2.method.as_deref(), r2.verified_by),
        (
            RefundStatus::Succeeded,
            PaymentKind::Manual,
            Some("CASH"),
            Some(SUPERVISOR)
        )
    );
    assert_eq!(
        totals(&db, &order).await,
        t(1_000_000, 1_000_000, 350_000, 350_000)
    );
    assert_exact(&db, &order).await;

    // the rest of the online payment: fully refunded -> REFUNDED
    refund_gateway_payment(&db, &gateways, online.id, 450_000, "cancelled", 1)
        .await
        .unwrap();
    assert_eq!(reload(&db, &online).await.status, PaymentStatus::Refunded);
    assert_eq!(
        totals(&db, &order).await,
        t(1_000_000, 1_000_000, 800_000, 800_000)
    );
    assert_exact(&db, &order).await;

    // never more than what was paid
    let err = refund_gateway_payment(&db, &gateways, online.id, 1, "", 1)
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            LedgerError::ExceedsRefundable {
                amount: 1,
                refundable: 0
            }
        ),
        "{err}"
    );
    let err = record_manual_refund(&db, dp.id, ManualMethod::Cash, 200_001, SUPERVISOR, "")
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            LedgerError::ExceedsRefundable {
                amount: 200_001,
                refundable: 200_000
            }
        ),
        "{err}"
    );
    assert_eq!(
        gw.refunds().len(),
        2,
        "rejected refunds never reach the gateway"
    );

    // the customer may pay the balance again; totals stay exact
    record_manual(&db, &order, ManualMethod::Transfer, 800_000, CASHIER)
        .await
        .unwrap();
    assert_eq!(
        totals(&db, &order).await,
        t(1_000_000, 1_800_000, 800_000, 0)
    );
    assert_exact(&db, &order).await;
}

#[tokio::test]
async fn refunds_go_the_way_the_payment_came() {
    let db = test_db().await;
    let gw = MockGateway::new();
    let gateways = Gateways::new().with(gw.clone());
    let order = payable(&db, 500_000).await;
    let cash = record_manual(&db, &order, ManualMethod::Cash, 200_000, CASHIER)
        .await
        .unwrap();
    let online = gateway_payment(&db, &gw, &order, 300_000).await;

    let err = record_manual_refund(&db, online.id, ManualMethod::Cash, 1, CASHIER, "")
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            LedgerError::WrongKind {
                expected: PaymentKind::Manual,
                ..
            }
        ),
        "{err}"
    );
    let err = refund_gateway_payment(&db, &gateways, cash.id, 1, "", 1)
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            LedgerError::WrongKind {
                expected: PaymentKind::Gateway,
                ..
            }
        ),
        "{err}"
    );
    let err = record_manual_refund(&db, cash.id, ManualMethod::Cash, 1, 0, "")
        .await
        .unwrap_err();
    assert!(matches!(err, LedgerError::InvalidVerifier(0)), "{err}");

    // an unpaid (pending) checkout cannot be refunded
    let other = payable(&db, 100).await;
    let checkouts = Checkouts::new(
        db.clone(),
        Gateways::new().with(gw.clone()),
        GatewayConfig {
            primary: gw.provider_name(),
            fallback: None,
        },
    )
    .unwrap();
    let pending = checkouts
        .open(NewCheckout {
            payable: other,
            amount: 100,
            description: "x".into(),
            payer_email: None,
            success_url: None,
            failure_url: None,
            expires_in: Duration::from_secs(60),
            opened_by: None,
        })
        .await
        .unwrap();
    let err = refund_gateway_payment(&db, &gateways, pending.payment.id, 100, "", 1)
        .await
        .unwrap_err();
    assert!(
        matches!(err, LedgerError::NotPaid(PaymentStatus::Pending)),
        "{err}"
    );
    assert!(gw.refunds().is_empty());
    assert_eq!(totals(&db, &order).await, t(500_000, 500_000, 0, 0));
}

#[tokio::test]
async fn gateway_refund_outcomes() {
    let db = test_db().await;
    let gw = MockGateway::new();
    let gateways = Gateways::new().with(gw.clone());
    let order = payable(&db, 1_000_000).await;
    let online = gateway_payment(&db, &gw, &order, 1_000_000).await;

    // declined: FAILED, does not count
    gw.next_refund(Err(GatewayError::Rejected("412: cannot refund".into())));
    let err = refund_gateway_payment(&db, &gateways, online.id, 100_000, "", 1)
        .await
        .unwrap_err();
    assert!(
        matches!(err, LedgerError::Gateway(GatewayError::Rejected(_))),
        "{err}"
    );
    gw.next_refund(Err(GatewayError::http(400)));
    assert!(
        refund_gateway_payment(&db, &gateways, online.id, 100_000, "", 1)
            .await
            .is_err()
    );
    let rows = refunds_of(&db, &online).await;
    assert!(
        rows.iter()
            .all(|r| r.status == RefundStatus::Failed && r.error.is_some())
    );
    assert_eq!(totals(&db, &order).await, t(1_000_000, 1_000_000, 0, 0));

    // no clear answer: stays PENDING and reserved
    gw.next_refund(Err(GatewayError::Transport("timed out".into())));
    let err = refund_gateway_payment(&db, &gateways, online.id, 600_000, "", 1)
        .await
        .unwrap_err();
    let LedgerError::RefundUncertain { refund_id, .. } = err else {
        panic!("{err}")
    };
    assert_eq!(
        totals(&db, &order).await,
        tr(1_000_000, 1_000_000, 600_000, 600_000, 600_000) // unconfirmed: reserved, not available
    );
    let err = refund_gateway_payment(&db, &gateways, online.id, 400_001, "", 1)
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            LedgerError::ExceedsRefundable {
                refundable: 400_000,
                ..
            }
        ),
        "reserved amount is not refundable twice: {err}"
    );

    // the retry resends the same key and confirms it
    let retried = retry_gateway_refund(&db, &gateways, refund_id, 1)
        .await
        .unwrap();
    assert_eq!(retried.status, RefundStatus::Succeeded);
    let keys: Vec<_> = gw.refunds().iter().map(|r| r.refund_key.clone()).collect();
    assert_eq!(
        keys[keys.len() - 1],
        keys[keys.len() - 2],
        "same idempotency key"
    );
    assert_eq!(
        totals(&db, &order).await,
        t(1_000_000, 1_000_000, 600_000, 600_000),
        "confirmed: now available"
    );
    let err = retry_gateway_refund(&db, &gateways, refund_id, 1)
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        LedgerError::RefundNotPending(RefundStatus::Succeeded)
    ));

    // accepted but still processing at the gateway: PENDING, counted
    gw.next_refund(Ok(RefundState::Pending));
    let r = refund_gateway_payment(&db, &gateways, online.id, 400_000, "", 1)
        .await
        .unwrap();
    assert_eq!(r.status, RefundStatus::Pending);
    assert_eq!(
        totals(&db, &order).await,
        tr(1_000_000, 1_000_000, 1_000_000, 1_000_000, 400_000) // 400000 still pending
    );
    assert_eq!(
        reload(&db, &online).await.status,
        PaymentStatus::Paid,
        "REFUNDED only once all succeeded"
    );
    assert_exact(&db, &order).await;
}

#[tokio::test]
async fn refund_made_in_the_gateway_dashboard_counts_in_full() {
    let db = test_db().await;
    let gw = MockGateway::new();
    let order = payable(&db, 500_000).await;
    let online = gateway_payment(&db, &gw, &order, 500_000).await;
    // the gateway reports REFUNDED (webhook / reconcile); no refund row exists
    assert!(
        apply_status(&db, online.id, PaymentStatus::Refunded, common::TEST_CAUSE)
            .await
            .unwrap()
    );
    assert_eq!(
        totals(&db, &order).await,
        t(500_000, 500_000, 500_000, 500_000)
    );
}

// --- database guards -----------------------------------------------------------------

fn db_message(err: &sea_orm::DbErr) -> String {
    database_error(err)
        .map(|e| e.message().to_owned())
        .unwrap_or_else(|| err.to_string())
}

#[tokio::test]
async fn the_database_enforces_the_rules_too() {
    let db = test_db().await;
    let gw = MockGateway::new();
    let order = payable(&db, 1_000_000).await;
    let cash = record_manual(&db, &order, ManualMethod::Cash, 300_000, CASHIER)
        .await
        .unwrap();
    let online = gateway_payment(&db, &gw, &order, 700_000).await;
    let refund_sql = |payment_id: i64,
                      kind: &str,
                      amount: i64,
                      status: &str,
                      method: &str,
                      verified: &str,
                      key: &str| {
        format!(
            "INSERT INTO pay_refunds (payment_id, kind, amount, status, method, verified_by, refund_key) \
             VALUES ({payment_id}, '{kind}', {amount}, '{status}', {method}, {verified}, '{key}')"
        )
    };

    // refunds can never exceed the payment, even written by hand
    let ok = refund_sql(
        online.id,
        "GATEWAY",
        700_000,
        "SUCCEEDED",
        "NULL",
        "NULL",
        "K1",
    );
    db.execute_unprepared(&ok).await.unwrap();
    let over = refund_sql(online.id, "GATEWAY", 1, "PENDING", "NULL", "NULL", "K2");
    let err = db.execute_unprepared(&over).await.unwrap_err();
    assert!(db_message(&err).contains("exceed"), "{err}");
    // ... and a FAILED one never counts
    db.execute_unprepared(&refund_sql(
        online.id, "GATEWAY", 5, "FAILED", "NULL", "NULL", "K3",
    ))
    .await
    .unwrap();

    // refund kind must match the payment
    let err = db
        .execute_unprepared(&refund_sql(
            cash.id, "GATEWAY", 1, "PENDING", "NULL", "NULL", "K4",
        ))
        .await
        .unwrap_err();
    assert!(db_message(&err).contains("kind"), "{err}");

    // a cashier refund names who checked it and how the money went back
    let no_verifier = refund_sql(cash.id, "MANUAL", 1, "SUCCEEDED", "'CASH'", "NULL", "K5");
    assert!(is_check_violation(
        &db.execute_unprepared(&no_verifier).await.unwrap_err()
    ));
    for (i, method) in ["'CHEQUE'", "NULL"].iter().enumerate() {
        let bad = refund_sql(
            cash.id,
            "MANUAL",
            1,
            "SUCCEEDED",
            method,
            "7",
            &format!("K6{i}"),
        );
        let err = db.execute_unprepared(&bad).await.unwrap_err();
        assert!(is_check_violation(&err), "{method}: {err}");
    }

    // a cashier payment must be CASH, TRANSFER or EDC
    for method in ["'CHEQUE'", "NULL", "'cash'"] {
        let sql = format!(
            "INSERT INTO pay_payments (reference, payable_type, payable_id, kind, method, amount, status, verified_by, organization_id, status_cause_kind, status_cause_id) \
             VALUES ('{}', 'order', 1, 'MANUAL', {method}, 100, 'PAID', 7, 1, 'MANUAL', 1)",
            mild_pay::reference::generate()
        );
        let err = db.execute_unprepared(&sql).await.unwrap_err();
        assert!(
            db_message(&err).contains("pay_payments_manual_method_check"),
            "{method}: {err}"
        );
    }
    let sql = format!(
        "UPDATE pay_payments SET method = 'CHEQUE' WHERE id = {}",
        cash.id
    );
    let err = db.execute_unprepared(&sql).await.unwrap_err();
    assert!(
        db_message(&err).contains("pay_payments_manual_method_check"),
        "{err}"
    );
}

// --- concurrency ---------------------------------------------------------------------

/// Two cashiers take the final payment at the same moment: only one is recorded.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_cashiers_cannot_overpay() {
    let (db, url) = test_db_with_url().await;
    for _ in 0..20 {
        let order = payable(&db, 1_000_000).await;
        record_manual(&db, &order, ManualMethod::Cash, 300_000, CASHIER)
            .await
            .unwrap();
        let start = std::sync::Arc::new(tokio::sync::Barrier::new(3));
        let mut tasks = Vec::new();
        for cashier in [CASHIER, SUPERVISOR, 13] {
            let conn = second_connection(&db, &url).await;
            let order = order.clone();
            let start = start.clone();
            tasks.push(tokio::spawn(async move {
                start.wait().await; // all cashiers at the same instant
                record_manual(&conn, &order, ManualMethod::Transfer, 700_000, cashier).await
            }));
        }
        let mut ok = 0;
        for task in tasks {
            match task.await.unwrap() {
                Ok(_) => ok += 1,
                Err(LedgerError::Overpayment { available: 0, .. }) => {}
                Err(e) => panic!("{e}"),
            }
        }
        assert_eq!(ok, 1);
        assert_eq!(totals(&db, &order).await, t(1_000_000, 1_000_000, 0, 0));
    }
}

/// Deterministic version: while one cashier's transaction holds the payable,
/// another cashier's `record_manual` waits, then sees the new balance.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn second_cashier_waits_for_the_first_and_sees_the_new_balance() {
    use sea_orm::TransactionTrait;
    let (db, url) = test_db_with_url().await;
    let order = payable(&db, 1_000_000).await;
    let other = second_connection(&db, &url).await;

    // cashier A: takes the payable (same lock record_manual takes) and is mid-way
    let a = db.begin().await.unwrap();
    a.execute_unprepared(&format!(
        "UPDATE pay_payables SET updated_at = updated_at WHERE payable_type = '{}' AND payable_id = {}",
        order.payable_type, order.payable_id
    ))
    .await
    .unwrap();

    // cashier B: must wait for A
    let b_order = order.clone();
    let b = tokio::spawn(async move {
        record_manual(&other, &b_order, ManualMethod::Cash, 1_000_000, SUPERVISOR).await
    });
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(
        !b.is_finished(),
        "cashier B did not wait for the payable lock"
    );

    // A records the full amount and commits; B then sees balance 0
    a.execute_unprepared(&format!(
        "INSERT INTO pay_payments (reference, payable_type, payable_id, kind, method, amount, status, verified_by, organization_id, status_cause_kind, status_cause_id) \
         VALUES ('{}', '{}', {}, 'MANUAL', 'CASH', 1000000, 'PAID', {CASHIER}, 1, 'MANUAL', 1)",
        mild_pay::reference::generate(),
        order.payable_type,
        order.payable_id
    ))
    .await
    .unwrap();
    a.commit().await.unwrap();

    let res = tokio::time::timeout(Duration::from_secs(10), b)
        .await
        .expect("B finishes")
        .unwrap();
    assert!(
        matches!(res, Err(LedgerError::Overpayment { available: 0, .. })),
        "{res:?}"
    );
    assert_eq!(totals(&db, &order).await, t(1_000_000, 1_000_000, 0, 0));
}

/// Concurrent refunds of one payment never add up to more than it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_refunds_never_exceed_the_payment() {
    let (db, url) = test_db_with_url().await;
    let gw = MockGateway::new();
    let order = payable(&db, 700_000).await;
    let online = gateway_payment(&db, &gw, &order, 700_000).await;
    let mut tasks = Vec::new();
    for _ in 0..5 {
        let conn = second_connection(&db, &url).await;
        let gateways = Gateways::new().with(gw.clone());
        tasks.push(tokio::spawn(async move {
            refund_gateway_payment(&conn, &gateways, online.id, 300_000, "", 1).await
        }));
    }
    let mut ok = 0;
    for task in tasks {
        match task.await.unwrap() {
            Ok(_) => ok += 1,
            Err(LedgerError::ExceedsRefundable { .. }) => {}
            Err(e) => panic!("{e}"),
        }
    }
    assert_eq!(ok, 2, "2 × 300000 fit into 700000, a third does not");
    assert_eq!(
        totals(&db, &order).await,
        t(700_000, 700_000, 600_000, 600_000)
    );
    assert_eq!(gw.refunds().len(), 2);
}

// --- random sequences against a model --------------------------------------------------

#[derive(Debug, Clone, Copy)]
enum Op {
    Cash(i64),
    Online(i64),
    Refund(usize, i64),
}

/// Seeded random payments and refunds; after every step the database must
/// agree with a simple in-memory model, accept exactly what the model
/// accepts, and stay exact.
#[tokio::test]
async fn random_sequences_match_the_model() {
    let db = test_db().await;
    let gw = MockGateway::new();
    let gateways = Gateways::new().with(gw.clone());
    let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut next = |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % n
    };

    for _scenario in 0..12 {
        let due = 100_000 * (1 + next(20) as i64);
        let order = payable(&db, due).await;
        // model: (payment row, amount, refunded so far)
        let mut payments: Vec<(payment::Model, i64, i64)> = Vec::new();
        for _step in 0..14 {
            let op = match next(3) {
                0 => Op::Cash(1 + next(due as u64 / 2 + 2) as i64),
                1 => Op::Online(1 + next(due as u64 / 2 + 2) as i64),
                _ if !payments.is_empty() => {
                    let i = next(payments.len() as u64) as usize;
                    Op::Refund(i, 1 + next(payments[i].1 as u64 + 50_000) as i64)
                }
                _ => Op::Cash(1 + next(1_000) as i64),
            };
            let model_paid: i64 = payments.iter().map(|p| p.1).sum();
            let model_refunded: i64 = payments.iter().map(|p| p.2).sum();
            let balance = due - model_paid + model_refunded;
            match op {
                Op::Cash(a) => {
                    let res = record_manual(&db, &order, ManualMethod::Cash, a, CASHIER).await;
                    assert_eq!(res.is_ok(), a <= balance, "{op:?} with balance {balance}");
                    if let Ok(p) = res {
                        payments.push((p, a, 0));
                    }
                }
                Op::Online(a) => {
                    if a <= balance {
                        let p = gateway_payment(&db, &gw, &order, a).await;
                        payments.push((p, a, 0));
                    } else {
                        let checkouts = Checkouts::new(
                            db.clone(),
                            gateways.clone(),
                            GatewayConfig {
                                primary: gw.provider_name(),
                                fallback: None,
                            },
                        )
                        .unwrap();
                        let err = checkouts
                            .open(NewCheckout {
                                payable: order.clone(),
                                amount: a,
                                description: "x".into(),
                                payer_email: None,
                                success_url: None,
                                failure_url: None,
                                expires_in: Duration::from_secs(60),
                                opened_by: None,
                            })
                            .await
                            .unwrap_err();
                        assert!(
                            matches!(err, CheckoutError::Ledger(LedgerError::Overpayment { .. })),
                            "{err}"
                        );
                    }
                }
                Op::Refund(i, a) => {
                    let (p, amount, refunded) = payments[i].clone();
                    let res = match p.kind {
                        PaymentKind::Manual => {
                            record_manual_refund(&db, p.id, ManualMethod::Cash, a, SUPERVISOR, "")
                                .await
                        }
                        PaymentKind::Gateway => {
                            refund_gateway_payment(&db, &gateways, p.id, a, "", 1).await
                        }
                    };
                    assert_eq!(res.is_ok(), a <= amount - refunded, "{op:?}: {res:?}");
                    if res.is_ok() {
                        payments[i].2 += a;
                    }
                }
            }
            let paid: i64 = payments.iter().map(|p| p.1).sum();
            let refunded: i64 = payments.iter().map(|p| p.2).sum();
            assert_eq!(
                totals(&db, &order).await,
                t(due, paid, refunded, due - paid + refunded),
                "after {op:?}"
            );
        }
        assert_exact(&db, &order).await;
    }
}

/// A refund that is still pending frees nothing: if it then fails, the
/// payment stays paid, and no new payment may have used that amount.
#[tokio::test]
async fn a_pending_refund_frees_nothing_until_it_succeeds() {
    let db = test_db().await;
    let gw = MockGateway::new();
    let gateways = Gateways::new().with(gw.clone());
    let order = payable(&db, 500_000).await;
    let online = gateway_payment(&db, &gw, &order, 500_000).await;

    gw.next_refund(Ok(RefundState::Pending));
    let r = refund_gateway_payment(&db, &gateways, online.id, 200_000, "", 1)
        .await
        .unwrap();
    assert_eq!(r.status, RefundStatus::Pending);
    assert_eq!(
        totals(&db, &order).await,
        tr(500_000, 500_000, 200_000, 200_000, 200_000)
    );
    let err = record_manual(&db, &order, ManualMethod::Cash, 200_000, CASHIER)
        .await
        .unwrap_err();
    assert!(
        matches!(err, LedgerError::Overpayment { available: 0, .. }),
        "{err}"
    );

    // the gateway finally declines it: still exactly paid once
    db.execute_unprepared(&format!(
        "UPDATE pay_refunds SET status = 'FAILED' WHERE id = {}",
        r.id
    ))
    .await
    .unwrap();
    let after = totals(&db, &order).await;
    assert_eq!(after, t(500_000, 500_000, 0, 0));
    assert!(!after.is_overpaid());
}
