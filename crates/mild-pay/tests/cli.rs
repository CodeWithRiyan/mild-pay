//! The `mild-pay` binary, run as real OS processes against a fresh database
//! (a new schema on PostgreSQL, a new file for SQLite) and a fixture-backed
//! Midtrans.

mod common;

use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use chrono::Utc;
use common::fresh_database_url;
use mild_pay::entity::payment::{self, PaymentKind, PaymentStatus};
use mild_pay::midtrans::signature;
use sea_orm::{ActiveModelTrait, DatabaseConnection, EntityTrait, Set};
use serde_json::Value;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const BIN: &str = env!("CARGO_BIN_EXE_mild-pay");
const SERVER_KEY: &str = "SB-Mid-server-TEST_ONLY_KEY";

/// An empty working directory, so the project's .env is not picked up.
fn workdir() -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("cli-workdir");
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn mild_pay(db_url: &str, gateway_url: &str, args: &[&str]) -> Command {
    let mut cmd = Command::new(BIN);
    cmd.args(args)
        .current_dir(workdir())
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("RUST_LOG", "warn")
        .env("DATABASE_URL", db_url)
        .env("MIDTRANS_SERVER_KEY", SERVER_KEY)
        .env("MIDTRANS_API_URL", gateway_url)
        .env("MIDTRANS_SNAP_URL", gateway_url);
    cmd
}

fn run(cmd: &mut Command) -> (bool, String, String) {
    let Output {
        status,
        stdout,
        stderr,
    } = cmd.output().unwrap();
    (
        status.success(),
        String::from_utf8_lossy(&stdout).into(),
        String::from_utf8_lossy(&stderr).into(),
    )
}

async fn stale_midtrans_payment(db: &DatabaseConnection) -> payment::Model {
    let created = Utc::now() - chrono::Duration::minutes(15);
    payment::ActiveModel {
        reference: Set(mild_pay::reference::generate()),
        payable_type: Set("subscription".into()),
        payable_id: Set(1),
        kind: Set(PaymentKind::Gateway),
        provider: Set(Some("midtrans".into())),
        amount: Set(150_000),
        organization_id: Set(1),
        created_at: Set(created),
        updated_at: Set(created),
        status_cause_kind: Set(Some("MANUAL".into())),
        status_cause_id: Set(Some(1)),
        ..Default::default()
    }
    .insert(db)
    .await
    .unwrap()
}

/// Midtrans status API answering "settlement" for `reference`, after `delay`.
async fn midtrans_settled(reference: &str, delay: Duration) -> MockServer {
    let server = MockServer::start().await;
    let mut body: Value =
        serde_json::from_str(include_str!("fixtures/midtrans/status_settlement.json")).unwrap();
    body["order_id"] = reference.into();
    Mock::given(method("GET"))
        .and(path(format!("/v2/{reference}/status")))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(body.to_string(), "application/json")
                .set_delay(delay),
        )
        .mount(&server)
        .await;
    server
}

async fn status_of(db: &DatabaseConnection, p: &payment::Model) -> PaymentStatus {
    payment::Entity::find_by_id(p.id)
        .one(db)
        .await
        .unwrap()
        .unwrap()
        .status
}

