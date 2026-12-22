//! In-memory runtime and image store for protocol tests.
//!
//! The state lives in the fake, not in towa-node, so a test can drop a node
//! and start a new one on the same fake to play a towa-node restart while the
//! machines keep running.
//!
//! A running fake machine has a real towa-guest-agent exec table, served
//! over the guest protocol on an in-memory connection, with its processes on
//! the host. Exec then means what it means in a real machine (exit codes,
//! signals, stdin), and the same exec tests can run on Firecracker.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use hyper_util::rt::TokioIo;
use tokio::task::AbortHandle;
use tonic::transport::{Channel, Endpoint, Server, Uri};
use towa_guest_agent::exec::{self, Execs};
use towa_guest_agent::service::GuestService;
use towa_node_proto::v1::{ErrorKind, Image, MachineSpec, OciSource, RuntimeClass};

use super::{Failure, ImageBackend, Imported, Observed, Result, Runtime};

#[derive(Default)]
pub struct FakeRuntime {
    name: String,
    machines: Mutex<HashMap<String, Observed>>,
    /// Fail the next `start` calls with this.
    fail_start: Mutex<Vec<Failure>>,
    /// Machines that cannot be observed.
    unseen: Mutex<std::collections::HashSet<String>>,
    /// The spec of the last start of each machine.
    started_with: Mutex<HashMap<String, MachineSpec>>,
    starts: std::sync::atomic::AtomicUsize,
    guests: Mutex<HashMap<String, FakeGuest>>,
    exec_config: Mutex<exec::Config>,
    /// The egress address of each machine's last start.
    nets: Mutex<HashMap<String, crate::egress::Address>>,
    /// The last Configure of each machine.
    configured: Mutex<HashMap<String, towa_guest_proto::v1::ConfigureRequest>>,
    /// Who kanata says a machine is, if not itself (to test the check).
    egress_client: Mutex<HashMap<String, String>>,
    /// Suspended machines: their guest's exec table, kept as it was, and the fingerprint of
    /// the runtime that suspended them.
    suspended: Mutex<HashMap<String, (Execs, String)>>,
    /// The runtime's fingerprint, if not the default (to play an upgrade).
    fingerprint: Mutex<Option<String>>,
    /// Machines whose guest agent predates stage 1f (no `restore` capability).
    old_guests: Mutex<std::collections::HashSet<String>>,
    /// Guest capabilities a machine's agent does not report (an agent from before them).
    lacking: Mutex<HashMap<String, Vec<String>>>,
    /// Machines told they were restored, in order.
    notified: Mutex<Vec<String>>,
    /// Fail the next `suspend` calls with this.
    fail_suspend: Mutex<Vec<Failure>>,
    /// The class does not report `suspend`.
    no_suspend: std::sync::atomic::AtomicBool,
    /// The class reports `disk.guest_blocks`, as Firecracker does.
    guest_blocks: std::sync::atomic::AtomicBool,
    /// The next restore fails once the machine ran: its image is gone.
    lose_restore: std::sync::atomic::AtomicBool,
    /// How many runs of each machine ended (a stop, a crash, a suspend), for `ended`.
    ends: tokio::sync::watch::Sender<HashMap<String, u64>>,
}

/// The guest side of a running fake machine.
struct FakeGuest {
    execs: Execs,
    /// Open connections, cut when the machine stops.
    connections: Vec<AbortHandle>,
}

impl FakeGuest {
    /// Cuts the connections first, as a machine that powers off does.
    fn stop(self) {
        for c in self.connections {
            c.abort();
        }
        self.execs.kill_all();
    }
}

impl FakeRuntime {
    pub fn net_of(&self, id: &str) -> Option<crate::egress::Address> {
        self.nets.lock().unwrap().get(id).copied()
    }

    pub fn configured_with(&self, id: &str) -> Option<towa_guest_proto::v1::ConfigureRequest> {
        self.configured.lock().unwrap().get(id).cloned()
    }

    /// Makes kanata's whoami name another client for the machine.
    pub fn set_egress_client(&self, id: &str, client: &str) {
        self.egress_client
            .lock()
            .unwrap()
            .insert(id.into(), client.into());
    }

