//! The core of towa-node: takes declarations, keeps them, reconciles machines
//! to them and reports what it sees. The gRPC server is a thin layer on top.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use prost_types::Timestamp;
use tokio::sync::{Notify, watch};
use towa_node_proto::condition;
use towa_node_proto::v1::{
    Capacity, ErrorDetail, ErrorKind, Event, Image, MachineStatus, Operation, Phase, StorageStatus,
    event, operation_spec,
};

use crate::events::EventLog;
use crate::runtime::{ImageBackend, Observed, Runtime};
use crate::store::{MachineRecord, SharedStore, Store, StoreError};

mod api;
mod egress;
mod execs;
mod guests;
mod operations;
mod reconcile;
mod room;
mod run_watch;
mod status;
mod storage;

pub use crate::runtime::MIB;
pub use execs::ExecStream;
pub use guests::Guest;

pub const COND_RECONCILING: condition::Type = condition::Type::Reconciling;

/// The runtime class capability for `EgressMode::Managed` (stage 1e).
pub use towa_node_proto::capability::CLASS_EGRESS_MANAGED as CAP_EGRESS_MANAGED;

#[derive(Clone, Debug)]
pub struct Config {
    pub capacity: Capacity,
    pub storage_capabilities: Vec<String>,
    /// How often a machine is looked at again without a new declaration (a machine that runs
    /// is also looked at when its run ends, when its class can tell: `Runtime::ended`).
    pub resync: Duration,
    pub max_backoff: Duration,
    /// A run that ends sooner than this after it started counts as a crash: the machine is
    /// started again after a wait that grows (from 1 s, doubling, to `max_backoff`) with each
    /// such end, and is reset by a run that lasts.
    pub stable_run: Duration,
    /// How long finished operations stay in `GetState`.
    pub operation_retention: Duration,
    /// How long a finished operation stays in the store (at least `operation_retention`): a
    /// `StartOperation` with its ID within this time answers it instead of doing it again, so
    /// a towa-api that was away past the retention does not run a commit or a deletion twice.
    pub operation_memory: Duration,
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
    /// How often the execs of a machine with running execs are listed again (an exec that ends
    /// with nobody attached is seen only so; until then it holds the machine off idle suspend).
    pub exec_poll: Duration,
    /// New machines, images and suspends are refused while less than this much of the storage
    /// (its data or its metadata) is free (ADR 1).
    pub min_free_percent: u32,
    /// How often the storage's use is read (and before each of what it may refuse).
    pub storage_poll: Duration,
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
            resync: Duration::from_secs(60),
            max_backoff: Duration::from_secs(60),
            stable_run: Duration::from_secs(30),
            operation_retention: Duration::from_secs(3600),
            operation_memory: Duration::from_secs(7 * 24 * 3600),
            event_history: 4096,
            data_endpoint: String::new(),
            egress: None,
            max_suspends: 2,
            max_restores: 4,
            exec_poll: Duration::from_secs(10),
            min_free_percent: 10,
            storage_poll: Duration::from_secs(30),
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
    /// Shared with the egress. Lock order: `state`, then the egress's state, then the store;
    /// nothing that takes the egress's state runs while the store is held. Writes that must be
    /// durable before they are reported (declarations, operations, deletions) run on blocking
    /// threads, but under `state` (their revision orders their event), so callers of `state`
    /// may still wait for them.
    store: SharedStore,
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
    /// One image deletion at a time per image: two DeleteImage operations on one image take
    /// turns.
    image_deletions: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Running execs per machine (after `state` in the lock order).
    execs: Mutex<execs::ExecCounts>,
    /// Wakes the listing of execs.
    execs_wake: Notify,
}

