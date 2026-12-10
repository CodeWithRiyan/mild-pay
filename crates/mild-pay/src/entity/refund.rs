//! `pay_refunds`: money returned for a payment, full or partial.

use sea_orm::entity::prelude::*;

pub use super::payment::PaymentKind;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, EnumIter, DeriveActiveEnum)]
#[sea_orm(rs_type = "String", db_type = "String(StringLen::N(16))")]
pub enum RefundStatus {
    /// Sent to the gateway (or about to be); reserved: counts as refunded.
    #[sea_orm(string_value = "PENDING")]
    Pending,
    #[sea_orm(string_value = "SUCCEEDED")]
    Succeeded,
    /// Declined; does not count.
    #[sea_orm(string_value = "FAILED")]
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "pay_refunds")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    pub payment_id: i64,
    /// Same kind as the payment (database-enforced).
    pub kind: PaymentKind,
    /// Whole Rupiah, > 0.
    pub amount: i64,
    pub status: RefundStatus,
    /// MANUAL: CASH, TRANSFER or EDC. GATEWAY: NULL.
    pub method: Option<String>,
    /// MANUAL: the cashier who handed the money back (required).
    pub verified_by: Option<i64>,
    /// Idempotency key sent to the gateway.
    pub refund_key: String,
    pub provider_refund_id: Option<String>,
    pub reason: Option<String>,
    /// Last gateway error, if any.
    pub error: Option<String>,
    pub created_at: DateTimeUtc,
    pub updated_at: DateTimeUtc,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
