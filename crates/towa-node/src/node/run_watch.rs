//! A reconciler's watch on its machine's run: what tells it the run ended (`Runtime::ended`),
//! and the wait before a machine whose runs keep ending soon is started again.

use std::time::Duration;

use tokio::sync::Notify;
use towa_node_proto::condition;
use towa_node_proto::v1::Phase;

use super::status::set_condition;
use super::{COND_RECONCILING, Node};
use crate::runtime::cgroup::Ended;
use crate::store::MachineRecord;

impl Node {
    /// Waits `wait` at most for a wake, or for the machine's run to end (watched from now if
    /// the step just taken saw it running at its end, `seen`, and it was not watched yet: a
    /// machine the step stopped is not watched, nor is its end a death). An end lets
    /// go of the machine's guest at once; a run that ended soon after it was watched (a crash
    /// loop) is looked at again only after a wait that grows with each such end.
    pub(super) async fn wait_or_end(
        &self,
        record: &MachineRecord,
        wait: Duration,
        notify: &Notify,
        run: &mut RunWatch,
        seen: &Seen,
    ) {
        let id = record.id();
        if run.ended.is_none() && seen.running {
            // Already resolved if the run ended since the step saw it: looked at at once.
            run.ended = self.ended_of(record).await;
            run.since = tokio::time::Instant::now();
        }
        let died = tokio::select! {
            _ = tokio::time::timeout(wait, notify.notified()) => false,
            () = async {
                match run.ended.as_mut() {
                    Some(e) => e.await,
                    None => std::future::pending().await,
                }
            } => true,
        };
        if !died {
            return;
        }
        run.ended = None;
        // Its guest went with it: not kept until the phase is seen.
        self.forget_guest(id);
        let stable = self.inner.config.stable_run;
        if run.since.elapsed() >= stable {
            run.crash_wait = Duration::ZERO;
            return;
        }
        let w = run.crash_wait;
        run.crash_wait = (w * 2)
            .max(Duration::from_secs(1))
            .min(self.inner.config.max_backoff);
        if !w.is_zero() {
            self.refresh_phase(record).await;
            // The others do not wait for it meanwhile: it asks for room again after the wait.
            self.leave_queue(id);
            const WHY: &str =
                "the machine's run ended soon after it started; starting it again after a wait";
            // A machine given up on keeps its Failed condition: it is only looked at.
            if !seen.given_up {
                self.update_status(id, |s| {
                    set_condition(s, COND_RECONCILING, true, condition::Reason::Retrying, WHY);
                });
            }
            tracing::info!(machine = %id, wait = ?w, "{WHY}");
            self.crash_wait(record, w, notify).await;
        }
    }

    /// Waits `w`, or less if the machine's declaration changes meanwhile: other wakes (an
    /// egress configuration put, an image imported) do not cut a crash loop's wait short.
    async fn crash_wait(&self, record: &MachineRecord, w: Duration, notify: &Notify) {
        let until = tokio::time::Instant::now() + w;
        while tokio::time::timeout_at(until, notify.notified())
            .await
            .is_ok()
        {
            let changed = self
                .state()
                .machines
                .get(record.id())
                .is_none_or(|r| r.deleted || r.generation() != record.generation());
            if changed {
                return;
            }
        }
    }

    pub(super) fn phase(&self, id: &str) -> Option<Phase> {
        self.state().statuses.get(id).map(|s| s.phase())
    }

    /// What resolves when the machine's run ends (at once if it no longer runs), if its class
    /// can tell.
    async fn ended_of(&self, record: &MachineRecord) -> Option<Ended> {
        let rt = self.inner.runtimes.get(&record.spec.runtime_class)?.clone();
        match rt.ended(record.id()).await {
            Ok(e) => e,
            Err(f) => {
                tracing::debug!(machine = record.id(), error = %f.detail.message, "watching for the machine's end");
                None
            }
        }
    }
}

/// The run of a machine that a reconciler watches for its end.
pub(super) struct RunWatch {
    /// Resolves when the run ends (it died, or was stopped or suspended): looked at then, not
    /// only at the next resync.
    pub(super) ended: Option<Ended>,
    /// Since when `ended` was watched (about when the run started, if the step started it).
    pub(super) since: tokio::time::Instant,
    /// How long to wait before looking again after the next run that ends within
    /// `Config::stable_run`.
    pub(super) crash_wait: Duration,
    /// The generation the crash wait and the recheck's backoff grew under: a new declaration
    /// starts them again (as does a step that acted, for the recheck).
    pub(super) generation: u64,
    /// The backoff of `Step::Recheck`.
    pub(super) recheck: Duration,
}

impl Default for RunWatch {
    fn default() -> Self {
        RunWatch {
            ended: None,
            since: tokio::time::Instant::now(),
            crash_wait: Duration::ZERO,
            generation: 0,
            recheck: Duration::from_millis(200),
        }
    }
}

impl RunWatch {
    /// The declaration the next step works on.
    pub(super) fn declared(&mut self, generation: u64) {
        if generation != self.generation {
            self.generation = generation;
            self.crash_wait = Duration::ZERO;
            self.recheck = Duration::from_millis(200);
        }
    }
}

/// What a step saw.
#[derive(Default)]
pub(super) struct Seen {
    /// It acted on the machine.
    pub(super) acted: bool,
    /// Its last observation (of its own) found the machine running.
    pub(super) running: bool,
    /// The declaration was given up on: the step only observed.
    pub(super) given_up: bool,
}
