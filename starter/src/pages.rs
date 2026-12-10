//! The shop's HTML pages. Every action is a plain form POST followed by a
//! redirect (POST/redirect/GET); a pending payment's page refreshes itself
//! with `<meta http-equiv=refresh>` until the gateway's webhook arrives.

use axum::Form;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Redirect, Response};
use mild_pay::checkout::{CloseOutcome, NewCheckout};
use mild_pay::entity::payment::{self, PaymentKind, PaymentStatus};
use mild_pay::entity::{payable, refund};
use mild_pay::ledger::{self, LedgerError, ManualMethod, NewPayable, PayableRef};
use mild_pay::query::{self, PaymentFilter, TracedCause};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder, QuerySelect};
use serde::Deserialize;

use crate::AppState;
use crate::html::{badge, esc, page, page_with_head, rupiah, when};

const ORDER: &str = "order";

fn error(status: StatusCode, title: &str, message: &str) -> Response {
    (
        status,
        page(
            title,
            &format!(
                "<p class=err>{}</p><p><a href=\"/\">Back to the shop</a></p>",
                esc(message)
            ),
        ),
    )
        .into_response()
}

fn bad(message: impl std::fmt::Display) -> Response {
    error(
        StatusCode::BAD_REQUEST,
        "Could not do that",
        &message.to_string(),
    )
}

/// `150000`, `150.000`, `Rp 150,000` -> 150000 (whole Rupiah, > 0).
fn parse_amount(s: &str) -> Result<i64, String> {
    let digits: String = s
        .trim()
        .trim_start_matches("Rp")
        .chars()
        .filter(|c| !matches!(c, '.' | ',' | ' ' | '_'))
        .collect();
    match digits.parse::<i64>() {
        Ok(n) if n > 0 && digits.bytes().all(|b| b.is_ascii_digit()) => Ok(n),
        _ => Err(format!("{s:?} is not a whole Rupiah amount above 0")),
    }
}

fn parse_user(s: &str, what: &str) -> Result<i64, String> {
    match s.trim().parse::<i64>() {
        Ok(n) if n > 0 => Ok(n),
        _ => Err(format!("{what} must be a staff id (a number above 0)")),
    }
}

fn method(s: &str) -> Result<ManualMethod, String> {
    match s {
        "CASH" => Ok(ManualMethod::Cash),
        "TRANSFER" => Ok(ManualMethod::Transfer),
        "EDC" => Ok(ManualMethod::Edc),
        other => Err(format!("unknown method {other:?}")),
    }
}

/// A new order (payable) for `amount`.
async fn new_order(s: &AppState, amount: i64) -> Result<PayableRef, LedgerError> {
    loop {
        let last = payable::Entity::find()
            .filter(payable::Column::PayableType.eq(ORDER))
            .order_by_desc(payable::Column::PayableId)
            .limit(1)
            .one(&s.db)
            .await?
            .map(|p| p.payable_id)
            .unwrap_or(1000);
        let r = PayableRef::new(ORDER, last + 1);
        let new = NewPayable {
            payable: r.clone(),
            amount_due: amount,
            organization_id: 1,
            unit_id: None,
        };
        match ledger::create_payable(&s.db, new).await {
            Ok(_) => return Ok(r),
            Err(LedgerError::PayableExists(_)) => continue, // another request took the number
            Err(e) => return Err(e),
        }
    }
}

fn totals_table(t: &ledger::PayableTotals) -> String {
    format!(
        "<table class=totals><tr><th>Due</th><th>Paid</th><th>Refunded</th><th>Balance</th><th>Reserved</th><th>Available</th></tr>\
         <tr><td>{}</td><td>{}</td><td>{}</td><td><b>{}</b></td><td>{}</td><td>{}</td></tr></table>{}",
        rupiah(t.due),
        rupiah(t.paid),
        rupiah(t.refunded),
        rupiah(t.balance),
        rupiah(t.reserved),
        rupiah(t.available),
        if t.is_settled() {
            "<p class=ok>Settled.</p>"
        } else if t.reserved > 0 {
            "<p class=muted>An open payment link reserves part of the balance until it is paid or closed.</p>"
        } else {
            ""
        }
    )
}

