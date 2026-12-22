//! What towa-api calls: the node's description, declarations of machines and what the
//! node reports.

use std::sync::Arc;

use towa_node_proto::capability;
use towa_node_proto::v1::{
    DesiredState, EgressMode, ErrorDetail, ErrorKind, Event, HelloResponse, ImageState,
    MachineSpec, MachineStatus, NodeState, Phase, StorageInfo, event,
};

use super::status::node_status;
use super::{CAP_EGRESS_MANAGED, MIB, Node, State, err, internal, now};
use crate::events::Subscription;
use crate::runtime::Runtime;
use crate::store::MachineRecord;

impl Node {
    pub fn hello(&self) -> HelloResponse {
        let mut classes: Vec<_> = self.inner.runtimes.values().map(|r| r.class()).collect();
        classes.sort_by(|a, b| a.name.cmp(&b.name));
        HelloResponse {
            node_id: self.inner.node_id.clone(),
            node_version: env!("CARGO_PKG_VERSION").into(),
            capabilities: [
                capability::IMAGE_IMPORT_OCI,
                capability::IMAGE_COMMIT,
                capability::IMAGE_USER,
                capability::MACHINE_HOSTNAME,
                capability::MACHINE_EXECS,
                capability::NODE_STORAGE,
                capability::DATA_EXEC_TTY,
                capability::DATA_FILES,
                capability::DATA_EXEC_LIST,
                capability::DATA_PORT,
            ]
            .into_iter()
            .chain(
                self.inner
                    .config
                    .egress
                    .as_ref()
                    .map(|_| capability::EGRESS),
            )
            .map(str::to_owned)
            .collect(),
            runtime_classes: classes,
            storage: Some(StorageInfo {
                capabilities: self.inner.config.storage_capabilities.clone(),
            }),
            capacity: Some(self.inner.config.capacity),
            data_endpoint: self.inner.config.data_endpoint.clone(),
        }
    }

    // ---- declarations ----

    fn validate_shape(&self, spec: &MachineSpec) -> Result<(), ErrorDetail> {
        let invalid =
            |field: &str, msg: &str| err(ErrorKind::InvalidSpec, msg).with("field", field);
        if spec.id.is_empty()
            || spec.id.len() > 128
            || spec.id.chars().any(|c| c.is_control() || c == '/')
        {
            return Err(invalid(
                "id",
                "the id must be 1 to 128 printable characters without '/'",
            ));
        }
        if spec.generation == 0 {
            return Err(invalid("generation", "the generation starts at 1"));
        }
        let desired = spec.desired();
        if desired == DesiredState::Unspecified {
            return Err(invalid("desired", "the desired state is missing"));
        }
        if desired == DesiredState::Deleted {
            // Nothing else matters for a deletion.
            return Ok(());
        }
        check_hostname(spec)?;
        let Some(rt) = self.inner.runtimes.get(&spec.runtime_class) else {
            return Err(
                err(ErrorKind::Unsupported, "the node has no such runtime class")
                    .with("runtime_class", spec.runtime_class.clone()),
            );
        };
        if desired == DesiredState::Suspended
            && !rt
                .class()
                .capabilities
                .iter()
                .any(|c| c == capability::CLASS_SUSPEND)
        {
            return Err(
                err(ErrorKind::Unsupported, "this runtime class cannot suspend")
                    .with("runtime_class", spec.runtime_class.clone()),
            );
        }
        if spec
            .network
            .is_some_and(|n| n.mode() == EgressMode::Managed)
            && !rt
                .class()
                .capabilities
                .iter()
                .any(|c| c == CAP_EGRESS_MANAGED)
        {
            return Err(err(
                ErrorKind::Unsupported,
                "this runtime class has no managed egress",
            )
            .with("runtime_class", spec.runtime_class.clone()));
        }
        if spec.image_id.is_empty() {
            return Err(invalid("image_id", "the image is missing"));
        }
        let cap = &self.inner.config.capacity;
        let Some(res) = spec.resources.as_ref() else {
            return Err(invalid("resources", "the resources are missing"));
        };
        if res.vcpus == 0 || res.vcpus > cap.vcpus {
            return Err(invalid(
                "resources.vcpus",
                "vcpus must be between 1 and the node's total",
            ));
        }
        if res.memory_bytes < 128 * MIB
            || res.memory_bytes % MIB != 0
            || res.memory_bytes > cap.memory_bytes
        {
            return Err(invalid(
                "resources.memory_bytes",
                "memory must be whole MiB, at least 128 MiB and at most the node's total",
            ));
        }
        if res.disk_bytes == 0 || res.disk_bytes % MIB != 0 || res.disk_bytes > cap.disk_bytes {
            return Err(invalid(
                "resources.disk_bytes",
                "the disk must be whole MiB and at most the node's total",
            ));
        }
        let mode = spec.network.as_ref().map(|n| n.mode()).unwrap_or_default();
        match mode {
            EgressMode::None => {}
            EgressMode::Managed if self.inner.config.egress.is_some() => {}
            EgressMode::Managed => {
                return Err(err(
                    ErrorKind::Unsupported,
                    "the node has no egress (kanata) configured",
                ));
            }
            EgressMode::Unspecified => {
                return Err(invalid("network.mode", "the egress mode is missing"));
            }
        }
        Ok(())
    }

