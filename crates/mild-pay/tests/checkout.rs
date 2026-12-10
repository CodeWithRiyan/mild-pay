//! The same checkout opens at Midtrans or Xendit depending only on
//! configuration (gateway.primary / gateway.fallback), with the real adapters
//! talking HTTP to fixture-backed mock servers.

mod common;

use std::time::Duration;

use common::test_db;
use mild_pay::checkout::{CheckoutError, Checkouts, NewCheckout};
use mild_pay::config::AppConfig;
use mild_pay::entity::payment::{self, PaymentKind, PaymentStatus};
use mild_pay::gateway::GatewayError;
use mild_pay::ledger::{self, LedgerError, NewPayable, PayableRef};
use mild_pay::webhook::{WebhookState, router};
use sea_orm::{DatabaseConnection, EntityTrait};
use serde_json::Value;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const UNREACHABLE: &str = "http://127.0.0.1:9";
const XENDIT_TOKEN: &str = "xnd-callback-TEST_ONLY_TOKEN";

/// Midtrans Snap: answers every checkout with a token derived from the order id.
async fn midtrans_server() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/snap/v1/transactions"))
        .respond_with(|req: &Request| {
            let body: Value = serde_json::from_slice(&req.body).unwrap();
            let order = body["transaction_details"]["order_id"].as_str().unwrap();
            let reply = serde_json::json!({
                "token": format!("snap-{order}"),
                "redirect_url": format!("https://app.sandbox.midtrans.com/snap/v4/redirection/snap-{order}"),
            });
            ResponseTemplate::new(201).set_body_raw(reply.to_string(), "application/json")
        })
        .mount(&server)
        .await;
    // status API: no transaction yet (the customer has not picked a method)
    Mock::given(method("GET"))
        .and(wiremock::matchers::path_regex(r"^/v2/[^/]+/status$"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"{"status_code":"404","status_message":"Transaction doesn't exist."}"#,
            "application/json",
        ))
        .mount(&server)
        .await;
    // expire API: closes it
    Mock::given(method("POST"))
        .and(wiremock::matchers::path_regex(r"^/v2/[^/]+/expire$"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"{"status_code":"407","status_message":"Success, transaction is expired"}"#,
            "application/json",
        ))
        .mount(&server)
        .await;
    server
}

/// Xendit: answers invoice creation with the fixture, echoing external_id.
async fn xendit_server() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v2/invoices"))
        .respond_with(|req: &Request| {
            let body: Value = serde_json::from_slice(&req.body).unwrap();
            let mut inv: Value =
                serde_json::from_str(include_str!("fixtures/xendit/invoice_created.json")).unwrap();
            let ext = body["external_id"].as_str().unwrap();
            inv["external_id"] = ext.into();
            inv["id"] = format!("inv-{ext}").into();
            inv["invoice_url"] = format!("https://checkout-staging.xendit.co/web/inv-{ext}").into();
            inv["amount"] = body["amount"].clone();
            ResponseTemplate::new(200).set_body_raw(inv.to_string(), "application/json")
        })
        .mount(&server)
        .await;
    server
}

/// A server that fails every request with `status`.
async fn failing_server(status: u16) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(wiremock::matchers::any())
        .respond_with(ResponseTemplate::new(status).set_body_raw(
            format!(r#"{{"error_code":"E{status}","message":"status {status}"}}"#),
            "application/json",
        ))
        .mount(&server)
        .await;
    server
}

/// Configuration exactly as the binary reads it from the environment.
fn config(
    primary: &str,
    fallback: Option<&str>,
    midtrans_url: &str,
    xendit_url: &str,
) -> AppConfig {
    let vars = [
        ("MIDTRANS_SERVER_KEY", "SB-Mid-server-TEST_ONLY_KEY"),
        ("MIDTRANS_API_URL", midtrans_url),
        ("MIDTRANS_SNAP_URL", midtrans_url),
        ("XENDIT_SECRET_KEY", "xnd_development_TEST_ONLY_KEY"),
        ("XENDIT_CALLBACK_TOKEN", XENDIT_TOKEN),
        ("XENDIT_API_URL", xendit_url),
        ("GATEWAY_PRIMARY", primary),
        ("GATEWAY_FALLBACK", fallback.unwrap_or("")),
    ];
    AppConfig::from_lookup(|k| {
        vars.iter()
            .find(|(n, _)| *n == k)
            .map(|(_, v)| v.to_string())
    })
    .unwrap()
}

fn checkouts(db: &DatabaseConnection, cfg: &AppConfig) -> Checkouts {
    Checkouts::new(
        db.clone(),
        cfg.gateways().unwrap(),
        cfg.gateway.clone().unwrap(),
    )
    .unwrap()
}