fn payments_table(payments: &[payment::Model]) -> String {
    if payments.is_empty() {
        return "<p class=muted>No payments yet.</p>".into();
    }
    let mut rows = String::new();
    for p in payments {
        rows.push_str(&format!(
            "<tr><td><a href=\"/payments/{r}\">{r}</a></td><td><a href=\"/orders/{o}\">#{o}</a></td><td>{kind}</td><td class=num>{amount}</td><td>{st}</td><td class=muted>{at}</td></tr>",
            r = esc(&p.reference),
            o = p.payable_id,
            kind = esc(&match p.kind {
                PaymentKind::Gateway => format!("online ({})", p.provider.clone().unwrap_or_default()),
                PaymentKind::Manual => format!("cashier ({})", p.method.clone().unwrap_or_default()),
            }),
            amount = rupiah(p.amount),
            st = badge(p.status.as_str()),
            at = when(p.created_at),
        ));
    }
    format!(
        "<table><tr><th>Reference</th><th>Order</th><th>How</th><th>Amount</th><th>Status</th><th>Created</th></tr>{rows}</table>"
    )
}

// --- home ------------------------------------------------------------------------------------

pub async fn home(State(s): State<AppState>) -> Response {
    let payments = query::find_payments(
        &s.db,
        &PaymentFilter {
            limit: 15,
            ..Default::default()
        },
    )
    .await;
    let Ok(payments) = payments else {
        return bad("could not read payments");
    };
    let events: Vec<String> = s.events.lock().unwrap().iter().take(15).cloned().collect();
    let events = if events.is_empty() {
        "<p class=muted>No hook events yet.</p>".to_owned()
    } else {
        format!(
            "<ul>{}</ul>",
            events
                .iter()
                .map(|e| format!("<li><code>{}</code></li>", esc(e)))
                .collect::<String>()
        )
    };
    let body = format!(
        r#"<div class=card><p>A small shop on mild-pay. Try it:</p>
<ol><li><a href="/checkout">Checkout</a>: pay online with the <b>fake gateway</b> (primary gateway: <b>{primary}</b>).</li>
<li><a href="/cashier">Cashier</a>: take a down payment and the rest at the counter.</li>
<li><a href="/refund">Refund</a>: give part of a payment back.</li></ol></div>
<h2>Latest payments</h2>{payments}
<h2>Hook events</h2><p class=muted>What the app's <code>PayHooks</code> received (delivered from <code>pay_outbox</code>).</p>{events}"#,
        primary = esc(&s.checkouts.config().primary),
        payments = payments_table(&payments),
    );
    page("Shop", &body).into_response()
}

// --- checkout --------------------------------------------------------------------------------

pub async fn checkout_form() -> Html<String> {
    page(
        "Checkout",
        r#"<form method=post class=card>
<label>What is being bought</label><input name=description value="Subscription Pro, 1 month" required>
<label>Amount (Rupiah)</label><input name=amount value="150000" inputmode=numeric required>
<label>Customer e-mail (optional)</label><input name=email type=email>
<div><button class=primary>Pay online</button></div></form>"#,
    )
}

#[derive(Deserialize)]
pub struct CheckoutForm {
    description: String,
    amount: String,
    #[serde(default)]
    email: String,
}

pub async fn checkout_submit(State(s): State<AppState>, Form(f): Form<CheckoutForm>) -> Response {
    let amount = match parse_amount(&f.amount) {
        Ok(a) => a,
        Err(e) => return bad(e),
    };
    let order = match new_order(&s, amount).await {
        Ok(o) => o,
        Err(e) => return bad(e),
    };
    open_link(
        &s,
        order,
        amount,
        f.description,
        Some(f.email).filter(|e| !e.trim().is_empty()),
    )
    .await
}

async fn open_link(
    s: &AppState,
    order: PayableRef,
    amount: i64,
    description: String,
    email: Option<String>,
) -> Response {
    let new = NewCheckout {
        payable: order.clone(),
        amount,
        description,
        payer_email: email,
        success_url: None,
        failure_url: None,
        expires_in: std::time::Duration::from_secs(30 * 60),
        opened_by: None,
    };
    match s.checkouts.open(new).await {
        // off to the gateway's page
        Ok(opened) => Redirect::to(&opened.redirect_url).into_response(),
        Err(e) => bad(format!("order #{}: {e}", order.payable_id)),
    }
}

// --- payment status ----------------------------------------------------------------------------