    /// Takes a declaration. Rejects only what the declaration and the records
    /// decide; the rest is reported in the machine's status.
    pub fn put_machine(&self, spec: MachineSpec) -> Result<u64, ErrorDetail> {
        self.validate_shape(&spec)?;
        let mut st = self.state();
        let existing = st.machines.get(&spec.id).cloned();
        let deleted = match &existing {
            None => self.declared_new(&st, &spec)?,
            Some(r) => match declared_again(&st, r, &spec)? {
                Declared::Same(generation) => return Ok(generation),
                Declared::Newer { deleted } => deleted,
            },
        };

        // A deletion keeps what is needed to find the machine.
        let mut spec = spec;
        if spec.desired() == DesiredState::Deleted
            && let Some(r) = &existing
        {
            let (generation, desired) = (spec.generation, spec.desired);
            spec = MachineSpec {
                generation,
                desired,
                ..r.spec.clone()
            };
        }
        let id = spec.id.clone();
        let generation = spec.generation;
        let record = MachineRecord { spec, deleted };
        let mut status = st.statuses.get(&id).cloned().unwrap_or(MachineStatus {
            id: id.clone(),
            phase: Phase::Absent as i32,
            ..Default::default()
        });
        status.generation = generation;
        if deleted {
            status.phase = Phase::Deleted as i32;
            status.observed_generation = generation;
            status.error = None;
            status.conditions.clear();
            status.running_execs = 0;
        }
        let revision = self
            .store()
            .write(|tx| {
                tx.put_machine(&record)?;
                Ok(tx.bump())
            })
            .map_err(internal)?;
        st.machines.insert(id.clone(), record);
        if deleted {
            st.guests.phase_changed(&id, Phase::Running, Phase::Deleted);
        }
        st.statuses.insert(id.clone(), status.clone());
        st.log.push(Event {
            revision,
            object: Some(event::Object::Machine(status)),
        });
        drop(st);
        if !deleted {
            self.wake_or_spawn(&id);
        }
        self.inner.machines_changed.notify_waiters();
        Ok(generation)
    }

    /// The declaration of a machine the node has no record of. Whether it is a tombstone at
    /// once.
    fn declared_new(&self, st: &State, spec: &MachineSpec) -> Result<bool, ErrorDetail> {
        if spec.desired() == DesiredState::Deleted {
            // Nothing to delete: record the tombstone right away.
            return Ok(true);
        }
        check_image(st, spec)?;
        self.check_image_class(st, spec)?;
        Ok(false)
    }

    pub fn forget_machine(&self, id: &str) -> Result<(), ErrorDetail> {
        let mut st = self.state();
        let Some(r) = st.machines.get(id) else {
            return Ok(());
        };
        if !r.deleted {
            return Err(err(
                ErrorKind::NotDeleted,
                "the machine has not been deleted",
            ));
        }
        let revision = self
            .store()
            .write(|tx| {
                tx.remove_machine(id)?;
                Ok(tx.bump())
            })
            .map_err(internal)?;
        st.machines.remove(id);
        st.statuses.remove(id);
        Self::emit(
            &mut st,
            revision,
            event::Object::MachineRemoved(id.to_owned()),
        );
        Ok(())
    }

