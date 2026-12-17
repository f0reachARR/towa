//! Operations on images: deletions that fail or overlap.
#![allow(clippy::too_many_lines, clippy::cognitive_complexity)] // a test reads as one scenario

mod common;

use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use common::*;
use towa_node::runtime::{ImageBackend, Imported};
use towa_node_proto::v1::{Image, OciSource};

fn image<'a>(s: &'a NodeState, id: &str) -> Option<&'a towa_node_proto::v1::Image> {
    s.images.iter().find(|i| i.id == id)
}

#[tokio::test]
async fn a_failed_deletion_puts_the_image_back() {
    let mut h = Harness::new().await;
    h.import("img").await;
    h.images.fail_next_delete();
    h.start_op("del", delete_op("img")).await.unwrap();
    let s = h
        .wait_for("the deletion to fail", |s| {
            op(s, "del").is_some_and(|o| o.state() == OperationState::Failed)
        })
        .await;
    assert_eq!(image(&s, "img").unwrap().state(), ImageState::Ready);
    // Machines may use it again, also after a restart.
    h.restart().await;
    h.put(spec("m1", 1, DesiredState::Running)).await.unwrap();
    h.wait_machine("m1", "running", |m| reconciled(m, 1, Phase::Running))
        .await;
}

/// Images whose deletions wait for a gate, counting how many run at once.
#[derive(Default)]
struct Turns {
    images: FakeImages,
    gate: tokio::sync::Mutex<()>,
    running: AtomicUsize,
    most: AtomicUsize,
    deletes: AtomicUsize,
}

#[async_trait]
impl ImageBackend for Turns {
    async fn import(
        &self,
        image_id: &str,
        source: &OciSource,
        progress: &(dyn Fn(u64, u64) + Send + Sync),
    ) -> Result<Imported, Failure> {
        self.images.import(image_id, source, progress).await
    }

    async fn commit(&self, image_id: &str, machine_id: &str) -> Result<Imported, Failure> {
        self.images.commit(image_id, machine_id).await
    }

    async fn delete(&self, image: &Image) -> Result<(), Failure> {
        let n = self.running.fetch_add(1, Ordering::SeqCst) + 1;
        self.most.fetch_max(n, Ordering::SeqCst);
        self.deletes.fetch_add(1, Ordering::SeqCst);
        let r = {
            let _g = self.gate.lock().await;
            self.images.delete(image).await
        };
        self.running.fetch_sub(1, Ordering::SeqCst);
        r
    }
}

#[tokio::test]
async fn two_deletions_of_one_image_take_turns() {
    let dir = tempfile::tempdir().unwrap();
    let images = Arc::new(Turns::default());
    let (node, _server, mut client, _data) = serve_any(
        &db(dir.path()),
        vec![Arc::new(FakeRuntime::new(CLASS))],
        images.clone(),
        config(),
    )
    .await;
    let start = |client: &mut NodeClient<Channel>, id: &str, spec: OperationSpec| {
        let mut client = client.clone();
        let id = id.to_owned();
        async move {
            client
                .start_operation(StartOperationRequest {
                    id,
                    spec: Some(spec),
                })
                .await
                .unwrap()
        }
    };
    start(
        &mut client,
        "imp",
        import_op("img", "docker.io/library/ubuntu:24.04"),
    )
    .await;
    let ready = || {
        node.get_state()
            .unwrap()
            .images
            .iter()
            .any(|i| i.id == "img" && i.state() == ImageState::Ready)
    };
    while !ready() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let gate = images.gate.lock().await;
    start(&mut client, "del-1", delete_op("img")).await;
    start(&mut client, "del-2", delete_op("img")).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    drop(gate);
    let done = |s: &NodeState| {
        ["del-1", "del-2"]
            .iter()
            .all(|id| op(s, id).is_some_and(|o| o.state() == OperationState::Succeeded))
    };
    while !done(&node.get_state().unwrap()) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(images.most.load(Ordering::SeqCst), 1);
    // The second found the image gone.
    assert_eq!(images.deletes.load(Ordering::SeqCst), 1);
    assert!(node.get_state().unwrap().images.is_empty());
}

/// Without a resync to fall back on, the end of an import wakes the machines waiting for it.
#[tokio::test]
async fn an_import_wakes_the_machines_waiting_for_it() {
    let mut h = Harness::with_config(Config {
        resync: Duration::from_secs(600),
        max_backoff: Duration::from_secs(600),
        ..config()
    })
    .await;
    let gate = h.images.hold().await;
    h.start_op("imp", import_op("img", "docker.io/library/ubuntu:24.04"))
        .await
        .unwrap();
    h.put(spec("m1", 1, DesiredState::Running)).await.unwrap();
    h.wait_machine("m1", "waiting", |m| {
        m.conditions.iter().any(|c| c.reason == "ImagePending")
    })
    .await;
    drop(gate);
    h.wait_machine("m1", "running", |m| reconciled(m, 1, Phase::Running))
        .await;
}

#[tokio::test]
async fn finished_operations_leave_the_store_after_their_retention() {
    let mut h = Harness::with_config(Config {
        operation_retention: Duration::from_secs(1),
        operation_memory: Duration::from_secs(1),
        ..config()
    })
    .await;
    h.import("img").await;
    let store = Store::open(&db(h.dir.path())).unwrap();
    assert!(store.operation("import-img").unwrap().is_some());
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while store.operation("import-img").unwrap().is_some() {
        assert!(tokio::time::Instant::now() < deadline, "not pruned");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    // The image it made stays.
    assert!(image(&h.state().await, "img").is_some());
}
