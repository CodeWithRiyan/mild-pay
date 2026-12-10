//! `pay_payments`: one row per payment attempt.

use sea_orm::entity::prelude::*;

pub use crate::status::PaymentStatus;

/// How a payment is settled. The database enforces:
/// - `Gateway`: `provider` is set and `verified_by` is NULL;
/// - `Manual`: `provider` is NULL and `verified_by` is set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, EnumIter, DeriveActiveEnum)]
#[sea_orm(rs_type = "String", db_type = "String(StringLen::N(16))")]
pub enum PaymentKind {
    #[sea_orm(string_value = "GATEWAY")]
    Gateway,
    #[sea_orm(string_value = "MANUAL")]
    Manual,
}

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "pay_payments")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    #[sea_orm(unique)]
    pub reference: String,
    pub payable_type: String,
    pub payable_id: i64,
    pub kind: PaymentKind,
    pub provider: Option<String>,
    pub method: Option<String>,
    /// Smallest currency unit (USD cents, IDR rupiah); always > 0.
    pub amount: i64,
    pub status: PaymentStatus,
    pub expires_at: Option<DateTimeUtc>,
    pub verified_by: Option<i64>,
    pub organization_id: i64,
    pub unit_id: Option<i64>,
    pub created_at: DateTimeUtc,
    pub updated_at: DateTimeUtc,
    /// The gateway's id for the checkout (Snap token, Xendit invoice id).
    pub provider_reference: Option<String>,
    /// Hosted payment page the customer was sent to.
    pub checkout_url: Option<String>,
    /// Write-only: set by the statement that creates the payment or changes
    /// its status (see [`crate::history::Cause`]); the database records it in
    /// `pay_status_history` and clears it, so it is always `None` when read.
    pub status_cause_kind: Option<String>,
    /// Write-only, with `status_cause_kind`.
    pub status_cause_id: Option<i64>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