#[tokio::test]
async fn migrate_then_reconcile_settles_a_dropped_webhook() {
    let url = fresh_database_url("cli-migrate").await;
    let nowhere = "http://127.0.0.1:9";

    // refuses to run on an unmigrated database
    let (ok, _, err) = run(&mut mild_pay(&url, nowhere, &["reconcile", "--once"]));
    assert!(!ok && err.contains("run `mild-pay migrate` first"), "{err}");

    let (ok, out, err) = run(&mut mild_pay(&url, nowhere, &["migrate"]));
    assert!(ok, "{err}");
    assert_eq!(out.trim(), "migrations applied: 9");
    let (ok, out, _) = run(&mut mild_pay(&url, nowhere, &["migrate"]));
    assert!(ok);
    assert_eq!(out.trim(), "migrations applied: 0", "idempotent");

    let db = mild_pay::db::connect(&url).await.unwrap();
    let p = stale_midtrans_payment(&db).await;
    let midtrans = midtrans_settled(&p.reference, Duration::ZERO).await;

    let (ok, out, err) = run(&mut mild_pay(
        &url,
        &midtrans.uri(),
        &["reconcile", "--once"],
    ));
    assert!(ok, "{err}");
    assert!(
        out.starts_with("completed ") && out.contains("checked=1 changed=1 errors=0"),
        "{out}"
    );
    assert_eq!(status_of(&db, &p).await, PaymentStatus::Paid);

    let (ok, out, _) = run(&mut mild_pay(
        &url,
        &midtrans.uri(),
        &["reconcile", "--once"],
    ));
    assert!(ok && out.contains("checked=0 changed=0"), "{out}");

    let (ok, _, err) = run(&mut mild_pay(&url, nowhere, &["bogus"]));
    assert!(!ok && err.contains("usage:"), "{err}");
}

