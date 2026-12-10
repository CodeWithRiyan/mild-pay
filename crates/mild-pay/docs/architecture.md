# mild-pay architecture

How the code and the database are organised, how a payment flows through
them, and where each guarantee is enforced. For how to *use* mild-pay, see the
[guide](guide.md).

## Repository layout

```text
mild-pay/                      workspace
├── Cargo.toml                 members: crates/*, starter
├── dev-db.sh                  local PostgreSQL + Redis in ./.dev (no root, no docker)
├── ci.sh                      fmt, build, clippy, tests on SQLite and PostgreSQL, docs, examples
├── crates/mild-pay/           the library and the `mild-pay` command
│   ├── src/                   see below
│   ├── examples/              cashier, checkout, subscription, hooks (run without accounts)
│   ├── docs/                  this file and the guide (their Rust blocks are doctests)
│   └── tests/                 integration tests; tests/live: sandbox tests (feature `live`)
└── starter/                   a demo shop: Axum + SQLite + a fake gateway (`cargo run -p starter`)
```

## Source layout

All paths below are relative to `crates/mild-pay/`.

| Path | What it does |
|---|---|
| `src/lib.rs` | crate root: module list and crate documentation |
| `src/main.rs` | the `mild-pay` command: migrate, reconcile, subscriptions, serve |
| `src/config.rs` | `AppConfig` from environment variables; builds the gateways |
| `src/db.rs` | `connect` (SQLite pragmas, in-memory handling) and `connect_from_env` |
| `src/migration/` | schema migrations, including the database triggers |
| `src/entity/` | SeaORM entities, one per `pay_*` table |
| `src/status.rs` | `PaymentStatus` and the forward-only `next_status` |
| `src/transition.rs` | the only place a payment status is written (`apply_status`) |
| `src/history.rs` | `Cause`: why a status changed |
| `src/ledger/mod.rs` | payables, cashier payments, totals, reservations, overpayment checks |
| `src/ledger/refund.rs` | gateway and cashier refunds, the refund cap, retries |
| `src/gateway.rs` | the `Gateway` trait, `Gateways`, errors and their fallback rules |
| `src/midtrans/` | Midtrans adapter (Snap, status, expire, refund), signature, amounts, status mapping |
| `src/xendit/` | Xendit adapter (invoices, expire, refund), callback token, status mapping |
| `src/testing.rs` | `InMemoryGateway` for tests and examples |
| `src/checkout.rs` | `Checkouts`: open a checkout with primary/fallback; `close` a link |
| `src/webhook.rs` | webhook routes and the shared processing (`process`) |
| `src/reconcile/mod.rs` | `Reconciler`: scheduled runs and `check_now` |
| `src/reconcile/lease.rs` | the single-row lease (one reconciler at a time) |
| `src/subscription/mod.rs` | plans, subscriptions, renewal and dunning (feature `subscription`) |
| `src/subscription/period.rs` | calendar arithmetic in local time (chrono-tz) |
| `src/hooks.rs` | the `PayHooks` trait and its events |
| `src/outbox.rs` | writing events in the caller's transaction; the delivery loop |
| `src/query.rs` | read-only queries for support and audit screens, `trace` |
| `src/redact.rs` | `scrub`: no secrets or card numbers in logs and stored errors |
| `src/reference.rs` | payment references such as `PAY-20261121-7F3K8Q` |

### How the modules depend on each other

```text
   webhook ── reconcile ── subscription ── checkout          (entry points)
        \          \             |            /
         \          \            |           /
          ├──────────┴───── transition ─────┤                 (status writes + history cause + hook event)
          │                      |          │
       gateway (trait) ◄─ midtrans, xendit, testing           (providers)
          │                      |
        ledger (payables, totals, refunds) ── outbox ── hooks
          │
   entity / migration / db                                    (storage)
```

Two rules keep it consistent:

- **One writer per fact.** A payment's status is written only by
  `transition::apply_status` (and by inserts that carry a cause); totals are
  computed only by `ledger::totals`; hook events are written only by
  `outbox::enqueue`, inside the same transaction.
- **The gateway decides, mild-pay applies.** Webhooks, reconciliation,
  `check_now` and closing a link all ask `Gateway::status` and pass the answer
  through the same forward-only update.

## Database

