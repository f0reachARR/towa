//! The harness of the contract tests: a towa-node on the fake runtime,
//! served over gRPC on localhost.
#![allow(dead_code, unused_imports)]

pub mod exec;
pub mod exec_cases;
pub mod flaky;
pub mod port;

pub use std::path::{Path, PathBuf};
pub use std::sync::Arc;
pub use std::time::Duration;

pub use tokio::task::JoinHandle;
pub use tokio_stream::StreamExt;
pub use tokio_stream::wrappers::TcpListenerStream;
pub use tonic::transport::Channel;
pub use towa_node::data::{DataService, serve};
pub use towa_node::node::{Config, MIB, Node};
pub use towa_node::runtime::fake::{FakeImages, FakeRuntime};
pub use towa_node::runtime::{Failure, Observed};
pub use towa_node::server::NodeService;
pub use towa_node::store::{SharedStore, Store};
pub use towa_node_proto::v1::data_client::DataClient;
pub use towa_node_proto::v1::node_client::NodeClient;
pub use towa_node_proto::v1::{
    DeleteImage, DesiredState, EgressMode, ErrorDetail, ErrorKind, ForgetMachineRequest,
    GetStateRequest, HelloRequest, ImageState, ImportImage, MachineSpec, MachineStatus,
    NetworkSpec, NodeState, OciSource, Operation, OperationSpec, OperationState, Phase,
    PutMachineRequest, Resources, StartOperationRequest, WatchRequest, event, import_image,
    operation_spec,
};

pub const CLASS: &str = "fake";
pub use exec::{Data, public_key, token};
pub use flaky::Flaky;

pub struct Harness {
    pub config: Config,
    pub dir: tempfile::TempDir,
    pub runtime: Arc<FakeRuntime>,
    /// The node's runtime: `runtime`, with failures a test may turn on.
    pub flaky: Arc<Flaky>,
    pub images: Arc<FakeImages>,
    pub node: Node,
    pub server: JoinHandle<()>,
    pub client: NodeClient<Channel>,
    pub data: Data,
}

pub fn config() -> Config {
    Config {
        resync: Duration::from_millis(50),
        max_backoff: Duration::from_millis(100),
        ..Config::default()
    }
}

pub async fn serve(
    db: &Path,
    runtime: Arc<FakeRuntime>,
    images: Arc<FakeImages>,
    config: Config,
) -> (Node, JoinHandle<()>, NodeClient<Channel>, Data) {
    serve_any(db, vec![runtime], images, config).await
}

/// A node on any runtimes, served on localhost.
pub async fn serve_any(
    db: &Path,
    runtimes: Vec<Arc<dyn towa_node::runtime::Runtime>>,
    images: Arc<dyn towa_node::runtime::ImageBackend>,
    config: Config,
) -> (Node, JoinHandle<()>, NodeClient<Channel>, Data) {
    let mut config = config;
    // One connection for the node and its egress, as towa-node has.
    let store = SharedStore::new(Store::open(db).unwrap());
    // A restarted node reads its egress state again from the store, as the process would.
    if let Some(e) = config.egress.as_mut() {
        e.egress =
            towa_node::egress::Egress::open(e.egress.kanata().clone(), store.clone()).unwrap();
    }
    let node = Node::start(store, runtimes, images, config).await.unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let svc = NodeService::new(node.clone()).into_server();
    let data = DataService::new(node.clone(), vec![public_key()]);
    let admission = data.admission();
    let data = data.into_server();
    // As towa-node serves its data plane (the node protocol is served apart there).
    let server = tokio::spawn(async move {
        serve::builder(admission)
            .add_service(svc)
            .add_service(data)
            .serve_with_incoming(serve::incoming(listener, serve::MAX_CONNECTIONS))
            .await
            .unwrap();
    });
    let channel = Channel::from_shared(format!("http://{addr}"))
        .unwrap()
        .connect()
        .await
        .unwrap();
    let node_id = node.node_id().to_owned();
    (
        node,
        server,
        NodeClient::new(channel.clone()),
        Data {
            client: DataClient::new(channel),
            node_id,
        },
    )
}

/// A node configuration with egress through `kanata`.
pub fn egress_config(kanata: Arc<towa_node::egress::fake::FakeKanata>) -> Config {
    let egress = towa_node::egress::Egress::open(kanata, Store::open_in_memory().unwrap()).unwrap();
    Config {
        egress: Some(towa_node::node::EgressSettings {
            egress,
            link_prefix: "tw".into(),
            ca_pem: b"-----BEGIN CERTIFICATE-----\nCA\n-----END CERTIFICATE-----\n".to_vec(),
            internal_host: "proxy.internal".into(),
            tables: vec![],
        }),
        ..config()
    }
}

impl Harness {
    pub async fn new() -> Self {
        Self::with_config(config()).await
    }

