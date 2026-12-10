//! Live tests against the Midtrans and Xendit **sandboxes**.
//!
//! ```text
//! export MILD_LIVE_TESTS=1
//! export MIDTRANS_SERVER_KEY=SB-Mid-server-…      # sandbox key, from your shell or secret store
//! export XENDIT_SECRET_KEY=xnd_development_…
//! cargo nextest run -p mild-pay --features live                 # gateways
//! cargo nextest run -p mild-pay --features live,subscription    # + subscriptions
//! ```
//!
//! - Without `MILD_LIVE_TESTS=1` every test returns at once (skipped).
//! - With it, a missing key is a failure, not a skip: passing means tested.
//! - Keys come from the environment only: a key that also appears in a file
//!   of the project (e.g. `.env`) fails the run, and production keys are refused.
//! - Hosts are the real sandboxes; `MIDTRANS_API_URL`, `MIDTRANS_SNAP_URL` and
//!   `XENDIT_API_URL` may point elsewhere (e.g. a proxy).
//!
//! Nothing here prints keys, signatures or account numbers.

#[path = "../common/mod.rs"]
#[allow(unused_imports)]
mod common;

mod env;
mod midtrans;
#[cfg(feature = "subscription")]
mod subscription;
mod xendit;
