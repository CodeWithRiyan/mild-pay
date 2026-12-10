//! `mild-pay` command line.
//!
//! ```text
//! mild-pay migrate            apply pending database migrations
//! mild-pay reconcile          reconcile every RECONCILE_INTERVAL_SECS until stopped
//! mild-pay reconcile --once   one reconcile run; prints its outcome
//! mild-pay subscriptions      renew / retry / end subscriptions every SUBSCRIPTIONS_INTERVAL_SECS
//! mild-pay subscriptions --once
//! mild-pay serve              webhooks on BIND_ADDR + reconcile and subscription loops
//! ```
//!
//! Settings come from the environment and `./.env`; see `mild_pay::config`.
//! Logs go to stderr (`RUST_LOG`, default `info,sqlx::postgres::notice=warn`).

use std::process::ExitCode;

#[cfg(feature = "subscription")]
use mild_pay::checkout::Checkouts;
use mild_pay::config::{AppConfig, load_dotenv};
use mild_pay::migration::{Migrator, MigratorTrait};
use mild_pay::reconcile::{Reconciler, RunOutcome, run_every};
#[cfg(feature = "subscription")]
use mild_pay::subscription::Subscriptions;
use mild_pay::webhook::{WebhookState, router};
use sea_orm::DatabaseConnection;
use tokio::sync::watch;

const USAGE: &str =
    "usage: mild-pay <migrate | reconcile [--once] | subscriptions [--once] | serve>";

fn main() -> ExitCode {
    // before the runtime starts: the only time changing the environment is sound
    let dotenv = load_dotenv(std::path::Path::new(".env"));

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                // Postgres NOTICEs ("already exists, skipping") are not worth an INFO line
                .unwrap_or_else(|_| "info,sqlx::postgres::notice=warn".into()),
        )
        .with_writer(std::io::stderr)
        .init();
    match dotenv {
        Ok(keys) if !keys.is_empty() => tracing::debug!(?keys, "loaded .env"),
        Err(e) => tracing::warn!(error = %e, "could not read .env"),
        _ => {}
    }

    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    let result = runtime.block_on(async {
        match args.as_slice() {
            ["migrate"] => migrate().await,
            ["reconcile"] => reconcile(false).await,
            ["reconcile", "--once"] => reconcile(true).await,
            #[cfg(feature = "subscription")]
            ["subscriptions"] => subscriptions(false).await,
            #[cfg(feature = "subscription")]
            ["subscriptions", "--once"] => subscriptions(true).await,
            #[cfg(not(feature = "subscription"))]
            ["subscriptions", ..] => Err(
                "this build has no subscription support (cargo feature `subscription`)".to_owned(),
            ),
            ["serve"] => serve().await,
            ["-h" | "--help" | "help"] => {
                println!("{USAGE}");
                Ok(())
            }
            _ => Err(USAGE.to_owned()),
        }
    });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("mild-pay: {e}");
            ExitCode::FAILURE
        }
    }
}

type Result<T = ()> = std::result::Result<T, String>;

async fn connect() -> Result<DatabaseConnection> {
    mild_pay::db::connect_from_env()
        .await
        .map_err(|e| format!("database: {e}"))
}

/// Connects and refuses to run against an out-of-date schema.
async fn connect_migrated() -> Result<DatabaseConnection> {
    let db = connect().await?;
    let pending = Migrator::get_pending_migrations(&db)
        .await
        .map_err(|e| e.to_string())?;
    if !pending.is_empty() {
        return Err(format!(
            "{} migration(s) pending; run `mild-pay migrate` first",
            pending.len()
        ));
    }
    Ok(db)
}

async fn migrate() -> Result {
    let db = connect().await?;
    let pending = Migrator::get_pending_migrations(&db)
        .await
        .map_err(|e| e.to_string())?;
    Migrator::up(&db, None)
        .await
        .map_err(|e| format!("migration failed: {e}"))?;
    tracing::info!(applied = pending.len(), "database is up to date");
    println!("migrations applied: {}", pending.len());
    Ok(())
}

fn config() -> Result<AppConfig> {
    AppConfig::from_env().map_err(|e| e.to_string())
}

fn reconciler(db: &DatabaseConnection, config: &AppConfig) -> Result<Reconciler> {
    let gateways = config.gateways().map_err(|e| e.to_string())?;
    if gateways.providers().next().is_none() {
        tracing::warn!(
            "no gateway configured (MIDTRANS_SERVER_KEY / XENDIT_SECRET_KEY); payments cannot be checked"
        );
    }
    Ok(Reconciler::new(
        db.clone(),
        gateways,
        config.reconcile.clone(),
    ))
}

async fn reconcile(once: bool) -> Result {
    let config = config()?;
    let db = connect_migrated().await?;
    let r = reconciler(&db, &config)?;
    if once {
        match r.run_once().await.map_err(|e| e.to_string())? {
            RunOutcome::Skipped => println!("skipped: another process holds the reconcile lease"),
            RunOutcome::Completed(rep) => println!(
                "completed run_id={} checked={} changed={} errors={}",
                rep.run_id, rep.payments_checked, rep.payments_changed, rep.errors
            ),
        }
        return Ok(());
    }
    let (stop, stopped) = shutdown_signal();
    tracing::info!(interval = ?config.reconcile_interval, holder = r.holder(), "reconciling");
    run_every(&r, config.reconcile_interval, wait(stopped)).await;
    drop(stop);
    Ok(())
}

