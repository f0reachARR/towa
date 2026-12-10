//! towa-mcp CONFIG.toml (docs/design/mcp.md).

use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    /// Where MCP clients connect: `127.0.0.1:8090`. No TLS yet: a loopback address, or behind
    /// a proxy that ends TLS.
    listen: std::net::SocketAddr,
    /// towa-api's base URL.
    api_url: String,
    /// The `Host` values accepted (default: loopback names). A proxy's public name goes here.
    #[serde(default = "default_hosts")]
    allowed_hosts: Vec<String>,
}

fn default_hosts() -> Vec<String> {
    ["localhost", "127.0.0.1", "::1"]
        .map(str::to_owned)
        .to_vec()
}

fn fail(what: impl std::fmt::Display) -> ! {
    eprintln!("towa-mcp: {what}");
    std::process::exit(1);
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
        .init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [path] = &args[..] else {
        eprintln!("usage: towa-mcp CONFIG.toml");
        std::process::exit(2);
    };
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| fail(format!("{path}: {e}")));
    let cfg: Config = toml::from_str(&text).unwrap_or_else(|e| fail(format!("{path}: {e}")));
    if cfg.allowed_hosts.is_empty() {
        // rmcp checks no Host at all with an empty list.
        fail(format!("{path}: allowed_hosts is empty"));
    }
    let app = towa_mcp::router(&towa_mcp::Settings {
        api_url: cfg.api_url.clone(),
        allowed_hosts: cfg.allowed_hosts.clone(),
    });
    let listener = tokio::net::TcpListener::bind(cfg.listen)
        .await
        .unwrap_or_else(|e| fail(format!("{}: {e}", cfg.listen)));
    tracing::info!(listen = %cfg.listen, api = %cfg.api_url, path = towa_mcp::PATH, "towa-mcp started");
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .unwrap_or_else(|e| fail(e));
    tokio::select! {
        r = axum::serve(listener, app) => if let Err(e) = r { fail(e) },
        _ = term.recv() => tracing::info!("stopping"),
        _ = tokio::signal::ctrl_c() => tracing::info!("stopping"),
    }
}