    /// The runtime of a running machine, for the data plane, and the default
    /// user of its image. Does not go through the reconciler: exec does not
    /// change what is declared.
    pub fn running(&self, id: &str) -> Result<(Arc<dyn Runtime>, String), ErrorDetail> {
        let st = self.state();
        let Some(record) = st.machines.get(id).filter(|r| !r.deleted) else {
            return Err(err(ErrorKind::MachineNotFound, format!("no machine {id}")));
        };
        let phase = st.statuses.get(id).map(|s| s.phase());
        if phase != Some(Phase::Running) {
            return Err(err(
                ErrorKind::MachineNotRunning,
                format!("machine {id} is not running"),
            ));
        }
        let user = st
            .images
            .get(&record.spec.image_id)
            .map(|i| i.user.clone())
            .unwrap_or_default();
        let rt = self
            .inner
            .runtimes
            .get(&record.spec.runtime_class)
            .cloned()
            .ok_or_else(|| err(ErrorKind::Internal, "the machine's runtime class is gone"))?;
        Ok((rt, user))
    }

    // ---- reporting ----

    pub fn get_state(&self) -> Result<NodeState, ErrorDetail> {
        let st = self.state();
        let retention = self.inner.config.operation_retention.as_secs() as i64;
        let since = now().seconds - retention;
        // Before the store: it takes the egress state, which is taken before the store
        // (lock order: node state, egress state, store).
        let node = node_status(&st, &self.inner.config);
        let store = self.store();
        let mut operations = store.unfinished_operations().map_err(internal)?;
        // With the progress reported since they were written.
        for op in &mut operations {
            if let Some(p) = st.progress.get(&op.id) {
                *op = p.clone();
            }
        }
        operations.extend(store.finished_operations_since(since).map_err(internal)?);
        let mut machines: Vec<_> = st.statuses.values().cloned().collect();
        machines.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(NodeState {
            revision: store.revision().map_err(internal)?,
            node: Some(node),
            machines,
            images: st.images.values().cloned().collect(),
            operations,
        })
    }

    pub fn subscribe(&self, from_revision: u64) -> Result<Subscription, ErrorDetail> {
        let st = self.state();
        let current = self.store().revision().map_err(internal)?;
        if from_revision > current {
            return Err(err(
                ErrorKind::RevisionExpired,
                "the revision is from another node state",
            )
            .with("current_revision", current.to_string()));
        }
        st.log.subscribe(from_revision).map_err(|_| {
            err(ErrorKind::RevisionExpired, "start again from GetState")
                .with("current_revision", current.to_string())
        })
    }
}

impl Node {
    /// A runtime class whose disks the host's kernel mounts takes no image a guest wrote.
    pub(super) fn check_image_class(
        &self,
        st: &State,
        spec: &MachineSpec,
    ) -> Result<(), ErrorDetail> {
        let guest_written = st
            .images
            .get(&spec.image_id)
            .is_some_and(|i| i.guest_written);
        let takes = self
            .inner
            .runtimes
            .get(&spec.runtime_class)
            .is_some_and(|rt| {
                rt.class()
                    .capabilities
                    .iter()
                    .any(|c| c == towa_node_proto::capability::CLASS_GUEST_BLOCKS)
            });
        if guest_written && !takes {
            return Err(err(
                ErrorKind::Unsupported,
                "the image was committed from a machine that wrote its disk's blocks itself; this runtime class mounts disks on the host and does not take it",
            )
            .with("image_id", spec.image_id.clone()));
        }
        Ok(())
    }
}

fn check_image(st: &State, spec: &MachineSpec) -> Result<(), ErrorDetail> {
    match st.images.get(&spec.image_id) {
        Some(img) if img.state() == ImageState::Ready => Ok(()),
        None if st.importing.contains(&spec.image_id) => Ok(()),
        _ => Err(err(ErrorKind::ImageNotFound, "the node has no such image")
            .with("image_id", spec.image_id.clone())),
    }
}

