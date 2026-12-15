//! The guest agent, over the socket it makes in the sandbox's `io/`.

use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::Duration;

use tokio::net::UnixStream;
use tonic::transport::Channel;
use towa_node_proto::v1::ErrorKind;

use super::Gvisor;
use crate::runtime::{Failure, Result, guest};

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
    /// `hostname`: empty after a restore, which keeps the one the sandbox had.
    pub(super) async fn wait_for_agent(
        &self,
        sandbox: &str,
        machine_id: &str,
        hostname: &str,
    ) -> Result<()> {
        let ended = || {
            self.processes(sandbox)
                .is_ok_and(|p| p.is_empty())
                .then(|| {
                    Failure::retry(
                        ErrorKind::GuestUnreachable,
                        format!("the sandbox ended while starting (see {sandbox}.console)"),
                    )
                })
        };
        guest::wait_for_agent(
            self.cfg.boot_timeout,
            (machine_id, hostname),
            || self.channel(sandbox),
            ended,
        )
        .await
    }

    pub(super) async fn channel(&self, sandbox: &str) -> Result<Channel> {
        let sock = self.socket(sandbox);
        guest::channel(move || {
            let sock = sock.clone();
            async move { dial_socket(&sock).await }
        })
        .await
    }
}