    /// Plays an upgrade of the runtime: images made before do not restore.
    pub fn set_fingerprint(&self, fingerprint: &str) {
        *self.fingerprint.lock().unwrap() = Some(fingerprint.into());
    }

    /// The machine's guest agent is from before stage 1f.
    pub fn set_old_guest(&self, id: &str) {
        self.old_guests.lock().unwrap().insert(id.into());
    }

    /// The machine's guest agent does not report `capability` (it is from before it).
    pub fn set_guest_lacking(&self, id: &str, capability: &str) {
        self.lacking
            .lock()
            .unwrap()
            .entry(id.into())
            .or_default()
            .push(capability.into());
    }

    fn lacking_of(&self, id: &str) -> Vec<String> {
        self.lacking
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .unwrap_or_default()
    }

    /// Machines told they were restored, in order.
    pub fn notified(&self) -> Vec<String> {
        self.notified.lock().unwrap().clone()
    }

    /// The next restore fails after the machine ran, which takes its image.
    pub fn lose_next_restore(&self) {
        self.lose_restore
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// The class reports `disk.guest_blocks` (its guests write their disks' blocks).
    pub fn set_guest_blocks(&self) {
        self.guest_blocks
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// The class stops reporting `suspend`.
    pub fn disable_suspend(&self) {
        self.no_suspend
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn fail_next_suspend(&self, failure: Failure) {
        self.fail_suspend.lock().unwrap().push(failure);
    }

    /// The exec table of a running or suspended machine's guest.
    pub fn execs_of(&self, id: &str) -> Option<Execs> {
        if let Some(g) = self.guests.lock().unwrap().get(id) {
            return Some(g.execs.clone());
        }
        self.suspended
            .lock()
            .unwrap()
            .get(id)
            .map(|(e, _)| e.clone())
    }

    pub fn new(name: &str) -> Self {
        FakeRuntime {
            name: name.into(),
            ..Default::default()
        }
    }

    pub fn observed(&self, id: &str) -> Observed {
        *self
            .machines
            .lock()
            .unwrap()
            .get(id)
            .unwrap_or(&Observed::Absent)
    }

    /// The machine cannot be observed while `unseen`.
    pub fn set_unseen(&self, id: &str, unseen: bool) {
        let mut u = self.unseen.lock().unwrap();
        if unseen {
            u.insert(id.into());
        } else {
            u.remove(id);
        }
    }

    pub fn fail_next_start(&self, failure: Failure) {
        self.fail_start.lock().unwrap().push(failure);
    }

    /// How many times any machine was started.
    pub fn starts(&self) -> usize {
        self.starts.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn started_with(&self, id: &str) -> Option<MachineSpec> {
        self.started_with.lock().unwrap().get(id).cloned()
    }

    /// The exec settings of machines started from now on.
    pub fn set_exec_config(&self, config: exec::Config) {
        *self.exec_config.lock().unwrap() = config;
    }

    /// Plays a machine dying behind towa-node's back.
    pub fn crash(&self, id: &str) {
        if let Some(o) = self.machines.lock().unwrap().get_mut(id) {
            *o = Observed::Stopped;
        }
        self.stop_guest(id);
        self.run_ended(id);
    }

    /// The machine's run ended: what `ended` gave for it resolves.
    fn run_ended(&self, id: &str) {
        self.ends
            .send_modify(|m| *m.entry(id.to_owned()).or_default() += 1);
    }

    /// Open guest connections of a machine.
    pub fn guest_connections(&self, id: &str) -> usize {
        self.guests.lock().unwrap().get(id).map_or(0, |g| {
            g.connections.iter().filter(|c| !c.is_finished()).count()
        })
    }

    fn stop_guest(&self, id: &str) {
        if let Some(g) = self.guests.lock().unwrap().remove(id) {
            g.stop();
        }
    }
}

#[async_trait]
impl Runtime for FakeRuntime {
    /// The fake guest shares the host's network: nothing is set there, and kanata's whoami
    /// answers with the machine (or what `set_egress_client` said).
    async fn configure(
        &self,
        id: &str,
        req: towa_guest_proto::v1::ConfigureRequest,
    ) -> Result<towa_guest_proto::v1::ConfigureResponse> {
        let execs = self
            .guests
            .lock()
            .unwrap()
            .get(id)
            .map(|g| g.execs.clone())
            .ok_or_else(|| Failure::retry(ErrorKind::GuestUnreachable, "not running"))?;
        execs.set_extra_env(req.env.clone().into_iter().collect());
        let egress_client = if req.egress_proxy.is_empty() {
            String::new()
        } else {
            self.egress_client
                .lock()
                .unwrap()
                .get(id)
                .cloned()
                .unwrap_or_else(|| id.to_owned())
        };
        self.configured.lock().unwrap().insert(id.into(), req);
        Ok(towa_guest_proto::v1::ConfigureResponse {
            egress_client,
            egress_env: vec![],
        })
    }

    fn class(&self) -> RuntimeClass {
        RuntimeClass {
            name: self.name.clone(),
            capabilities: [
                crate::node::CAP_EGRESS_MANAGED,
                towa_node_proto::capability::CLASS_SUSPEND,
                towa_node_proto::capability::CLASS_GUEST_BLOCKS,
            ]
            .into_iter()
            .filter(|c| {
                (*c != towa_node_proto::capability::CLASS_SUSPEND
                    || !self.no_suspend.load(std::sync::atomic::Ordering::SeqCst))
                    && (*c != towa_node_proto::capability::CLASS_GUEST_BLOCKS
                        || self.guest_blocks.load(std::sync::atomic::Ordering::SeqCst))
            })
            .map(str::to_owned)
            .collect(),
            fingerprint: self
                .fingerprint
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_else(|| format!("fake-{}", self.name)),
        }
    }

    async fn guest_capabilities(&self, id: &str) -> Result<Vec<String>> {
        if !self.guests.lock().unwrap().contains_key(id) {
            return Err(Failure::retry(ErrorKind::GuestUnreachable, "not running"));
        }
        let old = self.old_guests.lock().unwrap().contains(id);
        let lacking = self.lacking_of(id);
        Ok(towa_guest_agent::service::CAPABILITIES
            .iter()
            .filter(|c| !(old && **c == towa_guest_proto::capability::RESTORE))
            .filter(|c| !lacking.iter().any(|l| l == *c))
            .map(|c| c.to_string())
            .collect())
    }

    async fn suspend(&self, id: &str) -> Result<()> {
        if let Some(f) = self.fail_suspend.lock().unwrap().pop() {
            return Err(f);
        }
        let mut m = self.machines.lock().unwrap();
        if m.get(id) != Some(&Observed::Running) {
            return Err(Failure::retry(
                ErrorKind::Internal,
                "suspend while not running",
            ));
        }
        let Some(g) = self.guests.lock().unwrap().remove(id) else {
            return Err(Failure::retry(ErrorKind::Internal, "no guest"));
        };
        // The connections go, as a VM's vsock connections do; the processes stay.
        for c in g.connections {
            c.abort();
        }
        let fingerprint = self.class().fingerprint;
        self.suspended
            .lock()
            .unwrap()
            .insert(id.into(), (g.execs, fingerprint));
        m.insert(id.into(), Observed::Suspended);
        drop(m);
        self.run_ended(id);
        Ok(())
    }

    async fn image_fingerprint(&self, id: &str) -> Result<Option<String>> {
        Ok(self
            .suspended
            .lock()
            .unwrap()
            .get(id)
            .map(|(_, f)| f.clone()))
    }

    async fn restore(&self, spec: &MachineSpec, net: Option<&super::Net>) -> Result<()> {
        if let Some(n) = net {
            self.nets.lock().unwrap().insert(spec.id.clone(), n.addr);
        }
        if let Some(f) = self.fail_start.lock().unwrap().pop() {
            return Err(f);
        }
        let Some((execs, _)) = self.suspended.lock().unwrap().remove(&spec.id) else {
            return Err(Failure::retry(
                ErrorKind::Internal,
                "restore while not suspended",
            ));
        };
        if self
            .lose_restore
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            execs.kill_all();
            self.machines
                .lock()
                .unwrap()
                .insert(spec.id.clone(), Observed::Stopped);
            return Err(Failure::retry(
                ErrorKind::GuestUnreachable,
                "the guest did not answer",
            ));
        }
        self.guests.lock().unwrap().insert(
            spec.id.clone(),
            FakeGuest {
                execs,
                connections: vec![],
            },
        );
        self.machines
            .lock()
            .unwrap()
            .insert(spec.id.clone(), Observed::Running);
        Ok(())
    }

    async fn discard(&self, id: &str) -> Result<()> {
        if let Some((execs, _)) = self.suspended.lock().unwrap().remove(id) {
            execs.kill_all();
        }
        let mut m = self.machines.lock().unwrap();
        if m.get(id) == Some(&Observed::Suspended) {
            m.insert(id.into(), Observed::Stopped);
        }
        Ok(())
    }

    async fn notify_restored(&self, id: &str) -> Result<()> {
        if !self.guests.lock().unwrap().contains_key(id) {
            return Err(Failure::retry(ErrorKind::GuestUnreachable, "not running"));
        }
        self.notified.lock().unwrap().push(id.into());
        Ok(())
    }

    async fn observe(&self, id: &str) -> Result<Observed> {
        if self.unseen.lock().unwrap().contains(id) {
            return Err(Failure::retry(
                ErrorKind::Internal,
                "it cannot be looked at",
            ));
        }
        Ok(self.observed(id))
    }

    async fn create(&self, spec: &MachineSpec) -> Result<()> {
        self.machines
            .lock()
            .unwrap()
            .entry(spec.id.clone())
            .or_insert(Observed::Stopped);
        Ok(())
    }

    async fn start(&self, spec: &MachineSpec, net: Option<&super::Net>) -> Result<()> {
        // As the real classes: a machine that runs already is left as it is.
        if self.observed(&spec.id) == Observed::Running {
            return Ok(());
        }
        if let Some(n) = net {
            self.nets.lock().unwrap().insert(spec.id.clone(), n.addr);
        }
        if let Some(f) = self.fail_start.lock().unwrap().pop() {
            return Err(f);
        }
        let mut m = self.machines.lock().unwrap();
        match m.get_mut(&spec.id) {
            Some(o) => *o = Observed::Running,
            None => {
                return Err(Failure::retry(ErrorKind::Internal, "start before create"));
            }
        }
        drop(m);
        let execs = Execs::new(self.exec_config.lock().unwrap().clone());
        let old = self.guests.lock().unwrap().insert(
            spec.id.clone(),
            FakeGuest {
                execs,
                connections: vec![],
            },
        );
        if let Some(old) = old {
            old.stop();
        }
        self.started_with
            .lock()
            .unwrap()
            .insert(spec.id.clone(), spec.clone());
        self.starts
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }

    async fn stop(&self, id: &str) -> Result<()> {
        if let Some(o) = self.machines.lock().unwrap().get_mut(id) {
            *o = Observed::Stopped;
        }
        self.stop_guest(id);
        self.run_ended(id);
        Ok(())
    }

    /// As the real classes: resolves once the run going now ends (a stop, a crash, a suspend).
    async fn ended(&self, id: &str) -> Result<Option<super::cgroup::Ended>> {
        // The count first: a run that ends after it resolves what is given.
        let mut ends = self.ends.subscribe();
        let seen = ends.borrow().get(id).copied().unwrap_or(0);
        match self.observed(id) {
            Observed::Absent => return Ok(None),
            Observed::Running => {}
            // Ended already, as the real classes tell from an empty cgroup.
            Observed::Stopped | Observed::Suspended => {
                return Ok(Some(Box::pin(std::future::ready(()))));
            }
        }
        let id = id.to_owned();
        Ok(Some(Box::pin(async move {
            let _ = ends
                .wait_for(|m| m.get(&id).copied().unwrap_or(0) > seen)
                .await;
        })))
    }

    /// As the real classes: refused while it runs; a suspended machine goes with its image.
    async fn delete(&self, id: &str) -> Result<()> {
        let mut m = self.machines.lock().unwrap();
        if m.get(id) == Some(&Observed::Running) {
            return Err(Failure::retry(ErrorKind::Internal, "delete while running"));
        }
        if let Some((execs, _)) = self.suspended.lock().unwrap().remove(id) {
            execs.kill_all();
        }
        m.remove(id);
        Ok(())
    }

    async fn guest(&self, id: &str) -> Result<Channel> {
        // client <-> wire <-> server: aborting the wire cuts the connection
        // for both sides, whatever tasks the server spawned.
        let (client, wire_a) = tokio::io::duplex(64 * 1024);
        let (mut wire_b, server) = tokio::io::duplex(64 * 1024);
        let lacking = self.lacking_of(id);
        {
            let mut guests = self.guests.lock().unwrap();
            let Some(g) = guests.get_mut(id) else {
                return Err(Failure::retry(
                    ErrorKind::GuestUnreachable,
                    "the machine is not running",
                ));
            };
            let service = GuestService::new(g.execs.clone())
                .lacking(&lacking)
                .into_server();
            let serve = Server::builder()
                .add_service(service)
                .serve_with_incoming(tokio_stream::once(Ok::<_, std::io::Error>(server)));
            tokio::spawn(serve);
            let wire = tokio::spawn(async move {
                let mut wire_a = wire_a;
                let _ = tokio::io::copy_bidirectional(&mut wire_a, &mut wire_b).await;
            });
            g.connections.retain(|c| !c.is_finished());
            g.connections.push(wire.abort_handle());
        }
        let mut client = Some(client);
        Endpoint::from_static("http://guest")
            .connect_with_connector(tower::service_fn(move |_: Uri| {
                let client = client.take();
                async move {
                    client
                        .map(TokioIo::new)
                        .ok_or_else(|| std::io::Error::other("the connection was used"))
                }
            }))
            .await
            .map_err(|e| Failure::retry(ErrorKind::GuestUnreachable, e.to_string()))
    }
}

#[derive(Default)]
pub struct FakeImages {
    images: Mutex<HashMap<String, String>>,
    /// Hold imports until released, to observe RUNNING operations.
    gate: Arc<tokio::sync::Mutex<()>>,
    /// The next deletion fails (a busy device, say).
    fail_delete: std::sync::atomic::AtomicBool,
    /// How full the storage says it is.
    storage: Mutex<Option<super::StorageUse>>,
}

impl FakeImages {
    /// The storage's use cannot be told from now on, as before it is first read.
    pub fn forget_storage(&self) {
        *self.storage.lock().unwrap() = None;
    }

    /// The storage has `free` percent of its data free from now on.
    pub fn set_free_percent(&self, free: u64) {
        *self.storage.lock().unwrap() = Some(super::StorageUse {
            data: (100 - free, 100),
            metadata: (0, 100),
            writable: true,
        });
    }

    pub fn new() -> Self {
        Self::default()
    }

    /// While the guard lives, imports wait.
    pub async fn hold(&self) -> tokio::sync::OwnedMutexGuard<()> {
        self.gate.clone().lock_owned().await
    }

    pub fn fail_next_delete(&self) {
        self.fail_delete
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn has(&self, image_id: &str) -> bool {
        self.images.lock().unwrap().contains_key(image_id)
    }
}

#[async_trait]
impl ImageBackend for FakeImages {
    async fn import(
        &self,
        image_id: &str,
        source: &OciSource,
        progress: &(dyn Fn(u64, u64) + Send + Sync),
    ) -> Result<Imported> {
        if source.reference.contains("missing") {
            return Err(Failure::permanent(
                ErrorKind::SourceUnavailable,
                format!("{} not found", source.reference),
            ));
        }
        progress(0, 100);
        let _g = self.gate.lock().await;
        progress(100, 100);
        self.images
            .lock()
            .unwrap()
            .insert(image_id.into(), source.reference.clone());
        Ok(Imported {
            digest: format!("fake:{}", source.reference),
            size_bytes: 100,
            user: String::new(),
        })
    }

    async fn commit(&self, image_id: &str, machine_id: &str) -> Result<Imported> {
        let _g = self.gate.lock().await;
        self.images
            .lock()
            .unwrap()
            .insert(image_id.into(), format!("machine:{machine_id}"));
        Ok(Imported {
            digest: format!("commit:{machine_id}"),
            size_bytes: 100,
            user: String::new(),
        })
    }

    async fn delete(&self, image: &Image) -> Result<()> {
        if self
            .fail_delete
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            return Err(Failure::retry(ErrorKind::Internal, "the volume is busy"));
        }
        self.images.lock().unwrap().remove(&image.id);
        Ok(())
    }

    async fn storage_use(&self) -> Result<Option<super::StorageUse>> {
        Ok(*self.storage.lock().unwrap())
    }
}
