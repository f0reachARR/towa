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
    /// Events and ended egress grants older than this are deleted, hourly (docs/design/api.md,
    /// "保持"); events only once every webhook of their project has them. 0: never.
    #[serde(default = "default_retention")]
    retention_days: u64,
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
    /// The gRPC API for brokers outside towa (docs/design/broker-api.md); without it, no
    /// listener. It needs `[broker]`: the bindings come from its first key.
    source_api: Option<towa_api::source_api::Settings>,
    /// The longest a grant may last, in seconds (docs/design/egress.md): a grant without an
    /// expiry, or with a later one, is refused. Unset: no bound.
    max_grant_secs: Option<u64>,
}

fn default_resync() -> u64 {
    10
}

fn default_retention() -> u64 {
    90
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
    let cfg: Config = toml::from_str(&text).unwrap_or_else(|e| fail(format!("{path}: {e}")));
    if cfg.max_grant_secs == Some(0) {
        // No expiry is both to come and no later than now: every grant would be refused.
        fail(format!("{path}: max_grant_secs is at least 1"));
    }
    cfg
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
    let expiry = spawn_expiry(db.clone(), cfg.retention_days);
    let listener = tokio::net::TcpListener::bind(cfg.listen)
        .await
        .unwrap_or_else(|e| fail(format!("{}: {e}", cfg.listen)));
    tracing::info!(listen = %cfg.listen, backend = ?db.backend, "towa-api started");
    let state = app_state(&cfg, db.clone());
    let hooks = towa_api::webhooks::spawn(db.clone(), cfg.webhooks.clone(), state.broker.clone());
    let logins = towa_api::logins::spawn(db.clone(), cfg.logins.clone(), state.broker.clone());
    let source_api = start_source_api(&cfg, db, &state).await;
    serve_until_stopped(listener, router(state), source_api).await;
    control.abort();
    expiry.abort();
    hooks.abort();
    // The refreshes under way end: one cut after the server's answer loses its login.
    logins.stop().await;
}

/// Idempotency keys are kept a day; events and ended grants `retention_days` (docs/design/api.md).
fn spawn_expiry(db: Db, retention_days: u64) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut every = tokio::time::interval(Duration::from_secs(3600));
        loop {
            every.tick().await;
            match towa_api::db::expire_idempotency(&db).await {
                Ok(n) if n > 0 => tracing::info!(n, "idempotency keys expired"),
                Ok(_) => {}
                Err(e) => tracing::warn!(error = %e, "expiring idempotency keys"),
            }
            if retention_days == 0 {
                continue;
            }
            let retention = Duration::from_secs(retention_days.saturating_mul(24 * 3600));
            match towa_api::retention::prune(&db, retention, towa_api::retention::BATCH).await {
                Ok(p) if p != towa_api::retention::Pruned::default() => {
                    tracing::info!(events = p.events, grants = p.grants, "retention: deleted");
                }
                Ok(_) => {}
                Err(e) => tracing::warn!(error = %e, "retention: deleting"),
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
        .with_logins(cfg.logins.clone())
        .with_max_grant_secs(cfg.max_grant_secs);
    match &cfg.data_signing_key_file {
        Some(p) => state = state.with_signing_key(signing_key(p)),
        None => tracing::warn!("no data_signing_key_file: machines cannot be connected to"),
    }
    if let Some(b) = &cfg.broker {
        state = state.with_broker(b.open().unwrap_or_else(|e| fail(e)));
    }
    state
}

/// The source API's listener, if `[source_api]` asks for one.
async fn start_source_api(
    cfg: &Config,
    db: Db,
    state: &AppState,
) -> Option<towa_api::source_api::Running> {
    let settings = cfg.source_api.as_ref()?;
    let Some(broker) = state.broker.clone() else {
        fail("[source_api] needs [broker]: its bindings come from the first of broker.key_files");
    };
    Some(
        towa_api::source_api::start(settings, db, broker)
            .await
            .unwrap_or_else(|e| fail(format!("[source_api]: {e}"))),
    )
}

/// Serves the API (and the source API) until SIGTERM or Ctrl-C.
async fn serve_until_stopped(
    listener: tokio::net::TcpListener,
    app: axum::Router,
    mut source_api: Option<towa_api::source_api::Running>,
) {
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .unwrap_or_else(|e| fail(e));
    let source_failed = async {
        match &mut source_api {
            Some(s) => s.failed().await,
            None => std::future::pending().await,
        }
    };
    tokio::select! {
        r = axum::serve(listener, app) => if let Err(e) = r { fail(e) },
        e = source_failed => fail(format!("the source API: {e}")),
        _ = term.recv() => tracing::info!("stopping; the machines keep running"),
        _ = tokio::signal::ctrl_c() => tracing::info!("stopping; the machines keep running"),
    }
    if let Some(s) = source_api {
        s.stop().await;
    }
}
