use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{ConnectionTrait, DbBackend};

#[derive(DeriveMigrationName)]
pub struct Migration;

/// What is owed for one app object (subscription, invoice, …).
#[derive(DeriveIden)]
enum PayPayables {
    Table,
    Id,
    PayableType,
    PayableId,
    AmountDue,
    OrganizationId,
    UnitId,
    CreatedAt,
    UpdatedAt,
}

/// Money returned for a payment, full or partial.
#[derive(DeriveIden)]
enum PayRefunds {
    Table,
    Id,
    PaymentId,
    Kind,
    Amount,
    Status,
    Method,
    VerifiedBy,
    RefundKey,
    ProviderRefundId,
    Reason,
    Error,
    CreatedAt,
    UpdatedAt,
}

#[derive(DeriveIden)]
enum PayPayments {
    Table,
    Id,
}

const MANUAL_METHODS: [&str; 3] = ["CASH", "TRANSFER", "EDC"];

/// Postgres: refunds must match the payment's kind, the payment must be paid,
/// and non-failed refunds never add up to more than the payment.
const PG_REFUND_GUARD: &str = r#"
CREATE FUNCTION pay_refunds_guard() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    p RECORD;
    already BIGINT;
BEGIN
    SELECT kind, amount, status INTO p FROM pay_payments WHERE id = NEW.payment_id;
    IF NOT FOUND THEN
        RAISE EXCEPTION 'pay_refunds_guard: payment % does not exist', NEW.payment_id
            USING ERRCODE = '23503';
    END IF;
    IF p.kind <> NEW.kind THEN
        RAISE EXCEPTION 'pay_refunds_guard: refund kind % differs from payment kind %', NEW.kind, p.kind
            USING ERRCODE = '23514';
    END IF;
    IF NEW.status <> 'FAILED' THEN
        IF TG_OP = 'INSERT' AND p.status NOT IN ('PAID', 'REFUNDED') THEN
            RAISE EXCEPTION 'pay_refunds_guard: payment % is %, not paid', NEW.payment_id, p.status
                USING ERRCODE = '23514';
        END IF;
        SELECT COALESCE(SUM(amount), 0) INTO already
          FROM pay_refunds
         WHERE payment_id = NEW.payment_id AND status <> 'FAILED' AND id IS DISTINCT FROM NEW.id;
        IF already + NEW.amount > p.amount THEN
            RAISE EXCEPTION 'pay_refunds_guard: refunds % + % exceed payment amount %', already, NEW.amount, p.amount
                USING ERRCODE = '23514';
        END IF;
    END IF;
    RETURN NEW;
END
$$;
CREATE TRIGGER pay_refunds_guard BEFORE INSERT OR UPDATE ON pay_refunds
    FOR EACH ROW EXECUTE FUNCTION pay_refunds_guard();
"#;

/// SQLite: the same rules as triggers (SQLite has no procedural functions).
const SQLITE_REFUND_GUARD: &str = r#"
CREATE TRIGGER pay_refunds_guard_insert BEFORE INSERT ON pay_refunds
BEGIN
    SELECT RAISE(ABORT, 'pay_refunds_guard: payment does not exist')
     WHERE NOT EXISTS (SELECT 1 FROM pay_payments WHERE id = NEW.payment_id);
    SELECT RAISE(ABORT, 'pay_refunds_guard: refund kind differs from payment kind')
     WHERE (SELECT kind FROM pay_payments WHERE id = NEW.payment_id) <> NEW.kind;
    SELECT RAISE(ABORT, 'pay_refunds_guard: payment is not paid')
     WHERE NEW.status <> 'FAILED'
       AND (SELECT status FROM pay_payments WHERE id = NEW.payment_id) NOT IN ('PAID', 'REFUNDED');
    SELECT RAISE(ABORT, 'pay_refunds_guard: refunds exceed payment amount')
     WHERE NEW.status <> 'FAILED'
       AND (SELECT COALESCE(SUM(amount), 0) FROM pay_refunds
             WHERE payment_id = NEW.payment_id AND status <> 'FAILED') + NEW.amount
           > (SELECT amount FROM pay_payments WHERE id = NEW.payment_id);
