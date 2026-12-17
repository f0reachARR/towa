//! The running execs of each machine, reported as `MachineStatus.running_execs`: towa-api
//! counts them as an implicit Lease and does not suspend an idle machine while any run (ADR 3).
//!
//! The guest agent holds the execs (they outlive their streams and a towa-node restart), so the
//! count is its list's running entries. The node lists again when something may have changed:
//! when an exec stream it relays opens or ends, when a machine becomes running (a restore brings
//! its execs back, and machines found running at start are looked at once), and every
//! `exec_poll` while the last count is not zero (an exec that ends with nobody attached is seen
//! only so). A guest that cannot list (no `exec.list`) is counted by the exec streams open
//! through this node only. A machine that is not running counts 0.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use towa_guest_proto::capability as guest_cap;
use towa_guest_proto::v1 as guest;
use towa_guest_proto::v1::guest_client::GuestClient;
use towa_node_proto::v1::Phase;

use super::Node;

/// What the node knows of each machine's execs. Taken after the node's state lock, never
/// before it.
#[derive(Default)]
pub(super) struct ExecCounts {
    /// Exec streams relayed now.
    open: HashMap<String, u32>,
    /// Running execs in the guest's last list (none: never listed, or it cannot list).
    listed: HashMap<String, u32>,
    /// Machines to list again soon.
    dirty: HashSet<String>,
    /// Lists that failed in a row, per running machine: asked again at each poll, and after
    /// `MAX_FAILURES` the guest's list is no longer trusted (open streams count alone), so that
    /// a guest that stopped answering does not hold its machine off idle suspend for ever.
    failed: HashMap<String, u32>,
}

impl ExecCounts {
    fn count(&self, id: &str) -> u32 {
        let open = self.open.get(id).copied().unwrap_or(0);
        open.max(self.listed.get(id).copied().unwrap_or(0))
    }

    /// Forgets the guest's list of a machine no longer running.
    pub(super) fn left_running(&mut self, id: &str) {
        self.listed.remove(id);
        self.failed.remove(id);
    }
}

/// How long a burst of changes is let gather before listing.
const SETTLE: Duration = Duration::from_millis(200);
/// How long a guest has to list its execs.
const LIST_TIMEOUT: Duration = Duration::from_secs(10);
/// Lists that fail in a row before the guest's last list is dropped.
const MAX_FAILURES: u32 = 3;

/// An exec stream relayed to a machine: counted while it lives.
pub struct ExecStream {
    node: Node,
    id: String,
}

impl Drop for ExecStream {
    fn drop(&mut self) {
        {
            let mut c = self.node.inner.execs.lock().unwrap();
            if let Some(n) = c.open.get_mut(&self.id) {
                *n = n.saturating_sub(1);
                if *n == 0 {
                    c.open.remove(&self.id);
                }
            }
        }
        // Not reported here: the exec may run on detached. The list says.
        self.node.execs_changed(&self.id);
    }
}

impl Node {
    /// Counts an exec stream relayed to the machine until the returned value is dropped. A
    /// count that was 0 is reported at once.
    pub fn exec_stream(&self, id: &str) -> ExecStream {
        *self
            .inner
            .execs
            .lock()
            .unwrap()
            .open
            .entry(id.to_owned())
            .or_default() += 1;
        self.report_execs(id, true);
        self.execs_changed(id);
        ExecStream {
            node: self.clone(),
            id: id.to_owned(),
        }
    }

    /// Lists the machine's execs again soon.
    pub(super) fn execs_changed(&self, id: &str) {
        self.inner.execs.lock().unwrap().dirty.insert(id.to_owned());
        self.inner.execs_wake.notify_one();
    }

    /// Reports the machine's count if it changed (with `only_from_zero`, only if it was 0).
    /// Under the state lock, so that two reports land in the order their counts were read.
    fn report_execs(&self, id: &str, only_from_zero: bool) {
        self.report_listed(id, only_from_zero, |_| {});
    }