/// Registers a payable of 150000 (unique id per call).
async fn payable(db: &DatabaseConnection) -> PayableRef {
    use std::sync::atomic::{AtomicI64, Ordering};
    static NEXT: AtomicI64 = AtomicI64::new(0);
    let base = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_micros() as i64;
    let r = PayableRef::new("subscription", base + NEXT.fetch_add(1, Ordering::Relaxed));
    ledger::create_payable(
        db,
        NewPayable {
            payable: r.clone(),
            amount_due: 150_000,
            organization_id: 7,
            unit_id: Some(3),
        },
    )
    .await
    .unwrap();
    r
}

/// The one checkout the app asks for, whatever the gateway.
fn the_checkout(payable: &PayableRef) -> NewCheckout {
    NewCheckout {
        payable: payable.clone(),
        amount: 150_000,
        description: "Subscription Pro, 1 month".into(),
        payer_email: Some("owner@example.test".into()),
        success_url: Some("https://mild.test/paid".into()),
        failure_url: Some("https://mild.test/failed".into()),
        expires_in: Duration::from_secs(30 * 60),
        opened_by: None,
    }
}

async fn requests(server: &MockServer) -> usize {
    server.received_requests().await.unwrap().len()
}

async fn reload(db: &DatabaseConnection, p: &payment::Model) -> payment::Model {
    payment::Entity::find_by_id(p.id)
        .one(db)
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn same_checkout_opens_at_either_gateway_by_configuration() {
    let db = test_db().await;
    let bill = payable(&db).await;
    let (midtrans, xendit) = (midtrans_server().await, xendit_server().await);

    // gateway.primary = midtrans
    let cfg = config("midtrans", None, &midtrans.uri(), &xendit.uri());
    let at_midtrans = checkouts(&db, &cfg)
        .open(the_checkout(&bill))
        .await
        .unwrap();

    // the open Midtrans checkout reserves the whole bill: nothing else can be charged
    let cfg_x = config("xendit", None, &midtrans.uri(), &xendit.uri());
    let err = checkouts(&db, &cfg_x)
        .open(the_checkout(&bill))
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            CheckoutError::Ledger(LedgerError::Overpayment { available: 0, .. })
        ),
        "{err}"
    );

    // close it (Midtrans /expire), then the same bill opens at Xendit by configuration
    let closed = checkouts(&db, &cfg)
        .close(at_midtrans.payment.id, 1)
        .await
        .unwrap();
    assert_eq!(closed, mild_pay::checkout::CloseOutcome::Closed);
    assert_eq!(
        reload(&db, &at_midtrans.payment).await.status,
        PaymentStatus::Expired
    );

    // gateway.primary = xendit: same request, nothing else changed
    let cfg = cfg_x;
    let at_xendit = checkouts(&db, &cfg)
        .open(the_checkout(&bill))
        .await
        .unwrap();

    assert_eq!(requests(&xendit).await, 1);

    for (opened, provider, url_prefix, provider_ref_prefix) in [
        (
            &at_midtrans,
            "midtrans",
            "https://app.sandbox.midtrans.com/snap/",
            "snap-",
        ),
        (
            &at_xendit,
            "xendit",
            "https://checkout-staging.xendit.co/web/",
            "inv-",
        ),
    ] {
        let p = &opened.payment;
        assert!(
            opened.redirect_url.starts_with(url_prefix),
            "{provider}: {}",
            opened.redirect_url
        );
        assert!(!opened.used_fallback);
        assert_eq!(p.provider.as_deref(), Some(provider));
        assert_eq!(p.kind, PaymentKind::Gateway);
        assert_eq!(p.status, PaymentStatus::Pending);
        assert_eq!(
            p.checkout_url.as_deref(),
            Some(opened.redirect_url.as_str())
        );
        assert_eq!(
            p.provider_reference.as_deref(),
            Some(format!("{provider_ref_prefix}{}", p.reference).as_str())
        );
        assert!(mild_pay::reference::is_valid(&p.reference));
        assert_eq!(
            (
                p.amount,
                p.payable_type.as_str(),
                p.payable_id,
                p.organization_id,
                p.unit_id
            ),
            (150_000, "subscription", bill.payable_id, 7, Some(3))
        );
        assert!(p.expires_at.is_some());
        // stored as returned, except the Midtrans one, which was closed since
        let stored = reload(&db, p).await;
        let expected_status = if provider == "midtrans" {
            PaymentStatus::Expired
        } else {
            PaymentStatus::Pending
        };
        assert_eq!(stored.status, expected_status, "{provider}");
        assert_eq!(
            (stored.reference.as_str(), stored.checkout_url.as_deref()),
            (p.reference.as_str(), p.checkout_url.as_deref())
        );
    }

    // both gateways were asked for the same thing
    let snap_req = midtrans
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.url.path() == "/snap/v1/transactions")
        .unwrap();
    let snap: Value = serde_json::from_slice(&snap_req.body).unwrap();
    let inv: Value =
        serde_json::from_slice(&xendit.received_requests().await.unwrap()[0].body).unwrap();
    assert_eq!(
        snap["transaction_details"]["order_id"],
        at_midtrans.payment.reference.as_str()
    );
    assert_eq!(inv["external_id"], at_xendit.payment.reference.as_str());
    assert_eq!(snap["transaction_details"]["gross_amount"], inv["amount"]);
    assert_eq!(snap["customer_details"]["email"], inv["payer_email"]);
    assert_eq!(snap["callbacks"]["finish"], inv["success_redirect_url"]);
}

