//! `pay_payables`: what is owed for one app object, e.g. `("subscription", 42)`.

use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "pay_payables")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    pub payable_type: String,
    pub payable_id: i64,
    /// Whole Rupiah, > 0.
    pub amount_due: i64,
    pub organization_id: i64,
    pub unit_id: Option<i64>,
    pub created_at: DateTimeUtc,
    pub updated_at: DateTimeUtc,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
