//! Payments for Indonesian SaaS: **Midtrans** and **Xendit** checkouts,
//! cashier payments (cash, transfer, card terminal), refunds, subscriptions
//! with dunning, hooks for your app and an audit trail of every status change,
//! on **PostgreSQL** or **SQLite**. Amounts are whole Rupiah (`i64`).
//!
//! mild-pay depends on no other module of your app; you call it:
//!
//! | Module | Use it to |
//! |---|---|
//! | [`db`], [`migration`] | connect and create the `pay_*` tables |
//! | [`ledger`] | register what is due (payables), record cashier payments and refunds, read totals |
//! | [`checkout`] | open a hosted payment page at the configured gateway (primary / fallback); close it |
//! | [`gateway`], [`midtrans`], [`xendit`], [`testing`] | the gateways (and an in-memory one for tests) |
//! | [`webhook`] | receive the gateways' notifications (an axum router) |
//! | [`reconcile`] | find payments whose webhook was lost; check one payment now |
//! | `subscription` | plans, renewal, dunning and ending (feature `subscription`, on by default) |
//! | [`hooks`], [`outbox`] | hear about settled / failed payments and active / ended subscriptions |
//! | [`query`], [`history`] | support and audit screens: every status change with its cause |
//! | [`config`], [`redact`], [`reference`](mod@reference), [`status`], [`transition`] | settings, log scrubbing, references, statuses |
//!
//! The `mild-pay` command (`cargo install mild-pay`) runs the migrations,
//! reconciliation, subscriptions and a webhook server.
//!
//! # Example
//!
//! ```
//! use mild_pay::ledger::{self, ManualMethod, NewPayable, PayableRef};
//! use mild_pay::migration::{Migrator, MigratorTrait};
//!
//! # #[tokio::main(flavor = "current_thread")]
//! # async fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let db = mild_pay::db::connect("sqlite::memory:").await?;
//! Migrator::up(&db, None).await?;
//!
//! let order = PayableRef::new("order", 1001);
//! ledger::create_payable(&db, NewPayable { payable: order.clone(), amount_due: 150_000, organization_id: 1, unit_id: None })
//!     .await?;
//! ledger::record_manual(&db, &order, ManualMethod::Cash, 150_000, 11).await?; // checked by staff #11
//! assert!(ledger::totals(&db, &order).await?.is_settled());
//! # Ok(())
//! # }
//! ```
//!
//! # Features
//!
//! - `subscription` (default): plans and subscriptions; pulls in `chrono-tz`.
//! - `live`: for maintainers; builds the live tests against the gateways' sandboxes.
//!
//! # Guarantees
//!
//! The gateway is the source of truth (a webhook only triggers a status check);
//! statuses only move forward; open checkouts reserve their amount and the
//! database refuses an overpayment or a refund above what was paid; every status
//! change names its cause; hook events are written with their change and
//! delivered with retries; nothing secret is logged. Where each of these is
//! enforced is described in the crate's `docs/architecture.md`; how to use
//! every part, with examples, in `docs/guide.md` (both ship with the crate and
//! are in its repository).

#![warn(missing_docs)]

pub mod checkout;
pub mod config;
pub mod db;
// Entities are declared through SeaORM's derive macros, which generate
// undocumented items (Column, ActiveModel, …); their tables are documented.
#[allow(missing_docs)]
pub mod entity;
pub mod gateway;
mod hex;
pub mod history;
pub mod hooks;
pub mod ledger;
pub mod midtrans;
#[allow(missing_docs)]
pub mod migration;
pub mod outbox;
pub mod query;
pub mod reconcile;
pub mod redact;
pub mod reference;
pub mod status;
#[cfg(feature = "subscription")]
pub mod subscription;
pub mod testing;
pub mod transition;
pub mod webhook;
pub mod xendit;

// The README and the guides are tested: every Rust block in them runs as a doctest.
#[cfg(all(doctest, feature = "subscription"))]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;

#[cfg(all(doctest, feature = "subscription"))]
#[doc = include_str!("../docs/guide.md")]
struct GuideDoctests;
