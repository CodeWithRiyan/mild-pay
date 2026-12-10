use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

/// `pay_payments` columns.
#[derive(DeriveIden)]
enum PayPayments {
    Table,
    Id,
    Reference,
    PayableType,
    PayableId,
    Kind,
    Provider,
    Method,
    Amount,
    Status,
    ExpiresAt,
    VerifiedBy,
    OrganizationId,
    UnitId,
    CreatedAt,
    UpdatedAt,
}

const GATEWAY: &str = "GATEWAY";
const MANUAL: &str = "MANUAL";
const PAYMENT_STATUSES: [&str; 5] = ["PENDING", "FAILED", "EXPIRED", "PAID", "REFUNDED"];

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        use PayPayments as P;

        manager
            .create_table(
                Table::create()
                    .table(P::Table)
                    .col(
                        ColumnDef::new(P::Id)
                            .big_integer()
                            .not_null()
                            .auto_increment()
                            .primary_key(),
                    )
                    .col(
                        ColumnDef::new(P::Reference)
                            .string_len(32)
                            .not_null()
                            .unique_key(),
                    )
                    .col(ColumnDef::new(P::PayableType).string_len(64).not_null())
                    .col(ColumnDef::new(P::PayableId).big_integer().not_null())
                    .col(ColumnDef::new(P::Kind).string_len(16).not_null())
                    .col(ColumnDef::new(P::Provider).string_len(64).null())
                    .col(ColumnDef::new(P::Method).string_len(64).null())
                    // Smallest currency unit (USD cents, IDR rupiah). BIGINT holds
                    // up to 9.2e18, far above any realistic rupiah amount.
                    .col(ColumnDef::new(P::Amount).big_integer().not_null())
                    .col(
                        ColumnDef::new(P::Status)
                            .string_len(32)
                            .not_null()
                            .default("PENDING"),
                    )
                    .col(
                        ColumnDef::new(P::ExpiresAt)
                            .timestamp_with_time_zone()
                            .null(),
                    )
                    .col(ColumnDef::new(P::VerifiedBy).big_integer().null())
                    .col(ColumnDef::new(P::OrganizationId).big_integer().not_null())
                    .col(ColumnDef::new(P::UnitId).big_integer().null())
                    .col(
                        ColumnDef::new(P::CreatedAt)
                            .timestamp_with_time_zone()
                            .not_null()
                            .default(Expr::current_timestamp()),
                    )
                    .col(
                        ColumnDef::new(P::UpdatedAt)
                            .timestamp_with_time_zone()
                            .not_null()
                            .default(Expr::current_timestamp()),
                    )
                    // kind is one of GATEWAY / MANUAL
                    .check(Expr::col(P::Kind).is_in([GATEWAY, MANUAL]))
                    // GATEWAY: provider set, nobody verified it by hand
                    .check(
                        Expr::col(P::Kind).ne(GATEWAY).or(Expr::col(P::Provider)
                            .is_not_null()
                            .and(Expr::col(P::VerifiedBy).is_null())),
                    )
                    // MANUAL: no provider, verified_by required
                    .check(
                        Expr::col(P::Kind).ne(MANUAL).or(Expr::col(P::Provider)
                            .is_null()
                            .and(Expr::col(P::VerifiedBy).is_not_null())),
                    )
                    .check(Expr::col(P::Amount).gt(0))
                    // status is one of the PaymentStatus values (frozen here on purpose:
                    // a new status needs a new migration)
                    .check(Expr::col(P::Status).is_in(PAYMENT_STATUSES))
                    .to_owned(),
            )
            .await?;

        manager
            .create_index(
                Index::create()
                    .name("idx_pay_payments_payable")
                    .table(P::Table)
                    .col(P::PayableType)
                    .col(P::PayableId)
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("idx_pay_payments_organization_unit")
                    .table(P::Table)
                    .col(P::OrganizationId)
                    .col(P::UnitId)
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("idx_pay_payments_status_expires_at")
                    .table(P::Table)
                    .col(P::Status)
                    .col(P::ExpiresAt)
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(PayPayments::Table).to_owned())
            .await
    }
}
