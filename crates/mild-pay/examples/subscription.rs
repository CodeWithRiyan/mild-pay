//! A monthly subscription in Jakarta time: paid renewals, then an unpaid
//! period that is retried on days 1, 3 and 5 and ends after 7 days.
//!
//! ```text
//! cargo run -p mild-pay --example subscription
//! ```
//!
//! The job runs at chosen instants here; in production `mild-pay serve` (or
//! your own loop) calls `run_due(Utc::now())` every minute.

use chrono::{DateTime, NaiveDate, Utc};
use mild_pay::checkout::{Checkouts, GatewayConfig};
use mild_pay::entity::plan::PlanPeriod;
use mild_pay::entity::subscription::Entity as Subscription;
use mild_pay::gateway::Gateways;
use mild_pay::migration::{Migrator, MigratorTrait};
use mild_pay::subscription::{self, NewPlan, NewSubscription, SubscriptionConfig, Subscriptions};
use mild_pay::testing::InMemoryGateway;
use sea_orm::EntityTrait;

fn wib(t: DateTime<Utc>) -> String {
    t.with_timezone(&chrono_tz::Asia::Jakarta)
        .format("%Y-%m-%d %H:%M WIB")
        .to_string()
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let db = mild_pay::db::connect("sqlite::memory:").await?;
    Migrator::up(&db, None).await?;
    let gateway = InMemoryGateway::new("demo");
    let checkouts = Checkouts::new(
        db.clone(),
        Gateways::new().with(gateway.clone()),
        GatewayConfig {
            primary: "demo".into(),
            fallback: None,
        },
    )?;
    let subscriptions = Subscriptions::new(db.clone(), checkouts, SubscriptionConfig::default())?;

    subscription::create_plan(
        &db,
        NewPlan {
            plan_code: "pro".into(),
            price: 150_000,
            period: PlanPeriod::Month,
        },
    )
    .await?;
    let sub = subscriptions
        .subscribe(NewSubscription {
            organization_id: 42,
            plan_code: "pro".into(),
            timezone: "Asia/Jakarta".into(),
            start_date: NaiveDate::from_ymd_opt(2026, 1, 31).unwrap(),
        })
        .await?;
    println!(
        "subscribed: period {} .. {}",
        wib(sub.current_period_start),
        wib(sub.current_period_end)
    );

    // pays the open renewal link, like a customer would
    let pay = |sub_id: i64| {
        let db = db.clone();
        let gateway = gateway.clone();
        async move {
            let link = subscription::current_checkout(&db, sub_id)
                .await
                .unwrap()
                .expect("an open link");
            gateway.pay(&link.reference);
            // (a webhook or reconciliation would record it; here: check at once)
            let r = mild_pay::reconcile::Reconciler::new(
                db.clone(),
                Gateways::new().with(gateway.clone()),
                Default::default(),
            );
            r.check_now(link.id, None).await.unwrap();
        }
    };

    let mut now = sub.current_period_start;
    subscriptions.run_due(now).await?; // opens the first link
    pay(sub.id).await;
    for _ in 0..2 {
        let current = Subscription::find_by_id(sub.id).one(&db).await?.unwrap();
        now = current.current_period_end;
        let step = subscriptions.run_due(now).await?;
        let renewed = Subscription::find_by_id(sub.id).one(&db).await?.unwrap();
        println!(
            "{}  renewed ({}): next period ends {}",
            wib(now),
            step.renewed,
            wib(renewed.current_period_end)
        );
        pay(sub.id).await;
    }

    // the third renewal is never paid
    let current = Subscription::find_by_id(sub.id).one(&db).await?.unwrap();
    now = current.current_period_end;
    subscriptions.run_due(now).await?;
    println!("{}  renewed, not paid", wib(now));
    loop {
        let s = Subscription::find_by_id(sub.id).one(&db).await?.unwrap();
        let Some(next) = s.next_retry_at.or(s.grace_until) else {
            break;
        };
        subscriptions.run_due(next).await?;
        let s = Subscription::find_by_id(sub.id).one(&db).await?.unwrap();
        match s.ended_at {
            Some(ended) => {
                println!("{}  ENDED", wib(ended));
                break;
            }
            None => println!("{}  retry {} ({:?})", wib(next), s.dunning_step, s.status),
        }
    }
    Ok(())
}
