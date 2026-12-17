//! Reconciling: one task per machine brings it to its declaration, within the node's
//! room.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Notify;
use towa_node_proto::condition;
use towa_node_proto::v1::{
    DesiredState, ErrorDetail, ErrorKind, ImageState, MachineSpec, Phase, Restore, RestorePolicy,
    event,
};

use super::status::{allocated, set_condition};
use super::{COND_RECONCILING, MAX_ACTIONS, Node, Reservation, internal, now, phase_of};
use crate::runtime::cgroup::Ended;
use crate::runtime::{Failure, Observed, Runtime};
use crate::store::MachineRecord;

impl Node {
    /// One reconciler per machine: the lookup and the insertion under one
    /// lock, so two declarations at once do not start two.
    pub(super) fn wake_or_spawn(&self, id: &str) {
        let notify = {
            let mut wakers = self.inner.wakers.lock().unwrap();
            if let Some(n) = wakers.get(id) {
                n.notify_one();
                return;
            }
            let n = Arc::new(Notify::new());
            wakers.insert(id.to_owned(), n.clone());
            n
        };
        self.run_reconciler(id, notify);
    }

    /// Wakes the reconcilers of the machines that `which` picks among those declared (not
    /// tombstones). A reconciler busy when woken looks again once done (the wake is kept).
    pub(super) fn wake_where(&self, which: impl Fn(&MachineRecord, Option<Phase>) -> bool) {
        let ids: Vec<String> = {
            let st = self.state();
            st.machines
                .values()
                .filter(|r| !r.deleted && which(r, st.statuses.get(r.id()).map(|s| s.phase())))
                .map(|r| r.id().to_owned())
                .collect()
        };
        let wakers = self.inner.wakers.lock().unwrap();
        for id in ids {
            if let Some(n) = wakers.get(&id) {
                n.notify_one();
            }
        }
    }

    /// Wakes the machines waiting for `image` (imported or committed), and the machine it was
    /// committed from.
    pub(super) fn wake_for_image(&self, image: &str, committed_from: Option<&str>) {
        self.wake_where(|r, _| r.spec.image_id == image || Some(r.id()) == committed_from);
    }

    pub(super) fn spawn_reconciler(&self, id: &str) {
        let notify = Arc::new(Notify::new());
        self.inner
            .wakers
            .lock()
            .unwrap()
            .insert(id.to_owned(), notify.clone());
        self.run_reconciler(id, notify);
    }

    fn run_reconciler(&self, id: &str, notify: Arc<Notify>) {
        let node = self.clone();
        let id = id.to_owned();
        self.spawn(async move {
            node.reconcile_loop(&id, &notify).await;
            let mut wakers = node.inner.wakers.lock().unwrap();
            if wakers.get(&id).is_some_and(|n| Arc::ptr_eq(n, &notify)) {
                wakers.remove(&id);
            }
        });
    }

