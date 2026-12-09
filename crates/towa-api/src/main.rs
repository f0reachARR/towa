//! towa-api: the control plane.
//!
//! Usage:
//!   towa-api serve CONFIG.toml
//!   towa-api bootstrap CONFIG.toml NAME   (the first operator; prints a token)

use std::net::SocketAddr;
use std::time::Duration;

use serde::Deserialize;
use towa_api::api::{AppState, router};
use towa_api::{auth, control, db::Db};

/// Only what starting needs (docs/design/api.md): the rest is API resources.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    /// The HTTP API. No TLS yet: a loopback address only.
    listen: SocketAddr,
    /// `sqlite:///var/lib/towa-api/towa.db?mode=rwc` or `postgres://...`.
    database_url: String,
    #[serde(default = "default_resync")]
    resync_secs: u64,
}

fn default_resync() -> u64 {
    10
}

fn fail(what: impl std::fmt::Display) -> ! {
    eprintln!("towa-api: {what}");
    std::process::exit(1);
}

fn usage() -> ! {
    eprintln!("usage: towa-api serve CONFIG.toml | towa-api bootstrap CONFIG.toml NAME");
    std::process::exit(2);
}

fn load(path: &str) -> Config {
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| fail(format!("{path}: {e}")));
    toml::from_str(&text).unwrap_or_else(|e| fail(format!("{path}: {e}")))
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["serve", path] => serve(load(path)).await,
        ["bootstrap", path, name] => {
            let cfg = load(path);
            let db = Db::connect(&cfg.database_url)
                .await
                .unwrap_or_else(|e| fail(e));
            let (id, token) = auth::bootstrap(&db, name)
                .await
                .unwrap_or_else(|e| fail(e.message));
            eprintln!("operator {name} ({id})");
            println!("{}", token.token);
        }
        _ => usage(),
    }
}

async fn serve(cfg: Config) {
    if !cfg.listen.ip().is_loopback() {
        fail("listen must be a loopback address until the API has TLS");
    }
    let db = Db::connect(&cfg.database_url)
        .await
        .unwrap_or_else(|e| fail(e));
    let control = control::spawn(
        db.clone(),
        control::Config {
            resync: Duration::from_secs(cfg.resync_secs),
            ..Default::default()
        },
    );
    // Idempotency keys are kept a day (docs/design/api.md).
    let expiry = {
        let db = db.clone();
        tokio::spawn(async move {
            let mut every = tokio::time::interval(Duration::from_secs(3600));
            loop {
                every.tick().await;
                match towa_api::db::expire_idempotency(&db).await {
                    Ok(n) if n > 0 => tracing::info!(n, "idempotency keys expired"),
                    Ok(_) => {}
                    Err(e) => tracing::warn!(error = %e, "expiring idempotency keys"),
                }
            }
        })
    };
    let listener = tokio::net::TcpListener::bind(cfg.listen)
        .await
        .unwrap_or_else(|e| fail(format!("{}: {e}", cfg.listen)));
    tracing::info!(listen = %cfg.listen, backend = ?db.backend, "towa-api started");
    let app = router(AppState::new(db));
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .unwrap_or_else(|e| fail(e));
    tokio::select! {
        r = axum::serve(listener, app) => if let Err(e) = r { fail(e) },
        _ = term.recv() => tracing::info!("stopping; the machines keep running"),
        _ = tokio::signal::ctrl_c() => tracing::info!("stopping; the machines keep running"),
    }
    control.abort();
    expiry.abort();
}
