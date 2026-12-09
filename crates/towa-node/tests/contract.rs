//! Contract tests of the node protocol, over gRPC, with the fake runtime.
//! They need no KVM. The same checks run against real runtime classes later.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tokio::task::JoinHandle;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::transport::Channel;
use towa_node::node::{Config, MIB, Node};
use towa_node::runtime::fake::{FakeImages, FakeRuntime};
use towa_node::runtime::{Failure, Observed};
use towa_node::server::NodeService;
use towa_node::store::Store;
use towa_node_proto::v1::node_client::NodeClient;
use towa_node_proto::v1::{
    DeleteImage, DesiredState, EgressMode, ErrorDetail, ErrorKind, ForgetMachineRequest,
    GetStateRequest, HelloRequest, ImageState, ImportImage, MachineSpec, MachineStatus,
    NetworkSpec, NodeState, OciSource, Operation, OperationSpec, OperationState, Phase,
    PutMachineRequest, Resources, StartOperationRequest, WatchRequest, event, import_image,
    operation_spec,
};

const CLASS: &str = "fake";

struct Harness {
    config: Config,
    dir: tempfile::TempDir,
    runtime: Arc<FakeRuntime>,
    images: Arc<FakeImages>,
    node: Node,
    server: JoinHandle<()>,
    client: NodeClient<Channel>,
}

fn config() -> Config {
    Config {
        resync: Duration::from_millis(50),
        max_backoff: Duration::from_millis(100),
        ..Config::default()
    }
}

async fn serve(
    db: &Path,
    runtime: Arc<FakeRuntime>,
    images: Arc<FakeImages>,
    config: Config,
) -> (Node, JoinHandle<()>, NodeClient<Channel>) {
    let node = Node::start(Store::open(db).unwrap(), vec![runtime], images, config)
        .await
        .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let svc = NodeService::new(node.clone()).into_server();
    let server = tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(svc)
            .serve_with_incoming(TcpListenerStream::new(listener))
            .await
            .unwrap();
    });
    let client = NodeClient::connect(format!("http://{addr}")).await.unwrap();
    (node, server, client)
}

impl Harness {
    async fn new() -> Self {
        Self::with_config(config()).await
    }

    async fn with_config(config: Config) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let runtime = Arc::new(FakeRuntime::new(CLASS));
        let images = Arc::new(FakeImages::new());
        let (node, server, client) = serve(
            &db(dir.path()),
            runtime.clone(),
            images.clone(),
            config.clone(),
        )
        .await;
        Harness {
            config,
            dir,
            runtime,
            images,
            node,
            server,
            client,
        }
    }

    /// Plays a towa-node restart: the process goes away, the machines stay.
    async fn restart(&mut self) {
        self.node.shutdown();
        self.server.abort();
        let (node, server, client) = serve(
            &db(self.dir.path()),
            self.runtime.clone(),
            self.images.clone(),
            self.config.clone(),
        )
        .await;
        self.node = node;
        self.server = server;
        self.client = client;
    }

    async fn state(&mut self) -> NodeState {
        self.client
            .get_state(GetStateRequest {})
            .await
            .unwrap()
            .into_inner()
    }

    async fn put(&mut self, spec: MachineSpec) -> Result<u64, ErrorDetail> {
        self.client
            .put_machine(PutMachineRequest { spec: Some(spec) })
            .await
            .map(|r| r.into_inner().accepted_generation)
            .map_err(|s| ErrorDetail::from_status(&s).expect("a typed error"))
    }

    async fn start_op(&mut self, id: &str, spec: OperationSpec) -> Result<Operation, ErrorDetail> {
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
    async fn wait_for(&mut self, what: &str, f: impl Fn(&NodeState) -> bool) -> NodeState {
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

    async fn wait_machine(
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

    async fn import(&mut self, image_id: &str) {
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

fn db(dir: &Path) -> PathBuf {
    dir.join("state.db")
}

fn machine<'a>(s: &'a NodeState, id: &str) -> Option<&'a MachineStatus> {
    s.machines.iter().find(|m| m.id == id)
}

fn op<'a>(s: &'a NodeState, id: &str) -> Option<&'a Operation> {
    s.operations.iter().find(|o| o.id == id)
}

