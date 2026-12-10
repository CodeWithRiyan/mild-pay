use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[derive(DeriveIden)]
enum PayPayments {
    Table,
    ProviderReference,
    CheckoutUrl,
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // SQLite accepts one column per ALTER TABLE
        manager
            .alter_table(
                Table::alter()
                    .table(PayPayments::Table)
                    // the gateway's id for the checkout (Snap token, Xendit invoice id)
                    .add_column(
                        ColumnDef::new(PayPayments::ProviderReference)
                            .string_len(128)
                            .null(),
                    )
                    .to_owned(),
            )
            .await?;
        manager
            .alter_table(
                Table::alter()
                    .table(PayPayments::Table)
                    .add_column(
                        ColumnDef::new(PayPayments::CheckoutUrl)
                            .string_len(2048)
                            .null(),
                    )
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        for col in [PayPayments::CheckoutUrl, PayPayments::ProviderReference] {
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
