//! Overpayment guard in the database (PostgreSQL and SQLite).
//!
//! For every payable: `available = due − net paid − open checkouts ≥ 0`,
//! the same rule as `ledger::totals`:
//!
//! ```text
//! committed(payment) = amount  if PAID, or an open checkout
//!                              (GATEWAY and PENDING, or FAILED with a checkout page)
//!                      0       otherwise (REFUNDED, EXPIRED, …)
//! available = amount_due − Σ committed + Σ SUCCEEDED refunds of PAID payments
//! ```
//!
//! It is checked whenever a write *adds* a commitment: a new payment, a
//! payment that starts committing more (amount, kind, payable, reopened
//! checkout), a lower `amount_due`. One case is deliberately let through: a
//! GATEWAY payment becoming PAID. That money was already taken by the gateway
//! and must be recorded; `ledger::overpaid_payables` reports any excess.
//!
//! A SUCCEEDED refund is final (no update, no delete), so a settled balance
//! cannot be reopened by rewriting history.
//!
//! On PostgreSQL the check first locks the payable row, so concurrent writers
//! of one payable are serialised (under READ COMMITTED the sum that follows
//! sees the other's committed rows); SQLite has a single writer anyway.
//! Payments of a payable that does not exist are not checked (nothing is due).

use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{ConnectionTrait, DbBackend};

#[derive(DeriveMigrationName)]
pub struct Migration;

const PG_UP: &str = r#"
CREATE FUNCTION pay_payment_commitment(p_kind text, p_status text, p_checkout_url text, p_amount bigint)
RETURNS bigint LANGUAGE sql IMMUTABLE AS $$
    SELECT CASE
        WHEN p_status = 'PAID'
          OR (p_kind = 'GATEWAY' AND (p_status = 'PENDING' OR (p_status = 'FAILED' AND p_checkout_url IS NOT NULL)))
        THEN p_amount ELSE 0 END
$$;

CREATE FUNCTION pay_payable_available(p_type text, p_id bigint)
RETURNS bigint LANGUAGE sql STABLE AS $$
    SELECT b.amount_due
         - COALESCE((SELECT SUM(pay_payment_commitment(p.kind, p.status, p.checkout_url, p.amount))
                       FROM pay_payments p
                      WHERE p.payable_type = p_type AND p.payable_id = p_id), 0)
         + COALESCE((SELECT SUM(r.amount)
                       FROM pay_refunds r JOIN pay_payments p ON p.id = r.payment_id
                      WHERE p.payable_type = p_type AND p.payable_id = p_id
                        AND p.status = 'PAID' AND r.status = 'SUCCEEDED'), 0)
      FROM pay_payables b
     WHERE b.payable_type = p_type AND b.payable_id = p_id
$$;

CREATE FUNCTION pay_overpayment_check(p_type text, p_id bigint)
RETURNS void LANGUAGE plpgsql AS $$
DECLARE
    avail bigint;
BEGIN
    -- serialise writers of this payable; the next statement sees their commits
    PERFORM 1 FROM pay_payables WHERE payable_type = p_type AND payable_id = p_id FOR UPDATE;
    IF NOT FOUND THEN
        RETURN;
    END IF;
    avail := pay_payable_available(p_type, p_id);
    IF avail < 0 THEN
        RAISE EXCEPTION 'pay_overpayment_guard: payable %/% would be overpaid by %', p_type, p_id, -avail
            USING ERRCODE = '23514';
    END IF;
END
$$;

CREATE FUNCTION pay_payments_overpayment_guard() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'INSERT' THEN
        PERFORM pay_overpayment_check(NEW.payable_type, NEW.payable_id);
        RETURN NULL;
    END IF;
    -- the gateway took the money: record it (an excess is reported, not refused)
    IF OLD.kind = 'GATEWAY' AND NEW.kind = 'GATEWAY' AND OLD.status <> 'PAID' AND NEW.status = 'PAID'
       AND NEW.amount = OLD.amount AND NEW.payable_type = OLD.payable_type AND NEW.payable_id = OLD.payable_id THEN
        RETURN NULL;
    END IF;
    IF NEW.payable_type <> OLD.payable_type OR NEW.payable_id <> OLD.payable_id
       OR pay_payment_commitment(NEW.kind, NEW.status, NEW.checkout_url, NEW.amount)
        > pay_payment_commitment(OLD.kind, OLD.status, OLD.checkout_url, OLD.amount) THEN
        PERFORM pay_overpayment_check(NEW.payable_type, NEW.payable_id);
    END IF;
    RETURN NULL;
END
$$;
CREATE TRIGGER pay_payments_overpayment_guard AFTER INSERT OR UPDATE ON pay_payments
    FOR EACH ROW EXECUTE FUNCTION pay_payments_overpayment_guard();

CREATE FUNCTION pay_payables_overpayment_guard() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'INSERT' OR NEW.amount_due < OLD.amount_due
       OR NEW.payable_type <> OLD.payable_type OR NEW.payable_id <> OLD.payable_id THEN
        PERFORM pay_overpayment_check(NEW.payable_type, NEW.payable_id);
    END IF;
    RETURN NULL;
END
$$;
CREATE TRIGGER pay_payables_overpayment_guard AFTER INSERT OR UPDATE ON pay_payables
    FOR EACH ROW EXECUTE FUNCTION pay_payables_overpayment_guard();

CREATE FUNCTION pay_refunds_final() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'DELETE' THEN
        RAISE EXCEPTION 'pay_refunds_final: refunds are never deleted' USING ERRCODE = '23514';
    END IF;
    RAISE EXCEPTION 'pay_refunds_final: a SUCCEEDED refund is final' USING ERRCODE = '23514';