fn spec(id: &str, generation: u64, desired: DesiredState) -> MachineSpec {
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
    }
}

fn import_op(image_id: &str, reference: &str) -> OperationSpec {
    OperationSpec {
        kind: Some(operation_spec::Kind::ImportImage(ImportImage {
            image_id: image_id.into(),
            source: Some(import_image::Source::Oci(OciSource {
                reference: reference.into(),
                platform: String::new(),
            })),
        })),
    }
}

fn delete_op(image_id: &str) -> OperationSpec {
    OperationSpec {
        kind: Some(operation_spec::Kind::DeleteImage(DeleteImage {
            image_id: image_id.into(),
        })),
    }
}

fn reconciled(m: &MachineStatus, generation: u64, phase: Phase) -> bool {
    m.observed_generation == generation && m.phase() == phase && m.error.is_none()
}

#[tokio::test]
async fn hello_reports_runtime_classes_and_capacity() {
    let mut h = Harness::new().await;
    let r = h
        .client
        .hello(HelloRequest {
            capabilities: vec!["something-new".into()],
        })
        .await
        .unwrap()
        .into_inner();
    assert!(!r.node_id.is_empty());
    assert_eq!(r.runtime_classes.len(), 1);
    assert_eq!(r.runtime_classes[0].name, CLASS);
    assert!(r.capacity.unwrap().vcpus > 0);

    // The node id survives a restart.
    h.restart().await;
    let again = h
        .client
        .hello(HelloRequest::default())
        .await
        .unwrap()
        .into_inner();
    assert_eq!(again.node_id, r.node_id);
}

#[tokio::test]
async fn a_declared_machine_runs_stops_and_is_deleted() {
    let mut h = Harness::new().await;
    h.import("img").await;

    assert_eq!(
        h.put(spec("m1", 1, DesiredState::Running)).await.unwrap(),
        1
    );
    h.wait_machine("m1", "running", |m| reconciled(m, 1, Phase::Running))
        .await;
    assert_eq!(h.runtime.observed("m1"), Observed::Running);

    h.put(spec("m1", 2, DesiredState::Stopped)).await.unwrap();
    h.wait_machine("m1", "stopped", |m| reconciled(m, 2, Phase::Stopped))
        .await;

    h.put(spec("m1", 3, DesiredState::Deleted)).await.unwrap();
    h.wait_machine("m1", "deleted", |m| reconciled(m, 3, Phase::Deleted))
        .await;
    assert_eq!(h.runtime.observed("m1"), Observed::Absent);
}

#[tokio::test]
async fn declarations_are_idempotent_and_ordered_by_generation() {
    let mut h = Harness::new().await;
    h.import("img").await;

    h.put(spec("m1", 1, DesiredState::Running)).await.unwrap();
    // The same declaration again is accepted and changes nothing.
    assert_eq!(
        h.put(spec("m1", 1, DesiredState::Running)).await.unwrap(),
        1
    );
    // A different declaration under the same generation is refused.
    let e = h
        .put(spec("m1", 1, DesiredState::Stopped))
        .await
        .unwrap_err();
    assert_eq!(e.kind(), ErrorKind::AlreadyExists);

    h.put(spec("m1", 2, DesiredState::Running)).await.unwrap();
    let e = h
        .put(spec("m1", 1, DesiredState::Running))
        .await
        .unwrap_err();
    assert_eq!(e.kind(), ErrorKind::StaleGeneration);
    assert_eq!(e.metadata["accepted_generation"], "2");
}