#[tokio::test]
async fn falls_back_on_connection_errors_and_5xx() {
    let db = test_db().await;
    let midtrans = midtrans_server().await;
    for status in [500, 502, 503, 504] {
        let xendit = failing_server(status).await;
        let cfg = config("xendit", Some("midtrans"), &midtrans.uri(), &xendit.uri());
        let opened = checkouts(&db, &cfg)
            .open(the_checkout(&payable(&db).await))
            .await
            .unwrap();
        assert!(opened.used_fallback, "{status}");
        assert_eq!(
            opened.payment.provider.as_deref(),
            Some("midtrans"),
            "{status}"
        );
        assert_eq!(requests(&xendit).await, 1, "primary tried once");
    }

    // primary unreachable
    let cfg = config("xendit", Some("midtrans"), &midtrans.uri(), UNREACHABLE);
    let opened = checkouts(&db, &cfg)
        .open(the_checkout(&payable(&db).await))
        .await
        .unwrap();
    assert!(opened.used_fallback);
    assert_eq!(opened.payment.provider.as_deref(), Some("midtrans"));

    // and the other way round
    let xendit = xendit_server().await;
    let cfg = config("midtrans", Some("xendit"), UNREACHABLE, &xendit.uri());
    let opened = checkouts(&db, &cfg)
        .open(the_checkout(&payable(&db).await))
        .await
        .unwrap();
    assert!(opened.used_fallback);
    assert_eq!(opened.payment.provider.as_deref(), Some("xendit"));
    assert!(
        opened
            .redirect_url
            .starts_with("https://checkout-staging.xendit.co/")
    );
}

#[tokio::test]
async fn never_falls_back_on_4xx() {
    let db = test_db().await;
    let bill = payable(&db).await;
    let midtrans = midtrans_server().await;
    for status in [400, 401, 403, 404, 409, 422, 429] {
        let xendit = failing_server(status).await;
        let cfg = config("xendit", Some("midtrans"), &midtrans.uri(), &xendit.uri());
        let err = checkouts(&db, &cfg)
            .open(the_checkout(&bill))
            .await
            .unwrap_err();
        let CheckoutError::Gateway {
            provider,
            error,
            payment_id,
        } = err
        else {
            panic!("{status}: {err}")
        };
        assert_eq!(provider, "xendit");
        assert!(
            matches!(error, GatewayError::Http { status: s, .. } if s == status),
            "{error:?}"
        );
        let p = payment::Entity::find_by_id(payment_id)
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(p.status, PaymentStatus::Failed, "{status}: payment closed");
    }
    assert_eq!(
        requests(&midtrans).await,
        0,
        "fallback never called for a 4xx"
    );
}

