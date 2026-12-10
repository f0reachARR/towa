//! towa-broker CONFIG.toml (docs/adr/0006-machine-authority-and-broker.md).

use std::path::PathBuf;
use std::time::Duration;

use serde::Deserialize;
use tokio_stream::wrappers::{TcpListenerStream, UnixListenerStream};
use towa_api::db::Db;
use towa_broker::Service;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    /// `unix:/path` (for kanata on the same host: only the socket's mode keeps others out),
    /// or `tcp:host:port`, which takes `[tls]` with client certificates.
    listen: String,
    /// towa-api's database; towa-broker never changes its schema.
    database_url: String,
    /// How long kanata may keep a value.
    #[serde(default = "default_ttl")]
    ttl_secs: u64,
    broker: towa_api::broker::Settings,
    tls: Option<Tls>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Tls {
    cert: PathBuf,
    key: PathBuf,
    /// The CA of the nodes' kanata client certificates: required, since an answer is a value.
    client_ca: PathBuf,
}

fn default_ttl() -> u64 {
    60
}

fn fail(what: impl std::fmt::Display) -> ! {
    eprintln!("towa-broker: {what}");
    std::process::exit(1);
}

fn read(p: &PathBuf) -> Vec<u8> {
    std::fs::read(p).unwrap_or_else(|e| fail(format!("{}: {e}", p.display())))
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
        .init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [path] = &args[..] else {
        eprintln!("usage: towa-broker CONFIG.toml");
        std::process::exit(2);
    };
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| fail(format!("{path}: {e}")));
    let cfg: Config = toml::from_str(&text).unwrap_or_else(|e| fail(format!("{path}: {e}")));
    let broker = cfg.broker.open().unwrap_or_else(|e| fail(e));
    let db = Db::connect_existing(&cfg.database_url)
        .await
        .unwrap_or_else(|e| fail(e));
    let service = Service::new(db, broker, Duration::from_secs(cfg.ttl_secs)).server();
    let mut server = tonic::transport::Server::builder();
    let served = if let Some(socket) = cfg.listen.strip_prefix("unix:") {
        if cfg.tls.is_some() {
            fail("[tls] is for tcp: listeners");
        }
        let _ = std::fs::remove_file(socket);
        let listener = tokio::net::UnixListener::bind(socket)
            .unwrap_or_else(|e| fail(format!("{socket}: {e}")));
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600))
                .unwrap_or_else(|e| fail(format!("{socket}: {e}")));
        }
        tracing::info!(listen = %cfg.listen, "towa-broker started");
        tokio::spawn(
            server
                .add_service(service)
                .serve_with_incoming(UnixListenerStream::new(listener)),
        )
    } else if let Some(addr) = cfg.listen.strip_prefix("tcp:") {
        let Some(tls) = &cfg.tls else {
            fail("a tcp: listener takes [tls] with client_ca: an answer is a value");
        };
        use tonic::transport::{Certificate, Identity, ServerTlsConfig};
        server = server
            .tls_config(
                ServerTlsConfig::new()
                    .identity(Identity::from_pem(read(&tls.cert), read(&tls.key)))
                    .client_ca_root(Certificate::from_pem(read(&tls.client_ca))),
            )
            .unwrap_or_else(|e| fail(e));
        let listener = tokio::net::TcpListener::bind(addr)
            .await
            .unwrap_or_else(|e| fail(format!("{addr}: {e}")));
        tracing::info!(listen = %cfg.listen, "towa-broker started");
        tokio::spawn(
            server
                .add_service(service)
                .serve_with_incoming(TcpListenerStream::new(listener)),
        )
    } else {
        fail("listen is unix:PATH or tcp:HOST:PORT");
    };
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .unwrap_or_else(|e| fail(e));
    tokio::select! {
        r = served => match r {
            Ok(Err(e)) => fail(e),
            Err(e) => fail(e),
            Ok(Ok(())) => {}
        },
        _ = term.recv() => tracing::info!("stopping"),
        _ = tokio::signal::ctrl_c() => tracing::info!("stopping"),
    }
}
