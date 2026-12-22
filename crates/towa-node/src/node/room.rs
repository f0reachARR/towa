//! The node's vCPUs and memory for running machines: who gets them, and in which order.
//!
//! Only machines that run (or are being started) hold vCPUs and memory: a stopped or suspended
//! one gives its room up, and asks again to run. Machines that find no room wait in a queue, in
//! the order they asked. Only the first may take room, so a large machine is not passed by
//! smaller ones for ever. The queue is in memory: after a towa-node restart the machines ask
//! again, in no particular order.

use towa_node_proto::v1::{DesiredState, ErrorDetail, ErrorKind, MachineSpec, Phase};

use super::status::allocated;
use super::{Node, Reservation, State, err};
use crate::runtime::Failure;

/// A machine in the queue.
pub(super) struct Waiting {
    id: String,
    /// False while something else than room holds it up: it keeps its place, and the others
    /// do not wait for it.
    ready: bool,
}

impl Waiting {
    fn new(id: &str) -> Self {
        Waiting {
            id: id.to_owned(),
            ready: true,
        }
    }
}

/// What a machine waiting for room says (its status's error). Always the same text: towa-api
/// tells every change of it as an event.
pub(super) fn waiting_for_room() -> ErrorDetail {
    err(
        ErrorKind::NoCapacity,
        "waiting for room: not enough vcpus or memory on the node",
    )
}

impl Node {
    /// Reserves room to run the machine; false when it has to wait (it is in the queue then).
    pub(super) fn reserve_start(&self, spec: &MachineSpec) -> Result<bool, Failure> {
        let cap = &self.inner.config.capacity;
        let res = spec.resources.unwrap_or_default();
        if res.vcpus > cap.vcpus || res.memory_bytes > cap.memory_bytes {
            // The node was given less since the machine was made: it would hold up the queue.
            return Err(Failure::retry(
                ErrorKind::NoCapacity,
                "the machine is larger than the node",
            ));
        }
        let waited = {
            let mut st = self.state();
            // One left by a step whose end was not seen: not counted against itself.
            st.reserved.remove(&spec.id);
            match st.waiting.iter_mut().find(|w| w.id == spec.id) {
                Some(w) => w.ready = true,
                None => st.waiting.push(Waiting::new(&spec.id)),
            }
            let used = allocated(&st);
            let first = st.waiting.iter().find(|w| w.ready);
            let fits = used.vcpus.saturating_add(res.vcpus) <= cap.vcpus
                && used.memory_bytes.saturating_add(res.memory_bytes) <= cap.memory_bytes;
            if first.is_none_or(|w| w.id != spec.id) || !fits {
                return Ok(false);
            }
            st.waiting.retain(|w| w.id != spec.id);
            st.reserved.insert(spec.id.clone(), Reservation::Start(res));
            st.statuses
                .get(&spec.id)
                .is_some_and(|s| s.error == Some(waiting_for_room()))
        };
        if waited {
            self.update_status(&spec.id, |s| s.error = None);
        }
        // There may be room for the next one too.
        self.wake_first_waiting();
        Ok(true)
    }

    /// Lets go of what a start or a restore reserved. Its room goes to the first waiting,
    /// unless the machine runs in it.
    pub(super) fn release(&self, id: &str) {
        let freed = {
            let mut st = self.state();
            let had = st.reserved.remove(id);
            let running = st.statuses.get(id).map(|s| s.phase()) == Some(Phase::Running);
            matches!(had, Some(Reservation::Start(_))) && !running
        };
        if freed {
            self.wake_first_waiting();
        }
    }

    /// After a step of the machine that did not end waiting for room. One still to run that
    /// was held up by something else (its egress configuration, an error that may pass) keeps
    /// its place, but the others do not wait for it until it asks again. Any other leaves.
    pub(super) fn step_aside(&self, id: &str, still_to_run: bool) {
        if !still_to_run {
            return self.leave_queue(id);
        }
        let aside = match self.state().waiting.iter_mut().find(|w| w.id == id) {
            Some(w) => std::mem::replace(&mut w.ready, false),
            None => false,
        };
        if aside {
            self.wake_first_waiting();
        }
    }

    /// The machine no longer waits for room (it is to stop, it was deleted, it runs, or it was
    /// given up on): the next one is first.
    pub(super) fn leave_queue(&self, id: &str) {
        let left = {
            let mut st = self.state();
            let n = st.waiting.len();
            st.waiting.retain(|w| w.id != id);
            st.waiting.len() != n
        };
        if left {
            self.wake_first_waiting();
        }
    }

    /// A machine left running (called with the change of its phase, so no other takes its room
    /// in between). One still declared running crashed: it asked before any that waits, so it is
    /// first, and its reconciler starts it anew. True if the first waiting is to be woken
    /// instead.
    pub(super) fn left_running(st: &mut State, id: &str) -> bool {
        let coming_back = st
            .machines
            .get(id)
            .is_some_and(|r| !r.deleted && r.spec.desired() == DesiredState::Running);
        if coming_back {
            st.waiting.retain(|w| w.id != id);
            st.waiting.insert(0, Waiting::new(id));
        }
        !coming_back
    }

    pub(super) fn wake_first_waiting(&self) {
        let first = {
            let st = self.state();
            st.waiting.iter().find(|w| w.ready).map(|w| w.id.clone())
        };
        let Some(id) = first else {
            return;
        };
        if let Some(n) = self.inner.wakers.lock().unwrap().get(&id) {
            n.notify_one();
        }
    }
}