    async fn reconcile_loop(&self, id: &str, notify: &Notify) {
        let mut backoff = Duration::from_millis(200);
        // The generation given up on, with why. Not retried until it changes.
        let mut given_up: Option<(u64, ErrorDetail)> = None;
        let mut run = RunWatch::default();
        loop {
            let read = self.state().machines.get(id).cloned();
            let Some(record) = read.filter(|r| !r.deleted) else {
                return;
            };
            let generation = record.generation();
            let mut acted = false;
            let outcome = match &given_up {
                Some((g, detail)) if *g == generation => {
                    // Keep the phase true without acting.
                    self.refresh_phase(&record).await;
                    Err(Failure {
                        detail: detail.clone(),
                        permanent: true,
                    })
                }
                _ => {
                    given_up = None;
                    self.reconcile_once(&record, &mut acted).await
                }
            };
            if acted {
                // What was watched was the run before this step's action (stopped, suspended
                // or started here): its end is not a death, and the new run is watched anew.
                run.ended = None;
            }
            let wait = match outcome {
                Ok(step @ (Step::Done | Step::Recheck)) => {
                    if matches!(step, Step::Done) {
                        backoff = Duration::from_millis(200);
                    }
                    if record.spec.desired() == DesiredState::Deleted {
                        let deleted = record.clone();
                        match self.blocking(move |n| n.finish_deletion(&deleted)).await {
                            Finished::Done => return,
                            // A newer declaration came while deleting.
                            Finished::Newer => continue,
                            Finished::Failed => {
                                let w = backoff;
                                backoff = (backoff * 2).min(self.inner.config.max_backoff);
                                let _ = tokio::time::timeout(w, notify.notified()).await;
                                continue;
                            }
                        }
                    }
                    self.reconciled(id, generation);
                    if matches!(step, Step::Recheck) {
                        let w = backoff;
                        backoff = (backoff * 2).min(self.inner.config.max_backoff);
                        w
                    } else {
                        self.inner.config.resync
                    }
                }
                Ok(Step::Waiting(reason)) => {
                    self.update_status(id, |s| {
                        set_condition(s, COND_RECONCILING, true, reason, "");
                    });
                    self.inner.config.resync
                }
                Err(f) if f.permanent => {
                    given_up = Some((generation, f.detail.clone()));
                    self.update_status(id, |s| {
                        s.observed_generation = s.observed_generation.max(generation);
                        s.error = Some(f.detail.clone());
                        set_condition(
                            s,
                            COND_RECONCILING,
                            false,
                            condition::Reason::Failed,
                            &f.detail.message,
                        );
                    });
                    self.inner.config.resync
                }
                Err(f) => {
                    self.update_status(id, |s| {
                        s.error = Some(f.detail.clone());
                        set_condition(
                            s,
                            COND_RECONCILING,
                            true,
                            condition::Reason::Retrying,
                            &f.detail.message,
                        );
                    });
                    let w = backoff;
                    backoff = (backoff * 2).min(self.inner.config.max_backoff);
                    w
                }
            };
            // A permanent failure is not retried until the declaration changes,
            // but the machine is still looked at so its phase stays true.
            self.wait_or_end(&record, wait, notify, &mut run).await;
        }
    }

    /// The step reached the declaration: the status says so.
    fn reconciled(&self, id: &str, generation: u64) {
        self.update_status(id, |s| {
            s.observed_generation = s.observed_generation.max(generation);
            if s.generation == generation {
                s.error = None;
            }
            set_condition(
                s,
                COND_RECONCILING,
                false,
                condition::Reason::Reconciled,
                "",
            );
        });
    }

    /// Waits `wait` at most for a wake, or for the machine's run to end (watched from now if
    /// the last step saw it running and it was not watched yet). An end lets go of the
    /// machine's guest at once; a run that ended soon after it was watched (a crash loop)
    /// is looked at again only after a wait that grows with each such end.
    async fn wait_or_end(
        &self,
        record: &MachineRecord,
        wait: Duration,
        notify: &Notify,
        run: &mut RunWatch,
    ) {
        let id = record.id();
        if run.ended.is_none() && self.phase(id) == Some(Phase::Running) {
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
            tracing::info!(machine = %id, wait = ?w, "the machine's run ended soon after it started; starting it again after a wait");
            let _ = tokio::time::timeout(w, notify.notified()).await;
        }
    }

