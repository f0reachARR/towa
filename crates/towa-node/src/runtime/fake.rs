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
            capabilities: vec![crate::node::CAP_EGRESS_MANAGED.into()],
            fingerprint: format!("fake-{}", self.name),
        }
    }

    async fn observe(&self, id: &str) -> Result<Observed> {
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
        Ok(())
    }

    async fn delete(&self, id: &str) -> Result<()> {
        let mut m = self.machines.lock().unwrap();
        if m.get(id) == Some(&Observed::Running) {
            return Err(Failure::retry(ErrorKind::Internal, "delete while running"));
        }
        m.remove(id);
        Ok(())
    }

    async fn guest(&self, id: &str) -> Result<Channel> {
        // client <-> wire <-> server: aborting the wire cuts the connection
        // for both sides, whatever tasks the server spawned.
        let (client, wire_a) = tokio::io::duplex(64 * 1024);
        let (mut wire_b, server) = tokio::io::duplex(64 * 1024);
        {
            let mut guests = self.guests.lock().unwrap();
            let Some(g) = guests.get_mut(id) else {
                return Err(Failure::retry(
                    ErrorKind::GuestUnreachable,
                    "the machine is not running",
                ));
            };
            let service = GuestService::new(g.execs.clone()).into_server();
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
}

impl FakeImages {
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
}
