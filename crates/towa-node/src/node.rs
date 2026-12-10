//! The core of towa-node: takes declarations, keeps them, reconciles machines
//! to them and reports what it sees. The gRPC server is a thin layer on top.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use prost_types::Timestamp;
use tokio::sync::{Notify, watch};
use towa_node_proto::v1::{
    Capacity, Condition, DesiredState, EgressMode, ErrorDetail, ErrorKind, Event, HelloResponse,
    Image, ImageState, MachineSpec, MachineStatus, NodeState, NodeStatus, Operation, OperationSpec,
    OperationState, Phase, Progress, Restore, RestorePolicy, StorageInfo, event, operation,
    operation_spec,
};
use towa_node_proto::{capability, condition};

use crate::events::{EventLog, Subscription};
use crate::runtime::{Failure, ImageBackend, Observed, Runtime};
use crate::store::{MachineRecord, Store, StoreError};

pub const MIB: u64 = 1024 * 1024;

pub const COND_RECONCILING: condition::Type = condition::Type::Reconciling;

/// The runtime class capability for `EgressMode::Managed` (stage 1e).
pub use towa_node_proto::capability::CLASS_EGRESS_MANAGED as CAP_EGRESS_MANAGED;

#[derive(Clone, Debug)]
pub struct Config {
    pub capacity: Capacity,
    pub storage_capabilities: Vec<String>,
    /// How often a machine is looked at again without a new declaration.
    pub resync: Duration,
    pub max_backoff: Duration,
    /// How long finished operations stay in `GetState`.
    pub operation_retention: Duration,
    pub event_history: usize,
    /// The data plane's address, told to towa-api in Hello.
    pub data_endpoint: String,
    /// Machines that go out through kanata (stage 1e); without it, `EgressMode::Managed` is
    /// refused.
    pub egress: Option<EgressSettings>,
    /// At most this many machines are suspended at once: each writes its memory to the node's
    /// disk, and suspends that share the disk slow each other down (PoC item 2).
    pub max_suspends: usize,
    /// At most this many machines are restored at once (PoC item 7). The node's memory is
    /// checked as for a start too.
    pub max_restores: usize,
}

/// The node's egress: kanata, and what a machine's start needs.
#[derive(Clone)]
pub struct EgressSettings {
    pub egress: crate::egress::Egress,
    /// The machines' host-side links start with this.
    pub link_prefix: String,
    /// kanata's CA, put in each guest's trust stores.
    pub ca_pem: Vec<u8>,
    /// kanata's name for its own endpoints (`proxy.internal`).
    pub internal_host: String,
    /// nftables tables (`family name`) that must be loaded before a machine with egress
    /// starts: kanata's interception and towa's own drops.
    pub tables: Vec<String>,
}

impl std::fmt::Debug for EgressSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EgressSettings")
            .field("link_prefix", &self.link_prefix)
            .field("internal_host", &self.internal_host)
            .field("tables", &self.tables)
            .finish_non_exhaustive()
    }
}

impl Default for Config {
    fn default() -> Self {
        Config {
            capacity: Capacity {
                vcpus: 4,
                memory_bytes: 8 * 1024 * MIB,
                disk_bytes: 100 * 1024 * MIB,
                machines: 64,
            },
            storage_capabilities: vec![],
            resync: Duration::from_secs(10),
            max_backoff: Duration::from_secs(60),
            operation_retention: Duration::from_secs(3600),
            event_history: 4096,
            data_endpoint: String::new(),
            egress: None,
            max_suspends: 2,
            max_restores: 4,
        }
    }
}

#[derive(Clone)]
pub struct Node {
    inner: Arc<Inner>,
}

struct Inner {
    node_id: String,
    config: Config,
    runtimes: HashMap<String, Arc<dyn Runtime>>,
    images: Arc<dyn ImageBackend>,
    state: Mutex<State>,
    /// Wakes the reconciler of each machine.
    wakers: Mutex<HashMap<String, Arc<Notify>>>,
    /// Wakes operations waiting for machines to go away.
    machines_changed: Notify,
    /// Set to stop every task of this node.
    shutdown: watch::Sender<bool>,
    /// Machines with egress whose guest was configured and checked since they started under
    /// this process. One running without it (towa-node restarted between its start and the
    /// check) is configured and checked again.
    egress_checked: Mutex<HashSet<String>>,
    /// Running machines whose clock was checked under this process (see `check_clock`).
    clock_checked: Mutex<HashSet<String>>,
    suspends: tokio::sync::Semaphore,
    restores: tokio::sync::Semaphore,
}

struct State {
    store: Store,
    log: EventLog,
    statuses: HashMap<String, MachineStatus>,
    /// Images being imported or committed by an unfinished operation.
    importing: HashSet<String>,
    /// Images being committed by an unfinished operation, and the machine each is from.
    committing: HashMap<String, String>,
    /// Room taken by a create or start in progress.
    reserved: HashMap<String, Reservation>,
}

enum Reservation {
    Create(u64),
    Start(towa_node_proto::v1::Resources),
}

/// The most actions one pass takes before backing off.
const MAX_ACTIONS: usize = 4;

