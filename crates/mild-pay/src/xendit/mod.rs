//! Xendit: invoices (hosted checkout), invoice status and invoice callbacks.
//!
//! <https://developers.xendit.co/api-reference/#create-invoice>

mod callback;
mod gateway;
mod status;

pub use callback::{Callback, verify_callback_token};
pub use gateway::{API_URL, XenditGateway};
pub use status::{STATUS_TABLE, map_status};

/// Value of `pay_payments.provider` for Xendit payments.
pub const PROVIDER: &str = "xendit";

/// Xendit settings. `Debug` never prints the secrets.
#[derive(Clone)]
pub struct XenditConfig {
    /// Secret API key (`xnd_development_…` / `xnd_production_…`).
    pub secret_key: String,
    /// Callback verification token from the Xendit dashboard; Xendit sends
    /// it in the `x-callback-token` header of every callback.
    pub callback_token: String,
}

impl XenditConfig {
    /// From the secret key and the callback token.
    pub fn new(secret_key: impl Into<String>, callback_token: impl Into<String>) -> Self {
        Self {
            secret_key: secret_key.into(),
            callback_token: callback_token.into(),
        }
    }

    /// Reads `XENDIT_SECRET_KEY` and `XENDIT_CALLBACK_TOKEN`; `None` unless both are set.
    pub fn from_env() -> Option<Self> {
        let get = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
        Some(Self::new(
            get("XENDIT_SECRET_KEY")?,
            get("XENDIT_CALLBACK_TOKEN")?,
        ))
    }
}

impl std::fmt::Debug for XenditConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("XenditConfig")
            .field("secret_key", &"***")
            .field("callback_token", &"***")
            .finish()
    }
}
