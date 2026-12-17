//! Commits on the fake runtime (stage 1g): an image from a stopped machine's disk, what the
//! node refuses, a machine that waits while its disk is committed, and images a guest wrote.
#![allow(clippy::too_many_lines, clippy::cognitive_complexity)] // a test reads as one scenario

mod common;
use common::*;
use towa_node_proto::condition;
use towa_node_proto::v1::CommitImage;

fn commit_op(image_id: &str, machine_id: &str, generation: u64) -> OperationSpec {
    commit_op_as(image_id, machine_id, generation, "")
}

/// A commit naming `user` as the new image's default user (none when empty).
fn commit_op_as(image_id: &str, machine_id: &str, generation: u64, user: &str) -> OperationSpec {
    OperationSpec {
        kind: Some(operation_spec::Kind::CommitImage(CommitImage {
            image_id: image_id.into(),
            machine_id: machine_id.into(),
            generation,
            user: user.into(),
        })),
    }
}

async fn stopped(h: &mut Harness, id: &str, generation: u64) {
    h.put(spec(id, generation, DesiredState::Stopped))
        .await
        .unwrap();
    h.wait_machine(id, "stopped", |m| reconciled(m, generation, Phase::Stopped))
        .await;
}

#[tokio::test]
async fn a_stopped_machine_becomes_an_image_that_machines_start_from() {
    let mut h = Harness::new().await;
    h.import("img").await;
    h.put(spec("m1", 1, DesiredState::Running)).await.unwrap();
    h.wait_machine("m1", "running", |m| reconciled(m, 1, Phase::Running))
        .await;
    // Not while it runs, nor at a generation the node has not reconciled.
    let e = h
        .start_op("c0", commit_op("img2", "m1", 1))
        .await
        .unwrap_err();
    assert_eq!(e.kind(), ErrorKind::MachineNotStopped);
    stopped(&mut h, "m1", 2).await;
    let e = h
        .start_op("c0", commit_op("img2", "m1", 1))
        .await
        .unwrap_err();
    assert_eq!(e.kind(), ErrorKind::MachineNotStopped);
    let e = h
        .start_op("c0", commit_op("img2", "nope", 1))
        .await
        .unwrap_err();
    assert_eq!(e.kind(), ErrorKind::MachineNotFound);

    h.start_op("c1", commit_op("img2", "m1", 2)).await.unwrap();
    let s = h
        .wait_for("committed", |s| {
            op(s, "c1").is_some_and(|o| o.state() == OperationState::Succeeded)
        })
        .await;
    let img = s.images.iter().find(|i| i.id == "img2").expect("the image");
    assert_eq!(img.state(), ImageState::Ready);
    assert!(
        !img.guest_written,
        "the fake class does not report disk.guest_blocks"
    );
    assert!(h.images.has("img2"));
    // The same id again is not a second image.
    let e = h
        .start_op("c2", commit_op("img2", "m1", 2))
        .await
        .unwrap_err();
    assert_eq!(e.kind(), ErrorKind::AlreadyExists);

    let mut child = spec("m2", 1, DesiredState::Running);
    child.image_id = "img2".into();
    h.put(child).await.unwrap();
    h.wait_machine("m2", "running", |m| reconciled(m, 1, Phase::Running))
        .await;
}

#[tokio::test]
async fn a_machine_neither_starts_nor_goes_while_its_disk_is_committed() {
    let mut h = Harness::new().await;
    h.import("img").await;
    stopped(&mut h, "m1", 1).await;
    let gate = h.images.hold().await;
    h.start_op("c1", commit_op("img2", "m1", 1)).await.unwrap();
    h.put(spec("m1", 2, DesiredState::Running)).await.unwrap();
    h.wait_machine("m1", "waiting for the commit", |m| {
        m.phase() == Phase::Stopped
            && m.conditions
                .iter()
                .any(|c| c.reason == condition::Reason::Committing.as_str())
    })
    .await;
    // A machine from the image being committed waits for it too.
    let mut child = spec("m2", 1, DesiredState::Running);
    child.image_id = "img2".into();
    h.put(child).await.unwrap();
    // A restart in the middle: the commit is still unfinished, and still holds the machine.
    h.restart().await;
    h.wait_machine("m1", "still waiting", |m| {
        m.conditions
            .iter()
            .any(|c| c.reason == condition::Reason::Committing.as_str())
    })
    .await;
    assert_eq!(h.runtime.observed("m1"), Observed::Stopped);
    drop(gate);
    h.wait_machine("m1", "running after it", |m| {
        reconciled(m, 2, Phase::Running)
    })
    .await;
    h.wait_machine("m2", "the child runs", |m| reconciled(m, 1, Phase::Running))
        .await;
}