    fn phase(&self, id: &str) -> Option<Phase> {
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

    /// One step towards the declaration; `acted` set once it acted on the machine.
    async fn reconcile_once(
        &self,
        record: &MachineRecord,
        acted: &mut bool,
    ) -> Result<Step, Failure> {
        let id = record.id();
        let Some(rt) = self.inner.runtimes.get(&record.spec.runtime_class).cloned() else {
            return Err(Failure::permanent(
                ErrorKind::Unsupported,
                "the node has no such runtime class",
            ));
        };
        let mut observed = rt.observe(id).await?;
        self.update_status(id, |s| s.phase = phase_of(observed) as i32);
        for _ in 0..MAX_ACTIONS {
            let Some(action) = self.decide(&rt, record, observed).await? else {
                return Ok(self.settled(record));
            };
            // The disk is being committed: nothing touches it until that is done.
            if self.state().committing.values().any(|m| m == id) {
                return Ok(Step::Waiting(condition::Reason::Committing));
            }
            if !matches!(action, Action::Create) {
                self.inner.egress_checked.lock().unwrap().remove(id);
                self.inner.clock_checked.lock().unwrap().remove(id);
            }
            *acted = true;
            let result = match action {
                Action::Create => {
                    if let Some(waiting) = self.reserve_create(&record.spec)? {
                        return Ok(waiting);
                    }
                    rt.create(&record.spec).await
                }
                Action::Start => {
                    let net = match self.reserve_and_attach(&record.spec).await? {
                        Attached::Ready(net) => net,
                        Attached::EgressPending => {
                            return Ok(Step::Waiting(condition::Reason::EgressPending));
                        }
                    };
                    self.start_machine(&rt, record, net).await
                }
                Action::Suspend => self.suspend(&rt, id).await,
                Action::Restore => match self.restore(&rt, record).await {
                    Ok(Some(waiting)) => return Ok(waiting),
                    Ok(None) => Ok(()),
                    Err(f) => Err(f),
                },
                Action::Discard => rt.discard(id).await,
                Action::Stop => rt.stop(id).await,
                Action::Delete => match rt.delete(id).await {
                    Ok(()) => match &self.inner.config.egress {
                        // The address goes once kanata no longer has the machine.
                        Some(e) => e.egress.detach(id).await,
                        None => Ok(()),
                    },
                    Err(f) => Err(f),
                },
            };
            let seen = rt.observe(id).await;
            if let Ok(o) = seen {
                observed = o;
                self.update_status(id, |s| s.phase = phase_of(observed) as i32);
            }
            // The reservation ends once the phase shows what it was for.
            self.state().reserved.remove(id);
            result?;
            seen?;
        }
        Err(Failure::retry(
            ErrorKind::Internal,
            "the machine did not settle in the desired state",
        ))
    }

    /// What brings the machine from what is observed to what is declared; none once it is
    /// there (a running machine's clock and egress looked at, a deleted one's address let go).
    async fn decide(
        &self,
        rt: &Arc<dyn Runtime>,
        record: &MachineRecord,
        observed: Observed,
    ) -> Result<Option<Action>, Failure> {
        let id = record.id();
        let action = match (record.spec.desired(), observed) {
            (DesiredState::Running, Observed::Running) => {
                self.check_clock(rt, id).await;
                return self.egress_recheck(rt, record).await.map(|()| None);
            }
            (DesiredState::Stopped, Observed::Stopped) => return Ok(None),
            // Nothing runs to keep: a machine declared suspended that is stopped stays so.
            (DesiredState::Suspended, Observed::Suspended | Observed::Stopped) => {
                return Ok(None);
            }
            // Deleted once kanata let go of it too: a detach that failed after the
            // runtime's delete is tried again here, so its address is not leaked (and the
            // machine cannot be forgotten before).
            (DesiredState::Deleted, Observed::Absent) => {
                if let Some(e) = &self.inner.config.egress {
                    e.egress.detach(id).await?;
                }
                return Ok(None);
            }
            (
                DesiredState::Running | DesiredState::Stopped | DesiredState::Suspended,
                Observed::Absent,
            ) => Action::Create,
            (DesiredState::Running, Observed::Stopped) => Action::Start,
            (DesiredState::Running, Observed::Suspended) => Action::Restore,
            (DesiredState::Suspended, Observed::Running) => Action::Suspend,
            (DesiredState::Stopped | DesiredState::Deleted, Observed::Suspended) => Action::Discard,
            (DesiredState::Stopped | DesiredState::Deleted, Observed::Running) => Action::Stop,
            (DesiredState::Deleted, Observed::Stopped) => Action::Delete,
            (DesiredState::Unspecified, _) => {
                return Err(Failure::permanent(
                    ErrorKind::Unsupported,
                    "unsupported desired state",
                ));
            }
        };
        Ok(Some(action))
    }

    /// Starts a stopped machine with its room reserved and its egress attached, and configures
    /// and checks its egress.
    async fn start_machine(
        &self,
        rt: &Arc<dyn Runtime>,
        record: &MachineRecord,
        net: Option<crate::runtime::Net>,
    ) -> Result<(), Failure> {
        match rt.start(&record.spec, net.as_ref()).await {
            Ok(()) => match (&net, self.egress_of(&record.spec)) {
                (Some(n), Some(e)) => self.egress_configure(rt, e, record.id(), n.addr).await,
                _ => Ok(()),
            },
            Err(f) => Err(f),
        }
    }

    /// Suspends a running machine, if its guest can be restored (an agent from before stage 1f
    /// cannot set its clock, nor let go of a gVisor socket).
    async fn suspend(&self, rt: &Arc<dyn Runtime>, id: &str) -> Result<(), Failure> {
        let caps = rt.guest_capabilities(id).await?;
        if !caps
            .iter()
            .any(|c| c == towa_guest_proto::capability::RESTORE)
        {
            return Err(Failure::permanent(
                ErrorKind::Unsupported,
                "the guest agent cannot be restored (too old): stop and start the machine to update it",
            ));
        }
        let _turn = self
            .inner
            .suspends
            .acquire()
            .await
            .map_err(|_| Failure::retry(ErrorKind::Internal, "the node is shutting down"))?;
        rt.suspend(id).await
    }

    /// Restores a suspended machine, or by its restore policy boots it from its disk when its
    /// image cannot be restored here. Some step while it waits (for its egress configuration).
    async fn restore(
        &self,
        rt: &Arc<dyn Runtime>,
        record: &MachineRecord,
    ) -> Result<Option<Step>, Failure> {
        let id = record.id();
        let spec = &record.spec;
        if !self.restorable(rt, record).await? {
            // Observed stopped next: started from its disk.
            return Ok(None);
        }
        let _turn = self
            .inner
            .restores
            .acquire()
            .await
            .map_err(|_| Failure::retry(ErrorKind::Internal, "the node is shutting down"))?;
        let net = match self.reserve_and_attach(spec).await? {
            Attached::Ready(net) => net,
            Attached::EgressPending => {
                return Ok(Some(Step::Waiting(condition::Reason::EgressPending)));
            }
        };
        if let Err(f) = rt.restore(spec, net.as_ref()).await {
            self.restore_failed(rt, record, &f).await;
            return Err(f);
        }
        // The clock first: it stood still while the machine was suspended. Until it is set,
        // the running machine's reconciles try again (`clock_checked`).
        self.inner.clock_checked.lock().unwrap().remove(id);
        self.check_clock(rt, id).await;
        if let (Some(n), Some(e)) = (&net, self.egress_of(spec)) {
            // Not running until it holds; but suspended again rather than stopped, so its
            // processes are not lost to a check that may pass later.
            if let Err(f) = self.egress_check(rt, e, id, n.addr).await {
                self.suspend_again(rt, id).await;
                return Err(f.into_failure());
            }
        }
        self.update_status(id, |s| {
            s.last_restore = Some(Restore {
                generation: record.generation(),
                cold_boot: false,
                reason: String::new(),
                at: Some(now()),
            });
        });
        Ok(None)
    }

    /// Whether the machine's image was made by this node's runtime. If not, by its restore
    /// policy the restore fails for good, or the image is discarded (and told in the machine's
    /// status) so that the machine boots from its disk.
    async fn restorable(
        &self,
        rt: &Arc<dyn Runtime>,
        record: &MachineRecord,
    ) -> Result<bool, Failure> {
        let id = record.id();
        let made_by = rt.image_fingerprint(id).await?;
        let here = rt.class().fingerprint;
        if made_by.as_deref() == Some(here.as_str()) {
            return Ok(true);
        }
        let reason = format!(
            "the image was made by runtime {:?}, this node runs {here:?}",
            made_by.unwrap_or_default()
        );
        if record.spec.restore_policy() != RestorePolicy::ColdBoot {
            return Err(Failure::permanent(ErrorKind::RestoreIncompatible, reason));
        }
        rt.discard(id).await?;
        self.update_status(id, |s| {
            s.last_restore = Some(Restore {
                generation: record.generation(),
                cold_boot: true,
                reason,
                at: Some(now()),
            });
        });
        Ok(false)
    }

    /// After a failed restore, whether the machine was lost with it.
    async fn restore_failed(&self, rt: &Arc<dyn Runtime>, record: &MachineRecord, f: &Failure) {
        let id = record.id();
        // A restore that got as far as running the machine took its image with it: the
        // machine is lost and boots afresh next, which is told, never silent.
        if !matches!(rt.observe(id).await, Ok(Observed::Suspended)) {
            self.update_status(id, |s| {
                s.last_restore = Some(Restore {
                    generation: record.generation(),
                    cold_boot: true,
                    reason: format!(
                        "the restore failed once the machine ran: {}",
                        f.detail.message
                    ),
                    at: Some(now()),
                });
            });
        }
    }

    /// Suspends again a restored machine whose egress check failed; stops it if that fails.
    async fn suspend_again(&self, rt: &Arc<dyn Runtime>, id: &str) {
        let again = match self.inner.suspends.acquire().await {
            Ok(_turn) => rt.suspend(id).await,
            Err(_) => Err(Failure::retry(
                ErrorKind::Internal,
                "the node is shutting down",
            )),
        };
        if let Err(s) = again {
            tracing::warn!(machine = %id, error = %s.detail.message, "suspending again after a failed egress check; stopping it");
            if let Err(s) = rt.stop(id).await {
                tracing::warn!(machine = %id, error = %s.detail.message, "stopping after a failed egress check");
            }
        }
    }

    /// Sets a running machine's clock to the host's once under this process, if its guest can:
    /// after a restore, and after a towa-node restart (which may have resumed a VM that a
    /// restore left paused, before it was told). A failure is tried again soon (`Step::Recheck`).
    async fn check_clock(&self, rt: &Arc<dyn Runtime>, id: &str) {
        if self.inner.clock_checked.lock().unwrap().contains(id) {
            return;
        }
        let can = match rt.guest_capabilities(id).await {
            Ok(caps) => caps
                .iter()
                .any(|c| c == towa_guest_proto::capability::RESTORE),
            Err(_) => return,
        };
        if can && let Err(f) = rt.notify_restored(id).await {
            tracing::warn!(machine = %id, error = %f.detail.message, "setting the guest's clock; trying again later");
            return;
        }
        self.inner
            .clock_checked
            .lock()
            .unwrap()
            .insert(id.to_owned());
    }

    /// Done, or a recheck while a running machine's clock is not set yet.
    fn settled(&self, record: &MachineRecord) -> Step {
        let id = record.id();
        let clock_unset = record.spec.desired() == DesiredState::Running
            && self.phase(id) == Some(Phase::Running)
            && !self.inner.clock_checked.lock().unwrap().contains(id);
        if clock_unset {
            Step::Recheck
        } else {
            Step::Done
        }
    }

    async fn refresh_phase(&self, record: &MachineRecord) {
        if let Some(rt) = self.inner.runtimes.get(&record.spec.runtime_class)
            && let Ok(o) = rt.observe(record.id()).await
        {
            self.update_status(record.id(), |s| s.phase = phase_of(o) as i32);
        }
    }

    /// Reserves room for the machine's disk, if it can be made now.
    fn reserve_create(&self, spec: &MachineSpec) -> Result<Option<Step>, Failure> {
        let mut st = self.state();
        let image = st.images.get(&spec.image_id).cloned();
        match image {
            Some(img) if img.state() == ImageState::Ready => {
                // A machine that waited for its image (being committed) learns only now.
                self.check_image_class(&st, spec)
                    .map_err(|detail| Failure {
                        detail,
                        permanent: true,
                    })?;
                let disk = spec.resources.map(|r| r.disk_bytes).unwrap_or(0);
                if disk < img.size_bytes {
                    return Err(Failure::permanent(
                        ErrorKind::InvalidSpec,
                        "the disk is smaller than the image",
                    ));
                }
            }
            Some(_) => {
                return Err(Failure::permanent(
                    ErrorKind::ImageNotFound,
                    "the image is being deleted",
                ));
            }
            None if st.importing.contains(&spec.image_id) => {
                return Ok(Some(Step::Waiting(condition::Reason::ImagePending)));
            }
            None => {
                return Err(Failure::permanent(
                    ErrorKind::ImageNotFound,
                    "the node has no such image",
                ));
            }
        }
        let used = allocated(&st);
        let cap = &self.inner.config.capacity;
        let disk = spec.resources.map(|r| r.disk_bytes).unwrap_or(0);
        if used.machines >= cap.machines || used.disk_bytes + disk > cap.disk_bytes {
            return Err(Failure::retry(
                ErrorKind::NoCapacity,
                "not enough disk or machine slots on the node",
            ));
        }
        st.reserved
            .insert(spec.id.clone(), Reservation::Create(disk));
        Ok(None)
    }

    /// Reserves room to run the machine.
    fn reserve_start(&self, spec: &MachineSpec) -> Result<(), Failure> {
        let mut st = self.state();
        let used = allocated(&st);
        let cap = &self.inner.config.capacity;
        let res = spec.resources.unwrap_or_default();
        if used.vcpus + res.vcpus > cap.vcpus
            || used.memory_bytes + res.memory_bytes > cap.memory_bytes
        {
            return Err(Failure::retry(
                ErrorKind::NoCapacity,
                "not enough vcpus or memory on the node",
            ));
        }
        st.reserved.insert(spec.id.clone(), Reservation::Start(res));
        Ok(())
    }

    /// Reserves room to run the machine and attaches its egress, if it has one. The reservation
    /// is let go again unless the machine is ready to run.
    async fn reserve_and_attach(&self, spec: &MachineSpec) -> Result<Attached, Failure> {
        self.reserve_start(spec)?;
        let id = &spec.id;
        let net = match self.egress_of(spec) {
            None => None,
            Some(e) => match self.egress_attach(e, id).await {
                Ok(Some(n)) => Some(n),
                Ok(None) => {
                    self.state().reserved.remove(id);
                    return Ok(Attached::EgressPending);
                }
                Err(f) => {
                    self.state().reserved.remove(id);
                    return Err(f);
                }
            },
        };
        Ok(Attached::Ready(net))
    }

    /// Turns the machine into a tombstone, unless a newer declaration came
    /// in the meantime.
    fn finish_deletion(&self, record: &MachineRecord) -> Finished {
        let mut st = self.state();
        let id = record.id().to_owned();
        match st.machines.get(&id) {
            Some(cur) if cur.generation() == record.generation() => {}
            _ => return Finished::Newer,
        }
        let tomb = MachineRecord {
            spec: record.spec.clone(),
            deleted: true,
        };
        let Some(mut status) = st.statuses.get(&id).cloned() else {
            return Finished::Done;
        };
        status.phase = Phase::Deleted as i32;
        status.observed_generation = record.generation();
        status.error = None;
        status.conditions.clear();
        let revision = match self.store().write(|tx| {
            tx.put_machine(&tomb)?;
            Ok(tx.bump())
        }) {
            Ok(r) => r,
            Err(e) => {
                internal(e);
                return Finished::Failed;
            }
        };
        st.machines.insert(id.clone(), tomb);
        st.guests.phase_changed(&id, Phase::Running, Phase::Deleted);
        st.statuses.insert(id, status.clone());
        Self::emit(&mut st, revision, event::Object::Machine(status));
        drop(st);
        self.inner.machines_changed.notify_waiters();
        Finished::Done
    }
}

/// What came of turning a deleted machine into a tombstone.
enum Finished {
    Done,
    /// A newer declaration came while deleting: reconcile it.
    Newer,
    /// The store failed: try again after a pause.
    Failed,
}

enum Step {
    Done,
    /// At the declaration, but something is tried again soon (with the backoff): a running
    /// machine's clock that could not be set yet.
    Recheck,
    Waiting(condition::Reason),
}

/// The run of a machine that a reconciler watches for its end.
struct RunWatch {
    /// Resolves when the run ends (it died, or was stopped or suspended): looked at then, not
    /// only at the next resync.
    ended: Option<Ended>,
    /// Since when `ended` was watched (about when the run started, if the step started it).
    since: tokio::time::Instant,
    /// How long to wait before looking again after the next run that ends within
    /// `Config::stable_run`.
    crash_wait: Duration,
}

impl Default for RunWatch {
    fn default() -> Self {
        RunWatch {
            ended: None,
            since: tokio::time::Instant::now(),
            crash_wait: Duration::ZERO,
        }
    }
}

enum Action {
    Create,
    Start,
    Stop,
    Delete,
    Suspend,
    Restore,
    Discard,
}

/// A machine about to run: ready, with its egress if it has one, or waiting for the egress
/// configuration to name it.
enum Attached {
    Ready(Option<crate::runtime::Net>),
    EgressPending,
}
