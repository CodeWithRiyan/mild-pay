//! `pay_status_history`: every payment status change and what caused it.
//!
//! The database writes the history itself, so nothing can change a status
//! without leaving a trace (not even raw SQL):
//!
//! - `pay_payments` gets two *write-only* columns, `status_cause_kind` and
//!   `status_cause_id`. The statement that creates a payment or changes its
//!   status sets them;
//! - a trigger refuses the statement if they are missing, writes the
//!   history row (`from → to`, cause, time) and clears them again, so they
//!   are always NULL at rest and a stale cause can never be reused.
//!
//! Causes (`cause_id` meaning):
//!
//! | cause_kind | cause_id |
//! |---|---|
//! | WEBHOOK | `pay_webhook_events.id` |
//! | RECONCILE | `pay_reconcile_runs.id` (scheduled runs and `check_now`) |
//! | MANUAL | user id of the cashier / staff member who acted |
//! | SUBSCRIPTION | `pay_subscriptions.id` (renewal links, dunning) |
//! | CHECKOUT | NULL: a checkout opened by the customer |

use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{ConnectionTrait, DbBackend};

#[derive(DeriveMigrationName)]
pub struct Migration;

#[derive(DeriveIden)]
enum PayPayments {
    Table,
    Id,
    StatusCauseKind,
    StatusCauseId,
}

#[derive(DeriveIden)]
enum PayStatusHistory {
    Table,
    Id,
    PaymentId,
    FromStatus,
    ToStatus,
    CauseKind,
    CauseId,
    At,
}

const STATUSES: [&str; 5] = ["PENDING", "FAILED", "EXPIRED", "PAID", "REFUNDED"];

const PG_UP: &str = r#"
ALTER TABLE pay_status_history ADD CONSTRAINT fk_pay_status_history_payment
    FOREIGN KEY (payment_id) REFERENCES pay_payments (id) ON DELETE RESTRICT
    DEFERRABLE INITIALLY DEFERRED;

-- BEFORE: column defaults (the id) are already applied, so the history row
-- can be written for a new payment (the foreign key is checked at commit),
-- and the cause is cleared on the row itself.
CREATE FUNCTION pay_status_history_write() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'INSERT' OR NEW.status IS DISTINCT FROM OLD.status THEN
        IF NEW.status_cause_kind IS NULL THEN
            RAISE EXCEPTION 'pay_status_history: payment % status % needs a cause', NEW.id, NEW.status
                USING ERRCODE = '23514';
        END IF;
        INSERT INTO pay_status_history (payment_id, from_status, to_status, cause_kind, cause_id, at)
        VALUES (NEW.id,
                CASE WHEN TG_OP = 'INSERT' THEN NULL ELSE OLD.status END,
                NEW.status, NEW.status_cause_kind, NEW.status_cause_id, clock_timestamp());
    END IF;
    NEW.status_cause_kind := NULL;
    NEW.status_cause_id := NULL;
    RETURN NEW;
END
$$;
CREATE TRIGGER pay_status_history_write BEFORE INSERT OR UPDATE ON pay_payments
    FOR EACH ROW EXECUTE FUNCTION pay_status_history_write();
"#;

const PG_DOWN: &str = r#"
DROP TRIGGER IF EXISTS pay_status_history_write ON pay_payments;
DROP FUNCTION IF EXISTS pay_status_history_write();
"#;

/// SQLite: BEFORE triggers refuse a missing cause; AFTER triggers write the
/// history (the new row's id exists only then) and clear the cause.
const SQLITE_UP: [&str; 4] = [
    "CREATE TRIGGER pay_status_history_insert_needs_cause BEFORE INSERT ON pay_payments \
     WHEN NEW.status_cause_kind IS NULL \
     BEGIN SELECT RAISE(ABORT, 'pay_status_history: a new payment needs a cause'); END;",
    "CREATE TRIGGER pay_status_history_update_needs_cause BEFORE UPDATE OF status ON pay_payments \
     WHEN NEW.status <> OLD.status AND NEW.status_cause_kind IS NULL \
     BEGIN SELECT RAISE(ABORT, 'pay_status_history: a status change needs a cause'); END;",
    "CREATE TRIGGER pay_status_history_insert AFTER INSERT ON pay_payments BEGIN \
       INSERT INTO pay_status_history (payment_id, from_status, to_status, cause_kind, cause_id, at) \
       VALUES (NEW.id, NULL, NEW.status, NEW.status_cause_kind, NEW.status_cause_id, \
               strftime('%Y-%m-%dT%H:%M:%fZ', 'now')); \
       UPDATE pay_payments SET status_cause_kind = NULL, status_cause_id = NULL WHERE id = NEW.id; \
     END;",
    "CREATE TRIGGER pay_status_history_update AFTER UPDATE ON pay_payments \
     WHEN NEW.status_cause_kind IS NOT NULL BEGIN \
       INSERT INTO pay_status_history (payment_id, from_status, to_status, cause_kind, cause_id, at) \
       SELECT NEW.id, OLD.status, NEW.status, NEW.status_cause_kind, NEW.status_cause_id, \
              strftime('%Y-%m-%dT%H:%M:%fZ', 'now') \
        WHERE NEW.status <> OLD.status; \
       UPDATE pay_payments SET status_cause_kind = NULL, status_cause_id = NULL WHERE id = NEW.id; \
     END;",
];