#[tokio::test]
async fn failure_without_fallback_or_of_both_gateways_fails_the_payment() {
    let db = test_db().await;
    let bill = payable(&db).await;

    // no fallback configured
    let cfg = config("xendit", None, UNREACHABLE, UNREACHABLE);
    let err = checkouts(&db, &cfg)
        .open(the_checkout(&bill))
        .await
        .unwrap_err();
    let CheckoutError::Gateway {
        provider,
        error,
        payment_id,
    } = err
    else {
        panic!("{err}")
    };
    assert_eq!(provider, "xendit");
    assert!(matches!(error, GatewayError::Transport(_)));
    let p = payment::Entity::find_by_id(payment_id)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((p.status, p.checkout_url), (PaymentStatus::Failed, None));

    // both down: the fallback's error is reported
    let midtrans = failing_server(503).await;
    let cfg = config("xendit", Some("midtrans"), &midtrans.uri(), UNREACHABLE);
    let err = checkouts(&db, &cfg)
        .open(the_checkout(&bill))
        .await
        .unwrap_err();
    let CheckoutError::Gateway {
        provider,
        error,
        payment_id,
    } = err
    else {
        panic!("{err}")
    };
    assert_eq!(provider, "midtrans");
    assert!(
        matches!(error, GatewayError::Http { status: 503, .. }),
        "{error:?}"
    );
    let p = payment::Entity::find_by_id(payment_id)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(p.status, PaymentStatus::Failed);

    // invalid amount: nothing is created or sent
    let cfg = config("midtrans", None, &midtrans.uri(), UNREACHABLE);
    let before = requests(&midtrans).await;
    let err = checkouts(&db, &cfg)
        .open(NewCheckout {
            amount: 0,
            ..the_checkout(&bill)
        })
        .await
        .unwrap_err();
    assert!(matches!(err, CheckoutError::InvalidAmount(0)));
    assert_eq!(requests(&midtrans).await, before);
}

/// After opening at Xendit, the payment is settled by Xendit's callback,
/// confirmed through GET /v2/invoices/{provider_reference}.
#[tokio::test]
async fn checkout_opened_at_xendit_is_settled_by_its_callback() {
    let db = test_db().await;
    let bill = payable(&db).await;
    let xendit = xendit_server().await;
    let cfg = config("xendit", None, UNREACHABLE, &xendit.uri());
    let opened = checkouts(&db, &cfg)
        .open(the_checkout(&bill))
        .await
        .unwrap();
    let p = opened.payment;
    let invoice_id = p.provider_reference.clone().unwrap();

    let mut paid: Value =
        serde_json::from_str(include_str!("fixtures/xendit/invoice_paid.json")).unwrap();
    paid["id"] = invoice_id.clone().into();
    paid["external_id"] = p.reference.clone().into();
    Mock::given(method("GET"))
        .and(path(format!("/v2/invoices/{invoice_id}")))
        .respond_with(ResponseTemplate::new(200).set_body_raw(paid.to_string(), "application/json"))
        .expect(1)
        .mount(&xendit)
        .await;

    let app = router(WebhookState {
        db: db.clone(),
        gateways: cfg.gateways().unwrap(),
        midtrans: cfg.midtrans.as_ref().map(|m| m.config.clone()),
        xendit: cfg.xendit.as_ref().map(|x| x.config.clone()),
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/webhooks/xendit", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let mut cb: Value =
        serde_json::from_str(include_str!("fixtures/xendit/callback_paid.json")).unwrap();
    cb["id"] = invoice_id.into();
    cb["external_id"] = p.reference.clone().into();
    let res = reqwest::Client::new()
        .post(&url)
        .header("x-callback-token", XENDIT_TOKEN)
        .header("content-type", "application/json")
        .body(cb.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(res.status().as_u16(), 200);
    assert_eq!(reload(&db, &p).await.status, PaymentStatus::Paid);
}

#[tokio::test]
async fn checkout_is_limited_to_the_payable_balance() {
    let db = test_db().await;
    let bill = payable(&db).await;
    let midtrans = midtrans_server().await;
    let cfg = config("midtrans", None, &midtrans.uri(), UNREACHABLE);

    let err = checkouts(&db, &cfg)
        .open(NewCheckout {
            amount: 150_001,
            ..the_checkout(&bill)
        })
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            CheckoutError::Ledger(LedgerError::Overpayment {
                amount: 150_001,
                available: 150_000
            })
        ),
        "{err}"
    );

    // a down payment by the cashier lowers what can still be charged online
    ledger::record_manual(&db, &bill, ledger::ManualMethod::Cash, 50_000, 9)
        .await
        .unwrap();
    let err = checkouts(&db, &cfg)
        .open(the_checkout(&bill))
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            CheckoutError::Ledger(LedgerError::Overpayment {
                available: 100_000,
                ..
            })
        ),
        "{err}"
    );
    let rest = checkouts(&db, &cfg)
        .open(NewCheckout {
            amount: 100_000,
            ..the_checkout(&bill)
        })
        .await
        .unwrap();
    assert_eq!(rest.payment.amount, 100_000);

    let unknown = PayableRef::new("subscription", -1);
    let err = checkouts(&db, &cfg)
        .open(the_checkout(&unknown))
        .await
        .unwrap_err();
    assert!(
        matches!(err, CheckoutError::Ledger(LedgerError::UnknownPayable(_))),
        "{err}"
    );
    assert_eq!(
        requests(&midtrans).await,
        1,
        "only the valid checkout reached the gateway"
    );
}
