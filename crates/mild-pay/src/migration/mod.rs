//! Schema migrations. Every table is prefixed with `pay_`.

pub use sea_orm_migration::prelude::*;

mod m20261121_000001_create_pay_payments;
mod m20261121_000002_create_pay_webhook_events;
mod m20261121_000003_create_pay_reconcile;
mod m20261121_000004_add_checkout_to_pay_payments;
mod m20261121_000005_create_pay_payables_and_refunds;
mod m20261122_000006_create_pay_subscriptions;
mod m20261122_000007_add_overpayment_guard;
mod m20261122_000008_create_pay_outbox;
mod m20261122_000009_create_pay_status_history;

pub struct Migrator;

#[async_trait::async_trait]
impl MigratorTrait for Migrator {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![
            Box::new(m20261121_000001_create_pay_payments::Migration),
            Box::new(m20261121_000002_create_pay_webhook_events::Migration),
            Box::new(m20261121_000003_create_pay_reconcile::Migration),
            Box::new(m20261121_000004_add_checkout_to_pay_payments::Migration),
            Box::new(m20261121_000005_create_pay_payables_and_refunds::Migration),
            Box::new(m20261122_000006_create_pay_subscriptions::Migration),
            Box::new(m20261122_000007_add_overpayment_guard::Migration),
            Box::new(m20261122_000008_create_pay_outbox::Migration),
            Box::new(m20261122_000009_create_pay_status_history::Migration),
        ]
    }

    // Keep the bookkeeping table inside the pay_ prefix as well.
    fn migration_table_name() -> DynIden {
        Alias::new("pay_migrations").into_iden()
    }
}