const SQLITE_DOWN: [&str; 4] = [
    "DROP TRIGGER IF EXISTS pay_status_history_insert_needs_cause",
    "DROP TRIGGER IF EXISTS pay_status_history_update_needs_cause",
    "DROP TRIGGER IF EXISTS pay_status_history_insert",
    "DROP TRIGGER IF EXISTS pay_status_history_update",
];

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        use PayStatusHistory as H;
        let backend = manager.get_database_backend();

        for col in [
            ColumnDef::new(PayPayments::StatusCauseKind)
                .string_len(16)
                .null()
                .to_owned(),
            ColumnDef::new(PayPayments::StatusCauseId)
                .big_integer()
                .null()
                .to_owned(),
        ] {
            manager
                .alter_table(
                    Table::alter()
                        .table(PayPayments::Table)
                        .add_column(col)
                        .to_owned(),
                )
                .await?;
        }

        let mut table = Table::create();
        table
            .table(H::Table)
            .col(
                ColumnDef::new(H::Id)
                    .big_integer()
                    .not_null()
                    .auto_increment()
                    .primary_key(),
            )
            .col(ColumnDef::new(H::PaymentId).big_integer().not_null())
            // NULL: the payment was created with `to_status`
            .col(ColumnDef::new(H::FromStatus).string_len(32).null())
            .col(ColumnDef::new(H::ToStatus).string_len(32).not_null())
            .col(ColumnDef::new(H::CauseKind).string_len(16).not_null())
            .col(ColumnDef::new(H::CauseId).big_integer().null())
            .col(ColumnDef::new(H::At).timestamp_with_time_zone().not_null())
            .check(
                Expr::col(H::FromStatus)
                    .is_null()
                    .or(Expr::col(H::FromStatus).is_in(STATUSES)),
            )
            .check(Expr::col(H::ToStatus).is_in(STATUSES))
            .check(Expr::col(H::CauseKind).is_in([
                "WEBHOOK",
                "RECONCILE",
                "MANUAL",
                "SUBSCRIPTION",
                "CHECKOUT",
            ]))
            // every cause but a customer's own checkout names its record
            .check(
                Expr::col(H::CauseKind)
                    .eq("CHECKOUT")
                    .or(Expr::col(H::CauseId).is_not_null()),
            );
        if backend == DbBackend::Sqlite {
            table.foreign_key(
                ForeignKey::create()
                    .name("fk_pay_status_history_payment")
                    .from(H::Table, H::PaymentId)
                    .to(PayPayments::Table, PayPayments::Id)
                    .on_delete(ForeignKeyAction::Restrict),
            );
        }
        manager.create_table(table.to_owned()).await?;
        manager
            .create_index(
                Index::create()
                    .name("idx_pay_status_history_payment")
                    .table(H::Table)
                    .col(H::PaymentId)
                    .col(H::Id)
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("idx_pay_status_history_cause")
                    .table(H::Table)
                    .col(H::CauseKind)
                    .col(H::CauseId)
                    .to_owned(),
            )
            .await?;

        let db = manager.get_connection();
        match backend {
            DbBackend::Postgres => {
                db.execute_unprepared(PG_UP).await?;
            }
            DbBackend::Sqlite => {
                for sql in SQLITE_UP {
                    db.execute_unprepared(sql).await?;
                }
            }
            other => return Err(DbErr::Migration(format!("unsupported backend {other:?}"))),
        }
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        match manager.get_database_backend() {
            DbBackend::Postgres => {
                db.execute_unprepared(PG_DOWN).await?;
            }
            _ => {
                for sql in SQLITE_DOWN {
                    db.execute_unprepared(sql).await?;
                }
            }
        }
        manager
            .drop_table(Table::drop().table(PayStatusHistory::Table).to_owned())
            .await?;
        for col in [PayPayments::StatusCauseId, PayPayments::StatusCauseKind] {
            manager
                .alter_table(
                    Table::alter()
                        .table(PayPayments::Table)
                        .drop_column(col)
                        .to_owned(),
                )
                .await?;
        }
        Ok(())
    }
}
