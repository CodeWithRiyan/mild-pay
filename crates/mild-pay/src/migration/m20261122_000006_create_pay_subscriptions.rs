use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{ConnectionTrait, DbBackend};

#[derive(DeriveMigrationName)]
pub struct Migration;

/// What can be subscribed to.
#[derive(DeriveIden)]
enum PayPlans {
    Table,
    PlanCode,
    Price,
    Period,
    CreatedAt,
    UpdatedAt,
}

/// An organization's subscription to a plan.
#[derive(DeriveIden)]
enum PaySubscriptions {
    Table,
    Id,
    OrganizationId,
    PlanCode,
    Status,
    Timezone,
    AnchorDate,
    PeriodNumber,
    CurrentPeriodStart,
    CurrentPeriodEnd,
    GraceUntil,
    NextRetryAt,
    DunningStep,
    EndedAt,
    CreatedAt,
    UpdatedAt,
}

/// One billing period; each one is a payable ("subscription_period", id).
#[derive(DeriveIden)]
enum PaySubscriptionPeriods {
    Table,
    Id,
    SubscriptionId,
    PeriodNumber,
    StartsAt,
    EndsAt,
    Amount,
    CreatedAt,
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        use PayPlans as P;
        use PaySubscriptionPeriods as R;
        use PaySubscriptions as S;
        let backend = manager.get_database_backend();

        // plan_code: lowercase slug, e.g. "pro", "team-annual"
        let slug = match backend {
            DbBackend::Postgres => Expr::cust("plan_code ~ '^[a-z][a-z0-9-]{0,31}$'"),
            _ => Expr::cust(
                "length(plan_code) BETWEEN 1 AND 32 AND plan_code GLOB '[a-z]*' \
                 AND plan_code NOT GLOB '*[^a-z0-9-]*'",
            ),
        };
        manager
            .create_table(
                Table::create()
                    .table(P::Table)
                    .col(
                        ColumnDef::new(P::PlanCode)
                            .string_len(32)
                            .not_null()
                            .primary_key(),
                    )
                    // whole Rupiah per period
                    .col(ColumnDef::new(P::Price).big_integer().not_null())
                    .col(ColumnDef::new(P::Period).string_len(8).not_null())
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
                    .check(slug)
                    .check(Expr::col(P::Price).gt(0))
                    .check(Expr::col(P::Period).is_in(["MONTH", "YEAR"]))
                    .to_owned(),
            )
            .await?;

        manager
            .create_table(
                Table::create()
                    .table(S::Table)
                    .col(
                        ColumnDef::new(S::Id)
                            .big_integer()
                            .not_null()
                            .auto_increment()
                            .primary_key(),
                    )
                    .col(ColumnDef::new(S::OrganizationId).big_integer().not_null())
                    .col(ColumnDef::new(S::PlanCode).string_len(32).not_null())
                    .col(ColumnDef::new(S::Status).string_len(16).not_null())
                    // IANA name, e.g. "Asia/Jakarta": periods and dunning days are local
                    .col(ColumnDef::new(S::Timezone).string_len(64).not_null())
                    // local date the first period started; period n starts at anchor + n periods
                    .col(ColumnDef::new(S::AnchorDate).date().not_null())
                    .col(ColumnDef::new(S::PeriodNumber).integer().not_null())
                    .col(
                        ColumnDef::new(S::CurrentPeriodStart)
                            .timestamp_with_time_zone()
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(S::CurrentPeriodEnd)
                            .timestamp_with_time_zone()
                            .not_null(),
                    )
                    // set while the current period is unpaid: after it, the subscription ends
                    .col(
                        ColumnDef::new(S::GraceUntil)
                            .timestamp_with_time_zone()
                            .null(),
                    )
                    .col(
                        ColumnDef::new(S::NextRetryAt)
                            .timestamp_with_time_zone()
                            .null(),
                    )
                    // retries done for the current period (0..=3)
                    .col(
                        ColumnDef::new(S::DunningStep)
                            .integer()
                            .not_null()
                            .default(0),
                    )
                    .col(ColumnDef::new(S::EndedAt).timestamp_with_time_zone().null())
                    .col(
                        ColumnDef::new(S::CreatedAt)
                            .timestamp_with_time_zone()
                            .not_null()
                            .default(Expr::current_timestamp()),
                    )
                    .col(
                        ColumnDef::new(S::UpdatedAt)
                            .timestamp_with_time_zone()
                            .not_null()
                            .default(Expr::current_timestamp()),
                    )
                    .foreign_key(
                        ForeignKey::create()
                            .name("fk_pay_subscriptions_plan")
                            .from(S::Table, S::PlanCode)
                            .to(P::Table, P::PlanCode)
                            .on_delete(ForeignKeyAction::Restrict)
                            .on_update(ForeignKeyAction::Restrict),
                    )
                    .check(Expr::col(S::Status).is_in(["ACTIVE", "PAST_DUE", "ENDED"]))
                    .check(Expr::col(S::PeriodNumber).gte(0))
                    .check(Expr::col(S::DunningStep).between(0, 3))
                    // ended <=> ended_at
                    .check(
                        Expr::col(S::Status)
                            .ne("ENDED")
                            .or(Expr::col(S::EndedAt).is_not_null()),
                    )
                    .check(
                        Expr::col(S::Status)
                            .eq("ENDED")
                            .or(Expr::col(S::EndedAt).is_null()),
                    )
                    // past due always has a deadline
                    .check(
                        Expr::col(S::Status)
                            .ne("PAST_DUE")
                            .or(Expr::col(S::GraceUntil).is_not_null()),
                    )
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("idx_pay_subscriptions_status")
                    .table(S::Table)
                    .col(S::Status)
                    .to_owned(),
            )
            .await?;
        // at most one live (not ended) subscription per organization
        manager
            .get_connection()
            .execute_unprepared(
                "CREATE UNIQUE INDEX uq_pay_subscriptions_live_org ON pay_subscriptions (organization_id) \
                 WHERE status <> 'ENDED'",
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
                    .col(ColumnDef::new(R::SubscriptionId).big_integer().not_null())
                    .col(ColumnDef::new(R::PeriodNumber).integer().not_null())
                    .col(
                        ColumnDef::new(R::StartsAt)
                            .timestamp_with_time_zone()
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(R::EndsAt)
                            .timestamp_with_time_zone()
                            .not_null(),
                    )
                    // plan price when the period was created
                    .col(ColumnDef::new(R::Amount).big_integer().not_null())
                    .col(
                        ColumnDef::new(R::CreatedAt)
                            .timestamp_with_time_zone()
                            .not_null()
                            .default(Expr::current_timestamp()),
                    )
                    .foreign_key(
                        ForeignKey::create()
                            .name("fk_pay_subscription_periods_subscription")
                            .from(R::Table, R::SubscriptionId)
                            .to(S::Table, S::Id)
                            .on_delete(ForeignKeyAction::Restrict),
                    )
                    .check(Expr::col(R::PeriodNumber).gte(0))
                    .check(Expr::col(R::Amount).gt(0))
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("uq_pay_subscription_periods_number")
                    .table(R::Table)
                    .col(R::SubscriptionId)
                    .col(R::PeriodNumber)
                    .unique()
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(
                Table::drop()
                    .table(PaySubscriptionPeriods::Table)
                    .to_owned(),
            )
            .await?;
        manager
            .drop_table(Table::drop().table(PaySubscriptions::Table).to_owned())
            .await?;
        manager
            .drop_table(Table::drop().table(PayPlans::Table).to_owned())
            .await
    }
}