#[tokio::test]
async fn put_machine_rejects_what_the_records_decide() {
    let mut h = Harness::new().await;
    h.import("img").await;

    let mut s = spec("m1", 1, DesiredState::Running);
    s.runtime_class = "nope".into();
    assert_eq!(h.put(s).await.unwrap_err().kind(), ErrorKind::Unsupported);

    let mut s = spec("m1", 1, DesiredState::Running);
    s.image_id = "nope".into();
    assert_eq!(h.put(s).await.unwrap_err().kind(), ErrorKind::ImageNotFound);

    let s = spec("m1", 1, DesiredState::Suspended);
    assert_eq!(h.put(s).await.unwrap_err().kind(), ErrorKind::Unsupported);

    let mut s = spec("m1", 1, DesiredState::Running);
    s.resources.as_mut().unwrap().memory_bytes = 100;
    let e = h.put(s).await.unwrap_err();
    assert_eq!(e.kind(), ErrorKind::InvalidSpec);
    assert_eq!(e.metadata["field"], "resources.memory_bytes");

    let mut s = spec("m1", 1, DesiredState::Running);
    s.network.as_mut().unwrap().mode = EgressMode::Managed as i32;
    assert_eq!(h.put(s).await.unwrap_err().kind(), ErrorKind::Unsupported);

    // What is fixed at creation cannot change.
    h.import("img2").await;
    h.put(spec("m1", 1, DesiredState::Running)).await.unwrap();
    let mut s = spec("m1", 2, DesiredState::Running);
    s.image_id = "img2".into();
    let e = h.put(s).await.unwrap_err();
    assert_eq!(e.kind(), ErrorKind::InvalidSpec);
    assert_eq!(e.metadata["field"], "image_id");

    // Resources change only while the machine is declared stopped and has
    // stopped; they apply at the next start.
    let mut s = spec("m1", 2, DesiredState::Stopped);
    s.resources.as_mut().unwrap().vcpus = 2;
    let e = h.put(s).await.unwrap_err();
    assert_eq!(e.kind(), ErrorKind::InvalidSpec);
    assert_eq!(e.metadata["field"], "resources");
    h.put(spec("m1", 2, DesiredState::Stopped)).await.unwrap();
    h.wait_machine("m1", "stopped", |m| reconciled(m, 2, Phase::Stopped))
        .await;
    let mut s = spec("m1", 3, DesiredState::Running);
    s.resources.as_mut().unwrap().vcpus = 2;
    h.put(s).await.unwrap();
    h.wait_machine("m1", "running", |m| reconciled(m, 3, Phase::Running))
        .await;
    assert_eq!(
        h.runtime
            .started_with("m1")
            .unwrap()
            .resources
            .unwrap()
            .vcpus,
        2
    );
}

