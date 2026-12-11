//! What the node holds, and machines' conditions.

use towa_node_proto::condition;
use towa_node_proto::v1::{Capacity, Condition, MachineStatus, NodeStatus, Phase};

use super::{Config, Reservation, State, now};

/// What machines hold and what creates and starts in progress reserve.
pub(super) fn allocated(st: &State) -> Capacity {
    let mut used = Capacity::default();
    let Ok(records) = st.store.machines() else {
        return used;
    };
    for r in records {
        let phase = st
            .statuses
            .get(r.id())
            .map(|s| s.phase())
            .unwrap_or(Phase::Absent);
        let res = r.spec.resources.unwrap_or_default();
        if phase == Phase::Running {
            used.vcpus += res.vcpus;
            used.memory_bytes += res.memory_bytes;
        }
        if phase != Phase::Absent && phase != Phase::Deleted {
            used.machines += 1;
            used.disk_bytes += res.disk_bytes;
        }
        match st.reserved.get(r.id()) {
            Some(Reservation::Create(disk)) if phase == Phase::Absent => {
                used.machines += 1;
                used.disk_bytes += disk;
            }
            Some(Reservation::Start(res)) if phase != Phase::Running => {
                used.vcpus += res.vcpus;
                used.memory_bytes += res.memory_bytes;
            }
            _ => {}
        }
    }
    used
}

pub(super) fn node_status(st: &State, config: &Config) -> NodeStatus {
    NodeStatus {
        conditions: vec![],
        allocated: Some(allocated(st)),
        egress: config.egress.as_ref().map(|e| e.egress.status()),
    }
}

pub(super) fn set_condition(
    s: &mut MachineStatus,
    kind: condition::Type,
    status: bool,
    reason: condition::Reason,
    message: &str,
) {
    let (kind, reason) = (kind.as_str(), reason.as_str());
    match s.conditions.iter_mut().find(|c| c.r#type == kind) {
        Some(c) => {
            if c.status != status {
                c.last_transition = Some(now());
            }
            c.status = status;
            c.reason = reason.into();
            c.message = message.into();
        }
        None => s.conditions.push(Condition {
            r#type: kind.into(),
            status,
            reason: reason.into(),
            message: message.into(),
            last_transition: Some(now()),
        }),
    }
}