pub async fn payment_page(State(s): State<AppState>, Path(reference): Path<String>) -> Response {
    let Ok(Some(p)) = query::payment_by_reference(&s.db, &reference).await else {
        return error(
            StatusCode::NOT_FOUND,
            "Payment",
            "No payment with that reference.",
        );
    };
    let order = PayableRef::new(p.payable_type.clone(), p.payable_id);
    let totals = ledger::totals(&s.db, &order).await.ok();
    let trace = query::trace(&s.db, p.id).await.unwrap_or_default();
    let events = query::webhook_events_for_payment(&s.db, p.id)
        .await
        .unwrap_or_default();
    let refunds = refund::Entity::find()
        .filter(refund::Column::PaymentId.eq(p.id))
        .order_by_asc(refund::Column::Id)
        .all(&s.db)
        .await
        .unwrap_or_default();
    let open = p.kind == PaymentKind::Gateway && p.status == PaymentStatus::Pending;

    let mut body = format!(
        "<div class=card><p style=\"font-size:18px\">{st} &nbsp; <b>{amount}</b> &nbsp; <span class=muted>{how}</span></p>\
         <p>Order <a href=\"/orders/{o}\">#{o}</a> · reference <code>{r}</code> · created {created}</p>{link}</div>",
        st = badge(p.status.as_str()),
        amount = rupiah(p.amount),
        how = esc(&match p.kind {
            PaymentKind::Gateway =>
                format!("online via {}", p.provider.clone().unwrap_or_default()),
            PaymentKind::Manual => format!(
                "cashier, {}, checked by staff #{}",
                p.method.clone().unwrap_or_default(),
                p.verified_by.unwrap_or_default()
            ),
        }),
        o = p.payable_id,
        r = esc(&p.reference),
        created = when(p.created_at),
        link = match (&p.checkout_url, open) {
            (Some(url), true) => format!(
                "<p>Waiting for the customer… <a href=\"{}\">open the payment page</a> <span class=muted>(this page refreshes itself)</span></p>",
                esc(url)
            ),
            _ => String::new(),
        },
    );
    if let Some(t) = totals {
        body.push_str(&format!(
            "<h2>Order #{} totals</h2>{}",
            p.payable_id,
            totals_table(&t)
        ));
    }

    body.push_str(
        "<h2>Status history</h2><table><tr><th>When</th><th>Change</th><th>Cause</th></tr>",
    );
    for t in &trace {
        let change = format!(
            "{} → {}",
            t.change
                .from_status
                .map(|s| s.as_str())
                .unwrap_or("created"),
            t.change.to_status.as_str()
        );
        let cause = match &t.cause {
            TracedCause::Webhook(e) => format!(
                "webhook from {} (event #{}, <code>{}</code>)",
                esc(&e.provider),
                e.id,
                esc(&e.provider_event_id)
            ),
            TracedCause::Reconcile(r) => {
                format!("reconciliation run #{} ({})", r.id, esc(&r.holder))
            }
            TracedCause::Manual { user_id } => format!("staff #{user_id}"),
            TracedCause::Subscription(sub) => format!("subscription #{}", sub.id),
            TracedCause::Checkout => "customer checkout".into(),
            TracedCause::Missing { kind, id } => format!("{kind:?} {id:?} (missing)"),
        };
        body.push_str(&format!(
            "<tr><td class=muted>{}</td><td>{}</td><td>{}</td></tr>",
            when(t.change.at),
            esc(&change),
            cause
        ));
    }
    body.push_str("</table>");

    if !events.is_empty() {
        body.push_str("<h2>Webhooks received</h2><table><tr><th>When</th><th>Provider</th><th>Event</th></tr>");
        for e in &events {
            body.push_str(&format!(
                "<tr><td class=muted>{}</td><td>{}</td><td><code>{}</code></td></tr>",
                when(e.received_at),
                esc(&e.provider),
                esc(&e.provider_event_id)
            ));
        }
        body.push_str("</table>");
    }
    if !refunds.is_empty() {
        body.push_str("<h2>Refunds</h2><table><tr><th>When</th><th>Amount</th><th>Status</th><th>By</th><th>Reason</th></tr>");
        for r in &refunds {
            body.push_str(&format!(
                "<tr><td class=muted>{}</td><td class=num>{}</td><td>{}</td><td>staff #{}</td><td>{}</td></tr>",
                when(r.created_at),
                rupiah(r.amount),
                badge(match r.status {
                    refund::RefundStatus::Pending => "PENDING",
                    refund::RefundStatus::Succeeded => "SUCCEEDED",
                    refund::RefundStatus::Failed => "FAILED",
                }),
                r.verified_by.unwrap_or_default(),
                esc(r.reason.as_deref().unwrap_or(""))
            ));
        }
        body.push_str("</table>");
    }

    body.push_str("<h2>Actions</h2><div class=card>");
    if p.kind == PaymentKind::Gateway {
        body.push_str(&format!(
            "<form method=post action=\"/payments/{r}/check\" class=inline><button>Check with the gateway now</button></form>",
            r = esc(&p.reference)
        ));
    }
    if open {
        body.push_str(&format!(
            "<form method=post action=\"/payments/{r}/close\"><label>Close this link (staff id)</label><input name=staff inputmode=numeric required> <button>Close link</button></form>",
            r = esc(&p.reference)
        ));
    }
    if p.status == PaymentStatus::Paid {
        body.push_str(&format!(
            "<p><a href=\"/refund?reference={}\">Refund part or all of it</a></p>",
            esc(&p.reference)
        ));
    }
    body.push_str("</div>");

    let head = if open {
        "<meta http-equiv=refresh content=2>"
    } else {
        ""
    };
    page_with_head(&format!("Payment {}", p.reference), head, &body).into_response()
}

