//! The guest agent, over Firecracker's hybrid vsock.

use std::path::Path;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tonic::transport::Channel;

use super::{AGENT_PORT, Firecracker};
use crate::runtime::{Result, guest};

/// Opens a connection to the guest's vsock port through Firecracker's
/// hybrid vsock socket.
async fn dial_vsock(uds: &Path, port: u32) -> std::io::Result<UnixStream> {
    // A guest that hangs must not hang its stop: everything has a deadline.
    tokio::time::timeout(Duration::from_secs(2), dial_vsock_inner(uds, port))
        .await
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "vsock connect timed out"))?
}

async fn dial_vsock_inner(uds: &Path, port: u32) -> std::io::Result<UnixStream> {
    let mut s = UnixStream::connect(uds).await?;
    s.write_all(format!("CONNECT {port}\n").as_bytes()).await?;
    // One byte at a time: the guest's first HTTP/2 frame may follow the
    // acknowledgement at once, and must stay in the socket.
    let mut line = Vec::new();
    loop {
        let b = s.read_u8().await?;
        if b == b'\n' {
            break;
        }
        line.push(b);
        if line.len() > 64 {
            return Err(std::io::Error::other("an overlong vsock acknowledgement"));
        }
    }
    if !line.starts_with(b"OK ") {
        return Err(std::io::Error::other(format!(
            "vsock connect refused: {}",
            String::from_utf8_lossy(&line)
        )));
    }
    Ok(s)
}

impl Firecracker {
    /// `hostname`: empty after a restore, which keeps the one the VM had.
    pub(super) async fn wait_for_agent(
        &self,
        jail: &str,
        machine_id: &str,
        hostname: &str,
    ) -> Result<()> {
        guest::wait_for_agent(
            self.cfg.boot_timeout,
            (machine_id, hostname),
            || self.channel(jail),
            || None,
        )
        .await
    }

    pub(super) async fn channel(&self, jail: &str) -> Result<Channel> {
        let uds = self.jail_root(jail).join("v.sock");
        guest::channel(move || {
            let uds = uds.clone();
            async move { dial_vsock(&uds, AGENT_PORT).await }
        })
        .await
    }
}