    /// As `report_execs`, with `f` applied to the counts first, only if the machine runs (under
    /// the state lock: a list that ended after the machine left running is not kept).
    fn report_listed(&self, id: &str, only_from_zero: bool, f: impl FnOnce(&mut ExecCounts)) {
        self.update_status(id, |s| {
            if s.phase() != Phase::Running {
                return;
            }
            let mut c = self.inner.execs.lock().unwrap();
            f(&mut c);
            if only_from_zero && s.running_execs != 0 {
                return;
            }
            s.running_execs = c.count(id);
        });
    }

    /// Lists the execs of the machines marked, and of those whose count is not 0 every
    /// `exec_poll`, until the node shuts down.
    pub(super) async fn watch_execs(self) {
        let poll = self.inner.config.exec_poll;
        // The machines found running are listed first: their execs ran on meanwhile.
        let mut next_poll = tokio::time::Instant::now();
        {
            let st = self.state();
            let mut c = self.inner.execs.lock().unwrap();
            c.dirty.extend(
                st.statuses
                    .values()
                    .filter(|s| s.phase() == Phase::Running)
                    .map(|s| s.id.clone()),
            );
        }
        self.inner.execs_wake.notify_one();
        loop {
            let woken = tokio::select! {
                _ = self.inner.execs_wake.notified() => true,
                _ = tokio::time::sleep_until(next_poll) => false,
            };
            if woken {
                tokio::time::sleep(SETTLE).await;
            }
            let mut ids: HashSet<String> =
                std::mem::take(&mut self.inner.execs.lock().unwrap().dirty);
            if tokio::time::Instant::now() >= next_poll {
                next_poll = tokio::time::Instant::now() + poll;
                let st = self.state();
                ids.extend(
                    st.statuses
                        .values()
                        .filter(|s| s.running_execs != 0)
                        .map(|s| s.id.clone()),
                );
                ids.extend(self.inner.execs.lock().unwrap().failed.keys().cloned());
            }
            for id in ids {
                self.list_execs(&id).await;
            }
        }
    }

    /// Asks the machine's guest for its running execs and reports the count. A guest that
    /// cannot list is counted by its open streams. One that fails to answer keeps its last
    /// count and is asked again at each poll; after `MAX_FAILURES` in a row, its list is dropped.
    async fn list_execs(&self, id: &str) {
        let Ok((rt, _)) = self.running(id) else {
            return;
        };
        let asked = self.ask_guest(id, &rt).await;
        self.report_listed(id, false, |c| match asked {
            Ok(listed) => {
                c.failed.remove(id);
                match listed {
                    Some(n) => c.listed.insert(id.to_owned(), n),
                    None => c.listed.remove(id),
                };
            }
            Err(e) => {
                let n = c.failed.entry(id.to_owned()).or_default();
                *n += 1;
                tracing::debug!(machine = id, error = %e, failures = *n, "listing execs");
                if *n >= MAX_FAILURES {
                    c.listed.remove(id);
                }
            }
        });
    }

    /// The running execs the guest lists; none if it cannot list.
    async fn ask_guest(
        &self,
        id: &str,
        rt: &std::sync::Arc<dyn crate::runtime::Runtime>,
    ) -> Result<Option<u32>, String> {
        let g = self.guest(id, rt).await.map_err(|e| e.message)?;
        if !g.can(guest_cap::EXEC_LIST) {
            return Ok(None);
        }
        let mut client = GuestClient::new(g.channel);
        let asked = client.list_execs(guest::ListExecsRequest {});
        match tokio::time::timeout(LIST_TIMEOUT, asked).await {
            Ok(Ok(r)) => Ok(Some(running(&r.into_inner()))),
            Ok(Err(s)) => {
                // The agent may have been restarted or replaced: asked anew next time.
                self.forget_guest(id);
                Err(s.message().to_owned())
            }
            Err(_) => Err("the guest did not answer within 10 s".into()),
        }
    }
}

fn running(r: &guest::ListExecsResponse) -> u32 {
    r.execs
        .iter()
        .filter(|e| e.state() == guest::ExecState::Running)
        .count() as u32
}