#[cfg(feature = "subscription")]
/// The subscription service; needs GATEWAY_PRIMARY (renewals open checkouts).
fn subscription_service(
    db: &DatabaseConnection,
    config: &AppConfig,
) -> Result<Option<Subscriptions>> {
    let Some(gateway) = config.gateway.clone() else {
        return Ok(None);
    };
    let gateways = config.gateways().map_err(|e| e.to_string())?;
    let checkouts = Checkouts::new(db.clone(), gateways, gateway).map_err(|e| e.to_string())?;
    Subscriptions::new(db.clone(), checkouts, config.subscriptions.clone())
        .map(Some)
        .map_err(|e| e.to_string())
}

#[cfg(feature = "subscription")]
async fn run_subscriptions(s: &Subscriptions) {
    match s.run_due(chrono::Utc::now()).await {
        Ok(sum) if sum.renewed + sum.retried + sum.ended + sum.reactivated + sum.errors > 0 => {
            tracing::info!(?sum, "subscriptions run")
        }
        Ok(_) => {}
        Err(e) => tracing::error!(error = %e, "subscriptions run failed"),
    }
}

#[cfg(feature = "subscription")]
async fn subscriptions(once: bool) -> Result {
    let config = config()?;
    let db = connect_migrated().await?;
    let s = subscription_service(&db, &config)?
        .ok_or("GATEWAY_PRIMARY is not set: renewals need a gateway to open checkouts")?;
    if once {
        let sum = s
            .run_due(chrono::Utc::now())
            .await
            .map_err(|e| e.to_string())?;
        println!(
            "checked={} renewed={} reactivated={} retried={} ended={} checkouts_opened={} errors={}",
            sum.checked,
            sum.renewed,
            sum.reactivated,
            sum.retried,
            sum.ended,
            sum.checkouts_opened,
            sum.errors
        );
        return Ok(());
    }
    let (stop, stopped) = shutdown_signal();
    every(config.subscriptions_interval, wait(stopped), || {
        run_subscriptions(&s)
    })
    .await;
    drop(stop);
    Ok(())
}

#[cfg(feature = "subscription")]
/// Runs `f` every `interval` until `shutdown` resolves.
async fn every<F, Fut>(
    interval: std::time::Duration,
    shutdown: impl std::future::Future<Output = ()>,
    mut f: F,
) where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let mut shutdown = std::pin::pin!(shutdown);
    let mut tick = tokio::time::interval(interval);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = &mut shutdown => return,
            _ = tick.tick() => f().await,
        }
    }
}

async fn serve() -> Result {
    let config = config()?;
    let db = connect_migrated().await?;
    let gateways = config.gateways().map_err(|e| e.to_string())?;
    let state = WebhookState {
        db: db.clone(),
        gateways,
        midtrans: config.midtrans.as_ref().map(|m| m.config.clone()),
        xendit: config.xendit.as_ref().map(|x| x.config.clone()),
    };
    let app = router(state);
    let listener = tokio::net::TcpListener::bind(config.bind)
        .await
        .map_err(|e| format!("bind {}: {e}", config.bind))?;
    tracing::info!(addr = %config.bind, midtrans = config.midtrans.is_some(), xendit = config.xendit.is_some(), "serving webhooks");

    let (stop, stopped) = shutdown_signal();
    let r = reconciler(&db, &config)?;
    let interval = config.reconcile_interval;
    let loop_stopped = stopped.clone();
    let reconcile = tokio::spawn(async move { run_every(&r, interval, wait(loop_stopped)).await });
    #[cfg(feature = "subscription")]
    let subs_loop = match subscription_service(&db, &config)? {
        Some(subs) => {
            let every_secs = config.subscriptions_interval;
            let subs_stopped = stopped.clone();
            Some(tokio::spawn(async move {
                every(every_secs, wait(subs_stopped), || run_subscriptions(&subs)).await
            }))
        }
        None => {
            tracing::warn!("GATEWAY_PRIMARY is not set: subscriptions are not processed");
            None
        }
    };
    #[cfg(not(feature = "subscription"))]
    let subs_loop: Option<tokio::task::JoinHandle<()>> = None;

    axum::serve(listener, app)
        .with_graceful_shutdown(wait(stopped))
        .await
        .map_err(|e| e.to_string())?;
    reconcile.await.ok();
    if let Some(h) = subs_loop {
        h.await.ok();
    }
    drop(stop);
    tracing::info!("stopped");
    Ok(())
}

/// A channel that flips to `true` on Ctrl-C or SIGTERM.
fn shutdown_signal() -> (tokio::task::JoinHandle<()>, watch::Receiver<bool>) {
    let (tx, rx) = watch::channel(false);
    let task = tokio::spawn(async move {
        let ctrl_c = tokio::signal::ctrl_c();
        #[cfg(unix)]
        {
            let mut term =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                    .expect("SIGTERM handler");
            tokio::select! { _ = ctrl_c => {}, _ = term.recv() => {} }
        }
        #[cfg(not(unix))]
        ctrl_c.await.ok();
        tracing::info!("shutting down");
        tx.send(true).ok();
    });
    (task, rx)
}

async fn wait(mut rx: watch::Receiver<bool>) {
    let _ = rx.wait_for(|stop| *stop).await;
}
