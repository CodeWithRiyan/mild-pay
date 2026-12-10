//! `signature_key = SHA512(order_id + status_code + gross_amount + server_key)`, hex.

use crate::hex::hex;
use sha2::{Digest, Sha512};
use subtle::ConstantTimeEq;

/// Lower-case hex SHA-512 signature Midtrans puts in `signature_key`.
/// `gross_amount` must be the exact string from the notification (e.g. `"150000.00"`).
pub fn signature(
    order_id: &str,
    status_code: &str,
    gross_amount: &str,
    server_key: &str,
) -> String {
    let mut h = Sha512::new();
    h.update(order_id.as_bytes());
    h.update(status_code.as_bytes());
    h.update(gross_amount.as_bytes());
    h.update(server_key.as_bytes());
    hex(&h.finalize())
}

/// Constant-time check of `signature_key` against the expected signature.
/// The comparison does not stop at the first differing byte. Hex case is
/// ignored; a wrong length is rejected.
pub fn verify_signature(
    signature_key: &str,
    order_id: &str,
    status_code: &str,
    gross_amount: &str,
    server_key: &str,
) -> bool {
    let expected = signature(order_id, status_code, gross_amount, server_key);
    let given = signature_key.trim().to_ascii_lowercase();
    bool::from(expected.as_bytes().ct_eq(given.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "SB-Mid-server-TEST_ONLY_KEY";
    /// From coreutils: printf '%s' 'PAY-20261121-7F3K8Q200150000.00SB-Mid-server-TEST_ONLY_KEY' | sha512sum
    const VECTOR: &str = "2fbbcb6dfb73ff544511f1867aa89b253b5f9d0e636745865e421efd0de599704a0f8db82a77357d2bca6389960f065a5144ff0a9013516aff380962a90f04cc";

    #[test]
    fn matches_independent_sha512() {
        assert_eq!(
            signature("PAY-20261121-7F3K8Q", "200", "150000.00", KEY),
            VECTOR
        );
    }

    #[test]
    fn verify_accepts_only_exact_signature() {
        let ok = |sig: &str| verify_signature(sig, "PAY-20261121-7F3K8Q", "200", "150000.00", KEY);
        assert!(ok(VECTOR));
        assert!(ok(&VECTOR.to_ascii_uppercase()));
        assert!(!ok(""));
        assert!(!ok(&VECTOR[..127]));
        assert!(!ok(&format!("{VECTOR}0")));
        let mut flipped = VECTOR.to_owned().into_bytes();
        flipped[127] = if flipped[127] == b'0' { b'1' } else { b'0' };
        assert!(!ok(std::str::from_utf8(&flipped).unwrap()));
        // every signed field matters, including the exact amount string
        assert!(!verify_signature(
            VECTOR,
            "PAY-20261121-7F3K8R",
            "200",
            "150000.00",
            KEY
        ));
        assert!(!verify_signature(
            VECTOR,
            "PAY-20261121-7F3K8Q",
            "201",
            "150000.00",
            KEY
        ));
        assert!(!verify_signature(
            VECTOR,
            "PAY-20261121-7F3K8Q",
            "200",
            "150000",
            KEY
        ));
        assert!(!verify_signature(
            VECTOR,
            "PAY-20261121-7F3K8Q",
            "200",
            "150000.00",
            "other"
        ));
    }
}