| Table | One row per |
|---|---|
| `pay_payments` | payment attempt (gateway checkout or cashier payment) |
| `pay_payables` | thing being paid for, with its amount due |
| `pay_refunds` | refund, full or partial |
| `pay_webhook_events` | webhook event processed (provider event id, body hash) |
| `pay_status_history` | payment status change and its cause |
| `pay_reconcile_lease` | (exactly one row) the reconciliation lease |
| `pay_reconcile_runs` | reconciliation run, scheduled or `check_now` |
| `pay_outbox` | hook event, delivered or waiting |
| `pay_plans` | subscription plan |
| `pay_subscriptions` | subscription |
| `pay_subscription_periods` | billing period (each one is a payable) |
| `pay_migrations` | applied migration (SeaORM's bookkeeping) |

Rules enforced by the database itself, on both PostgreSQL and SQLite (CHECK
constraints where possible, triggers where a rule spans rows or SQLite cannot
alter a table):

| Rule | Where |
|---|---|
| `GATEWAY` payments name a provider and no verifier; `MANUAL` ones name who checked them and no provider | CHECK on `pay_payments` |
| amounts > 0; statuses, kinds, periods from fixed lists | CHECKs |
| a cashier payment's method is `CASH`, `TRANSFER` or `EDC` | `pay_payments_manual_method_check` |
| refunds match their payment's kind, the payment is paid, and never exceed it | `pay_refunds_guard` |
| a `SUCCEEDED` refund is never changed; refunds are never deleted | `pay_refunds_final`, `pay_refunds_no_delete` |
| no payable is committed beyond its amount due (payments, open checkouts, lower `amount_due`) | `pay_payments_overpayment_guard`, `pay_payables_overpayment_guard` |
| every payment insert and status change names a cause, recorded in `pay_status_history` | `pay_status_history_write` |
| one reconciliation lease row; one live subscription per organization | CHECK `id = 1`; partial unique index |
| `plan_code` is a lowercase slug | CHECK (regex on PostgreSQL, GLOB on SQLite) |

On SQLite, timestamps may be stored in two text formats (SeaORM's and
`CURRENT_TIMESTAMP`), so every time comparison in SQL goes through
`julianday()`.

## Flows

### Checkout and webhook

```text
app                 Checkouts::open            gateway               webhook::process
 │  create_payable ──►│                          │                         │
 │  open(NewCheckout)►│ lock payable, check      │                         │
 │                    │ available, insert        │                         │
 │                    │ PENDING (cause) ─────────► create_checkout         │
 │  ◄── redirect_url ─│ store checkout_url       │                         │
 │                                               │ customer pays           │
 │                                               ├── notification ────────►│ authenticate
 │                                               │                         │ event seen? -> duplicate
 │                                               │◄──── status? ───────────│ (no transaction open)
 │                                               │───── PAID ─────────────►│ one transaction:
 │                                               │                         │  record event,
 │                                               │                         │  apply_status (WEBHOOK cause),
 │  ◄── PayHooks::on_payment_settled ── outbox ◄─┴─────────────────────────│  enqueue payment.settled
```

### Reconciliation

```text
Reconciler::run_once
  try_acquire lease (database clock) ──► taken by someone else? -> Skipped
  insert run row
  for each stale PENDING / open FAILED gateway payment (oldest first):
      renew lease (lost? stop)
      gateway.status (with a timeout shorter than the lease)
      renew lease again, apply_status (RECONCILE cause, run id)
      expired checkout the gateway no longer holds open -> EXPIRED (releases its reservation)
  finish run row, release lease
```

### Subscriptions

```text
Subscriptions::run_due(now), per live subscription, under a row lock:
  period paid, now ≥ end         -> next period + payable; ACTIVE        then: open a checkout
  paid while PAST_DUE            -> ACTIVE (event subscription.active)
  unpaid, now ≥ grace_until      -> ENDED at grace_until (event)         then: close open links
  unpaid, now ≥ next_retry_at    -> PAST_DUE, next retry                 then: close link, open a new one
  otherwise                      ->                                      then: make sure a link is open
(the decision is committed before any gateway is called)
```

### Hook delivery

```text
Outbox::deliver_due(now): for each undelivered, due event, oldest first
  earlier event of the same subject undelivered?   -> wait (order per subject)
  claim it (compare-and-set on claim_version)      -> someone else has it? skip
  call the hook on its own task, with a timeout
  ok  -> delivered_at = now (never again)
  err -> attempts + 1, next attempt after 1 s, 5 s, 30 s, 5 min, then hourly
```

## Guarantees and where they are enforced

| Guarantee | In code | In the database | Proven by |
|---|---|---|---|
| A forged or replayed notification cannot change a payment | `webhook::process` asks the gateway | unique `(provider, provider_event_id)` | `tests/webhook_midtrans.rs` |
| Status never moves backwards | `status::next_status`, `transition::apply_status` | | `src/status.rs` (property tests) |
| No overpayment | `ledger::record_manual`, `Checkouts::open` (lock + `available`) | overpayment triggers | `tests/ledger.rs`, `tests/overpayment_guard.rs` |
| A refund never exceeds the payment | `src/ledger/refund.rs` (checked when the refund is reserved) | `pay_refunds_guard` | `tests/ledger.rs` |
| Every status change has a traceable cause | `transition`, inserts carry a `Cause` | `pay_status_history_write` | `tests/audit.rs` |
| One reconciler at a time | `reconcile::lease` | conditional `UPDATE` on the lease row | `tests/reconcile.rs`, `tests/cli.rs` |
| A hook event is written with its change, delivered once | `outbox::enqueue` in the transaction; a compare-and-set claim before each delivery | unique `event_id` | `tests/hooks.rs` |
| Renewal and end on the right local day | `subscription::period` | | `tests/subscription.rs` |
| No secrets in logs or stored errors | `redact::scrub` in every error `Display` / `Debug` | | `tests/redaction.rs` |

## Testing

- `cargo nextest run -p mild-pay`: unit and integration tests on SQLite in memory.
- `MILD_TEST_DATABASE_URL=postgres://…`: the same tests on PostgreSQL (each
  test gets its own schema); a `sqlite:` file URL: each test gets its own file.
- `./ci.sh`: everything, on both databases (it starts a local PostgreSQL with
  `./dev-db.sh` unless `MILD_TEST_DATABASE_URL` points to one).
- `tests/live`: against the Midtrans and Xendit sandboxes; see the crate
  README and `tests/live/main.rs`.
