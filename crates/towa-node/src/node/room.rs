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
        {
            let mut st = self.state();
            let used = allocated(&st);
            let first = st.waiting.first().is_none_or(|w| *w == spec.id);
            let fits = used.vcpus.saturating_add(res.vcpus) <= cap.vcpus
                && used.memory_bytes.saturating_add(res.memory_bytes) <= cap.memory_bytes;
            if !(first && fits) {
                if !st.waiting.contains(&spec.id) {
                    st.waiting.push(spec.id.clone());
                }
                return Ok(false);
            }
            st.waiting.retain(|w| *w != spec.id);
            st.reserved.insert(spec.id.clone(), Reservation::Start(res));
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

    /// The machine no longer waits for room (it is to stop, it was deleted, or something else
    /// holds it up): the next one is first.
    pub(super) fn leave_queue(&self, id: &str) {
        let left = {
            let mut st = self.state();
            let n = st.waiting.len();
            st.waiting.retain(|w| w != id);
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
            st.waiting.retain(|w| w != id);
            st.waiting.insert(0, id.to_owned());
        }
        !coming_back
    }

    pub(super) fn wake_first_waiting(&self) {
        let Some(id) = self.state().waiting.first().cloned() else {
            return;
        };
        if let Some(n) = self.inner.wakers.lock().unwrap().get(&id) {
            n.notify_one();
        }
    }
}