END;
CREATE TRIGGER pay_refunds_guard_update BEFORE UPDATE OF payment_id, kind, amount, status ON pay_refunds
BEGIN
    SELECT RAISE(ABORT, 'pay_refunds_guard: refund kind differs from payment kind')
     WHERE (SELECT kind FROM pay_payments WHERE id = NEW.payment_id) <> NEW.kind;
    SELECT RAISE(ABORT, 'pay_refunds_guard: refunds exceed payment amount')
     WHERE NEW.status <> 'FAILED'
       AND (SELECT COALESCE(SUM(amount), 0) FROM pay_refunds
             WHERE payment_id = NEW.payment_id AND status <> 'FAILED' AND id <> NEW.id) + NEW.amount
           > (SELECT amount FROM pay_payments WHERE id = NEW.payment_id);
END;
"#;

/// A MANUAL payment's method is CASH, TRANSFER or EDC. `IS NOT NULL` matters:
/// `NULL IN (…)` is NULL, and a CHECK only rejects FALSE.
const PG_MANUAL_METHOD: &str = "ALTER TABLE pay_payments ADD CONSTRAINT pay_payments_manual_method_check \
     CHECK (kind <> 'MANUAL' OR (method IS NOT NULL AND method IN ('CASH', 'TRANSFER', 'EDC')))";

/// SQLite cannot add a CHECK to an existing table; triggers give the same guarantee.
const SQLITE_MANUAL_METHOD: &str = r#"
CREATE TRIGGER pay_payments_manual_method_insert BEFORE INSERT ON pay_payments
WHEN NEW.kind = 'MANUAL' AND (NEW.method IS NULL OR NEW.method NOT IN ('CASH', 'TRANSFER', 'EDC'))
BEGIN
    SELECT RAISE(ABORT, 'pay_payments_manual_method_check: MANUAL method must be CASH, TRANSFER or EDC');
END;
CREATE TRIGGER pay_payments_manual_method_update BEFORE UPDATE OF kind, method ON pay_payments
WHEN NEW.kind = 'MANUAL' AND (NEW.method IS NULL OR NEW.method NOT IN ('CASH', 'TRANSFER', 'EDC'))
BEGIN
    SELECT RAISE(ABORT, 'pay_payments_manual_method_check: MANUAL method must be CASH, TRANSFER or EDC');
