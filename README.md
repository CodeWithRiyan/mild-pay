# mild-pay workspace

Payments for Indonesian apps: Midtrans and Xendit checkouts, cashier payments,
refunds, subscriptions with dunning, hooks for your app, and an audit trail of
every status change, on PostgreSQL or SQLite.

| Crate | What it is |
|---|---|
| [`crates/mild-pay`](crates/mild-pay) | the library and the `mild-pay` command (published on crates.io). Start with its [README](crates/mild-pay/README.md). |
| [`starter`](starter) | a small demo shop on mild-pay with a fake gateway; [README](starter/README.md) |

Documentation:

- [mild-pay README](crates/mild-pay/README.md): what it does, install, features, examples
- [Guide](crates/mild-pay/docs/guide.md): every feature and how to use it
- [Architecture](crates/mild-pay/docs/architecture.md): code structure, database rules, flows

## Try it

```text
cargo run -p starter
```

Open the address it prints (`http://localhost:3000`, or another port if 3000
is taken), go to **Checkout** and pay with the fake gateway.

## Developing

Requirements: Rust 1.91.1 or newer, `cargo-nextest`, and for the PostgreSQL
tests a local PostgreSQL and Redis (installed, not running; no root or docker
needed).

```text
./dev-db.sh            # start PostgreSQL and Redis in ./.dev; prints their URLs
./dev-db.sh status
./dev-db.sh stop
./ci.sh                # fmt, build, clippy, tests on SQLite and PostgreSQL, docs, examples
```

`ci.sh` tests on SQLite and PostgreSQL every time. `MILD_TEST_DATABASE_URL`
(in the environment or `.env`) chooses them:

| `MILD_TEST_DATABASE_URL` | SQLite tests use | PostgreSQL tests use |
|---|---|---|
| unset | a new in-memory database per test | `./dev-db.sh`'s `mild_pay_test`, a new schema per test |
| `sqlite:<file>` | a new file next to `<file>` per test | `./dev-db.sh`'s `mild_pay_test` |
| `postgres://…` | a new in-memory database per test | that server, a new schema per test |

Live tests against the Midtrans and Xendit sandboxes are skipped unless
`MILD_LIVE_TESTS=1`; keys come from the environment only (the tests fail if a
key is found in a project file):

```text
MILD_LIVE_TESTS=1 MIDTRANS_SERVER_KEY=SB-Mid-server-… XENDIT_SECRET_KEY=xnd_development_… \
  cargo nextest run -p mild-pay --features live,subscription
```