#[tokio::test]
async fn a_machine_on_an_importing_image_waits_for_it() {
    let mut h = Harness::new().await;
    let gate = h.images.hold().await;
    h.start_op("imp", import_op("img", "docker.io/library/ubuntu:24.04"))
        .await
        .unwrap();
    h.wait_for("the import to run", |s| {
        op(s, "imp").is_some_and(|o| o.state() == OperationState::Running)
    })
    .await;

    h.put(spec("m1", 1, DesiredState::Running)).await.unwrap();
    let m = h
        .wait_machine("m1", "waiting", |m| {
            m.conditions
                .iter()
                .any(|c| c.r#type == "Reconciling" && c.status && c.reason == "ImagePending")
        })
        .await;
    assert_eq!(m.phase(), Phase::Absent);
    assert_eq!(m.observed_generation, 0);

    drop(gate);
    h.wait_machine("m1", "running", |m| reconciled(m, 1, Phase::Running))
        .await;
}

#[tokio::test]
async fn tombstones_stop_old_declarations_until_forgotten() {
    let mut h = Harness::new().await;
    h.import("img").await;

    let e = h
        .client
        .forget_machine(ForgetMachineRequest { id: "m1".into() })
        .await;
    assert!(e.is_ok(), "forgetting an unknown id succeeds");

    h.put(spec("m1", 1, DesiredState::Running)).await.unwrap();
    let e = h
        .client
        .forget_machine(ForgetMachineRequest { id: "m1".into() })
        .await
        .unwrap_err();
    assert_eq!(
        ErrorDetail::from_status(&e).unwrap().kind(),
        ErrorKind::NotDeleted
    );

    h.put(spec("m1", 2, DesiredState::Deleted)).await.unwrap();
    h.wait_machine("m1", "deleted", |m| reconciled(m, 2, Phase::Deleted))
        .await;

    // A late, older declaration does not bring the machine back.
    let e = h
        .put(spec("m1", 1, DesiredState::Running))
        .await
        .unwrap_err();
    assert_eq!(e.kind(), ErrorKind::StaleGeneration);
    // Nor does a newer one: the id must be forgotten first.
    let e = h
        .put(spec("m1", 3, DesiredState::Running))
        .await
        .unwrap_err();
    assert_eq!(e.kind(), ErrorKind::InvalidSpec);
    // The tombstone survives a restart.
    h.restart().await;
    let e = h
        .put(spec("m1", 1, DesiredState::Running))
        .await
        .unwrap_err();
    assert_eq!(e.kind(), ErrorKind::StaleGeneration);

    h.client
        .forget_machine(ForgetMachineRequest { id: "m1".into() })
        .await
        .unwrap();
    assert!(machine(&h.state().await, "m1").is_none());
    h.put(spec("m1", 1, DesiredState::Running)).await.unwrap();
    h.wait_machine("m1", "running again", |m| reconciled(m, 1, Phase::Running))
        .await;
}

#[tokio::test]
async fn watch_follows_get_state_without_gaps() {
    let mut h = Harness::new().await;
    h.import("img").await;
    let start = h.state().await.revision;

    let mut stream = h
        .client
        .watch(WatchRequest {
            from_revision: start,
        })
        .await
        .unwrap()
        .into_inner();
    h.put(spec("m1", 1, DesiredState::Running)).await.unwrap();

    let mut last = start;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let ev = tokio::time::timeout_at(deadline, stream.next())
            .await
            .expect("an event")
            .unwrap()
            .unwrap();
        assert!(ev.revision > last, "revisions increase");
        last = ev.revision;
        if let Some(event::Object::Machine(m)) = ev.object
            && reconciled(&m, 1, Phase::Running)
        {
            break;
        }
    }

    // A revision the node never reached is refused.
    let e = h
        .client
        .watch(WatchRequest {
            from_revision: last + 1000,
        })
        .await
        .unwrap_err();
    assert_eq!(
        ErrorDetail::from_status(&e).unwrap().kind(),
        ErrorKind::RevisionExpired
    );

    // After a restart the history is gone: start again from GetState.
    h.restart().await;
    let e = h
        .client
        .watch(WatchRequest {
            from_revision: start,
        })
        .await
        .unwrap_err();
    assert_eq!(
        ErrorDetail::from_status(&e).unwrap().kind(),
        ErrorKind::RevisionExpired
    );
    let fresh = h.state().await.revision;
    assert!(
        fresh > last,
        "the revision does not go back after a restart"
    );
    assert!(
        h.client
            .watch(WatchRequest {
                from_revision: fresh
            })
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn a_restart_keeps_declarations_and_adopts_running_machines() {
    let mut h = Harness::new().await;
    h.import("img").await;
    h.put(spec("m1", 1, DesiredState::Running)).await.unwrap();
    h.wait_machine("m1", "running", |m| reconciled(m, 1, Phase::Running))
        .await;
    let starts = h.runtime.starts();

    h.restart().await;
    let m = machine(&h.state().await, "m1").unwrap().clone();
    assert_eq!(m.generation, 1);
    assert_eq!(
        m.phase(),
        Phase::Running,
        "the phase comes from what exists"
    );
    h.wait_machine("m1", "reconciled again", |m| {
        reconciled(m, 1, Phase::Running)
    })
    .await;
    assert_eq!(
        h.runtime.starts(),
        starts,
        "the running machine was adopted, not restarted"
    );
}

#[tokio::test]
async fn a_machine_that_dies_is_started_again() {
    let mut h = Harness::new().await;
    h.import("img").await;
    h.put(spec("m1", 1, DesiredState::Running)).await.unwrap();
    h.wait_machine("m1", "running", |m| reconciled(m, 1, Phase::Running))
        .await;
    let starts = h.runtime.starts();
    h.runtime.crash("m1");
    let rt = h.runtime.clone();
    h.wait_for("a restart", |_| rt.starts() > starts).await;
    h.wait_machine("m1", "running", |m| reconciled(m, 1, Phase::Running))
        .await;
}

#[tokio::test]
async fn failures_are_retried_or_given_up_as_documented() {
    let mut h = Harness::new().await;
    h.import("img").await;

    // A failure that can pass is retried; the error shows meanwhile.
    h.runtime
        .fail_next_start(Failure::retry(ErrorKind::GuestUnreachable, "no answer"));
    h.put(spec("m1", 1, DesiredState::Running)).await.unwrap();
    h.wait_machine("m1", "running after a retry", |m| {
        reconciled(m, 1, Phase::Running)
    })
    .await;

    // A failure only a new declaration can fix is given up: observed equals
    // the generation and the error stays.
    h.runtime
        .fail_next_start(Failure::permanent(ErrorKind::InvalidSpec, "cannot boot"));
    h.put(spec("m3", 1, DesiredState::Running)).await.unwrap();
    let m = h
        .wait_machine("m3", "given up", |m| {
            m.error.is_some() && m.observed_generation == 1
        })
        .await;
    assert_eq!(m.phase(), Phase::Stopped, "the phase stays what exists");
    assert_eq!(m.error.unwrap().kind(), ErrorKind::InvalidSpec);
    assert!(
        m.conditions
            .iter()
            .any(|c| c.r#type == "Reconciling" && !c.status && c.reason == "Failed")
    );
    // Not retried on its own.
    let starts = h.runtime.starts();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(h.runtime.starts(), starts);
    // A new declaration tries again.
    h.put(spec("m3", 2, DesiredState::Running)).await.unwrap();
    h.wait_machine("m3", "running", |m| reconciled(m, 2, Phase::Running))
        .await;
}

#[tokio::test]
async fn operations_are_idempotent_by_id() {
    let mut h = Harness::new().await;
    let a = h
        .start_op("op1", import_op("img", "docker.io/library/ubuntu:24.04"))
        .await
        .unwrap();
    let b = h
        .start_op("op1", import_op("img", "docker.io/library/ubuntu:24.04"))
        .await
        .unwrap();
    assert_eq!(a.id, b.id);
    let e = h
        .start_op("op1", import_op("img", "docker.io/library/debian:12"))
        .await
        .unwrap_err();
    assert_eq!(e.kind(), ErrorKind::AlreadyExists);
    // Another operation cannot import under the same image id.
    let e = h
        .start_op("op2", import_op("img", "docker.io/library/debian:12"))
        .await
        .unwrap_err();
    assert_eq!(e.kind(), ErrorKind::AlreadyExists);

    let s = h
        .wait_for("op1", |s| {
            op(s, "op1").is_some_and(|o| o.state() == OperationState::Succeeded)
        })
        .await;
    assert!(s.images.iter().any(|i| i.id == "img"));

    h.start_op("op3", import_op("bad", "docker.io/library/missing:1"))
        .await
        .unwrap();
    let s = h
        .wait_for("op3", |s| {
            op(s, "op3").is_some_and(|o| o.state() == OperationState::Failed)
        })
        .await;
    assert_eq!(
        op(&s, "op3").unwrap().error.as_ref().unwrap().kind(),
        ErrorKind::SourceUnavailable
    );
}

#[tokio::test]
async fn deleting_an_image_waits_for_its_machines() {
    let mut h = Harness::new().await;
    h.import("img").await;
    h.put(spec("m1", 1, DesiredState::Running)).await.unwrap();
    h.wait_machine("m1", "running", |m| reconciled(m, 1, Phase::Running))
        .await;

    h.start_op("del", delete_op("img")).await.unwrap();
    h.wait_for("deleting", |s| {
        s.images
            .iter()
            .any(|i| i.id == "img" && i.state() == ImageState::Deleting)
            && op(s, "del").is_some_and(|o| o.state() == OperationState::Running)
    })
    .await;
    // A new machine cannot use an image being deleted.
    let e = h
        .put(spec("m2", 1, DesiredState::Running))
        .await
        .unwrap_err();
    assert_eq!(e.kind(), ErrorKind::ImageNotFound);
    assert!(h.images.has("img"));

    h.put(spec("m1", 2, DesiredState::Deleted)).await.unwrap();
    let s = h
        .wait_for("the image to go", |s| {
            op(s, "del").is_some_and(|o| o.state() == OperationState::Succeeded)
        })
        .await;
    assert!(s.images.is_empty());
    assert!(!h.images.has("img"));
}

#[tokio::test]
async fn an_unfinished_operation_resumes_after_a_restart() {
    let mut h = Harness::new().await;
    let gate = h.images.hold().await;
    h.start_op("imp", import_op("img", "docker.io/library/ubuntu:24.04"))
        .await
        .unwrap();
    h.wait_for("running", |s| {
        op(s, "imp").is_some_and(|o| o.state() == OperationState::Running)
    })
    .await;
    h.restart().await;
    drop(gate);
    h.wait_for("the import", |s| {
        op(s, "imp").is_some_and(|o| o.state() == OperationState::Succeeded)
    })
    .await;
}

#[tokio::test]
async fn a_passing_failure_after_reconciling_is_retried_not_given_up() {
    let mut h = Harness::new().await;
    h.import("img").await;
    h.put(spec("m1", 1, DesiredState::Running)).await.unwrap();
    h.wait_machine("m1", "running", |m| reconciled(m, 1, Phase::Running))
        .await;

    h.runtime
        .fail_next_start(Failure::retry(ErrorKind::GuestUnreachable, "no answer"));
    h.runtime.crash("m1");
    // Retrying: observed equals the generation, the error shows, and
    // Reconciling is true. Only a false Reconciling with an error is giving up.
    h.wait_machine("m1", "retrying", |m| {
        m.error.is_some()
            && m.conditions
                .iter()
                .any(|c| c.r#type == "Reconciling" && c.status && c.reason == "Retrying")
    })
    .await;
    h.wait_machine("m1", "running again", |m| reconciled(m, 1, Phase::Running))
        .await;
}

#[tokio::test]
async fn a_repeated_deletion_is_accepted_before_and_after_it_finishes() {
    let mut h = Harness::new().await;
    h.import("img").await;
    h.put(spec("m1", 1, DesiredState::Running)).await.unwrap();
    h.wait_machine("m1", "running", |m| reconciled(m, 1, Phase::Running))
        .await;

    // A deletion carries only the id, the generation and the desired state.
    let deletion = MachineSpec {
        id: "m1".into(),
        generation: 2,
        desired: DesiredState::Deleted as i32,
        ..Default::default()
    };
    // Twice in a row, before the reconciler can finish.
    assert_eq!(h.node.put_machine(deletion.clone()).unwrap(), 2);
    assert_eq!(h.node.put_machine(deletion.clone()).unwrap(), 2);
    h.wait_machine("m1", "deleted", |m| reconciled(m, 2, Phase::Deleted))
        .await;
    assert_eq!(h.put(deletion).await.unwrap(), 2);
}

#[tokio::test]
async fn forgetting_a_machine_is_reported() {
    let mut h = Harness::new().await;
    h.import("img").await;
    h.put(spec("m1", 1, DesiredState::Deleted)).await.unwrap();
    let start = h.state().await.revision;
    let mut stream = h
        .client
        .watch(WatchRequest {
            from_revision: start,
        })
        .await
        .unwrap()
        .into_inner();
    h.client
        .forget_machine(ForgetMachineRequest { id: "m1".into() })
        .await
        .unwrap();
    let ev = tokio::time::timeout(Duration::from_secs(5), stream.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(ev.revision > start);
    assert_eq!(ev.object, Some(event::Object::MachineRemoved("m1".into())));
}

#[tokio::test]
async fn starts_beyond_the_capacity_wait_for_room() {
    let mut cfg = config();
    cfg.capacity.vcpus = 2;
    let mut h = Harness::with_config(cfg).await;
    h.import("img").await;
    let mut a = spec("a", 1, DesiredState::Running);
    a.resources.as_mut().unwrap().vcpus = 2;
    let mut b = spec("b", 1, DesiredState::Running);
    b.resources.as_mut().unwrap().vcpus = 2;
    h.put(a).await.unwrap();
    h.put(b).await.unwrap();
    let s = h
        .wait_for("one running, one waiting", |s| {
            let running = s
                .machines
                .iter()
                .filter(|m| m.phase() == Phase::Running)
                .count();
            let waiting = s.machines.iter().any(|m| {
                m.error
                    .as_ref()
                    .is_some_and(|e| e.kind() == ErrorKind::NoCapacity)
            });
            running == 1 && waiting
        })
        .await;
    let running = s
        .machines
        .iter()
        .find(|m| m.phase() == Phase::Running)
        .unwrap()
        .id
        .clone();
    let other = if running == "a" { "b" } else { "a" };
    let mut stop = spec(&running, 2, DesiredState::Stopped);
    stop.resources.as_mut().unwrap().vcpus = 2;
    h.put(stop).await.unwrap();
    h.wait_machine(other, "running once there is room", |m| {
        reconciled(m, 1, Phase::Running)
    })
    .await;
}
