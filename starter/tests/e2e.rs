//! The starter end to end, through its HTML forms only (as a browser without
//! JavaScript would): checkout, the fake gateway's pay page, its signed
//! webhook, the payment status page, cashier entry and refunds.

use std::time::Duration;

use starter::{Config, build, router, spawn_background};

struct Shop {
    url: String,
    http: reqwest::Client,
    state: starter::AppState,
}

async fn start() -> Shop {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let config = Config {
        database_url: "sqlite::memory:".into(),
        public_url: format!("http://127.0.0.1:{port}"),
        internal_url: format!("http://127.0.0.1:{port}"),
        primary: "fake".into(),
    };
    let state = build(&config).await.unwrap();
    let (_stop, stopped) = tokio::sync::watch::channel(false);
    std::mem::forget(_stop); // keep the background loops running for the test
    spawn_background(&state, stopped);
    let app = router(state.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Shop {
        url: config.public_url,
        http: reqwest::Client::new(),
        state,
    }
}

/// Page text without tags, whitespace collapsed.
fn text(html: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    for c in html.chars() {
        match c {
            '<' => in_tag = true,
            '>' => {
                in_tag = false;
                out.push(' ');
            }
            c if !in_tag => out.push(c),
            _ => {}
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

impl Shop {
    async fn get(&self, path: &str) -> (u16, String) {
        let res = self
            .http
            .get(format!("{}{path}", self.url))
            .send()
            .await
            .unwrap();
        (res.status().as_u16(), res.text().await.unwrap())
    }

    /// Submits a form; redirects are followed. Returns (final url, status, html).
    async fn post(&self, url_or_path: &str, form: &[(&str, &str)]) -> (String, u16, String) {
        let url = if url_or_path.starts_with("http") {
            url_or_path.to_owned()
        } else {
            format!("{}{url_or_path}", self.url)
        };
        let res = self.http.post(url).form(form).send().await.unwrap();
        let final_url = res.url().to_string();
        let status = res.status().as_u16();
        (final_url, status, res.text().await.unwrap())
    }

    /// Checkout -> the fake gateway's page.
    async fn checkout(&self, amount: &str) -> String {
        let (pay_page, status, html) = self
            .post(
                "/checkout",
                &[
                    ("description", "Subscription Pro, 1 month"),
                    ("amount", amount),
                ],
            )
            .await;
        assert_eq!(status, 200, "{html}");
        assert!(pay_page.contains("/fake-gateway/pay/"), "{pay_page}");
        assert!(text(&html).contains("FAKE GATEWAY"), "{html}");
        pay_page
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pay_online_with_the_fake_gateway() {
    let shop = start().await;
    let (code, home) = shop.get("/").await;
    assert_eq!(code, 200);
    assert!(text(&home).contains("primary gateway: fake"));

    let pay_page = shop.checkout("150.000").await;
    let (_, _, pay_html) = (
        String::new(),
        0,
        shop.http
            .get(&pay_page)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap(),
    );
    assert!(text(&pay_html).contains("Pay Rp 150.000"), "{pay_html}");

    // the customer pays; the gateway sends its signed webhook and returns to the shop
    let (status_url, code, html) = shop.post(&pay_page, &[("action", "pay")]).await;
    assert_eq!(code, 200);
    assert!(status_url.contains("/payments/PAY-"), "{status_url}");
    let page = text(&html);
    assert!(page.contains("PAID"), "{page}");
    assert!(
        page.contains("created → PENDING customer checkout"),
        "{page}"
    );
    assert!(page.contains("PENDING → PAID webhook from fake"), "{page}");
    assert!(page.contains("Settled."), "{page}");
    assert!(
        !html.contains("http-equiv=refresh"),
        "a settled page does not refresh"
    );

    // the page cannot be paid twice
    let (_, code, _) = shop.post(&pay_page, &[("action", "pay")]).await;
    assert_eq!(code, 409);

    // the app's hook heard about it (outbox delivery runs every second)
    let mut seen = false;
    for _ in 0..50 {
        if text(&shop.get("/").await.1).contains("payment.settled PAY-") {
            seen = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(seen, "hook event shown on the home page");

    // "check with the gateway now" runs a one-payment reconciliation
    let reference = status_url.rsplit('/').next().unwrap().to_owned();
    let (_, code, html) = shop
        .post(&format!("/payments/{reference}/check"), &[])
        .await;
    assert_eq!(code, 200);
    assert!(text(&html).contains("PAID"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn declined_and_cancelled_payments() {
    let shop = start().await;
    let pay_page = shop.checkout("50000").await;
    let (_, _, html) = shop.post(&pay_page, &[("action", "decline")]).await;
    assert!(
        text(&html).contains("PENDING → FAILED webhook from fake"),
        "{}",
        text(&html)
    );

    let pay_page = shop.checkout("50000").await;
    let (_, _, html) = shop.post(&pay_page, &[("action", "cancel")]).await;
    assert!(
        text(&html).contains("PENDING → EXPIRED webhook from fake"),
        "{}",
        text(&html)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn down_payment_and_final_payment_at_the_counter() {
    let shop = start().await;
    let (order_url, _, html) = shop
        .post("/cashier/orders", &[("amount", "1.000.000")])
        .await;
    assert!(text(&html).contains("Rp 1.000.000"));
    let order: String = order_url.rsplit('/').next().unwrap().into();

    let pay = |amount: &'static str| {
        let order = order.clone();
        let shop = &shop;
        async move {
            shop.post(
                "/cashier",
                &[
                    ("order", &order),
                    ("amount", amount),
                    ("method", "CASH"),
                    ("cashier", "11"),
                ],
            )
            .await
        }
    };
    let (_, code, html) = pay("300000").await;
    assert_eq!(code, 200);
    assert!(
        text(&html).contains("Rp 1.000.000 Rp 300.000 Rp 0 Rp 700.000"),
        "{}",
        text(&html)
    );
    // more than what is still due is refused
    let (_, code, html) = pay("700001").await;
    assert_eq!(code, 400);
    assert!(
        text(&html).contains("exceeds the 700000 still available"),
        "{}",
        text(&html)
    );
    let (_, _, html) = pay("700000").await;
    assert!(text(&html).contains("Settled."), "{}", text(&html));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn partial_refund_of_an_online_payment() {
    let shop = start().await;
    let pay_page = shop.checkout("150000").await;
    let (status_url, _, _) = shop.post(&pay_page, &[("action", "pay")]).await;
    let reference = status_url.rsplit('/').next().unwrap().to_owned();

    let (_, code, html) = shop
        .post(
            "/refund",
            &[
                ("reference", &reference),
                ("amount", "50000"),
                ("staff", "7"),
                ("reason", "one item back"),
            ],
        )
        .await;
    assert_eq!(code, 200);
    let page = text(&html);
    assert!(
        page.contains("Rp 150.000 Rp 150.000 Rp 50.000 Rp 50.000"),
        "{page}"
    );
    assert!(
        page.contains("Rp 50.000 SUCCEEDED staff #7 one item back"),
        "{page}"
    );

    // never more than what was paid
    let (_, code, html) = shop
        .post(
            "/refund",
            &[
                ("reference", &reference),
                ("amount", "100001"),
                ("staff", "7"),
                ("reason", ""),
            ],
        )
        .await;
    assert_eq!(code, 400);
    assert!(
        text(&html).contains("exceeds the 100000 still refundable"),
        "{}",
        text(&html)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_open_link_blocks_the_counter_until_a_cashier_closes_it() {
    let shop = start().await;
    let pay_page = shop.checkout("200000").await;
    let reference = {
        let html = shop
            .http
            .get(&pay_page)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        let t = text(&html);
        t.split("order ")
            .nth(1)
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
            .to_owned()
    };
    let (_, _, status_html) = (0, 0, shop.get(&format!("/payments/{reference}")).await.1);
    assert!(
        status_html.contains("http-equiv=refresh"),
        "pending: refreshes itself"
    );
    let order = text(&status_html)
        .split("Order #")
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .to_owned();

    let (_, code, html) = shop
        .post(
            "/cashier",
            &[
                ("order", &order),
                ("amount", "200000"),
                ("method", "EDC"),
                ("cashier", "3"),
            ],
        )
        .await;
    assert_eq!(code, 400, "the open link reserves the order");
    assert!(text(&html).contains("still available"));

    let (_, _, html) = shop
        .post(&format!("/payments/{reference}/close"), &[("staff", "3")])
        .await;
    assert!(
        text(&html).contains("PENDING → EXPIRED staff #3"),
        "{}",
        text(&html)
    );
    // the customer can no longer pay it
    let (_, code, _) = shop.post(&pay_page, &[("action", "pay")]).await;
    assert_eq!(code, 409);
    let (_, code, html) = shop
        .post(
            "/cashier",
            &[
                ("order", &order),
                ("amount", "200000"),
                ("method", "EDC"),
                ("cashier", "3"),
            ],
        )
        .await;
    assert_eq!(code, 200);
    assert!(text(&html).contains("Settled."));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn forged_webhooks_are_refused() {
    let shop = start().await;
    let pay_page = shop.checkout("10000").await;
    let html = shop
        .http
        .get(&pay_page)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let reference = text(&html)
        .split("order ")
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .to_owned();
    let body =
        format!(r#"{{"event_id":"x","reference":"{reference}","status":"PAID","amount":10000}}"#);

    for sig in [None, Some("00".repeat(32)), Some("nothex".into())] {
        let mut req = shop
            .http
            .post(format!("{}/webhooks/fake", shop.url))
            .body(body.clone());
        if let Some(s) = sig {
            req = req.header("x-fake-signature", s);
        }
        assert_eq!(req.send().await.unwrap().status().as_u16(), 401);
    }
    // correctly signed but the fake gateway says it is still pending: nothing changes
    let sig = shop.state.fake.sign(body.as_bytes());
    let res = shop
        .http
        .post(format!("{}/webhooks/fake", shop.url))
        .header("x-fake-signature", sig)
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status().as_u16(), 200);
    assert!(res.text().await.unwrap().contains("unchanged"));
    assert!(text(&shop.get(&format!("/payments/{reference}")).await.1).contains("PENDING"));
}

#[tokio::test]
async fn bad_input_is_explained() {
    let shop = start().await;
    for amount in ["0", "-5", "12.5x", ""] {
        let (_, code, html) = shop
            .post("/checkout", &[("description", "x"), ("amount", amount)])
            .await;
        assert_eq!(code, 400, "{amount}");
        assert!(
            text(&html).contains("not a whole Rupiah amount"),
            "{amount}"
        );
    }
    let (_, code, _) = shop
        .post(
            "/cashier",
            &[
                ("order", "1"),
                ("amount", "1"),
                ("method", "CHEQUE"),
                ("cashier", "1"),
            ],
        )
        .await;
    assert_eq!(code, 400);
    assert_eq!(shop.get("/payments/PAY-00000000-XXXXXX").await.0, 404);
    assert_eq!(shop.get("/orders/999999").await.0, 404);
    // user input is escaped: in an error message and on the pay page
    let (_, _, html) = shop
        .post("/checkout", &[("description", "x"), ("amount", "abc<b>")])
        .await;
    assert!(
        html.contains("abc&lt;b&gt;") && !html.contains("abc<b>"),
        "{html}"
    );
    let (_, _, html) = shop
        .post(
            "/checkout",
            &[
                ("description", "<script>alert(1)</script>"),
                ("amount", "1000"),
            ],
        )
        .await;
    assert!(
        html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"),
        "{html}"
    );
    assert!(!html.contains("<script"), "no script tag anywhere: {html}");
}