/// A declared hostname: none (the node makes one from the id), or one DNS label.
fn check_hostname(spec: &MachineSpec) -> Result<(), ErrorDetail> {
    if spec.hostname.is_empty() || towa_node_proto::hostname_ok(&spec.hostname) {
        return Ok(());
    }
    Err(err(
        ErrorKind::InvalidSpec,
        "a hostname is 1 to 63 of a-z, 0-9 and -, not starting or ending with -",
    )
    .with("field", "hostname"))
}

/// What a declaration is to the record of the machine it names.
enum Declared {
    /// The accepted declaration again: nothing changes.
    Same(u64),
    /// A newer one, and whether the machine is a tombstone with it.
    Newer { deleted: bool },
}

/// A declaration of a machine the node has a record of: the same again, or a newer one that
/// may change what it changes.
fn declared_again(
    st: &State,
    r: &MachineRecord,
    spec: &MachineSpec,
) -> Result<Declared, ErrorDetail> {
    if spec.generation < r.generation() {
        return Err(err(
            ErrorKind::StaleGeneration,
            "a newer declaration was accepted",
        )
        .with("accepted_generation", r.generation().to_string()));
    }
    if spec.generation == r.generation() {
        if r.spec == *spec
            || (r.spec.desired() == DesiredState::Deleted
                && spec.desired() == DesiredState::Deleted)
        {
            return Ok(Declared::Same(r.generation()));
        }
        return Err(err(
            ErrorKind::AlreadyExists,
            "a different declaration has this generation",
        )
        .with("accepted_generation", r.generation().to_string()));
    }
    if r.deleted {
        if spec.desired() != DesiredState::Deleted {
            return Err(err(
                ErrorKind::InvalidSpec,
                "the machine was deleted; forget it before reusing the id",
            ));
        }
        return Ok(Declared::Newer { deleted: true });
    }
    if spec.desired() == DesiredState::Deleted {
        return Ok(Declared::Newer { deleted: false });
    }
    // Once a deletion is accepted, the machine goes: a newer declaration to keep it (running,
    // stopped or suspended) would make it again from its image, which is not what the deletion
    // asked for. Refused as after the deletion is carried out.
    if r.spec.desired() == DesiredState::Deleted {
        return Err(err(
            ErrorKind::InvalidSpec,
            "the machine is being deleted; forget it once deleted before reusing the id",
        ));
    }
    check_change(st, r, spec)?;
    Ok(Declared::Newer { deleted: false })
}

/// The fields a newer declaration of a machine that is not deleted may change, and when.
fn check_change(st: &State, r: &MachineRecord, spec: &MachineSpec) -> Result<(), ErrorDetail> {
    // The disk is made at its size once; growing it later
    // would mean touching a filesystem the tenant wrote.
    let disk = |s: &MachineSpec| s.resources.map(|r| r.disk_bytes);
    for (field, same) in [
        ("runtime_class", r.spec.runtime_class == spec.runtime_class),
        ("image_id", r.spec.image_id == spec.image_id),
        ("hostname", r.spec.hostname == spec.hostname),
        ("resources.disk_bytes", disk(&r.spec) == disk(spec)),
    ] {
        if !same {
            return Err(
                err(ErrorKind::InvalidSpec, "this field cannot change").with("field", field)
            );
        }
    }
    // Resources and network change only while the machine is
    // declared stopped and is not running, so a running
    // machine never reports a generation it does not run with.
    let phase = st
        .statuses
        .get(&spec.id)
        .map(|s| s.phase())
        .unwrap_or(Phase::Absent);
    // Not while suspended either: the image holds the old resources until the
    // declaration to stop it has discarded it.
    let stopped = r.spec.desired() == DesiredState::Stopped
        && matches!(phase, Phase::Stopped | Phase::Absent)
        // Nor while an earlier declaration's start is in progress, with what that one said.
        && !matches!(st.reserved.get(&spec.id), Some(super::Reservation::Start(_)));
    for (field, same) in [
        ("resources", r.spec.resources == spec.resources),
        ("network", r.spec.network == spec.network),
    ] {
        if !same && !stopped {
            return Err(err(
                ErrorKind::InvalidSpec,
                "stop the machine before changing this field",
            )
            .with("field", field));
        }
    }
    Ok(())
}
