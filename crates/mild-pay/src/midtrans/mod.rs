//! Midtrans HTTP notifications (payment webhooks).
//!
//! <https://docs.midtrans.com/docs/https-notification-webhooks>

mod amount;
mod gateway;
mod notification;
mod signature;
mod status;

pub use amount::{AmountError, parse_gross_amount};
pub use gateway::{
    MidtransGateway, PRODUCTION_SNAP_URL, PRODUCTION_URL, SANDBOX_SNAP_URL, SANDBOX_URL,
};
pub(crate) use gateway::{join, parse_url};
pub use notification::Notification;
pub use signature::{signature, verify_signature};
pub use status::{STATUS_TABLE, map_status};

/// Value of `pay_payments.provider` for Midtrans payments.
pub const PROVIDER: &str = "midtrans";

/// Midtrans settings. `Debug` never prints the server key.
#[derive(Clone)]
pub struct MidtransConfig {
    /// The server key (`SB-Mid-server-…` in the sandbox).
    pub server_key: String,
}

impl MidtransConfig {
    /// From a server key.
    pub fn new(server_key: impl Into<String>) -> Self {
        Self {
            server_key: server_key.into(),
        }
    }

    /// Reads `MIDTRANS_SERVER_KEY`; `None` when unset or empty.
    pub fn from_env() -> Option<Self> {
        std::env::var("MIDTRANS_SERVER_KEY")
            .ok()
            .filter(|k| !k.trim().is_empty())
            .map(Self::new)
    }
}

impl std::fmt::Debug for MidtransConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MidtransConfig")
            .field("server_key", &"***")
            .finish()
    }
}
