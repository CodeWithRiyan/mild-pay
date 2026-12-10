//! `cargo run -p starter`: the mild-pay starter shop; see the library docs.

use starter::{Config, build, router, spawn_background};

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,sqlx::postgres::notice=warn".into()),
        )
        .init();

    // STARTER_PORT (default 3000); any free port if it is taken
    let wanted: u16 = std::env::var("STARTER_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(3000);
    let listener = match tokio::net::TcpListener::bind(("127.0.0.1", wanted)).await {
        Ok(l) => l,
        Err(e) => {
            tracing::warn!(port = wanted, error = %e, "port taken; using a free one");
            tokio::net::TcpListener::bind(("127.0.0.1", 0))
                .await
                .expect("a free port")
        }
    };
    let port = listener.local_addr().expect("bound").port();
    let config = Config::from_env(port);
    let state = match build(&config).await {
        Ok(s) => s,
        Err(e) => {
            eprintln!("starter: {e}");
            std::process::exit(1);
        }
    };

    let (stop, stopped) = tokio::sync::watch::channel(false);
    let background = spawn_background(&state, stopped.clone());
    println!(
        "mild-pay starter: open {} (database {})",
        config.public_url, config.database_url
    );
    let mut wait = stopped;
    let shutdown = async move {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = wait.wait_for(|s| *s) => {}
        }
    };
    let served = axum::serve(listener, router(state))
        .with_graceful_shutdown(shutdown)
        .await;
    stop.send(true).ok();
    for h in background {
        h.await.ok();
    }
    if let Err(e) = served {
        eprintln!("starter: {e}");
        std::process::exit(1);
    }
}
