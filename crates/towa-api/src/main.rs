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
    /// The key that signs data plane tokens (`towa-api keygen` makes one;
    /// towa-node gets the public half). Without it, no machine can be
    /// connected to.
    data_signing_key_file: Option<std::path::PathBuf>,
    /// What egress validation needs of the nodes' kanata (docs/design/egress.md, "検証"):
    /// the same as their kanata settings say.
    #[serde(default)]
    egress: towa_api::egress::Settings,
    /// Where Credentials with a value keep it (ADR 6); without it, none can be made.
    broker: Option<towa_api::broker::Settings>,
    /// Where webhooks may go, and how long they are tried (docs/design/webhooks.md).
    #[serde(default)]
    webhooks: towa_api::webhooks::Settings,
    /// Logins outside the machine: whether OAuth Apps may be http, when tokens are refreshed
    /// (docs/design/logins.md).
    #[serde(default)]
    logins: towa_api::logins::Settings,
}

fn default_resync() -> u64 {
    10
}

fn fail(what: impl std::fmt::Display) -> ! {
    eprintln!("towa-api: {what}");
    std::process::exit(1);
}

fn usage() -> ! {
    eprintln!(
        "usage: towa-api serve CONFIG.toml | towa-api bootstrap CONFIG.toml NAME | towa-api keygen KEYFILE | towa-api credential-keygen KEYFILE"
    );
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
        ["keygen", path] => keygen(path),
        ["credential-keygen", path] => credential_keygen(path),
        _ => usage(),
    }
}

/// A new data plane signing key in `path` (made, never overwritten, 0600);
/// its public half on stdout, for towa-node's data_public_keys.
fn keygen(path: &str) {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut seed = [0u8; 32];
    getrandom::fill(&mut seed).unwrap_or_else(|e| fail(e));
    let key = ed25519_dalek::SigningKey::from_bytes(&seed);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .unwrap_or_else(|e| fail(format!("{path}: {e}")));
    writeln!(
        f,
        "{}",
        towa_node_proto::data_token::signing_key_string(&key)
    )
    .unwrap_or_else(|e| fail(format!("{path}: {e}")));
    println!(
        "{}",
        towa_node_proto::data_token::public_key_string(&key.verifying_key())
    );
}

/// A new key that seals the values towa-broker holds, in `path` (made, never overwritten,
/// 0600). towa-api and towa-broker both read it.
fn credential_keygen(path: &str) {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .unwrap_or_else(|e| fail(format!("{path}: {e}")));
    writeln!(f, "{}", towa_api::vault::new_key()).unwrap_or_else(|e| fail(format!("{path}: {e}")));
}

fn signing_key(path: &std::path::Path) -> ed25519_dalek::SigningKey {
    use std::os::unix::fs::PermissionsExt;
    let meta = std::fs::metadata(path).unwrap_or_else(|e| fail(format!("{}: {e}", path.display())));
    if meta.permissions().mode() & 0o077 != 0 {
        fail(format!(
            "{}: readable by others (chmod 600)",
            path.display()
        ));
    }
    let text =
        std::fs::read_to_string(path).unwrap_or_else(|e| fail(format!("{}: {e}", path.display())));
    towa_node_proto::data_token::parse_signing_key(&text)
        .unwrap_or_else(|| fail(format!("{}: not a signing key", path.display())))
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
    let expiry = spawn_expiry(db.clone());
    let listener = tokio::net::TcpListener::bind(cfg.listen)
        .await
        .unwrap_or_else(|e| fail(format!("{}: {e}", cfg.listen)));
    tracing::info!(listen = %cfg.listen, backend = ?db.backend, "towa-api started");
    let state = app_state(&cfg, db.clone());
    let hooks = towa_api::webhooks::spawn(db.clone(), cfg.webhooks.clone(), state.broker.clone());
    let logins = towa_api::logins::spawn(db, cfg.logins.clone(), state.broker.clone());
    serve_until_stopped(listener, router(state)).await;
    control.abort();
    expiry.abort();
    hooks.abort();
    // The refreshes under way end: one cut after the server's answer loses its login.
    logins.stop().await;
}

/// Idempotency keys are kept a day (docs/design/api.md).
fn spawn_expiry(db: Db) -> tokio::task::JoinHandle<()> {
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
}

/// The API's state from the settings: egress, webhooks, the data plane's signing key and
/// towa-broker's keys.
fn app_state(cfg: &Config, db: Db) -> AppState {
    let mut state = AppState::new(db)
        .with_egress(cfg.egress.clone())
        .with_webhooks(cfg.webhooks.clone())
        .with_logins(cfg.logins.clone());
    match &cfg.data_signing_key_file {
        Some(p) => state = state.with_signing_key(signing_key(p)),
        None => tracing::warn!("no data_signing_key_file: machines cannot be connected to"),
    }
    if let Some(b) = &cfg.broker {
        state = state.with_broker(b.open().unwrap_or_else(|e| fail(e)));
    }
    state
}

/// Serves the API until SIGTERM or Ctrl-C.
async fn serve_until_stopped(listener: tokio::net::TcpListener, app: axum::Router) {
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .unwrap_or_else(|e| fail(e));
    tokio::select! {
        r = axum::serve(listener, app) => if let Err(e) = r { fail(e) },
        _ = term.recv() => tracing::info!("stopping; the machines keep running"),
        _ = tokio::signal::ctrl_c() => tracing::info!("stopping; the machines keep running"),
    }
}
