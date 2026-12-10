use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

/// One row per webhook event received from a payment provider.
#[derive(DeriveIden)]
enum PayWebhookEvents {
    Table,
    Id,
    Provider,
    ProviderEventId,
    Reference,
    PayloadHash,
    ReceivedAt,
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        use PayWebhookEvents as E;

        manager
            .create_table(
                Table::create()
                    .table(E::Table)
                    .col(
                        ColumnDef::new(E::Id)
                            .big_integer()
                            .not_null()
                            .auto_increment()
                            .primary_key(),
                    )
                    .col(ColumnDef::new(E::Provider).string_len(32).not_null())
                    // Midtrans: "<transaction_id>:<transaction_status>:<fraud_status>"
                    .col(
                        ColumnDef::new(E::ProviderEventId)
                            .string_len(191)
                            .not_null(),
                    )
                    // order_id as sent by the provider (our payment reference)
                    .col(ColumnDef::new(E::Reference).string_len(64).not_null())
                    // lower-case hex SHA-256 of the raw request body
                    .col(ColumnDef::new(E::PayloadHash).char_len(64).not_null())
                    .col(
                        ColumnDef::new(E::ReceivedAt)
                            .timestamp_with_time_zone()
                            .not_null()
                            .default(Expr::current_timestamp()),
                    )
                    .to_owned(),
            )
            .await?;

        // A provider event is processed at most once.
        manager
            .create_index(
                Index::create()
                    .name("uq_pay_webhook_events_provider_event")
                    .table(E::Table)
                    .col(E::Provider)
                    .col(E::ProviderEventId)
                    .unique()
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("idx_pay_webhook_events_reference")
                    .table(E::Table)
                    .col(E::Reference)
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(PayWebhookEvents::Table).to_owned())
            .await
    }
}
