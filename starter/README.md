# starter

A small shop on [mild-pay](../crates/mild-pay/README.md), to see it work end to
end: Axum, SQLite, plain HTML pages (no JavaScript, no build step) and a
`FakeGateway` that shows a local "pay" page and sends a signed webhook back.

```text
cargo run -p starter
```

It prints the address to open, `http://localhost:3000` unless that port is
taken. Its database is `starter.db` in the folder you start it from.

## Pages

| Page | What you can do |
|---|---|
| `/` | latest payments and the hook events the shop received |
| `/checkout` | pay online: you are sent to the fake gateway, where you pay, decline or cancel |
| `/payments/{reference}` | status, order totals, status history with causes, webhooks, refunds; check with the gateway now; close an open link |
| `/orders/{id}` | an order's totals and payments; pay the rest online or at the counter |
| `/cashier` | create an order at the counter; record a cash, transfer or card-terminal payment |
| `/refund` | refund part or all of a payment (through its gateway, or in cash) |

## The fake gateway

`src/fake.rs` implements mild-pay's `Gateway` trait. A checkout is a page at
`/fake-gateway/pay/{token}` with three buttons. Pressing one changes the fake
gateway's own status and sends a webhook to `/webhooks/fake`, signed with
HMAC-SHA256 in the `x-fake-signature` header (a random key per run, checked in
constant time). mild-pay then asks the fake gateway for the status, as it does
with Midtrans and Xendit. Its sessions live in memory: restart the starter and
open payment pages are gone.

## Settings

All optional, from the environment (never from a file):

| Variable | Default |
|---|---|
| `STARTER_DATABASE_URL` | `sqlite://starter.db?mode=rwc` |
| `STARTER_PORT` | `3000`, or a free port if it is taken |
| `GATEWAY_PRIMARY` | `fake`; `midtrans` or `xendit` if their sandbox keys are set |
| `MIDTRANS_SERVER_KEY`, `XENDIT_SECRET_KEY` + `XENDIT_CALLBACK_TOKEN` | add the real sandbox gateways |

It is a demo: there is no login, and staff ids are typed into the forms.

## Tests

```text
cargo nextest run -p starter
```

They start the shop on a free port with an in-memory database and use only
its HTML forms: checkout, pay, decline, cancel, cashier payments, refunds,
closing a link, forged webhooks.