pub async fn payment_check(State(s): State<AppState>, Path(reference): Path<String>) -> Response {
    let Ok(Some(p)) = query::payment_by_reference(&s.db, &reference).await else {
        return error(
            StatusCode::NOT_FOUND,
            "Payment",
            "No payment with that reference.",
        );
    };
    match s.reconciler.check_now(p.id, None).await {
        Ok(_) => Redirect::to(&format!("/payments/{reference}")).into_response(),
        Err(e) => bad(e),
    }
}

#[derive(Deserialize)]
pub struct StaffForm {
    staff: String,
}

pub async fn payment_close(
    State(s): State<AppState>,
    Path(reference): Path<String>,
    Form(f): Form<StaffForm>,
) -> Response {
    let staff = match parse_user(&f.staff, "staff") {
        Ok(u) => u,
        Err(e) => return bad(e),
    };
    let Ok(Some(p)) = query::payment_by_reference(&s.db, &reference).await else {
        return error(
            StatusCode::NOT_FOUND,
            "Payment",
            "No payment with that reference.",
        );
    };
    match s.checkouts.close(p.id, staff).await {
        Ok(CloseOutcome::Closed | CloseOutcome::Paid | CloseOutcome::NotOpen) => {
            Redirect::to(&format!("/payments/{reference}")).into_response()
        }
        Err(e) => bad(e),
    }
}

// --- orders --------------------------------------------------------------------------------------

pub async fn order_page(State(s): State<AppState>, Path(id): Path<i64>) -> Response {
    let order = PayableRef::new(ORDER, id);
    let Ok(totals) = ledger::totals(&s.db, &order).await else {
        return error(StatusCode::NOT_FOUND, "Order", "No order with that number.");
    };
    let payments = query::find_payments(
        &s.db,
        &PaymentFilter {
            payable: Some(order),
            ..Default::default()
        },
    )
    .await
    .unwrap_or_default();
    let mut body = format!(
        "{}<h2>Payments</h2>{}",
        totals_table(&totals),
        payments_table(&payments)
    );
    if totals.available > 0 {
        body.push_str(&format!(
            r#"<h2>Pay the rest</h2><div class=card>
<form method=post action="/orders/{id}/checkout"><label>Online (amount)</label><input name=amount value="{avail}" inputmode=numeric> <button class=primary>Open payment link</button></form>
<form method=post action="/cashier"><input type=hidden name=order value="{id}">
<label>At the counter (amount)</label><input name=amount value="{avail}" inputmode=numeric>
<label>Method</label><select name=method><option>CASH</option><option>TRANSFER</option><option>EDC</option></select>
<label>Checked by (staff id)</label><input name=cashier inputmode=numeric required>
<div><button>Record cashier payment</button></div></form></div>"#,
            avail = totals.available
        ));
    }
    page(&format!("Order #{id}"), &body).into_response()
}

#[derive(Deserialize)]
pub struct AmountForm {
    amount: String,
}

pub async fn order_checkout(
    State(s): State<AppState>,
    Path(id): Path<i64>,
    Form(f): Form<AmountForm>,
) -> Response {
    let amount = match parse_amount(&f.amount) {
        Ok(a) => a,
        Err(e) => return bad(e),
    };
    open_link(
        &s,
        PayableRef::new(ORDER, id),
        amount,
        format!("Order #{id}"),
        None,
    )
    .await
}

// --- cashier -------------------------------------------------------------------------------------

