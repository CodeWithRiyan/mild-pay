//! Invoice callbacks Xendit POSTs to us.

use serde::Deserialize;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

/// Fields of an invoice callback that mild-pay uses.
#[derive(Debug, Clone, Deserialize)]
pub struct Callback {
    /// Xendit invoice id.
    pub id: String,
    /// Our payment reference.
    pub external_id: String,
    /// What Xendit claims (never applied: the API is asked).
    pub status: String,
    /// JSON number; must be a whole Rupiah amount.
    pub amount: serde_json::Number,
    /// Must be `IDR` when present.
    #[serde(default)]
    pub currency: Option<String>,
}

impl Callback {
    /// Provider event id for de-duplication: one per status of an invoice.
    pub fn event_id(&self) -> String {
        format!("{}:{}", self.id, self.status)
    }
}

/// Constant-time check of the `x-callback-token` header against the
/// configured token. Both sides are hashed first, so neither the content nor
/// the length of the expected token leaks through timing. A missing header
/// or an empty configured token never matches.
pub fn verify_callback_token(header: Option<&str>, expected: &str) -> bool {
    let Some(given) = header else { return false };
    if expected.is_empty() {
        return false;
    }
    let a = Sha256::digest(given.as_bytes());
    let b = Sha256::digest(expected.as_bytes());
    bool::from(a.as_slice().ct_eq(b.as_slice()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_check() {
        let t = "xnd-callback-TEST_ONLY_TOKEN";
        assert!(verify_callback_token(Some(t), t));
        assert!(!verify_callback_token(None, t));
        assert!(!verify_callback_token(Some(""), t));
        assert!(!verify_callback_token(Some(&t[..t.len() - 1]), t));
        assert!(!verify_callback_token(Some(&format!("{t}x")), t));
        assert!(
            !verify_callback_token(Some(&t.to_uppercase()), t),
            "case-sensitive"
        );
        assert!(
            !verify_callback_token(Some(""), ""),
            "empty configured token never matches"
        );
    }
}
