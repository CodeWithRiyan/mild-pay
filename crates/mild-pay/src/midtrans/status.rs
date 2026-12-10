//! Midtrans `transaction_status` (+ `fraud_status`) -> [`PaymentStatus`].

use crate::status::PaymentStatus::{self, *};

/// `(transaction_status, fraud_status, result)`. A `None` fraud status matches
/// any value, including a missing one. The first matching row wins.
pub const STATUS_TABLE: &[(&str, Option<&str>, PaymentStatus)] = &[
    // card: captured, but the fraud check decides
    ("capture", Some("challenge"), Pending), // awaiting manual review in the dashboard
    ("capture", Some("deny"), Failed),
    ("capture", None, Paid), // fraud_status "accept" or missing
    ("settlement", None, Paid),
    ("pending", None, Pending),
    ("authorize", None, Pending), // card pre-authorisation, not captured yet
    ("deny", None, Failed),
    ("cancel", None, Failed),
    ("failure", None, Failed),
    ("expire", None, Expired),
    ("refund", None, Refunded),
    ("chargeback", None, Refunded),
    // Partial refunds keep the payment PAID: most of the money is still received.
    ("partial_refund", None, Paid),
    ("partial_chargeback", None, Paid),
];

/// Maps a notification to a payment status; `None` for a status Midtrans
/// may add in future (the event is recorded, the payment is left alone).
pub fn map_status(transaction_status: &str, fraud_status: Option<&str>) -> Option<PaymentStatus> {
    STATUS_TABLE
        .iter()
        .find(|(ts, fs, _)| {
            *ts == transaction_status && fs.is_none_or(|fs| Some(fs) == fraud_status)
        })
        .map(|&(_, _, status)| status)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mapping() {
        let cases = [
            ("capture", Some("accept"), Some(Paid)),
            ("capture", None, Some(Paid)),
            ("capture", Some("challenge"), Some(Pending)),
            ("capture", Some("deny"), Some(Failed)),
            ("settlement", Some("accept"), Some(Paid)),
            ("settlement", None, Some(Paid)),
            ("pending", None, Some(Pending)),
            ("authorize", None, Some(Pending)),
            ("deny", None, Some(Failed)),
            ("cancel", None, Some(Failed)),
            ("failure", None, Some(Failed)),
            ("expire", None, Some(Expired)),
            ("refund", None, Some(Refunded)),
            ("chargeback", None, Some(Refunded)),
            ("partial_refund", None, Some(Paid)),
            ("partial_chargeback", None, Some(Paid)),
            ("SETTLEMENT", None, None), // exact match only
            ("something_new", None, None),
        ];
        for (ts, fs, expected) in cases {
            assert_eq!(map_status(ts, fs), expected, "{ts} / {fs:?}");
        }
    }
}