fn err(kind: ErrorKind, message: impl Into<String>) -> ErrorDetail {
    ErrorDetail::new(kind, message)
}

fn internal(e: StoreError) -> ErrorDetail {
    tracing::error!(error = %e, "state store failed");
    err(ErrorKind::Internal, "the node could not update its state")
}

fn now() -> Timestamp {
    Timestamp::from(SystemTime::now())
}

fn phase_of(observed: Observed) -> Phase {
    match observed {
        Observed::Absent => Phase::Absent,
        Observed::Stopped => Phase::Stopped,
        Observed::Running => Phase::Running,
        Observed::Suspended => Phase::Suspended,
    }
}

impl Node {
    /// Opens the node on `store`, adopts what exists and starts reconciling.
    pub async fn start(
        mut store: Store,
        runtimes: Vec<Arc<dyn Runtime>>,
        images: Arc<dyn ImageBackend>,
        config: Config,
    ) -> Result<Node, StoreError> {
        let node_id = store.node_id()?;
        let runtimes: HashMap<_, _> = runtimes.into_iter().map(|r| (r.class().name, r)).collect();

        let records = store.machines()?;
        let mut statuses = HashMap::new();
        for r in &records {
            let phase = if r.deleted {
                Phase::Deleted
            } else {
                match runtimes.get(&r.spec.runtime_class) {
                    Some(rt) => rt
                        .observe(r.id())
                        .await
                        .map(phase_of)
                        .unwrap_or(Phase::Absent),
                    None => Phase::Absent,
                }
            };
            statuses.insert(
                r.id().to_owned(),
                MachineStatus {
                    id: r.id().to_owned(),
                    generation: r.generation(),
                    // Nothing is known to be reconciled until it is looked at again.
                    observed_generation: if r.deleted { r.generation() } else { 0 },
                    phase: phase as i32,
                    conditions: vec![],
                    error: None,
                    last_restore: None,
                },
            );
        }
        let unfinished = store.unfinished_operations()?;
        let importing = unfinished
            .iter()
            .filter_map(|op| match op.spec.as_ref()?.kind.as_ref()? {
                operation_spec::Kind::ImportImage(i) => Some(i.image_id.clone()),
                operation_spec::Kind::CommitImage(c) => Some(c.image_id.clone()),
                _ => None,
            })
            .collect();
        let committing = unfinished
            .iter()
            .filter_map(|op| match op.spec.as_ref()?.kind.as_ref()? {
                operation_spec::Kind::CommitImage(c) => {
                    Some((c.image_id.clone(), c.machine_id.clone()))
                }
                _ => None,
            })
            .collect();
        // Statuses rebuilt at start are reported under a fresh revision.
        let revision = store.write(|tx| Ok(tx.bump()))?;
        let log = EventLog::new(revision, config.event_history);
        let config_limits = (config.max_suspends, config.max_restores);

        let node = Node {
            inner: Arc::new(Inner {
                node_id,
                config,
                runtimes,
                images,
                state: Mutex::new(State {
                    store,
                    log,
                    statuses,
                    importing,
                    committing,
                    reserved: HashMap::new(),
                }),
                wakers: Mutex::new(HashMap::new()),
                machines_changed: Notify::new(),
                shutdown: watch::channel(false).0,
                egress_checked: Mutex::new(HashSet::new()),
                clock_checked: Mutex::new(HashSet::new()),
                suspends: tokio::sync::Semaphore::new(config_limits.0.max(1)),
                restores: tokio::sync::Semaphore::new(config_limits.1.max(1)),
            }),
        };
        if let Some(e) = &node.inner.config.egress {
            node.spawn(e.egress.clone().run());
            // Watchers learn how the configuration was applied (towa-api shows it).
            let (n, mut applied) = (node.clone(), e.egress.subscribe_applied());
            node.spawn(async move {
                let mut last = None;
                while applied.changed().await.is_ok() {
                    n.egress_status_changed(&mut last);
                }
            });
        }
        for r in records.iter().filter(|r| !r.deleted) {
            node.spawn_reconciler(r.id());
        }
        for op in unfinished {
            node.spawn_operation(op);
        }
        Ok(node)
    }

    /// Stops every task of this node. Machines keep running.
    pub fn shutdown(&self) {
        let _ = self.inner.shutdown.send(true);
    }

    /// Runs `fut` until it ends or the node shuts down.
    fn spawn(&self, fut: impl std::future::Future<Output = ()> + Send + 'static) {
        let mut stop = self.inner.shutdown.subscribe();
        tokio::spawn(async move {
            tokio::select! {
                _ = stop.wait_for(|s| *s) => {}
                _ = fut => {}
            }
        });
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.inner.state.lock().unwrap()
    }

    pub fn node_id(&self) -> &str {
        &self.inner.node_id
    }