/// Two OS processes start `reconcile --once` at the same moment; the gateway
/// answers slowly, so their runs would overlap without the lease.
#[tokio::test]
async fn two_processes_never_reconcile_at_the_same_time() {
    let url = fresh_database_url("cli-lease").await;
    let (ok, _, err) = run(&mut mild_pay(&url, "http://127.0.0.1:9", &["migrate"]));
    assert!(ok, "{err}");
    let db = mild_pay::db::connect(&url).await.unwrap();
    let p = stale_midtrans_payment(&db).await;
    let midtrans = midtrans_settled(&p.reference, Duration::from_millis(1500)).await;

    let spawn = || {
        mild_pay(&url, &midtrans.uri(), &["reconcile", "--once"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let (a, b) = (spawn(), spawn());
    let outputs: Vec<String> = [a, b]
        .into_iter()
        .map(|c| {
            let o = c.wait_with_output().unwrap();
            assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
            String::from_utf8_lossy(&o.stdout).trim().to_owned()
        })
        .collect();

    let completed = outputs
        .iter()
        .filter(|o| o.starts_with("completed "))
        .count();
    let skipped = outputs.iter().filter(|o| o.starts_with("skipped")).count();
    assert_eq!((completed, skipped), (1, 1), "{outputs:?}");
    assert_eq!(
        midtrans.received_requests().await.unwrap().len(),
        1,
        "one gateway call in total"
    );
    assert_eq!(status_of(&db, &p).await, PaymentStatus::Paid);
}

#[tokio::test]
async fn serve_answers_webhooks_and_stops_on_sigterm() {
    let url = fresh_database_url("cli-serve").await;
    let (ok, _, err) = run(&mut mild_pay(&url, "http://127.0.0.1:9", &["migrate"]));
    assert!(ok, "{err}");
    let db = mild_pay::db::connect(&url).await.unwrap();
    let p = stale_midtrans_payment(&db).await;
    let midtrans = midtrans_settled(&p.reference, Duration::ZERO).await;

    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let mut child = mild_pay(&url, &midtrans.uri(), &["serve"])
        .env("BIND_ADDR", format!("127.0.0.1:{port}"))
        .env("RECONCILE_INTERVAL_SECS", "3600")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    // wait until it listens
    let http = reqwest::Client::new();
    let hook = format!("http://127.0.0.1:{port}/webhooks/midtrans");
    let mut up = false;
    for _ in 0..100 {
        if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
            up = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(up, "server did not start");

    let mut note: Value =
        serde_json::from_str(include_str!("fixtures/midtrans/status_settlement.json")).unwrap();
    note["order_id"] = p.reference.clone().into();
    note["signature_key"] = signature(&p.reference, "200", "150000.00", SERVER_KEY).into();
    let res = http
        .post(&hook)
        .header("content-type", "application/json")
        .body(note.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(res.status().as_u16(), 200);
    assert_eq!(status_of(&db, &p).await, PaymentStatus::Paid);

    let killed = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
    let mut exited = None;
    for _ in 0..100 {
        if let Some(s) = child.try_wait().unwrap() {
            exited = Some(s);
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let status = exited.unwrap_or_else(|| {
        child.kill().ok();
        panic!("serve did not stop on SIGTERM")
    });
    assert!(status.success(), "exit status {status:?}");
}

#[cfg(feature = "subscription")]
#[tokio::test]
async fn subscriptions_command_renews_a_due_subscription() {
    use mild_pay::entity::plan::PlanPeriod;
    use mild_pay::ledger::{self, ManualMethod};
    use mild_pay::subscription::{self as subs, NewPlan, NewSubscription, period_payable};

    let url = fresh_database_url("cli-subs").await;
    let (ok, _, err) = run(&mut mild_pay(&url, "http://127.0.0.1:9", &["migrate"]));
    assert!(ok, "{err}");
    let db = mild_pay::db::connect(&url).await.unwrap();
    subs::create_plan(
        &db,
        NewPlan {
            plan_code: "pro".into(),
            price: 150_000,
            period: PlanPeriod::Month,
        },
    )
    .await
    .unwrap();

    // a Jakarta subscription whose first (paid) period ended in the last day or two
    // (searched with the library's own period maths, so month ends are handled)
    use mild_pay::subscription::period::period_start_date;
    let today = Utc::now()
        .with_timezone(&chrono_tz::Asia::Jakarta)
        .date_naive();
    let start = (0..6u64)
        .map(|k| today.checked_sub_months(chrono::Months::new(1)).unwrap() - chrono::Days::new(k))
        .find(|s| {
            let end = period_start_date(*s, PlanPeriod::Month, 1);
            end <= today && end + chrono::Days::new(2) >= today
        })
        .expect("an anchor whose first period just ended");
    let snap = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/snap/v1/transactions"))
        .respond_with(ResponseTemplate::new(201).set_body_raw(
            r#"{"token":"t-1","redirect_url":"https://app.sandbox.midtrans.com/snap/v4/redirection/t-1"}"#,
            "application/json",
        ))
        .expect(1)
        .mount(&snap)
        .await;
    let checkouts = mild_pay::checkout::Checkouts::new(
        db.clone(),
        mild_pay::gateway::Gateways::new().with(
            mild_pay::midtrans::MidtransGateway::new(
                &mild_pay::midtrans::MidtransConfig::new(SERVER_KEY),
                &snap.uri(),
                &snap.uri(),
            )
            .unwrap(),
        ),
        mild_pay::checkout::GatewayConfig {
            primary: "midtrans".into(),
            fallback: None,
        },
    )
    .unwrap();
    let service = subs::Subscriptions::new(db.clone(), checkouts, Default::default()).unwrap();
    let sub = service
        .subscribe(NewSubscription {
            organization_id: 1,
            plan_code: "pro".into(),
            timezone: "Asia/Jakarta".into(),
            start_date: start,
        })
        .await
        .unwrap();
    let first = mild_pay::entity::subscription_period::Entity::find()
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    ledger::record_manual(&db, &period_payable(&first), ManualMethod::Cash, 150_000, 7)
        .await
        .unwrap();

    // without a primary gateway the command refuses to run
    let (ok, _, err) = run(&mut mild_pay(
        &url,
        &snap.uri(),
        &["subscriptions", "--once"],
    ));
    assert!(!ok && err.contains("GATEWAY_PRIMARY"), "{err}");

    let (ok, out, err) = run(mild_pay(&url, &snap.uri(), &["subscriptions", "--once"])
        .env("GATEWAY_PRIMARY", "midtrans"));
    assert!(ok, "{err}");
    assert!(
        out.contains("renewed=1") && out.contains("checkouts_opened=1") && out.contains("errors=0"),
        "{out}"
    );
    let sub = mild_pay::entity::subscription::Entity::find_by_id(sub.id)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(sub.period_number, 1);
    assert_eq!(
        sub.current_period_start,
        mild_pay::subscription::period::local_midnight(
            chrono_tz::Asia::Jakarta,
            period_start_date(start, PlanPeriod::Month, 1)
        )
    );
}
