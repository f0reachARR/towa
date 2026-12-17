//! The guest agent, over the socket it makes in the sandbox's `io/`.

use tonic::transport::Channel;
use towa_node_proto::v1::ErrorKind;

use super::Gvisor;
use crate::runtime::{Failure, Result, guest};

impl Gvisor {
    /// `hostname`: empty after a restore, which keeps the one the sandbox had.
    pub(super) async fn wait_for_agent(
        &self,
        sandbox: &str,
        machine_id: &str,
        hostname: &str,
    ) -> Result<()> {
        let ended = || {
            matches!(self.cgroup(sandbox).populated(), Ok(false)).then(|| {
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
            // Not through a link the sandbox may have put in its place.
            async move { sock.connect().await }
        })
        .await
    }
}
