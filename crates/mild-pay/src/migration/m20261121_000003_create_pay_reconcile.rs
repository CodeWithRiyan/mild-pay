use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

/// Single-row lease: whoever holds an unexpired lease is the only reconciler.
#[derive(DeriveIden)]
enum PayReconcileLease {
    Table,
    Id,
    Holder,
    AcquiredAt,
    ExpiresAt,
}

/// One row per reconciliation run.
#[derive(DeriveIden)]
enum PayReconcileRuns {
    Table,
    Id,
    Holder,
    StartedAt,
    FinishedAt,
    PaymentsChecked,
    PaymentsChanged,
    Errors,
    LastError,
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        use PayReconcileLease as L;
        use PayReconcileRuns as R;

        manager
            .create_table(
                Table::create()
                    .table(L::Table)
                    .col(ColumnDef::new(L::Id).integer().not_null().primary_key())
                    .col(ColumnDef::new(L::Holder).string_len(128).null())
                    .col(
                        ColumnDef::new(L::AcquiredAt)
                            .timestamp_with_time_zone()
                            .null(),
                    )
                    .col(
                        ColumnDef::new(L::ExpiresAt)
                            .timestamp_with_time_zone()
                            .null(),
                    )
                    // exactly one row
                    .check(Expr::col(L::Id).eq(1))
                    // a holder always has an expiry
                    .check(
                        Expr::col(L::Holder)
                            .is_null()
                            .or(Expr::col(L::ExpiresAt).is_not_null()),
                    )
                    .to_owned(),
            )
            .await?;
        manager
            .exec_stmt(
                Query::insert()
                    .into_table(L::Table)
                    .columns([L::Id])
                    .values_panic([1.into()])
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
                    .col(ColumnDef::new(R::Holder).string_len(128).not_null())
                    .col(
                        ColumnDef::new(R::StartedAt)
                            .timestamp_with_time_zone()
                            .not_null(),
                    )
                    // NULL while running (or if the process died mid-run)
                    .col(
                        ColumnDef::new(R::FinishedAt)
                            .timestamp_with_time_zone()
                            .null(),
                    )
                    .col(
                        ColumnDef::new(R::PaymentsChecked)
                            .integer()
                            .not_null()
                            .default(0),
                    )
                    .col(
                        ColumnDef::new(R::PaymentsChanged)
                            .integer()
                            .not_null()
                            .default(0),
                    )
                    .col(ColumnDef::new(R::Errors).integer().not_null().default(0))
                    .col(ColumnDef::new(R::LastError).text().null())
                    .check(Expr::col(R::PaymentsChecked).gte(0))
                    .check(Expr::col(R::PaymentsChanged).gte(0))
                    .check(Expr::col(R::PaymentsChanged).lte(Expr::col(R::PaymentsChecked)))
                    .check(Expr::col(R::Errors).gte(0))
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("idx_pay_reconcile_runs_started_at")
                    .table(R::Table)
                    .col(R::StartedAt)
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(PayReconcileRuns::Table).to_owned())
            .await?;
        manager
            .drop_table(Table::drop().table(PayReconcileLease::Table).to_owned())
            .await
    }
}