/// A deletion declared while the disk is committed waits for the commit, across a restart too:
/// the disk stays until the image is made, then the machine goes and the image stays ready. A
/// commit asked for after the deletion is refused.
#[tokio::test]
async fn a_machine_deleted_while_its_disk_is_committed_goes_after_the_commit() {
    let mut h = Harness::new().await;
    h.import("img").await;
    stopped(&mut h, "m1", 1).await;
    let gate = h.images.hold().await;
    h.start_op("c1", commit_op("img2", "m1", 1)).await.unwrap();
    h.put(spec("m1", 2, DesiredState::Deleted)).await.unwrap();
    h.wait_machine("m1", "waiting for the commit", |m| {
        m.conditions
            .iter()
            .any(|c| c.reason == condition::Reason::Committing.as_str())
    })
    .await;
    h.restart().await;
    h.wait_machine("m1", "still waiting", |m| {
        m.conditions
            .iter()
            .any(|c| c.reason == condition::Reason::Committing.as_str())
    })
    .await;
    assert_eq!(h.runtime.observed("m1"), Observed::Stopped);
    drop(gate);
    h.wait_machine("m1", "deleted", |m| m.phase() == Phase::Deleted)
        .await;
    let s = h
        .wait_for("committed", |s| {
            op(s, "c1").is_some_and(|o| o.state() == OperationState::Succeeded)
        })
        .await;
    let img = s.images.iter().find(|i| i.id == "img2").expect("the image");
    assert_eq!(img.state(), ImageState::Ready);
    assert_eq!(h.runtime.observed("m1"), Observed::Absent);

    // Declared deleted first: a commit is refused.
    stopped(&mut h, "m2", 1).await;
    h.put(spec("m2", 2, DesiredState::Deleted)).await.unwrap();
    let e = h
        .start_op("c2", commit_op("img3", "m2", 1))
        .await
        .unwrap_err();
    assert!(
        matches!(
            e.kind(),
            ErrorKind::MachineNotStopped | ErrorKind::MachineNotFound
        ),
        "{e:?}"
    );
}

#[tokio::test]
async fn an_image_a_guest_wrote_runs_only_where_guests_write_their_blocks() {
    let dir = tempfile::tempdir().unwrap();
    let raw = Arc::new(FakeRuntime::new(CLASS));
    raw.set_guest_blocks();
    let mounted = Arc::new(FakeRuntime::new("mounted"));
    let images = Arc::new(FakeImages::new());
    let (_node, _server, client, _data) = serve_any(
        &db(dir.path()),
        vec![raw.clone(), mounted.clone()],
        images.clone(),
        config(),
    )
    .await;
    let mut h = Driver { client };
    h.op("i", import_op("img", "docker.io/library/ubuntu:24.04"))
        .await
        .unwrap();
    h.wait("imported", |s| s.images.iter().any(|i| i.id == "img"))
        .await;
    h.put(spec("m1", 1, DesiredState::Stopped)).await.unwrap();
    h.wait("stopped", |s| {
        machine(s, "m1").is_some_and(|m| reconciled(m, 1, Phase::Stopped))
    })
    .await;
    h.op("c1", commit_op("img2", "m1", 1)).await.unwrap();
    let s = h
        .wait("committed", |s| s.images.iter().any(|i| i.id == "img2"))
        .await;
    assert!(
        s.images
            .iter()
            .find(|i| i.id == "img2")
            .unwrap()
            .guest_written
    );

    // The class that mounts disks on the host refuses it; the other takes it.
    let mut on_mounted = spec("m2", 1, DesiredState::Running);
    on_mounted.image_id = "img2".into();
    on_mounted.runtime_class = "mounted".into();
    let e = h.put(on_mounted.clone()).await.unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Unsupported);
    // From a gVisor-like machine on a clean image: not marked.
    on_mounted.image_id = "img".into();
    on_mounted.desired = DesiredState::Stopped as i32;
    h.put(on_mounted).await.unwrap();
    h.wait("stopped", |s| {
        machine(s, "m2").is_some_and(|m| reconciled(m, 1, Phase::Stopped))
    })
    .await;
    h.op("c2", commit_op("img3", "m2", 1)).await.unwrap();
    let s = h
        .wait("committed", |s| s.images.iter().any(|i| i.id == "img3"))
        .await;
    assert!(
        !s.images
            .iter()
            .find(|i| i.id == "img3")
            .unwrap()
            .guest_written
    );

    let mut on_raw = spec("m3", 1, DesiredState::Running);
    on_raw.image_id = "img2".into();
    h.put(on_raw).await.unwrap();
    h.wait("running", |s| {
        machine(s, "m3").is_some_and(|m| reconciled(m, 1, Phase::Running))
    })
    .await;

    // A machine declared on a class that mounts disks, before the image it waits for turns
    // out marked, fails then, permanently.
    let mut early = spec("m4", 1, DesiredState::Running);
    early.image_id = "img4".into();
    early.runtime_class = "mounted".into();
    let gate = images.hold().await;
    h.op("c4", commit_op("img4", "m1", 1)).await.unwrap();
    h.put(early).await.unwrap();
    drop(gate);
    let s = h
        .wait("refused", |s| {
            machine(s, "m4").is_some_and(|m| m.error.is_some())
        })
        .await;
    let m = machine(&s, "m4").unwrap();
    assert_eq!(m.error.as_ref().unwrap().kind(), ErrorKind::Unsupported);
    assert_eq!(mounted.observed("m4"), Observed::Absent);
}

