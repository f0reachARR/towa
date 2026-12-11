//! The guest agent, over Firecracker's hybrid vsock.

use std::path::Path;
use std::time::Duration;

use hyper_util::rt::TokioIo;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tonic::transport::{Channel, Endpoint, Uri};
use towa_guest_proto::v1::HelloRequest;
use towa_guest_proto::v1::guest_client::GuestClient;
use towa_node_proto::v1::ErrorKind;

use super::{AGENT_PORT, Firecracker};
use crate::runtime::{Failure, Result};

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
    pub(super) async fn wait_for_agent(&self, jail: &str, machine_id: &str) -> Result<()> {
        let deadline = tokio::time::Instant::now() + self.cfg.boot_timeout;
        let mut last = String::new();
        while tokio::time::Instant::now() < deadline {
            match self.channel(jail).await {
                Ok(ch) => {
                    let mut client = GuestClient::new(ch);
                    let hello = client.hello(HelloRequest {
                        machine_id: machine_id.into(),
                    });
                    match tokio::time::timeout(Duration::from_secs(2), hello).await {
                        Ok(Ok(_)) => return Ok(()),
                        Ok(Err(e)) => last = e.to_string(),
                        Err(_) => last = "hello timed out".into(),
                    }
                }
                Err(e) => last = e.detail.message,
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Err(Failure::retry(
            ErrorKind::GuestUnreachable,
            format!("the guest agent did not answer: {last}"),
        ))
    }

    pub(super) async fn channel(&self, jail: &str) -> Result<Channel> {
        let uds = self.jail_root(jail).join("v.sock");
        Endpoint::from_static("http://guest")
            .connect_with_connector(tower::service_fn(move |_: Uri| {
                let uds = uds.clone();
                async move { dial_vsock(&uds, AGENT_PORT).await.map(TokioIo::new) }
            }))
            .await
            .map_err(|e| Failure::retry(ErrorKind::GuestUnreachable, format!("{e:?}")))
    }
}
