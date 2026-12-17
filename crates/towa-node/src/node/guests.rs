//! The guest agents of running machines as the data plane uses them: a connection for short
//! calls, and what the agent can do (its Hello), kept while the machine runs.
//!
//! What is kept goes when the machine leaves running (as the reconciler sees it), and when a
//! call over the kept connection finds the guest unreachable. Streams that live long (exec,
//! files, ports) do not share the kept connection: each has its own, so that one stalled
//! stream's HTTP/2 window does not hold up the machine's other streams.

use std::collections::HashMap;
use std::sync::Arc;

use tonic::transport::Channel;
use towa_guest_proto::v1 as guest;
use towa_guest_proto::v1::guest_client::GuestClient;
use towa_node_proto::v1::{ErrorDetail, ErrorKind, Phase};

use super::{Node, State};
use crate::runtime::Runtime;

/// A running machine's guest agent, as kept.
#[derive(Clone)]
pub struct Guest {
    /// For short calls (Hello, stat, the list of execs).
    pub channel: Channel,
    /// What it reported in Hello.
    pub capabilities: Arc<[String]>,
}

impl Guest {
    pub fn can(&self, capability: &str) -> bool {
        self.capabilities.iter().any(|c| c == capability)
    }
}

/// The kept guests, under the node's state lock.
#[derive(Default)]
pub(super) struct Guests {
    kept: HashMap<String, Guest>,
    /// Bumped for a machine whenever what is kept of it goes: a Hello that began before is not
    /// kept.
    epochs: HashMap<String, u64>,
}

impl Guests {
    fn epoch(&self, id: &str) -> u64 {
        self.epochs.get(id).copied().unwrap_or(0)
    }

    /// Lets go of what is kept of the machine.
    pub(super) fn forget(&mut self, id: &str) {
        self.kept.remove(id);
        *self.epochs.entry(id.to_owned()).or_default() += 1;
    }

    /// Lets go of what is kept of a machine no longer running (and of its epoch, once it is
    /// gone).
    pub(super) fn phase_changed(&mut self, id: &str, old: Phase, new: Phase) {
        if old == Phase::Running && new != Phase::Running {
            self.forget(id);
        }
        if new == Phase::Deleted {
            self.epochs.remove(id);
        }
    }
}

impl Node {
    /// The running machine's guest: kept, or reached and asked Hello now (and kept, if the
    /// machine still runs as it did).
    pub async fn guest(&self, id: &str, rt: &Arc<dyn Runtime>) -> Result<Guest, ErrorDetail> {
        let epoch = {
            let st = self.state();
            if let Some(g) = st.guests.kept.get(id) {
                return Ok(g.clone());
            }
            st.guests.epoch(id)
        };
        let channel = rt.guest(id).await.map_err(|f| f.detail)?;
        let hello = GuestClient::new(channel.clone())
            .hello(guest::HelloRequest {
                machine_id: id.into(),
                // Left as the start set it.
                hostname: String::new(),
            })
            .await
            .map_err(|s| {
                ErrorDetail::new(
                    ErrorKind::GuestUnreachable,
                    format!("hello: {}", s.message()),
                )
            })?
            .into_inner();
        let g = Guest {
            channel,
            capabilities: hello.capabilities.into(),
        };
        let mut st = self.state();
        if running(&st, id) && st.guests.epoch(id) == epoch {
            st.guests.kept.insert(id.to_owned(), g.clone());
        }
        Ok(g)
    }

    /// Lets go of what is kept of the machine's guest (a call over it failed).
    pub fn forget_guest(&self, id: &str) {
        self.state().guests.forget(id);
    }
}

fn running(st: &State, id: &str) -> bool {
    st.statuses.get(id).map(|s| s.phase()) == Some(Phase::Running)
}
