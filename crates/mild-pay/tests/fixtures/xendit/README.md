# Xendit invoice fixtures

Hand-written mockups of Xendit invoice API responses and callbacks, modelled on
the public Xendit documentation. They are **not** captured from a real account
and contain no real keys, ids or customer data.

Base invoice: id `6745a1b2c3d4e5f601234567`, external_id `PAY-20261121-7F3K8Q`,
150000 IDR. Tests replace `external_id`/`id` where needed.

| file | what |
|---|---|
| invoice_created.json | `POST /v2/invoices` response (status PENDING, `invoice_url`) |
| invoice_paid.json | `GET /v2/invoices/{id}`, status PAID |
| invoice_settled.json | status SETTLED |
| invoice_expired.json | status EXPIRED |
| invoice_not_found.json | 404 body |
| callback_paid.json | invoice callback body for a paid invoice |
| refund_succeeded.json | `POST /refunds`, SUCCEEDED |
| refund_pending.json | `POST /refunds`, PENDING |
| refund_failed.json | `POST /refunds`, FAILED |