END
$$;
CREATE TRIGGER pay_refunds_final BEFORE UPDATE ON pay_refunds
    FOR EACH ROW WHEN (OLD.status = 'SUCCEEDED') EXECUTE FUNCTION pay_refunds_final();
CREATE TRIGGER pay_refunds_no_delete BEFORE DELETE ON pay_refunds
    FOR EACH ROW EXECUTE FUNCTION pay_refunds_final();
"#;

const PG_DOWN: &str = r#"
DROP TRIGGER IF EXISTS pay_refunds_no_delete ON pay_refunds;
DROP TRIGGER IF EXISTS pay_refunds_final ON pay_refunds;
DROP FUNCTION IF EXISTS pay_refunds_final();
DROP TRIGGER IF EXISTS pay_payables_overpayment_guard ON pay_payables;
DROP FUNCTION IF EXISTS pay_payables_overpayment_guard();
DROP TRIGGER IF EXISTS pay_payments_overpayment_guard ON pay_payments;
DROP FUNCTION IF EXISTS pay_payments_overpayment_guard();
DROP FUNCTION IF EXISTS pay_overpayment_check(text, bigint);
DROP FUNCTION IF EXISTS pay_payable_available(text, bigint);
DROP FUNCTION IF EXISTS pay_payment_commitment(text, text, text, bigint);
"#;

/// SQLite has no functions; the same expressions are written out.
fn sqlite_available(t: &str, id: &str) -> String {
    format!(
        "(SELECT b.amount_due \
           - COALESCE((SELECT SUM(CASE WHEN p.status = 'PAID' OR (p.kind = 'GATEWAY' AND (p.status = 'PENDING' \
                            OR (p.status = 'FAILED' AND p.checkout_url IS NOT NULL))) THEN p.amount ELSE 0 END) \
                         FROM pay_payments p WHERE p.payable_type = {t} AND p.payable_id = {id}), 0) \
           + COALESCE((SELECT SUM(r.amount) FROM pay_refunds r JOIN pay_payments p ON p.id = r.payment_id \
                        WHERE p.payable_type = {t} AND p.payable_id = {id} \
                          AND p.status = 'PAID' AND r.status = 'SUCCEEDED'), 0) \
          FROM pay_payables b WHERE b.payable_type = {t} AND b.payable_id = {id})"
    )
}

fn sqlite_commitment(row: &str) -> String {
    format!(
        "(CASE WHEN {row}.status = 'PAID' OR ({row}.kind = 'GATEWAY' AND ({row}.status = 'PENDING' \
             OR ({row}.status = 'FAILED' AND {row}.checkout_url IS NOT NULL))) THEN {row}.amount ELSE 0 END)"
    )
}

fn sqlite_up() -> Vec<String> {
    let avail = sqlite_available("NEW.payable_type", "NEW.payable_id");
    let raise = |what: &str| {
        format!(
            "SELECT RAISE(ABORT, 'pay_overpayment_guard: {what} would overpay the payable') WHERE {avail} < 0;"
        )
    };
    vec![
        format!(
            "CREATE TRIGGER pay_payments_overpayment_insert AFTER INSERT ON pay_payments BEGIN {} END;",
            raise("payment")
        ),
        format!(
            "CREATE TRIGGER pay_payments_overpayment_update AFTER UPDATE ON pay_payments \
             WHEN NOT (OLD.kind = 'GATEWAY' AND NEW.kind = 'GATEWAY' AND OLD.status <> 'PAID' AND NEW.status = 'PAID' \
                       AND NEW.amount = OLD.amount AND NEW.payable_type = OLD.payable_type AND NEW.payable_id = OLD.payable_id) \
              AND (NEW.payable_type <> OLD.payable_type OR NEW.payable_id <> OLD.payable_id OR {} > {}) \
             BEGIN {} END;",
            sqlite_commitment("NEW"),
            sqlite_commitment("OLD"),
            raise("payment change")
        ),
        format!(
            "CREATE TRIGGER pay_payables_overpayment_insert AFTER INSERT ON pay_payables BEGIN {} END;",
            raise("amount due")
        ),
        format!(
            "CREATE TRIGGER pay_payables_overpayment_update AFTER UPDATE OF amount_due, payable_type, payable_id ON pay_payables \
             WHEN NEW.amount_due < OLD.amount_due OR NEW.payable_type <> OLD.payable_type OR NEW.payable_id <> OLD.payable_id \
             BEGIN {} END;",
            raise("lower amount due")
        ),
        "CREATE TRIGGER pay_refunds_final BEFORE UPDATE ON pay_refunds WHEN OLD.status = 'SUCCEEDED' \
         BEGIN SELECT RAISE(ABORT, 'pay_refunds_final: a SUCCEEDED refund is final'); END;"
            .into(),
        "CREATE TRIGGER pay_refunds_no_delete BEFORE DELETE ON pay_refunds \
         BEGIN SELECT RAISE(ABORT, 'pay_refunds_final: refunds are never deleted'); END;"
            .into(),
    ]
}

const SQLITE_DOWN: [&str; 6] = [
    "DROP TRIGGER IF EXISTS pay_payments_overpayment_insert",
    "DROP TRIGGER IF EXISTS pay_payments_overpayment_update",
    "DROP TRIGGER IF EXISTS pay_payables_overpayment_insert",
    "DROP TRIGGER IF EXISTS pay_payables_overpayment_update",
    "DROP TRIGGER IF EXISTS pay_refunds_final",
    "DROP TRIGGER IF EXISTS pay_refunds_no_delete",
];

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        match manager.get_database_backend() {
            DbBackend::Postgres => {
                db.execute_unprepared(PG_UP).await?;
            }
            DbBackend::Sqlite => {
                for sql in sqlite_up() {
                    db.execute_unprepared(&sql).await?;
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
        Ok(())
    }
}
