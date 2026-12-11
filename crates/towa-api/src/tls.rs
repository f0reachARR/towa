//! TLS of the gRPC listeners on TCP: the source API's and towa-broker's. Both require client
//! certificates of their `client_ca`.

use std::path::Path;
use std::time::Duration;

use tonic::transport::{Certificate, Identity, ServerTlsConfig};

/// How long a TCP connection may take to finish its TLS handshake: one that stalls is closed
/// then, not kept open by a client that never finishes.
pub const HANDSHAKE: Duration = Duration::from_secs(10);

/// Makes aws-lc-rs the process's rustls provider. With both ring and aws-lc-rs built in (the
/// workspace has both), rustls cannot choose by itself, and building a TLS configuration
/// without a provider panics. One already installed stays.
pub fn install_provider() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}

/// A listener's TLS from its files: its certificate and key (readable by its owner only), and
/// the CA of its clients' certificates, which every client must present. Installs the
/// provider first (`install_provider`).
pub fn server_config(cert: &Path, key: &Path, client_ca: &Path) -> anyhow::Result<ServerTlsConfig> {
    install_provider();
    Ok(ServerTlsConfig::new()
        .identity(Identity::from_pem(read(cert)?, read_private(key)?))
        .client_ca_root(Certificate::from_pem(read(client_ca)?))
        .timeout(HANDSHAKE))
}

fn read(p: &Path) -> anyhow::Result<Vec<u8>> {
    std::fs::read(p).map_err(|e| anyhow::anyhow!("{}: {e}", p.display()))
}

/// A private key's file: readable by its owner only, like the credential keys.
fn read_private(p: &Path) -> anyhow::Result<Vec<u8>> {
    use std::os::unix::fs::PermissionsExt;
    let meta = std::fs::metadata(p).map_err(|e| anyhow::anyhow!("{}: {e}", p.display()))?;
    anyhow::ensure!(
        meta.permissions().mode() & 0o077 == 0,
        "{}: readable by others (chmod 600)",
        p.display()
    );
    read(p)
}