/// The few calls the test above needs, without a Harness's single runtime.
struct Driver {
    client: NodeClient<Channel>,
}

impl Driver {
    async fn put(&mut self, spec: MachineSpec) -> Result<u64, ErrorDetail> {
        self.client
            .put_machine(PutMachineRequest { spec: Some(spec) })
            .await
            .map(|r| r.into_inner().accepted_generation)
            .map_err(|s| ErrorDetail::from_status(&s).expect("a typed error"))
    }

    async fn op(&mut self, id: &str, spec: OperationSpec) -> Result<Operation, ErrorDetail> {
        self.client
            .start_operation(StartOperationRequest {
                id: id.into(),
                spec: Some(spec),
            })
            .await
            .map(|r| r.into_inner())
            .map_err(|s| ErrorDetail::from_status(&s).expect("a typed error"))
    }

    async fn wait(&mut self, what: &str, f: impl Fn(&NodeState) -> bool) -> NodeState {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let s = self
                .client
                .get_state(GetStateRequest {})
                .await
                .unwrap()
                .into_inner();
            if f(&s) {
                return s;
            }
            assert!(tokio::time::Instant::now() < deadline, "timed out: {what}");
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }
}

/// The user an image's import or commit names is its default user; one not named is the
/// config's (the fake's: none) or the parent's. Kept across a restart.
#[tokio::test]
async fn an_image_takes_the_user_its_import_or_commit_names() {
    let mut h = Harness::new().await;
    let reference = "docker.io/library/ubuntu:24.04";
    let ready = |s: &NodeState, id: &str| {
        s.images
            .iter()
            .find(|i| i.id == id && i.state() == ImageState::Ready)
            .map(|i| i.user.clone())
    };
    for bad in ["a b", "a:b:c", "-a", ":"] {
        let e = h
            .start_op(&format!("bad-{bad}"), import_op_as("bad", reference, bad))
            .await
            .unwrap_err();
        assert_eq!(e.kind(), ErrorKind::InvalidSpec, "{bad:?}");
    }
    h.start_op("i-a", import_op_as("a", reference, "ubuntu"))
        .await
        .unwrap();
    // The same content without one: the override was the first image's alone.
    h.start_op("i-b", import_op("b", reference)).await.unwrap();
    let s = h
        .wait_for("both imports", |s| {
            ready(s, "a").is_some() && ready(s, "b").is_some()
        })
        .await;
    assert_eq!(ready(&s, "a").unwrap(), "ubuntu");
    assert_eq!(ready(&s, "b").unwrap(), "");

    let mut m = spec("m1", 1, DesiredState::Running);
    m.image_id = "a".into();
    h.put(m).await.unwrap();
    h.wait_machine("m1", "running", |m| reconciled(m, 1, Phase::Running))
        .await;
    let mut m = spec("m1", 2, DesiredState::Stopped);
    m.image_id = "a".into();
    h.put(m).await.unwrap();
    h.wait_machine("m1", "stopped", |m| reconciled(m, 2, Phase::Stopped))
        .await;
    let e = h
        .start_op("c-bad", commit_op_as("bad", "m1", 2, "a b"))
        .await
        .unwrap_err();
    assert_eq!(e.kind(), ErrorKind::InvalidSpec);
    h.start_op("c-1", commit_op("c1", "m1", 2)).await.unwrap();
    h.wait_for("the first commit", |s| ready(s, "c1").is_some())
        .await;
    h.start_op("c-2", commit_op_as("c2", "m1", 2, "0:0"))
        .await
        .unwrap();
    let s = h
        .wait_for("the second commit", |s| ready(s, "c2").is_some())
        .await;
    assert_eq!(ready(&s, "c1").unwrap(), "ubuntu", "the parent's");
    assert_eq!(ready(&s, "c2").unwrap(), "0:0", "the one named");

    h.restart().await;
    let s = h.state().await;
    for (id, user) in [("a", "ubuntu"), ("b", ""), ("c1", "ubuntu"), ("c2", "0:0")] {
        assert_eq!(ready(&s, id).as_deref(), Some(user), "{id}");
    }
}
