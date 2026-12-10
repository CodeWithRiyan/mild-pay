//! `pay_subscriptions`: an organization's subscription to a plan.

use sea_orm::entity::prelude::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, EnumIter, DeriveActiveEnum)]
#[sea_orm(rs_type = "String", db_type = "String(StringLen::N(16))")]
pub enum SubscriptionStatus {
    #[sea_orm(string_value = "ACTIVE")]
    Active,
    /// The current period is unpaid and a retry was due; ends at `grace_until`.
    #[sea_orm(string_value = "PAST_DUE")]
    PastDue,
    #[sea_orm(string_value = "ENDED")]
    Ended,
}

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "pay_subscriptions")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    pub organization_id: i64,
    pub plan_code: String,
    pub status: SubscriptionStatus,
    /// IANA time zone (e.g. `Asia/Jakarta`); periods start at local midnight.
    pub timezone: String,
    /// Local date the first period started; period n starts at anchor + n periods.
    pub anchor_date: Date,
    pub period_number: i32,
    pub current_period_start: DateTimeUtc,
    pub current_period_end: DateTimeUtc,
    /// While the current period is unpaid: when the subscription ends.
    pub grace_until: Option<DateTimeUtc>,
    /// When the next payment retry is due.
    pub next_retry_at: Option<DateTimeUtc>,
    /// Retries done for the current period (0..=3).
    pub dunning_step: i32,
    pub ended_at: Option<DateTimeUtc>,
    pub created_at: DateTimeUtc,
    pub updated_at: DateTimeUtc,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
