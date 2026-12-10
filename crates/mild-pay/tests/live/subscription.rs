//! Subscriptions against the sandboxes (feature `subscription`): renewal links
//! are opened at the real gateway, closed on the retry, and the subscription
//! ends on the right day, with every link closed.

use chrono::Utc;
use mild_pay::checkout::{Checkouts, GatewayConfig};
use mild_pay::entity::payment::PaymentStatus;
use mild_pay::entity::plan::PlanPeriod;
use mild_pay::entity::subscription::SubscriptionStatus;
use mild_pay::gateway::{Gateway, Gateways};
use mild_pay::query::{self, PaymentFilter};
use mild_pay::subscription::{
    self as subs, NewPlan, NewSubscription, SubscriptionConfig, Subscriptions,
};

use crate::common::test_db;
use crate::env::{self, live_or_skip};

async fn renew_retry_and_end(gateway: impl Gateway + Clone + 'static) {
    let provider = gateway.provider().to_owned();
    let db = test_db().await;
    let checkouts = Checkouts::new(
        db.clone(),
        Gateways::new().with(gateway),
        GatewayConfig {
            primary: provider.clone(),
            fallback: None,
        },
    )
    .unwrap();
    let s = Subscriptions::new(db.clone(), checkouts, SubscriptionConfig::default()).unwrap();
    subs::create_plan(
        &db,
        NewPlan {
            plan_code: "live-pro".into(),
            price: 10_000,
            period: PlanPeriod::Month,
        },
    )
    .await
    .unwrap();
    let today = Utc::now()
        .with_timezone(&chrono_tz::Asia::Jakarta)
        .date_naive();
    let sub = s
        .subscribe(NewSubscription {
            organization_id: 1,
            plan_code: "live-pro".into(),
            timezone: "Asia/Jakarta".into(),
            start_date: today,
        })
        .await
        .unwrap();

    // the first link, at the real gateway
    let first = s.run_due(sub.current_period_start).await.unwrap();
    assert_eq!(
        (first.checkouts_opened, first.errors),
        (1, 0),
        "{provider}: {first:?}"
    );
    let link = subs::current_checkout(&db, sub.id)
        .await
        .unwrap()
        .expect("an open link");
    assert!(
        link.checkout_url
            .as_deref()
            .unwrap_or_default()
            .starts_with("https://"),
        "{provider}"
    );

    // retry 1: that link is closed (Xendit: expired at the gateway; Midtrans:
    // the Snap page has expired by then) and a new one opened
    let retry = s.run_due(sub.next_retry_at.unwrap()).await.unwrap();
    assert_eq!(
        (retry.retried, retry.checkouts_opened, retry.errors),
        (1, 1, 0),
        "{provider}: {retry:?}"
    );

    // unpaid: ends exactly at the end of grace, with every link closed
    let end = s.run_due(sub.grace_until.unwrap()).await.unwrap();
    assert_eq!((end.ended, end.errors), (1, 0), "{provider}: {end:?}");
    let ended = mild_pay::entity::subscription::Entity::find_by_id(sub.id)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (ended.status, ended.ended_at),
        (SubscriptionStatus::Ended, sub.grace_until)
    );
    let links = query::find_payments(&db, &PaymentFilter::default())
        .await
        .unwrap();
    assert_eq!(links.len(), 2, "{provider}");
    assert!(
        links.iter().all(|p| p.status == PaymentStatus::Expired),
        "{provider}: {links:?}"
    );
}

use sea_orm::EntityTrait;

#[tokio::test]
async fn midtrans_subscription_renews_retries_and_ends() {
    live_or_skip!();
    renew_retry_and_end(env::midtrans()).await;
}

#[tokio::test]
async fn xendit_subscription_renews_retries_and_ends() {
    live_or_skip!();
    renew_retry_and_end(env::xendit()).await;
}