    pub async fn with_config(config: Config) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let runtime = Arc::new(FakeRuntime::new(CLASS));
        let flaky = Arc::new(Flaky::new(runtime.clone()));
        let images = Arc::new(FakeImages::new());
        let (node, server, client, data) = serve_any(
            &db(dir.path()),
            vec![flaky.clone()],
            images.clone(),
            config.clone(),
        )
        .await;
        Harness {
            config,
            dir,
            runtime,
            flaky,
            images,
            node,
            server,
            client,
            data,
        }
    }

    /// Plays a towa-node restart: the process goes away, the machines stay.
    pub async fn restart(&mut self) {
        self.node.shutdown();
        self.server.abort();
        let (node, server, client, data) = serve_any(
            &db(self.dir.path()),
            vec![self.flaky.clone()],
            self.images.clone(),
            self.config.clone(),
        )
        .await;
        self.node = node;
        self.server = server;
        self.client = client;
        self.data = data;
    }

    pub async fn state(&mut self) -> NodeState {
        self.client
            .get_state(GetStateRequest {})
            .await
            .unwrap()
            .into_inner()
    }

    pub async fn put(&mut self, spec: MachineSpec) -> Result<u64, ErrorDetail> {
        self.client
            .put_machine(PutMachineRequest { spec: Some(spec) })
            .await
            .map(|r| r.into_inner().accepted_generation)
            .map_err(|s| ErrorDetail::from_status(&s).expect("a typed error"))
    }

    pub async fn start_op(
        &mut self,
        id: &str,
        spec: OperationSpec,
    ) -> Result<Operation, ErrorDetail> {
        self.client
            .start_operation(StartOperationRequest {
                id: id.into(),
                spec: Some(spec),
            })
            .await
            .map(|r| r.into_inner())
            .map_err(|s| ErrorDetail::from_status(&s).expect("a typed error"))
    }

    /// Polls GetState until `f` holds.
    pub async fn wait_for(&mut self, what: &str, f: impl Fn(&NodeState) -> bool) -> NodeState {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let s = self.state().await;
            if f(&s) {
                return s;
            }
            if tokio::time::Instant::now() > deadline {
                panic!("timed out waiting for {what}: {s:#?}");
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    pub async fn wait_machine(
        &mut self,
        id: &str,
        what: &str,
        f: impl Fn(&MachineStatus) -> bool,
    ) -> MachineStatus {
        let s = self
            .wait_for(what, |s| machine(s, id).is_some_and(&f))
            .await;
        machine(&s, id).unwrap().clone()
    }

    pub async fn import(&mut self, image_id: &str) {
        self.start_op(
            &format!("import-{image_id}"),
            import_op(image_id, "docker.io/library/ubuntu:24.04"),
        )
        .await
        .unwrap();
        self.wait_for("the import", |s| {
            s.images
                .iter()
                .any(|i| i.id == image_id && i.state() == ImageState::Ready)
        })
        .await;
    }
}

pub fn db(dir: &Path) -> PathBuf {
    dir.join("state.db")
}

pub fn machine<'a>(s: &'a NodeState, id: &str) -> Option<&'a MachineStatus> {
    s.machines.iter().find(|m| m.id == id)
}

pub fn op<'a>(s: &'a NodeState, id: &str) -> Option<&'a Operation> {
    s.operations.iter().find(|o| o.id == id)
}

pub fn spec(id: &str, generation: u64, desired: DesiredState) -> MachineSpec {
    MachineSpec {
        id: id.into(),
        generation,
        desired: desired as i32,
        runtime_class: CLASS.into(),
        image_id: "img".into(),
        resources: Some(Resources {
            vcpus: 1,
            memory_bytes: 512 * MIB,
            disk_bytes: 1024 * MIB,
        }),
        network: Some(NetworkSpec {
            mode: EgressMode::None as i32,
        }),
        restore_policy: 0,
        hostname: String::new(),
    }
}

pub fn import_op(image_id: &str, reference: &str) -> OperationSpec {
    import_op_as(image_id, reference, "")
}

/// An import naming `user` as the image's default user (none when empty).
pub fn import_op_as(image_id: &str, reference: &str, user: &str) -> OperationSpec {
    OperationSpec {
        kind: Some(operation_spec::Kind::ImportImage(ImportImage {
            image_id: image_id.into(),
            source: Some(import_image::Source::Oci(OciSource {
                reference: reference.into(),
                platform: String::new(),
            })),
            user: user.into(),
        })),
    }
}

pub fn delete_op(image_id: &str) -> OperationSpec {
    OperationSpec {
        kind: Some(operation_spec::Kind::DeleteImage(DeleteImage {
            image_id: image_id.into(),
        })),
    }
}

pub fn reconciled(m: &MachineStatus, generation: u64, phase: Phase) -> bool {
    m.observed_generation == generation && m.phase() == phase && m.error.is_none()
}
