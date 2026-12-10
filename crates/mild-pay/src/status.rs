//! Payment status and its forward-only state machine.
//!
//! Statuses are ranked and may only move up:
//!
//! ```text
//! PENDING(0) -> FAILED(1) -> EXPIRED(2) -> PAID(3) -> REFUNDED(4)
//! ```
//!
//! [`next_status`] accepts a move only to a higher rank. So:
//! - `PAID` never goes back to `PENDING`, `FAILED` or `EXPIRED`;
//! - a `FAILED`/`EXPIRED` payment can still become `PAID`, e.g. a Snap customer
//!   whose card was denied pays again by bank transfer on the same order;
//! - `REFUNDED` is final.
//!
//! Because the rank is a total order, the status after any set of
//! notifications is the highest-ranked one among them, whatever order they
//! arrive in and however often they are repeated. A replayed or reordered
//! webhook therefore cannot change the outcome.

use sea_orm::Iterable;
use sea_orm::entity::prelude::*;

/// A payment's status; see the module docs for the order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, EnumIter, DeriveActiveEnum)]
#[sea_orm(rs_type = "String", db_type = "String(StringLen::N(32))")]
pub enum PaymentStatus {
    /// Waiting for the customer or the gateway.
    #[sea_orm(string_value = "PENDING")]
    Pending,
    /// Refused (e.g. a declined card), or the checkout could not be opened.
    #[sea_orm(string_value = "FAILED")]
    Failed,
    /// Closed: the customer can no longer pay it.
    #[sea_orm(string_value = "EXPIRED")]
    Expired,
    /// The money was received.
    #[sea_orm(string_value = "PAID")]
    Paid,
    /// Refunded in full.
    #[sea_orm(string_value = "REFUNDED")]
    Refunded,
}

impl PaymentStatus {
    /// Position in the forward-only order; higher wins.
    pub const fn rank(self) -> u8 {
        match self {
            Self::Pending => 0,
            Self::Failed => 1,
            Self::Expired => 2,
            Self::Paid => 3,
            Self::Refunded => 4,
        }
    }

    /// Database value, e.g. `"PAID"`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "PENDING",
            Self::Failed => "FAILED",
            Self::Expired => "EXPIRED",
            Self::Paid => "PAID",
            Self::Refunded => "REFUNDED",
        }
    }

    /// Every status that [`next_status`] allows to move to `target`.
    pub fn predecessors(target: Self) -> Vec<Self> {
        Self::iter()
            .filter(|&s| next_status(s, target) == Some(target))
            .collect()
    }
}

/// The status to move to when `incoming` is reported for a payment that is
/// `current`, or `None` when the payment must stay as it is (same status, or
/// `incoming` would be a step backwards).
pub fn next_status(current: PaymentStatus, incoming: PaymentStatus) -> Option<PaymentStatus> {
    (incoming.rank() > current.rank()).then_some(incoming)
}

#[cfg(test)]
mod tests {
    use super::PaymentStatus::*;
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn transition_table() {
        // (current, incoming, expected)
        let cases = [
            (Pending, Pending, None),
            (Pending, Paid, Some(Paid)),
            (Pending, Failed, Some(Failed)),
            (Pending, Expired, Some(Expired)),
            (Pending, Refunded, Some(Refunded)),
            (Paid, Pending, None),
            (Paid, Failed, None),
            (Paid, Expired, None),
            (Paid, Paid, None),
            (Paid, Refunded, Some(Refunded)),
            (Failed, Paid, Some(Paid)),
            (Failed, Expired, Some(Expired)),
            (Expired, Failed, None),
            (Expired, Pending, None),
            (Refunded, Paid, None),
            (Refunded, Pending, None),
        ];
        for (current, incoming, expected) in cases {
            assert_eq!(
                next_status(current, incoming),
                expected,
                "{current:?} + {incoming:?}"
            );
        }
    }

    #[test]
    fn paid_never_goes_back() {
        for s in PaymentStatus::iter() {
            if s != Refunded {
                assert_eq!(next_status(Paid, s), None, "PAID -> {s:?}");
            }
        }
        for s in PaymentStatus::iter() {
            assert_eq!(next_status(Refunded, s), None, "REFUNDED -> {s:?}");
        }
    }

    fn status() -> impl Strategy<Value = PaymentStatus> {
        prop::sample::select(PaymentStatus::iter().collect::<Vec<_>>())
    }

    fn apply(events: &[PaymentStatus]) -> PaymentStatus {
        events
            .iter()
            .fold(Pending, |cur, &inc| next_status(cur, inc).unwrap_or(cur))
    }

    proptest! {
        /// Any order, any duplicates: the result is the highest-ranked status seen.
        #[test]
        fn outcome_ignores_order_and_replays(
            events in prop::collection::vec(status(), 0..12),
            seed in any::<u64>(),
        ) {
            let expected = events.iter().copied().chain([Pending]).max_by_key(|s| s.rank()).unwrap();

            let mut shuffled = events.clone();
            // deterministic Fisher-Yates from the seed
            let mut x = seed | 1;
            for i in (1..shuffled.len()).rev() {
                x ^= x << 13; x ^= x >> 7; x ^= x << 17;
                shuffled.swap(i, (x % (i as u64 + 1)) as usize);
            }
            let mut replayed = shuffled.clone();
            replayed.extend_from_slice(&events);

            prop_assert_eq!(apply(&events), expected);
            prop_assert_eq!(apply(&shuffled), expected);
            prop_assert_eq!(apply(&replayed), expected);
        }

        /// Once a status is reached, the rank never decreases.
        #[test]
        fn never_moves_backwards(current in status(), incoming in status()) {
            let after = next_status(current, incoming).unwrap_or(current);
            prop_assert!(after.rank() >= current.rank());
        }
    }
}