END;
"#;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        use PayPayables as B;
        use PayRefunds as R;

        manager
            .create_table(
                Table::create()
                    .table(B::Table)
                    .col(
                        ColumnDef::new(B::Id)
                            .big_integer()
                            .not_null()
                            .auto_increment()
                            .primary_key(),
                    )
                    .col(ColumnDef::new(B::PayableType).string_len(64).not_null())
                    .col(ColumnDef::new(B::PayableId).big_integer().not_null())
                    // whole Rupiah
                    .col(ColumnDef::new(B::AmountDue).big_integer().not_null())
                    .col(ColumnDef::new(B::OrganizationId).big_integer().not_null())
                    .col(ColumnDef::new(B::UnitId).big_integer().null())
                    .col(
                        ColumnDef::new(B::CreatedAt)
                            .timestamp_with_time_zone()
                            .not_null()
                            .default(Expr::current_timestamp()),
                    )
                    .col(
                        ColumnDef::new(B::UpdatedAt)
                            .timestamp_with_time_zone()
                            .not_null()
                            .default(Expr::current_timestamp()),
                    )
                    .check(Expr::col(B::AmountDue).gt(0))
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("uq_pay_payables_payable")
                    .table(B::Table)
                    .col(B::PayableType)
                    .col(B::PayableId)
                    .unique()
                    .to_owned(),
            )
            .await?;

        manager
            .create_table(
                Table::create()
                    .table(R::Table)
                    .col(
                        ColumnDef::new(R::Id)
                            .big_integer()
                            .not_null()
                            .auto_increment()
                            .primary_key(),
                    )
                    .col(ColumnDef::new(R::PaymentId).big_integer().not_null())
                    // GATEWAY: through Gateway::refund; MANUAL: handed back by a cashier
                    .col(ColumnDef::new(R::Kind).string_len(16).not_null())
                    .col(ColumnDef::new(R::Amount).big_integer().not_null())
                    // PENDING counts as refunded (reserved) until it SUCCEEDED or FAILED
                    .col(ColumnDef::new(R::Status).string_len(16).not_null())
                    .col(ColumnDef::new(R::Method).string_len(16).null())
                    .col(ColumnDef::new(R::VerifiedBy).big_integer().null())
                    // idempotency key sent to the gateway
                    .col(
                        ColumnDef::new(R::RefundKey)
                            .string_len(64)
                            .not_null()
                            .unique_key(),
                    )
                    .col(ColumnDef::new(R::ProviderRefundId).string_len(128).null())
                    .col(ColumnDef::new(R::Reason).text().null())
                    .col(ColumnDef::new(R::Error).text().null())
                    .col(
                        ColumnDef::new(R::CreatedAt)
                            .timestamp_with_time_zone()
                            .not_null()
                            .default(Expr::current_timestamp()),
                    )
                    .col(
                        ColumnDef::new(R::UpdatedAt)
                            .timestamp_with_time_zone()
                            .not_null()
                            .default(Expr::current_timestamp()),
                    )
                    .foreign_key(
                        ForeignKey::create()
                            .name("fk_pay_refunds_payment")
                            .from(R::Table, R::PaymentId)
                            .to(PayPayments::Table, PayPayments::Id)
                            .on_delete(ForeignKeyAction::Restrict),
                    )
                    .check(Expr::col(R::Amount).gt(0))
                    .check(Expr::col(R::Kind).is_in(["GATEWAY", "MANUAL"]))
                    .check(Expr::col(R::Status).is_in(["PENDING", "SUCCEEDED", "FAILED"]))
                    // a cashier refund names who checked it, how the money went back, and is final
                    .check(
                        Expr::col(R::Kind).ne("MANUAL").or(Expr::col(R::VerifiedBy)
                            .is_not_null()
                            // IS NOT NULL: `NULL IN (…)` is NULL, which a CHECK lets through
                            .and(Expr::col(R::Method).is_not_null())
                            .and(Expr::col(R::Method).is_in(MANUAL_METHODS))
                            .and(Expr::col(R::Status).eq("SUCCEEDED"))),
                    )
                    .check(
                        Expr::col(R::Kind)
                            .ne("GATEWAY")
                            .or(Expr::col(R::Method).is_null()),
                    )
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("idx_pay_refunds_payment")
                    .table(R::Table)
                    .col(R::PaymentId)
                    .to_owned(),
            )
            .await?;

        let db = manager.get_connection();
        match manager.get_database_backend() {
            DbBackend::Postgres => {
                db.execute_unprepared(PG_MANUAL_METHOD).await?;
                db.execute_unprepared(PG_REFUND_GUARD).await?;
            }
            DbBackend::Sqlite => {
                db.execute_unprepared(SQLITE_MANUAL_METHOD).await?;
                db.execute_unprepared(SQLITE_REFUND_GUARD).await?;
            }
            other => return Err(DbErr::Migration(format!("unsupported backend {other:?}"))),
        }
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        match manager.get_database_backend() {
            DbBackend::Postgres => {
                db.execute_unprepared(
                    "ALTER TABLE pay_payments DROP CONSTRAINT pay_payments_manual_method_check",
                )
                .await?;
            }
            _ => {
                db.execute_unprepared("DROP TRIGGER IF EXISTS pay_payments_manual_method_insert")
                    .await?;
                db.execute_unprepared("DROP TRIGGER IF EXISTS pay_payments_manual_method_update")
                    .await?;
            }
        }
        manager
            .drop_table(Table::drop().table(PayRefunds::Table).to_owned())
            .await?;
        if manager.get_database_backend() == DbBackend::Postgres {
            db.execute_unprepared("DROP FUNCTION IF EXISTS pay_refunds_guard()")
                .await?;
        }
        manager
            .drop_table(Table::drop().table(PayPayables::Table).to_owned())
            .await
    }
}
