//! `pay_status_history`: every payment status change and its cause. Written
//! by the database (triggers on `pay_payments`), never by code.

use sea_orm::entity::prelude::*;

use crate::status::PaymentStatus;

/// What caused a status change; see [`crate::history::Cause`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, EnumIter, DeriveActiveEnum)]
#[sea_orm(rs_type = "String", db_type = "String(StringLen::N(16))")]
pub enum CauseKind {
    #[sea_orm(string_value = "WEBHOOK")]
    Webhook,
    #[sea_orm(string_value = "RECONCILE")]
    Reconcile,
    #[sea_orm(string_value = "MANUAL")]
    Manual,
    #[sea_orm(string_value = "SUBSCRIPTION")]
    Subscription,
    #[sea_orm(string_value = "CHECKOUT")]
    Checkout,
}

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "pay_status_history")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    pub payment_id: i64,
    /// `None`: the payment was created with `to_status`.
    pub from_status: Option<PaymentStatus>,
    pub to_status: PaymentStatus,
    pub cause_kind: CauseKind,
    pub cause_id: Option<i64>,
    pub at: DateTimeUtc,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
