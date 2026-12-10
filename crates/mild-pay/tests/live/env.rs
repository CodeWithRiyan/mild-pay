//! Live-test switches and sandbox credentials, from the environment only.

use std::path::{Path, PathBuf};

use chrono::Utc;
use mild_pay::entity::payment::{self, PaymentKind, PaymentStatus};
use mild_pay::midtrans::{self, MidtransConfig, MidtransGateway};
use mild_pay::xendit::{self, XenditConfig, XenditGateway};

/// `true` when `MILD_LIVE_TESTS=1`.
pub fn enabled() -> bool {
    std::env::var("MILD_LIVE_TESTS").as_deref() == Ok("1")
}

/// Returns from the test unless live tests are switched on.
macro_rules! live_or_skip {
    () => {
        if !crate::env::enabled() {
            eprintln!(
                "skipped: live test (set MILD_LIVE_TESTS=1 and sandbox keys in the environment)"
            );
            return;
        }
    };
}
pub(crate) use live_or_skip;

fn project_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("workspace root")
}

/// Fails if `value` is written in any file of the project: keys belong in the
/// environment (shell, CI secret store), never in a file next to the code.
fn not_in_project_files(name: &str, value: &str) {
    fn walk(dir: &Path, value: &str, found: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for e in entries.flatten() {
            let path = e.path();
            let file_name = e.file_name();
            let n = file_name.to_string_lossy();
            if path.is_dir() {
                if !matches!(n.as_ref(), "target" | ".git" | ".dev" | "node_modules") {
                    walk(&path, value, found);
                }
            } else if e.metadata().map(|m| m.len() < 2_000_000).unwrap_or(false)
                && std::fs::read(&path)
                    .is_ok_and(|bytes| bytes.windows(value.len()).any(|w| w == value.as_bytes()))
            {
                found.push(path);
            }
        }
    }
    let mut found = Vec::new();
    walk(&project_root(), value, &mut found);
    assert!(
        found.is_empty(),
        "{name} is written in {found:?}: keep sandbox keys in the environment only, never in a project file"
    );
}

fn key(name: &str, sandbox_prefix: &str) -> String {
    let value = std::env::var(name)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| panic!("MILD_LIVE_TESTS=1 but {name} is not set: export your sandbox key in the environment"));
    assert!(
        value.starts_with(sandbox_prefix),
        "{name} is not a sandbox key (expected it to start with {sandbox_prefix}); live tests never use production keys"
    );
    not_in_project_files(name, &value);
    value
}

fn url(name: &str, default: &str) -> String {
    std::env::var(name)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| default.to_owned())
}

pub fn midtrans_config() -> MidtransConfig {
    MidtransConfig::new(key("MIDTRANS_SERVER_KEY", "SB-Mid-server-"))
}

pub fn midtrans_api_url() -> String {
    url("MIDTRANS_API_URL", midtrans::SANDBOX_URL)
}

/// The Midtrans adapter on the sandbox, with the key from the environment.
pub fn midtrans() -> MidtransGateway {
    midtrans_with(&midtrans_config())
}

pub fn midtrans_with(config: &MidtransConfig) -> MidtransGateway {
    MidtransGateway::new(
        config,
        &midtrans_api_url(),
        &url("MIDTRANS_SNAP_URL", midtrans::SANDBOX_SNAP_URL),
    )
    .unwrap()
}

pub fn xendit_config() -> XenditConfig {
    // the callback token is not needed to call the API
    XenditConfig::new(key("XENDIT_SECRET_KEY", "xnd_development_"), "unused")
}

/// The Xendit adapter in test mode, with the key from the environment.
pub fn xendit() -> XenditGateway {
    xendit_with(&xendit_config())
}

pub fn xendit_with(config: &XenditConfig) -> XenditGateway {
    XenditGateway::new(config, &url("XENDIT_API_URL", xendit::API_URL)).unwrap()
}

/// An unsaved payment row for the adapters (they only read it).
pub fn payment(
    reference: &str,
    provider: &str,
    amount: i64,
    provider_reference: Option<String>,
) -> payment::Model {
    let now = Utc::now();
    payment::Model {
        id: 1,
        reference: reference.to_owned(),
        payable_type: "live-test".into(),
        payable_id: 1,
        kind: PaymentKind::Gateway,
        provider: Some(provider.to_owned()),
        method: None,
        amount,
        status: PaymentStatus::Pending,
        expires_at: None,
        verified_by: None,
        organization_id: 1,
        unit_id: None,
        created_at: now,
        updated_at: now,
        provider_reference,
        checkout_url: None,
        status_cause_kind: None,
        status_cause_id: None,
    }
}

/// A fresh reference, marked as a live test.
pub fn reference() -> String {
    mild_pay::reference::generate()
}
