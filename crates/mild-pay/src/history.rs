//! Why a payment status changed. Every statement that creates a payment or
//! changes its status names a [`Cause`]; the database records it in
//! `pay_status_history` (see migration `m20261122_000009`).

use crate::entity::status_history::CauseKind;

/// What caused a payment status change; recorded in `pay_status_history`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cause {
    /// A gateway notification: the `pay_webhook_events` row.
    Webhook {
        /// `pay_webhook_events.id`.
        event_id: i64,
    },
    /// A reconciliation run (scheduled or `check_now`): the `pay_reconcile_runs` row.
    Reconcile {
        /// `pay_reconcile_runs.id`.
        run_id: i64,
    },
    /// A person: the cashier or staff member who acted (user id).
    Manual {
        /// The staff member's user id in your app.
        user_id: i64,
    },
    /// The subscription job (renewal links, dunning): the subscription.
    Subscription {
        /// `pay_subscriptions.id`.
        subscription_id: i64,
    },
    /// A checkout the customer opened themselves.
    Checkout,
}

impl Cause {
    /// The kind stored in `cause_kind`.
    pub fn kind(self) -> CauseKind {
        match self {
            Self::Webhook { .. } => CauseKind::Webhook,
            Self::Reconcile { .. } => CauseKind::Reconcile,
            Self::Manual { .. } => CauseKind::Manual,
            Self::Subscription { .. } => CauseKind::Subscription,
            Self::Checkout => CauseKind::Checkout,
        }
    }

    /// The id stored in `cause_id` (none for [`Cause::Checkout`]).
    pub fn id(self) -> Option<i64> {
        match self {
            Self::Webhook { event_id } => Some(event_id),
            Self::Reconcile { run_id } => Some(run_id),
            Self::Manual { user_id } => Some(user_id),
            Self::Subscription { subscription_id } => Some(subscription_id),
            Self::Checkout => None,
        }
    }

    /// Database value of the kind (`WEBHOOK`, …).
    pub fn kind_str(self) -> &'static str {
        match self.kind() {
            CauseKind::Webhook => "WEBHOOK",
            CauseKind::Reconcile => "RECONCILE",
            CauseKind::Manual => "MANUAL",
            CauseKind::Subscription => "SUBSCRIPTION",
            CauseKind::Checkout => "CHECKOUT",
        }
    }
}
