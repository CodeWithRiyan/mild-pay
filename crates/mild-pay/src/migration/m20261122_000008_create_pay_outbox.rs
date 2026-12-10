use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::ConnectionTrait;

#[derive(DeriveMigrationName)]
pub struct Migration;

/// Events for the app's hooks, written in the same transaction as the change
/// they describe and delivered (at least once, in order per subject) later.
#[derive(DeriveIden)]
enum PayOutbox {
    Table,
    Id,
    EventId,
    EventType,
    Subject,
    Payload,
    CreatedAt,
    Attempts,
    NextAttemptAt,
    DeliveredAt,
    LastError,
    ClaimedBy,
    ClaimedUntil,
    ClaimVersion,
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        use PayOutbox as O;
        manager
            .create_table(
                Table::create()
                    .table(O::Table)
                    .col(
                        ColumnDef::new(O::Id)
                            .big_integer()
                            .not_null()
                            .auto_increment()
                            .primary_key(),
                    )
                    // handed to the app on every attempt, for idempotency
                    .col(
                        ColumnDef::new(O::EventId)
                            .string_len(40)
                            .not_null()
                            .unique_key(),
                    )
                    .col(ColumnDef::new(O::EventType).string_len(40).not_null())
                    // "payment:<id>" / "subscription:<id>": delivered in order per subject
                    .col(ColumnDef::new(O::Subject).string_len(64).not_null())
                    // JSON
                    .col(ColumnDef::new(O::Payload).text().not_null())
                    .col(
                        ColumnDef::new(O::CreatedAt)
                            .timestamp_with_time_zone()
                            .not_null(),
                    )
                    .col(ColumnDef::new(O::Attempts).integer().not_null().default(0))
                    .col(
                        ColumnDef::new(O::NextAttemptAt)
                            .timestamp_with_time_zone()
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(O::DeliveredAt)
                            .timestamp_with_time_zone()
                            .null(),
                    )
                    .col(ColumnDef::new(O::LastError).text().null())
                    .col(ColumnDef::new(O::ClaimedBy).string_len(64).null())
                    .col(
                        ColumnDef::new(O::ClaimedUntil)
                            .timestamp_with_time_zone()
                            .null(),
                    )
                    // bumped by every claim: a claim is a compare-and-set on it
                    .col(
                        ColumnDef::new(O::ClaimVersion)
                            .big_integer()
                            .not_null()
                            .default(0),
                    )
                    .check(Expr::col(O::EventType).is_in([
                        "payment.settled",
                        "payment.failed",
                        "subscription.active",
                        "subscription.ended",
                    ]))
                    .check(Expr::col(O::Attempts).gte(0))
                    .to_owned(),
            )
            .await?;
        // the delivery loop only looks at undelivered events
        manager
            .get_connection()
            .execute_unprepared(
                "CREATE INDEX idx_pay_outbox_undelivered ON pay_outbox (next_attempt_at) WHERE delivered_at IS NULL",
            )
            .await?;
        manager
            .get_connection()
            .execute_unprepared(
                "CREATE INDEX idx_pay_outbox_subject_undelivered ON pay_outbox (subject, id) WHERE delivered_at IS NULL",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(PayOutbox::Table).to_owned())
            .await
    }
}