pub async fn cashier_page() -> Html<String> {
    page(
        "Cashier",
        r#"<div class=card><h2>New order at the counter</h2>
<form method=post action="/cashier/orders"><label>Amount due (Rupiah)</label><input name=amount value="1000000" inputmode=numeric required>
<div><button>Create order</button></div></form></div>
<div class=card><h2>Record a payment</h2><p class=muted>A down payment now and the rest later: record each one. More than what is still due is refused.</p>
<form method=post action="/cashier"><label>Order number</label><input name=order inputmode=numeric required>
<label>Amount (Rupiah)</label><input name=amount inputmode=numeric required>
<label>Method</label><select name=method><option>CASH</option><option>TRANSFER</option><option>EDC</option></select>
<label>Checked by (staff id)</label><input name=cashier inputmode=numeric required>
<div><button class=primary>Record payment</button></div></form></div>"#,
    )
}

pub async fn cashier_new_order(State(s): State<AppState>, Form(f): Form<AmountForm>) -> Response {
    let amount = match parse_amount(&f.amount) {
        Ok(a) => a,
        Err(e) => return bad(e),
    };
    match new_order(&s, amount).await {
        Ok(o) => Redirect::to(&format!("/orders/{}", o.payable_id)).into_response(),
        Err(e) => bad(e),
    }
}

#[derive(Deserialize)]
pub struct CashierForm {
    order: String,
    amount: String,
    method: String,
    cashier: String,
}

pub async fn cashier_pay(State(s): State<AppState>, Form(f): Form<CashierForm>) -> Response {
    let parsed = (|| -> Result<_, String> {
        let order: i64 = f
            .order
            .trim()
            .parse()
            .map_err(|_| "order must be a number".to_owned())?;
        Ok((
            order,
            parse_amount(&f.amount)?,
            method(&f.method)?,
            parse_user(&f.cashier, "checked by")?,
        ))
    })();
    let (order, amount, how, cashier) = match parsed {
        Ok(v) => v,
        Err(e) => return bad(e),
    };
    match ledger::record_manual(&s.db, &PayableRef::new(ORDER, order), how, amount, cashier).await {
        Ok(_) => Redirect::to(&format!("/orders/{order}")).into_response(),
        Err(e) => bad(e),
    }
}

// --- refund -------------------------------------------------------------------------------------

#[derive(Deserialize)]
pub struct RefundQuery {
    #[serde(default)]
    reference: String,
}

pub async fn refund_page(Query(q): Query<RefundQuery>) -> Html<String> {
    page(
        "Refund",
        &format!(
            r#"<form method=post class=card>
<label>Payment reference</label><input name=reference value="{r}" required>
<label>Amount to give back (Rupiah)</label><input name=amount inputmode=numeric required>
<label>Staff id</label><input name=staff inputmode=numeric required>
<label>Reason</label><input name=reason>
<label>For cashier payments: how the money goes back</label><select name=method><option>CASH</option><option>TRANSFER</option><option>EDC</option></select>
<p class=muted>Online payments are refunded through their gateway; a refund can never exceed what was paid.</p>
<div><button class=primary>Refund</button></div></form>"#,
            r = esc(&q.reference)
        ),
    )
}

#[derive(Deserialize)]
pub struct RefundForm {
    reference: String,
    amount: String,
    staff: String,
    #[serde(default)]
    reason: String,
    #[serde(default)]
    method: String,
}

pub async fn refund_submit(State(s): State<AppState>, Form(f): Form<RefundForm>) -> Response {
    let parsed = (|| -> Result<_, String> {
        Ok((parse_amount(&f.amount)?, parse_user(&f.staff, "staff")?))
    })();
    let (amount, staff) = match parsed {
        Ok(v) => v,
        Err(e) => return bad(e),
    };
    let Ok(Some(p)) = query::payment_by_reference(&s.db, f.reference.trim()).await else {
        return bad("no payment with that reference");
    };
    let done = match p.kind {
        PaymentKind::Gateway => {
            ledger::refund_gateway_payment(&s.db, &s.gateways, p.id, amount, &f.reason, staff)
                .await
                .map(|_| ())
        }
        PaymentKind::Manual => match method(&f.method) {
            Ok(m) => ledger::record_manual_refund(&s.db, p.id, m, amount, staff, &f.reason)
                .await
                .map(|_| ()),
            Err(e) => return bad(e),
        },
    };
    match done {
        Ok(()) => Redirect::to(&format!("/payments/{}", p.reference)).into_response(),
        Err(e) => bad(e),
    }
}
