//! `pay_outbox`: events waiting for (or delivered to) the app's [`PayHooks`](crate::hooks::PayHooks).

use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "pay_outbox")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    /// Same on every delivery attempt: the app's idempotency key.
    pub event_id: String,
    pub event_type: String,
    /// `payment:<id>` or `subscription:<id>`; delivered in order per subject.
    pub subject: String,
    /// The event as JSON.
    pub payload: String,
    pub created_at: DateTimeUtc,
    /// Failed attempts so far.
    pub attempts: i32,
    pub next_attempt_at: DateTimeUtc,
    pub delivered_at: Option<DateTimeUtc>,
    pub last_error: Option<String>,
    pub claimed_by: Option<String>,
    pub claimed_until: Option<DateTimeUtc>,
    pub claim_version: i64,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