struct State {
    log: EventLog,
    statuses: HashMap<String, MachineStatus>,
    /// The store's machines and images, kept in memory too: written to the store first, then
    /// here, under this lock.
    machines: HashMap<String, MachineRecord>,
    images: BTreeMap<String, Image>,
    /// Images being imported or committed by an unfinished operation.
    importing: HashSet<String>,
    /// Images being committed by an unfinished operation, and the machine each is from.
    committing: HashMap<String, String>,
    /// Room taken by a create or start in progress.
    reserved: HashMap<String, Reservation>,
    /// Machines waiting for vCPUs and memory to run in, in the order they asked (see `room`).
    waiting: Vec<room::Waiting>,
    /// The storage's use as last reported.
    storage: Option<StorageStatus>,
    /// Unfinished DeleteImage operations per image: the last one to fail puts the image back
    /// to ready.
    deleting: HashMap<String, usize>,
    /// Unfinished operations' progress since they were last written: reported, not kept (an
    /// operation that resumes after a restart reports it again).
    progress: HashMap<String, Operation>,
    /// Running machines' guest agents, for the data plane.
    guests: guests::Guests,
    /// Machines found running when this process started, until they leave running: only
    /// their egress check is lenient (docs/design/egress.md).
    found_running: HashSet<String>,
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

/// What the node starts from: its id, machines, images, unfinished operations, and a fresh
/// revision for the statuses rebuilt at start.
#[allow(clippy::type_complexity)]
fn load(
    store: &mut Store,
) -> Result<
    (
        String,
        Vec<MachineRecord>,
        BTreeMap<String, Image>,
        Vec<Operation>,
        u64,
    ),
    StoreError,
> {
    let node_id = store.node_id()?;
    let records = store.machines()?;
    let images = store
        .images()?
        .into_iter()
        .map(|i| (i.id.clone(), i))
        .collect();
    let unfinished = store.unfinished_operations()?;
    let revision = store.bump()?;
    Ok((node_id, records, images, unfinished, revision))
}

/// The images that unfinished operations import or commit, commit (with their machines) and
/// delete (with how many deletions of each).
#[allow(clippy::type_complexity)]
fn images_in_progress(
    unfinished: &[Operation],
) -> (
    HashSet<String>,
    HashMap<String, String>,
    HashMap<String, usize>,
) {
    let (mut importing, mut committing, mut deleting) =
        (HashSet::new(), HashMap::new(), HashMap::new());
    for op in unfinished {
        match op.spec.as_ref().and_then(|s| s.kind.as_ref()) {
            Some(operation_spec::Kind::ImportImage(i)) => {
                importing.insert(i.image_id.clone());
            }
            Some(operation_spec::Kind::CommitImage(c)) => {
                importing.insert(c.image_id.clone());
                committing.insert(c.image_id.clone(), c.machine_id.clone());
            }
            Some(operation_spec::Kind::DeleteImage(d)) => {
                *deleting.entry(d.image_id.clone()).or_default() += 1;
            }
            None => {}
        }
    }
    (importing, committing, deleting)
}

/// The machines as they are found when towa-node starts, and the room kept for those that could
/// not be looked at.
async fn look_at(
    records: &[MachineRecord],
    runtimes: &HashMap<String, Arc<dyn Runtime>>,
) -> (HashMap<String, MachineStatus>, HashMap<String, Reservation>) {
    let mut statuses = HashMap::new();
    let mut reserved = HashMap::new();
    for r in records {
        let phase = if r.deleted {
            Phase::Deleted
        } else {
            match runtimes.get(&r.spec.runtime_class) {
                Some(rt) => match rt.observe(r.id()).await {
                    Ok(o) => phase_of(o),
                    Err(_) => {
                        // It may run: its room is no other's until it is looked at.
                        if r.spec.desired() == towa_node_proto::v1::DesiredState::Running {
                            let res = r.spec.resources.unwrap_or_default();
                            reserved.insert(r.id().to_owned(), Reservation::Start(res));
                        }
                        Phase::Absent
                    }
                },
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
                running_execs: 0,
            },
        );
    }
    (statuses, reserved)
}

impl Node {
    /// Opens the node on `store` (shared with its egress, if it has one), adopts what exists
    /// and starts reconciling.
    pub async fn start(
        store: impl Into<SharedStore>,
        runtimes: Vec<Arc<dyn Runtime>>,
        backend: Arc<dyn ImageBackend>,
        config: Config,
    ) -> Result<Node, StoreError> {
        let shared: SharedStore = store.into();
        let (node_id, records, images, unfinished, revision) = load(&mut shared.lock())?;
        let runtimes: HashMap<_, _> = runtimes.into_iter().map(|r| (r.class().name, r)).collect();

        let (statuses, reserved) = look_at(&records, &runtimes).await;
        let (importing, committing, deleting) = images_in_progress(&unfinished);
        let found_running = statuses
            .values()
            .filter(|s| s.phase() == Phase::Running)
            .map(|s| s.id.clone())
            .collect();
        let log = EventLog::new(revision, config.event_history);
        let config_limits = (config.max_suspends, config.max_restores);

        let machines = records
            .iter()
            .map(|r| (r.id().to_owned(), r.clone()))
            .collect();
        let node = Node {
            inner: Arc::new(Inner {
                node_id,
                config,
                store: shared,
                runtimes,
                images: backend,
                state: Mutex::new(State {
                    log,
                    statuses,
                    machines,
                    images,
                    importing,
                    committing,
                    reserved,
                    waiting: Vec::new(),
                    storage: None,
                    deleting,
                    progress: HashMap::new(),
                    guests: guests::Guests::default(),
                    found_running,
                }),
                wakers: Mutex::new(HashMap::new()),
                machines_changed: Notify::new(),
                shutdown: watch::channel(false).0,
                egress_checked: Mutex::new(HashSet::new()),
                clock_checked: Mutex::new(HashSet::new()),
                suspends: tokio::sync::Semaphore::new(config_limits.0.max(1)),
                restores: tokio::sync::Semaphore::new(config_limits.1.max(1)),
                image_deletions: Mutex::new(HashMap::new()),
                execs: Mutex::default(),
                execs_wake: Notify::new(),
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
        node.spawn(node.clone().prune_operations());
        node.spawn(node.clone().watch_execs());
        node.spawn(node.clone().watch_storage());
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

    /// The store: after `state` and the egress's state, if they are taken.
    fn store(&self) -> MutexGuard<'_, Store> {
        self.inner.store.lock()
    }

    /// Runs `f` on a blocking thread: for what writes the store durably (an fsync), so that
    /// the calling task's thread does not wait for the disk.
    async fn blocking<T: Send + 'static>(&self, f: impl FnOnce(&Node) -> T + Send + 'static) -> T {
        let node = self.clone();
        tokio::task::spawn_blocking(move || f(&node))
            .await
            .expect("a store write panicked")
    }

    pub fn node_id(&self) -> &str {
        &self.inner.node_id
    }

    /// Records a status change and reports it, if anything changed.
    fn update_status(&self, id: &str, f: impl FnOnce(&mut MachineStatus)) {
        let mut st = self.state();
        let Some(old) = st.statuses.get(id).cloned() else {
            return;
        };
        let mut new = old.clone();
        f(&mut new);
        // Only a running machine runs execs.
        if new.phase() != Phase::Running {
            new.running_execs = 0;
        }
        if new == old {
            return;
        }
        // Kept only in what is reported: no write of its own.
        let revision = match self.store().bump() {
            Ok(r) => r,
            Err(e) => {
                internal(e);
                return;
            }
        };
        st.guests.phase_changed(id, old.phase(), new.phase());
        if new.phase() != Phase::Running {
            st.found_running.remove(id);
        }
        let left_running = old.phase() == Phase::Running && new.phase() != Phase::Running;
        if left_running {
            self.inner.execs.lock().unwrap().left_running(id);
        } else if old.phase() != Phase::Running && new.phase() == Phase::Running {
            // A restore brings back the execs that ran.
            self.execs_changed(id);
        }
        st.statuses.insert(id.to_owned(), new.clone());
        st.log.push(Event {
            revision,
            object: Some(event::Object::Machine(new)),
        });
        let freed = left_running && Self::left_running(&mut st, id);
        drop(st);
        if freed {
            self.wake_first_waiting();
        }
    }

    /// Removes finished operations older than `operation_memory` (and `operation_retention`)
    /// from the store, now and then.
    async fn prune_operations(self) {
        let config = &self.inner.config;
        let retention = config.operation_retention.max(config.operation_memory);
        let every = retention.clamp(Duration::from_secs(1), Duration::from_secs(600));
        loop {
            let before = now().seconds - retention.as_secs() as i64;
            match self
                .blocking(move |n| n.store().prune_operations(before))
                .await
            {
                Ok(0) => {}
                Ok(n) => tracing::debug!(n, "finished operations pruned"),
                Err(e) => tracing::warn!(error = %e, "pruning finished operations"),
            }
            tokio::time::sleep(every).await;
        }
    }

    fn emit(st: &mut State, revision: u64, object: event::Object) {
        st.log.push(Event {
            revision,
            object: Some(object),
        });
    }
}
