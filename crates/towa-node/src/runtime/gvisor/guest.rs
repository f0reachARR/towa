//! The guest agent, over the socket it makes in the sandbox's `io/`.

use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::Duration;

use hyper_util::rt::TokioIo;
use tokio::net::UnixStream;
use tonic::transport::{Channel, Endpoint, Uri};
use towa_guest_proto::v1::HelloRequest;
use towa_guest_proto::v1::guest_client::GuestClient;
use towa_node_proto::v1::ErrorKind;

use super::Gvisor;
use crate::runtime::{Failure, Result};

/// Opens the socket without following a link the sandbox may have put in its
/// place, and connects to that very inode.
async fn dial_socket(path: &Path) -> std::io::Result<UnixStream> {
    use std::os::unix::fs::FileTypeExt;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    if !file.metadata()?.file_type().is_socket() {
        return Err(std::io::Error::other(format!(
            "{} is not a socket",
            path.display()
        )));
    }
    let via = format!("/proc/self/fd/{}", file.as_raw_fd());
    // A hung sandbox must not hang its stop.
    let s = tokio::time::timeout(Duration::from_secs(2), UnixStream::connect(via))
        .await
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "connect timed out"))??;
    drop(file);
    Ok(s)
}

impl Gvisor {
    pub(super) async fn wait_for_agent(&self, sandbox: &str, machine_id: &str) -> Result<()> {
        let deadline = tokio::time::Instant::now() + self.cfg.boot_timeout;
        let mut last = String::new();
        while tokio::time::Instant::now() < deadline {
            match self.channel(sandbox).await {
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
            if self.processes(sandbox).is_ok_and(|p| p.is_empty()) {
                return Err(Failure::retry(
                    ErrorKind::GuestUnreachable,
                    format!("the sandbox ended while starting (see {sandbox}.console)"),
                ));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Err(Failure::retry(
            ErrorKind::GuestUnreachable,
            format!("the guest agent did not answer: {last}"),
        ))
    }

    pub(super) async fn channel(&self, sandbox: &str) -> Result<Channel> {
        let sock = self.socket(sandbox);
        Endpoint::from_static("http://guest")
            .connect_with_connector(tower::service_fn(move |_: Uri| {
                let sock = sock.clone();
                async move { dial_socket(&sock).await.map(TokioIo::new) }
            }))
            .await
            .map_err(|e| Failure::retry(ErrorKind::GuestUnreachable, format!("{e:?}")))
    }
}
