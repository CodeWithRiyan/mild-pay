# Midtrans status API fixtures

Hand-written mockups of `GET /v2/{order_id}/status` responses, modelled on
the public Midtrans documentation. They are **not** captured from a real account
and contain no real keys, ids or customer data.

Tests replace `order_id` with the payment under test where needed. The base
order is `PAY-20261121-7F3K8Q` for 150000 IDR.

| file | transaction_status | maps to |
|---|---|---|
| status_settlement.json | settlement | PAID |
| status_pending.json | pending | PENDING |
| status_expire.json | expire | EXPIRED |
| status_capture_challenge.json | capture / challenge | PENDING |
| status_refund.json | refund | REFUNDED |
| status_not_found.json | (status_code 404, HTTP 200) | not found |
| refund_success.json | `POST /v2/{order_id}/refund`, approved (partial) | succeeded |
| refund_denied.json | refund refused: HTTP 200, status_code 412 | rejected |
