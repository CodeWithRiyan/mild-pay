//! `pay_reconcile_runs`: one row per reconciliation run.

use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "pay_reconcile_runs")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    pub holder: String,
    pub started_at: DateTimeUtc,
    /// `None` while the run is in progress (or if its process died).
    pub finished_at: Option<DateTimeUtc>,
    pub payments_checked: i32,
    pub payments_changed: i32,
    pub errors: i32,
    pub last_error: Option<String>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