    pub fn hello(&self) -> HelloResponse {
        let mut classes: Vec<_> = self.inner.runtimes.values().map(|r| r.class()).collect();
        classes.sort_by(|a, b| a.name.cmp(&b.name));
        HelloResponse {
            node_id: self.inner.node_id.clone(),
            node_version: env!("CARGO_PKG_VERSION").into(),
            capabilities: [
                capability::IMAGE_IMPORT_OCI,
                capability::IMAGE_COMMIT,
                capability::DATA_EXEC_TTY,
                capability::DATA_FILES,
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
        let existing = st.store.machine(&spec.id).map_err(internal)?;
        let mut deleted = false;
        match &existing {
            None => {
                if spec.desired() == DesiredState::Deleted {
                    // Nothing to delete: record the tombstone right away.
                    deleted = true;
                } else {
                    check_image(&st, &spec)?;
                    self.check_image_class(&st, &spec)?;
                }
            }
            Some(r) => {
                if spec.generation < r.generation() {
                    return Err(err(
                        ErrorKind::StaleGeneration,
                        "a newer declaration was accepted",
                    )
                    .with("accepted_generation", r.generation().to_string()));
                }
                if spec.generation == r.generation() {
                    if r.spec == spec
                        || (r.spec.desired() == DesiredState::Deleted
                            && spec.desired() == DesiredState::Deleted)
                    {
                        return Ok(r.generation());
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
                    deleted = true;
                } else if spec.desired() != DesiredState::Deleted {
                    // The disk is made at its size once; growing it later
                    // would mean touching a filesystem the tenant wrote.
                    let disk = |s: &MachineSpec| s.resources.map(|r| r.disk_bytes);
                    for (field, same) in [
                        ("runtime_class", r.spec.runtime_class == spec.runtime_class),
                        ("image_id", r.spec.image_id == spec.image_id),
                        ("resources.disk_bytes", disk(&r.spec) == disk(&spec)),
                    ] {
                        if !same {
                            return Err(err(ErrorKind::InvalidSpec, "this field cannot change")
                                .with("field", field));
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
                        && matches!(phase, Phase::Stopped | Phase::Absent);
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
                }
            }
        }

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
        }
        let revision = st
            .store
            .write(|tx| {
                tx.put_machine(&record)?;
                Ok(tx.bump())
            })
            .map_err(internal)?;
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

    pub fn forget_machine(&self, id: &str) -> Result<(), ErrorDetail> {
        let mut st = self.state();
        let Some(r) = st.store.machine(id).map_err(internal)? else {
            return Ok(());
        };
        if !r.deleted {
            return Err(err(
                ErrorKind::NotDeleted,
                "the machine has not been deleted",
            ));
        }
        let revision = st
            .store
            .write(|tx| {
                tx.remove_machine(id)?;
                Ok(tx.bump())
            })
            .map_err(internal)?;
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
        let record = st.store.machine(id).map_err(internal)?;
        let Some(record) = record.filter(|r| !r.deleted) else {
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
            .store
            .image(&record.spec.image_id)
            .map_err(internal)?
            .map(|i| i.user)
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
        let mut operations = st.store.unfinished_operations().map_err(internal)?;
        operations.extend(
            st.store
                .finished_operations_since(since)
                .map_err(internal)?,
        );
        let mut machines: Vec<_> = st.statuses.values().cloned().collect();
        machines.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(NodeState {
            revision: st.store.revision().map_err(internal)?,
            node: Some(node_status(&st, &self.inner.config)),
            machines,
            images: st.store.images().map_err(internal)?,
            operations,
        })
    }

    pub fn subscribe(&self, from_revision: u64) -> Result<Subscription, ErrorDetail> {
        let st = self.state();
        let current = st.store.revision().map_err(internal)?;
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

    /// Records a status change and reports it, if anything changed.
    fn update_status(&self, id: &str, f: impl FnOnce(&mut MachineStatus)) {
        let mut st = self.state();
        let Some(old) = st.statuses.get(id).cloned() else {
            return;
        };
        let mut new = old.clone();
        f(&mut new);
        if new == old {
            return;
        }
        let revision = match st.store.write(|tx| Ok(tx.bump())) {
            Ok(r) => r,
            Err(e) => {
                internal(e);
                return;
            }
        };
        st.statuses.insert(id.to_owned(), new.clone());
        st.log.push(Event {
            revision,
            object: Some(event::Object::Machine(new)),
        });
    }

    fn emit(st: &mut State, revision: u64, object: event::Object) {
        st.log.push(Event {
            revision,
            object: Some(object),
        });
    }

    // ---- reconciling ----

    /// One reconciler per machine: the lookup and the insertion under one
    /// lock, so two declarations at once do not start two.
    fn wake_or_spawn(&self, id: &str) {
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

    fn wake_all(&self) {
        for n in self.inner.wakers.lock().unwrap().values() {
            n.notify_one();
        }
    }

    fn spawn_reconciler(&self, id: &str) {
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
        loop {
            let record = match self.state().store.machine(id) {
                Ok(Some(r)) if !r.deleted => r,
                Ok(_) => return,
                Err(e) => {
                    internal(e);
                    return;
                }
            };
            let generation = record.generation();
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
                    self.reconcile_once(&record).await
                }
            };
            let wait = match outcome {
                Ok(Step::Done) => {
                    backoff = Duration::from_millis(200);
                    if record.spec.desired() == DesiredState::Deleted {
                        if self.finish_deletion(&record) {
                            return;
                        }
                        // A newer declaration came while deleting.
                        continue;
                    }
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
                    self.inner.config.resync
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
            let _ = tokio::time::timeout(wait, notify.notified()).await;
        }
    }

    async fn reconcile_once(&self, record: &MachineRecord) -> Result<Step, Failure> {
        let id = record.id();
        let Some(rt) = self.inner.runtimes.get(&record.spec.runtime_class).cloned() else {
            return Err(Failure::permanent(
                ErrorKind::Unsupported,
                "the node has no such runtime class",
            ));
        };
        let mut observed = rt.observe(id).await?;
        self.update_status(id, |s| s.phase = phase_of(observed) as i32);
        let desired = record.spec.desired();
        for _ in 0..MAX_ACTIONS {
            let action = match (desired, observed) {
                (DesiredState::Running, Observed::Running) => {
                    self.check_clock(&rt, id).await;
                    return self.egress_recheck(&rt, record).await.map(|()| Step::Done);
                }
                (DesiredState::Stopped, Observed::Stopped) => return Ok(Step::Done),
                // Nothing runs to keep: a machine declared suspended that is stopped stays so.
                (DesiredState::Suspended, Observed::Suspended | Observed::Stopped) => {
                    return Ok(Step::Done);
                }
                // Deleted once kanata let go of it too: a detach that failed after the
                // runtime's delete is tried again here, so its address is not leaked (and the
                // machine cannot be forgotten before).
                (DesiredState::Deleted, Observed::Absent) => {
                    if let Some(e) = &self.inner.config.egress {
                        e.egress.detach(id).await?;
                    }
                    return Ok(Step::Done);
                }
                (
                    DesiredState::Running | DesiredState::Stopped | DesiredState::Suspended,
                    Observed::Absent,
                ) => Action::Create,
                (DesiredState::Running, Observed::Stopped) => Action::Start,
                (DesiredState::Running, Observed::Suspended) => Action::Restore,
                (DesiredState::Suspended, Observed::Running) => Action::Suspend,
                (DesiredState::Stopped | DesiredState::Deleted, Observed::Suspended) => {
                    Action::Discard
                }
                (DesiredState::Stopped | DesiredState::Deleted, Observed::Running) => Action::Stop,
                (DesiredState::Deleted, Observed::Stopped) => Action::Delete,
                (DesiredState::Unspecified, _) => {
                    return Err(Failure::permanent(
                        ErrorKind::Unsupported,
                        "unsupported desired state",
                    ));
                }
            };
            // The disk is being committed: nothing touches it until that is done.
            if self.state().committing.values().any(|m| m == id) {
                return Ok(Step::Waiting(condition::Reason::Committing));
            }
            if !matches!(action, Action::Create) {
                self.inner.egress_checked.lock().unwrap().remove(id);
                self.inner.clock_checked.lock().unwrap().remove(id);
            }
            let result = match action {
                Action::Create => {
                    if let Some(waiting) = self.reserve_create(&record.spec)? {
                        return Ok(waiting);
                    }
                    rt.create(&record.spec).await
                }
                Action::Start => {
                    self.reserve_start(&record.spec)?;
                    let net = match self.egress_of(&record.spec) {
                        None => None,
                        Some(e) => match self.egress_attach(e, id).await {
                            Ok(Some(n)) => Some(n),
                            Ok(None) => {
                                self.state().reserved.remove(id);
                                return Ok(Step::Waiting(condition::Reason::EgressPending));
                            }
                            Err(f) => {
                                self.state().reserved.remove(id);
                                return Err(f);
                            }
                        },
                    };
                    match rt.start(&record.spec, net.as_ref()).await {
                        Ok(()) => match (&net, self.egress_of(&record.spec)) {
                            (Some(n), Some(e)) => self.egress_configure(&rt, e, id, n.addr).await,
                            _ => Ok(()),
                        },
                        Err(f) => Err(f),
                    }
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
        let made_by = rt.image_fingerprint(id).await?;
        let here = rt.class().fingerprint;
        if made_by.as_deref() != Some(here.as_str()) {
            let reason = format!(
                "the image was made by runtime {:?}, this node runs {here:?}",
                made_by.unwrap_or_default()
            );
            if spec.restore_policy() != RestorePolicy::ColdBoot {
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
            // Observed stopped next: started from its disk.
            return Ok(None);
        }
        let _turn = self
            .inner
            .restores
            .acquire()
            .await
            .map_err(|_| Failure::retry(ErrorKind::Internal, "the node is shutting down"))?;
        self.reserve_start(spec)?;
        let net = match self.egress_of(spec) {
            None => None,
            Some(e) => match self.egress_attach(e, id).await {
                Ok(Some(n)) => Some(n),
                Ok(None) => {
                    self.state().reserved.remove(id);
                    return Ok(Some(Step::Waiting(condition::Reason::EgressPending)));
                }
                Err(f) => {
                    self.state().reserved.remove(id);
                    return Err(f);
                }
            },
        };
        if let Err(f) = rt.restore(spec, net.as_ref()).await {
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
                return Err(f);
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

    /// Sets a running machine's clock to the host's once under this process, if its guest can:
    /// after a restore, and after a towa-node restart (which may have resumed a VM that a
    /// restore left paused, before it was told). A failure is tried again at the next reconcile.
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

    /// The node's egress, if the machine goes out through it.
    fn egress_of(&self, spec: &MachineSpec) -> Option<&EgressSettings> {
        let managed = spec.network.as_ref().map(|n| n.mode()) == Some(EgressMode::Managed);
        if managed {
            self.inner.config.egress.as_ref()
        } else {
            None
        }
    }

    /// The host's rules are there and kanata has the machine as a client. None while the
    /// egress configuration does not name the machine.
    async fn egress_attach(
        &self,
        e: &EgressSettings,
        id: &str,
    ) -> Result<Option<crate::runtime::Net>, Failure> {
        for t in &e.tables {
            if !crate::runtime::net::has_table(t).await {
                return Err(Failure::retry(
                    ErrorKind::NodeUnhealthy,
                    format!(
                        "the nftables table {t} is not loaded: machines with egress do not start"
                    ),
                ));
            }
        }
        Ok(e.egress.attach(id).await?.map(|addr| crate::runtime::Net {
            addr,
            link_prefix: e.link_prefix.clone(),
        }))
    }

    /// A running machine with egress not checked under this process: configured and checked
    /// again (see `egress_checked`).
    async fn egress_recheck(
        &self,
        rt: &Arc<dyn Runtime>,
        record: &MachineRecord,
    ) -> Result<(), Failure> {
        let id = record.id();
        let Some(e) = self.egress_of(&record.spec) else {
            return Ok(());
        };
        if self.inner.egress_checked.lock().unwrap().contains(id) {
            return Ok(());
        }
        let Some(addr) = e.egress.address(id) else {
            // Running with egress but without an address: it cannot have gone out. Stopped, and
            // started again through the usual steps.
            rt.stop(id).await?;
            return Err(Failure::retry(
                ErrorKind::NodeUnhealthy,
                "a machine with egress ran without an address",
            ));
        };
        self.egress_configure(rt, e, id, addr).await
    }

    /// Configures the guest of a machine just started with egress, and checks from inside that
    /// kanata takes its traffic as the machine's. On failure the machine is stopped: it is not
    /// running until this holds.
    async fn egress_configure(
        &self,
        rt: &Arc<dyn Runtime>,
        e: &EgressSettings,
        id: &str,
        addr: crate::egress::Address,
    ) -> Result<(), Failure> {
        let r = self.egress_check(rt, e, id, addr).await;
        if r.is_err()
            && let Err(s) = rt.stop(id).await
        {
            tracing::warn!(machine = %id, error = %s.detail.message, "stopping after a failed egress check");
        }
        r
    }

    /// `egress_configure` without the stop.
    async fn egress_check(
        &self,
        rt: &Arc<dyn Runtime>,
        e: &EgressSettings,
        id: &str,
        addr: crate::egress::Address,
    ) -> Result<(), Failure> {
        use towa_guest_proto::v1 as guest;
        let check = async {
            let caps = rt.guest_capabilities(id).await?;
            if !caps
                .iter()
                .any(|c| c == towa_guest_proto::capability::EGRESS)
            {
                return Err(Failure::permanent(
                    ErrorKind::Unsupported,
                    "the guest agent does not know egress (too old)",
                ));
            }
            let reply = rt
                .configure(
                    id,
                    guest::ConfigureRequest {
                        // gVisor's netstack takes its address from the sandbox's netns.
                        network: rt.guest_sets_network().then(|| guest::Network {
                            address_cidr: crate::egress::GUEST_CIDR.into(),
                            gateway: crate::egress::GUEST_GATEWAY.into(),
                            mtu: 0,
                        }),
                        dns: Some(guest::Dns {
                            nameservers: vec![addr.host().to_string()],
                            search: vec![],
                        }),
                        ca: Some(guest::CaBundle {
                            pem: e.ca_pem.clone(),
                        }),
                        egress_proxy: e.internal_host.clone(),
                        ..Default::default()
                    },
                )
                .await?;
            if reply.egress_client != id {
                return Err(Failure::retry(
                    ErrorKind::NodeUnhealthy,
                    format!(
                        "kanata takes the machine's traffic as {:?}, not as the machine: \
                         is the interception in place?",
                        reply.egress_client
                    ),
                ));
            }
            Ok(())
        };
        check.await?;
        self.inner
            .egress_checked
            .lock()
            .unwrap()
            .insert(id.to_owned());
        Ok(())
    }

    // ---- egress ----

    /// Takes the node's egress configuration.
    /// Emits the node's status when the egress status differs from `last`.
    fn egress_status_changed(&self, last: &mut Option<towa_node_proto::v1::EgressStatus>) {
        let Some(e) = &self.inner.config.egress else {
            return;
        };
        let now = e.egress.status();
        if last.as_ref() == Some(&now) {
            return;
        }
        *last = Some(now);
        let mut st = self.state();
        let revision = match st.store.write(|tx| Ok(tx.bump())) {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(error = %e, "telling the egress status");
                return;
            }
        };
        let status = node_status(&st, &self.inner.config);
        Self::emit(&mut st, revision, event::Object::Node(status));
    }

    pub fn put_egress(
        &self,
        config: towa_node_proto::v1::EgressConfig,
    ) -> Result<u64, ErrorDetail> {
        let Some(e) = &self.inner.config.egress else {
            return Err(err(
                ErrorKind::Unsupported,
                "the node has no egress (kanata) configured",
            ));
        };
        let v = e
            .egress
            .put(config)
            .map_err(|m| err(ErrorKind::InvalidSpec, m))?;
        // Machines waiting for it go on.
        self.wake_all();
        let mut st = self.state();
        let revision = match st.store.write(|tx| Ok(tx.bump())) {
            Ok(r) => r,
            Err(e) => return Err(internal(e)),
        };
        let status = node_status(&st, &self.inner.config);
        Self::emit(&mut st, revision, event::Object::Node(status));
        Ok(v)
    }

    /// Denials kanata kept, after a cursor.
    pub async fn read_denials(
        &self,
        req: towa_node_proto::v1::ReadDenialsRequest,
    ) -> Result<towa_node_proto::v1::ReadDenialsResponse, ErrorDetail> {
        let Some(e) = &self.inner.config.egress else {
            return Err(err(
                ErrorKind::Unsupported,
                "the node has no egress (kanata) configured",
            ));
        };
        let limit = if req.limit == 0 {
            100
        } else {
            req.limit.min(1000)
        };
        let page = e
            .egress
            .kanata()
            .denials(req.after, limit, req.wait_secs.min(60))
            .await
            .map_err(|m| err(ErrorKind::Internal, m))?;
        let store = page["store"].as_str().unwrap_or_default().to_owned();
        let records = page["records"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|r| towa_node_proto::v1::Denial {
                seq: r["seq"].as_u64().unwrap_or(0),
                at_unix_ms: r["at_ms"].as_i64().unwrap_or(0),
                client: r["client"].as_str().unwrap_or_default().to_owned(),
                record_json: r["record"].to_string(),
            })
            .collect();
        Ok(towa_node_proto::v1::ReadDenialsResponse {
            store,
            oldest: page["oldest"].as_u64().unwrap_or(0),
            next: page["next"].as_u64().unwrap_or(req.after),
            records,
        })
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
        let image = st.store.image(&spec.image_id).map_err(|e| Failure {
            detail: internal(e),
            permanent: false,
        })?;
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

    /// Turns the machine into a tombstone, unless a newer declaration came
    /// in the meantime. Returns whether it did.
    fn finish_deletion(&self, record: &MachineRecord) -> bool {
        let mut st = self.state();
        let id = record.id().to_owned();
        match st.store.machine(&id) {
            Ok(Some(cur)) if cur.generation() == record.generation() => {}
            Ok(_) => return false,
            Err(e) => {
                internal(e);
                return false;
            }
        }
        let tomb = MachineRecord {
            spec: record.spec.clone(),
            deleted: true,
        };
        let Some(mut status) = st.statuses.get(&id).cloned() else {
            return false;
        };
        status.phase = Phase::Deleted as i32;
        status.observed_generation = record.generation();
        status.error = None;
        status.conditions.clear();
        let revision = match st.store.write(|tx| {
            tx.put_machine(&tomb)?;
            Ok(tx.bump())
        }) {
            Ok(r) => r,
            Err(e) => {
                internal(e);
                return false;
            }
        };
        st.statuses.insert(id, status.clone());
        Self::emit(&mut st, revision, event::Object::Machine(status));
        drop(st);
        self.inner.machines_changed.notify_waiters();
        true
    }

    // ---- operations ----

    pub fn start_operation(
        &self,
        id: String,
        spec: OperationSpec,
    ) -> Result<Operation, ErrorDetail> {
        if id.is_empty() || id.len() > 128 {
            return Err(err(
                ErrorKind::InvalidSpec,
                "the operation id must be 1 to 128 characters",
            ));
        }
        let mut st = self.state();
        if let Some(op) = st.store.operation(&id).map_err(internal)? {
            if op.spec.as_ref() == Some(&spec) {
                return Ok(op);
            }
            return Err(err(
                ErrorKind::AlreadyExists,
                "a different operation has this id",
            ));
        }
        let Some(kind) = spec.kind.as_ref() else {
            return Err(err(ErrorKind::InvalidSpec, "the operation kind is missing"));
        };
        let op = Operation {
            id: id.clone(),
            spec: Some(spec.clone()),
            state: OperationState::Pending as i32,
            created_at: Some(now()),
            ..Default::default()
        };
        let mut deleting = None;
        let mut committing = None;
        match kind {
            operation_spec::Kind::ImportImage(imp) => {
                if imp.image_id.is_empty() {
                    return Err(err(ErrorKind::InvalidSpec, "the image id is missing"));
                }
                let reference = match &imp.source {
                    Some(towa_node_proto::v1::import_image::Source::Oci(oci)) => &oci.reference,
                    None => return Err(err(ErrorKind::InvalidSpec, "the source is missing")),
                };
                if reference.is_empty() {
                    return Err(err(
                        ErrorKind::InvalidSpec,
                        "the image reference is missing",
                    ));
                }
                if st.store.image(&imp.image_id).map_err(internal)?.is_some()
                    || st.importing.contains(&imp.image_id)
                {
                    return Err(err(
                        ErrorKind::AlreadyExists,
                        "the node already has this image id",
                    ));
                }
            }
            operation_spec::Kind::CommitImage(c) => {
                if c.image_id.is_empty() || c.machine_id.is_empty() {
                    return Err(err(
                        ErrorKind::InvalidSpec,
                        "the image id and the machine id are needed",
                    ));
                }
                if st.store.image(&c.image_id).map_err(internal)?.is_some()
                    || st.importing.contains(&c.image_id)
                {
                    return Err(err(
                        ErrorKind::AlreadyExists,
                        "the node already has this image id",
                    ));
                }
                let record = st
                    .store
                    .machine(&c.machine_id)
                    .map_err(internal)?
                    .filter(|r| !r.deleted)
                    .ok_or_else(|| {
                        err(ErrorKind::MachineNotFound, "the node has no such machine")
                    })?;
                let status = st.statuses.get(&c.machine_id);
                let stopped = record.generation() == c.generation
                    && record.spec.desired() == DesiredState::Stopped
                    && status.is_some_and(|s| {
                        s.phase() == Phase::Stopped && s.observed_generation == c.generation
                    });
                if !stopped {
                    return Err(err(
                        ErrorKind::MachineNotStopped,
                        "the machine is not stopped at this generation",
                    )
                    .with("accepted_generation", record.generation().to_string()));
                }
                committing = Some((c.image_id.clone(), c.machine_id.clone()));
            }
            operation_spec::Kind::DeleteImage(del) => {
                let Some(mut img) = st.store.image(&del.image_id).map_err(internal)? else {
                    return Err(err(ErrorKind::ImageNotFound, "the node has no such image"));
                };
                img.state = ImageState::Deleting as i32;
                deleting = Some(img);
            }
        }
        let (r_op, r_img) = st
            .store
            .write(|tx| {
                let r_img = match &deleting {
                    Some(img) => {
                        tx.put_image(img)?;
                        Some(tx.bump())
                    }
                    None => None,
                };
                tx.put_operation(&op)?;
                Ok((tx.bump(), r_img))
            })
            .map_err(internal)?;
        if let (Some(r), Some(img)) = (r_img, deleting) {
            Self::emit(&mut st, r, event::Object::Image(img));
        }
        if let operation_spec::Kind::ImportImage(imp) = kind {
            st.importing.insert(imp.image_id.clone());
        }
        if let Some((image, machine)) = committing {
            st.importing.insert(image.clone());
            st.committing.insert(image, machine);
        }
        Self::emit(&mut st, r_op, event::Object::Operation(op.clone()));
        drop(st);
        self.spawn_operation(op.clone());
        Ok(op)
    }

    /// Writes an operation and reports it.
    fn save_operation(&self, op: &Operation, image: Option<ImageChange>) {
        let mut st = self.state();
        let result = st.store.write(|tx| {
            let r_img = match &image {
                Some(ImageChange::Put(img)) => {
                    tx.put_image(img)?;
                    Some(tx.bump())
                }
                Some(ImageChange::Remove(id)) => {
                    tx.remove_image(id)?;
                    Some(tx.bump())
                }
                None => None,
            };
            tx.put_operation(op)?;
            Ok((r_img, tx.bump()))
        });
        let (r_img, r_op) = match result {
            Ok(r) => r,
            Err(e) => {
                internal(e);
                return;
            }
        };
        match (r_img, image) {
            (Some(r), Some(ImageChange::Put(img))) => {
                Self::emit(&mut st, r, event::Object::Image(img))
            }
            (Some(r), Some(ImageChange::Remove(id))) => {
                Self::emit(&mut st, r, event::Object::ImageRemoved(id))
            }
            _ => {}
        }
        Self::emit(&mut st, r_op, event::Object::Operation(op.clone()));
    }

    fn spawn_operation(&self, op: Operation) {
        let node = self.clone();
        self.spawn(async move { node.run_operation(op).await });
    }

    async fn run_operation(&self, mut op: Operation) {
        let Some(kind) = op.spec.as_ref().and_then(|s| s.kind.clone()) else {
            return;
        };
        op.state = OperationState::Running as i32;
        self.save_operation(&op, None);
        match kind {
            operation_spec::Kind::ImportImage(imp) => {
                let Some(towa_node_proto::v1::import_image::Source::Oci(oci)) = &imp.source else {
                    return;
                };
                let progress_op = op.clone();
                let node = self.clone();
                let progress = move |done: u64, total: u64| {
                    let mut p = progress_op.clone();
                    p.progress = Some(Progress {
                        done,
                        total,
                        unit: "bytes".into(),
                    });
                    node.save_operation(&p, None);
                };
                let result = self
                    .inner
                    .images
                    .import(&imp.image_id, oci, &progress)
                    .await;
                op.finished_at = Some(now());
                let change = match result {
                    Ok(imported) => {
                        let img = Image {
                            id: imp.image_id.clone(),
                            digest: imported.digest,
                            size_bytes: imported.size_bytes,
                            state: ImageState::Ready as i32,
                            created_at: op.finished_at,
                            user: imported.user,
                            guest_written: false,
                        };
                        op.state = OperationState::Succeeded as i32;
                        op.result = Some(operation::Result::Image(img.clone()));
                        Some(ImageChange::Put(img))
                    }
                    Err(f) => {
                        op.state = OperationState::Failed as i32;
                        op.error = Some(f.detail);
                        None
                    }
                };
                self.save_operation(&op, change);
                self.state().importing.remove(&imp.image_id);
                self.wake_all();
            }
            operation_spec::Kind::CommitImage(c) => {
                let (parent, class) = {
                    let st = self.state();
                    let record = st.store.machine(&c.machine_id).ok().flatten();
                    let parent = record
                        .as_ref()
                        .and_then(|r| st.store.image(&r.spec.image_id).ok().flatten());
                    (parent, record.map(|r| r.spec.runtime_class))
                };
                // Fails closed: a class or a parent the node cannot tell about (a class no longer
                // configured, a store that cannot be read) marks the image as a guest's.
                let guest_blocks = class
                    .and_then(|c| self.inner.runtimes.get(&c).map(|rt| rt.class()))
                    .is_none_or(|c| {
                        c.capabilities
                            .iter()
                            .any(|x| x == towa_node_proto::capability::CLASS_GUEST_BLOCKS)
                    });
                let result = self.inner.images.commit(&c.image_id, &c.machine_id).await;
                op.finished_at = Some(now());
                let change = match result {
                    Ok(made) => {
                        let img = Image {
                            id: c.image_id.clone(),
                            digest: made.digest,
                            size_bytes: made.size_bytes,
                            state: ImageState::Ready as i32,
                            created_at: op.finished_at,
                            // What the machine ran as by default, it still does.
                            user: parent.as_ref().map(|p| p.user.clone()).unwrap_or_default(),
                            guest_written: guest_blocks
                                || parent.as_ref().is_none_or(|p| p.guest_written),
                        };
                        op.state = OperationState::Succeeded as i32;
                        op.result = Some(operation::Result::Image(img.clone()));
                        Some(ImageChange::Put(img))
                    }
                    Err(f) => {
                        op.state = OperationState::Failed as i32;
                        op.error = Some(f.detail);
                        None
                    }
                };
                self.save_operation(&op, change);
                {
                    let mut st = self.state();
                    st.importing.remove(&c.image_id);
                    st.committing.remove(&c.image_id);
                }
                self.wake_all();
            }
            operation_spec::Kind::DeleteImage(del) => {
                loop {
                    let changed = self.inner.machines_changed.notified();
                    tokio::pin!(changed);
                    changed.as_mut().enable();
                    if !self.image_in_use(&del.image_id) {
                        break;
                    }
                    changed.await;
                }
                let image = self.state().store.image(&del.image_id).ok().flatten();
                let result = match &image {
                    Some(img) => self.inner.images.delete(img).await,
                    None => Ok(()),
                };
                op.finished_at = Some(now());
                let change = match result {
                    Ok(()) => {
                        op.state = OperationState::Succeeded as i32;
                        image.map(|_| ImageChange::Remove(del.image_id.clone()))
                    }
                    Err(f) => {
                        op.state = OperationState::Failed as i32;
                        op.error = Some(f.detail);
                        None
                    }
                };
                self.save_operation(&op, change);
            }
        }
    }

    fn image_in_use(&self, image_id: &str) -> bool {
        let st = self.state();
        st.store
            .machines()
            .map(|ms| ms.iter().any(|m| !m.deleted && m.spec.image_id == image_id))
            .unwrap_or(true)
    }
}

enum ImageChange {
    Put(Image),
    Remove(String),
}

enum Step {
    Done,
    Waiting(condition::Reason),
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

impl Node {
    /// A runtime class whose disks the host's kernel mounts takes no image a guest wrote.
    fn check_image_class(&self, st: &State, spec: &MachineSpec) -> Result<(), ErrorDetail> {
        let guest_written = st
            .store
            .image(&spec.image_id)
            .map_err(internal)?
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
    match st.store.image(&spec.image_id).map_err(internal)? {
        Some(img) if img.state() == ImageState::Ready => Ok(()),
        None if st.importing.contains(&spec.image_id) => Ok(()),
        _ => Err(err(ErrorKind::ImageNotFound, "the node has no such image")
            .with("image_id", spec.image_id.clone())),
    }
}

/// What machines hold and what creates and starts in progress reserve.
fn allocated(st: &State) -> Capacity {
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

fn node_status(st: &State, config: &Config) -> NodeStatus {
    NodeStatus {
        conditions: vec![],
        allocated: Some(allocated(st)),
        egress: config.egress.as_ref().map(|e| e.egress.status()),
    }
}

fn set_condition(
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
