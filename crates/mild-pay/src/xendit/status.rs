//! Xendit invoice `status` -> [`PaymentStatus`].

use crate::status::PaymentStatus::{self, *};

/// Invoice statuses. Refunds are a separate Xendit API; a refunded invoice
/// stays `PAID`/`SETTLED` here.
pub const STATUS_TABLE: &[(&str, PaymentStatus)] = &[
    ("PENDING", Pending),
    ("PAID", Paid),
    ("SETTLED", Paid), // paid and the funds reached our balance
    ("EXPIRED", Expired),
];

/// `None` for a status Xendit may add later.
pub fn map_status(status: &str) -> Option<PaymentStatus> {
    STATUS_TABLE
        .iter()
        .find(|(s, _)| *s == status)
        .map(|&(_, p)| p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mapping() {
        assert_eq!(map_status("PENDING"), Some(Pending));
        assert_eq!(map_status("PAID"), Some(Paid));
        assert_eq!(map_status("SETTLED"), Some(Paid));
        assert_eq!(map_status("EXPIRED"), Some(Expired));
        assert_eq!(map_status("paid"), None);
        assert_eq!(map_status("SOMETHING_NEW"), None);
    }
}
