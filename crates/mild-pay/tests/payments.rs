//! pay_payments schema and CHECK constraints, on whatever MILD_TEST_DATABASE_URL points at.

mod common;

use common::{is_check_violation, test_db};
use mild_pay::entity::payment::{self, PaymentKind};
use mild_pay::migration::{Migrator, MigratorTrait};
use mild_pay::reference;
use sea_orm::{ActiveModelTrait, ConnectionTrait, DatabaseConnection, DbErr, EntityTrait, Set};

fn gateway() -> payment::ActiveModel {
    payment::ActiveModel {
        reference: Set(reference::generate()),
        payable_type: Set("subscription".into()),
        payable_id: Set(42),
        kind: Set(PaymentKind::Gateway),
        provider: Set(Some("midtrans".into())),
        method: Set(Some("qris".into())),
        amount: Set(150_000),
        verified_by: Set(None),
        organization_id: Set(1),
        unit_id: Set(Some(7)),
        status_cause_kind: Set(Some("MANUAL".into())),
        status_cause_id: Set(Some(1)),
        ..Default::default()
    }
}

fn manual() -> payment::ActiveModel {
    payment::ActiveModel {
        kind: Set(PaymentKind::Manual),
        provider: Set(None),
        method: Set(Some("TRANSFER".into())),
        verified_by: Set(Some(99)),
        ..gateway()
    }
}

async fn insert(
    db: &DatabaseConnection,
    row: payment::ActiveModel,
) -> Result<payment::Model, DbErr> {
    row.insert(db).await
}

fn assert_check_violation(result: Result<payment::Model, DbErr>, what: &str) {
    match result {
        Ok(row) => panic!("{what}: database accepted {row:?}"),
        Err(e) => assert!(
            is_check_violation(&e),
            "{what}: expected CHECK violation, got {e}"
        ),
    }
}

#[tokio::test]
async fn migrations_create_prefixed_tables_and_are_idempotent() {
    let db = test_db().await;
    // running again applies nothing and does not fail
    Migrator::up(&db, None).await.unwrap();
    assert!(
        Migrator::get_pending_migrations(&db)
            .await
            .unwrap()
            .is_empty()
    );

    let tables: Vec<String> = match db.get_database_backend() {
        sea_orm::DbBackend::Sqlite => {
            query_strings(&db, "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'").await
        }
        _ => query_strings(&db, "SELECT table_name::text FROM information_schema.tables WHERE table_schema = current_schema()").await,
    };
    assert!(tables.contains(&"pay_payments".to_owned()), "{tables:?}");
    for t in &tables {
        assert!(
            t.starts_with("pay_"),
            "table {t} is missing the pay_ prefix"
        );
    }
}

async fn query_strings(db: &DatabaseConnection, sql: &str) -> Vec<String> {
    db.query_all(sea_orm::Statement::from_string(
        db.get_database_backend(),
        sql,
    ))
    .await
    .unwrap()
    .into_iter()
    .map(|r| r.try_get_by_index::<String>(0).unwrap())
    .collect()
}

#[tokio::test]
async fn valid_gateway_and_manual_rows_are_accepted() {
    let db = test_db().await;
    let g = insert(&db, gateway()).await.unwrap();
    assert_eq!(g.kind, PaymentKind::Gateway);
    assert_eq!(g.status, payment::PaymentStatus::Pending);
    let m = insert(&db, manual()).await.unwrap();
    assert_eq!(m.kind, PaymentKind::Manual);
    assert_eq!(m.verified_by, Some(99));
    assert!(payment::Entity::find().all(&db).await.unwrap().len() >= 2);
}

#[tokio::test]
async fn manual_without_verified_by_is_rejected() {
    let db = test_db().await;
    let row = payment::ActiveModel {
        verified_by: Set(None),
        ..manual()
    };
    assert_check_violation(insert(&db, row).await, "MANUAL without verified_by");
}

#[tokio::test]
async fn manual_with_provider_is_rejected() {
    let db = test_db().await;
    let row = payment::ActiveModel {
        provider: Set(Some("midtrans".into())),
        ..manual()
    };
    assert_check_violation(insert(&db, row).await, "MANUAL with provider");
}

#[tokio::test]
async fn gateway_without_provider_is_rejected() {
    let db = test_db().await;
    let row = payment::ActiveModel {
        provider: Set(None),
        ..gateway()
    };
    assert_check_violation(insert(&db, row).await, "GATEWAY without provider");
}

#[tokio::test]
async fn gateway_with_verified_by_is_rejected() {
    let db = test_db().await;
    let row = payment::ActiveModel {
        verified_by: Set(Some(1)),
        ..gateway()
    };
    assert_check_violation(insert(&db, row).await, "GATEWAY with verified_by");
}

#[tokio::test]
async fn amount_must_be_positive() {
    let db = test_db().await;
    for amount in [0, -1] {
        let row = payment::ActiveModel {
            amount: Set(amount),
            ..gateway()
        };
        assert_check_violation(insert(&db, row).await, &format!("amount {amount}"));
    }
    // largest BIGINT fits (e.g. huge rupiah amounts)
    insert(
        &db,
        payment::ActiveModel {
            amount: Set(i64::MAX),
            ..gateway()
        },
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn unknown_kind_is_rejected() {
    let db = test_db().await;
    let sql = format!(
        "INSERT INTO pay_payments (reference, payable_type, payable_id, kind, provider, amount, organization_id, status_cause_kind, status_cause_id) \
         VALUES ('{}', 'subscription', 1, 'CASH', 'x', 100, 1, 'MANUAL', 1)",
        reference::generate()
    );
    let err = db.execute_unprepared(&sql).await.unwrap_err();
    assert!(
        is_check_violation(&err),
        "expected CHECK violation, got {err}"
    );
}

#[tokio::test]
async fn reference_is_unique() {
    let db = test_db().await;
    let first = insert(&db, gateway()).await.unwrap();
    let dup = payment::ActiveModel {
        reference: Set(first.reference.clone()),
        ..gateway()
    };
    let err = insert(&db, dup).await.unwrap_err();
    assert!(
        matches!(
            err.sql_err(),
            Some(sea_orm::SqlErr::UniqueConstraintViolation(_))
        ),
        "expected unique violation, got {err}"
    );
}

#[tokio::test]
async fn status_is_enforced_by_the_database() {
    use sea_orm::Iterable;
    let db = test_db().await;

    // every PaymentStatus value is accepted
    for status in payment::PaymentStatus::iter() {
        let row = payment::ActiveModel {
            status: Set(status),
            ..gateway()
        };
        assert_eq!(insert(&db, row).await.unwrap().status, status);
    }

    // anything else is rejected, on insert and on update
    let ok = insert(&db, gateway()).await.unwrap();
    for bad in ["paid", "SETTLED", "", "PENDING "] {
        let sql = format!(
            "INSERT INTO pay_payments (reference, payable_type, payable_id, kind, provider, amount, organization_id, status, status_cause_kind, status_cause_id) \
             VALUES ('{}', 'subscription', 1, 'GATEWAY', 'x', 100, 1, '{bad}', 'MANUAL', 1)",
            reference::generate()
        );
        let err = db.execute_unprepared(&sql).await.unwrap_err();
        assert!(is_check_violation(&err), "insert {bad:?}: {err}");

        let sql = format!(
            "UPDATE pay_payments SET status = '{bad}', status_cause_kind = 'MANUAL', status_cause_id = 1 WHERE id = {}",
            ok.id
        );
        let err = db.execute_unprepared(&sql).await.unwrap_err();
        assert!(is_check_violation(&err), "update {bad:?}: {err}");
    }
}
