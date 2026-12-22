//! The node's room: vCPUs and memory handed out in the order they were asked for, and storage
//! that takes nothing new while little of it is left.
#![allow(clippy::too_many_lines, clippy::cognitive_complexity)] // a test reads as one scenario

mod common;
use common::*;
use towa_node_proto::v1::{CommitImage, StorageStatus};

/// Only wakes move a waiting machine: the next look is out of reach.
fn no_resync() -> Config {
    let mut c = Config {
        resync: Duration::from_secs(3600),
        ..config()
    };
    c.capacity.vcpus = 4;
    c
}

fn sized(id: &str, generation: u64, desired: DesiredState, vcpus: u32) -> MachineSpec {
    let mut s = spec(id, generation, desired);
    s.resources.as_mut().unwrap().vcpus = vcpus;
    s
}

fn waits(m: &MachineStatus) -> bool {
    m.phase() != Phase::Running
        && m.error
            .as_ref()
            .is_some_and(|e| e.kind() == ErrorKind::NoCapacity)
        && m.conditions
            .iter()
            .any(|c| c.r#type == "Reconciling" && c.status && c.reason == "RoomPending")
}

async fn run(h: &mut Harness, id: &str, generation: u64, vcpus: u32) {
    h.put(sized(id, generation, DesiredState::Running, vcpus))
        .await
        .unwrap();
    h.wait_machine(id, "running", |m| reconciled(m, generation, Phase::Running))
        .await;
}

async fn queue(h: &mut Harness, id: &str, generation: u64, vcpus: u32) {
    h.put(sized(id, generation, DesiredState::Running, vcpus))
        .await
        .unwrap();
    h.wait_machine(id, "waiting for room", waits).await;
}

#[tokio::test]
async fn a_large_machine_is_not_passed_by_smaller_ones() {
    let mut h = Harness::with_config(no_resync()).await;
    h.import("img").await;
    run(&mut h, "a", 1, 2).await;
    run(&mut h, "b", 1, 1).await;
    queue(&mut h, "large", 1, 4).await;
    // One vCPU is free, and it stays so: the large one asked first.
    queue(&mut h, "small", 1, 1).await;

    h.put(sized("a", 2, DesiredState::Stopped, 2))
        .await
        .unwrap();
    h.wait_machine("a", "stopped", |m| reconciled(m, 2, Phase::Stopped))
        .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let s = h.state().await;
    assert!(waits(machine(&s, "large").unwrap()));
    assert!(waits(machine(&s, "small").unwrap()));

    h.put(sized("b", 2, DesiredState::Suspended, 1))
        .await
        .unwrap();
    h.wait_machine("large", "running", |m| reconciled(m, 1, Phase::Running))
        .await;
    assert!(waits(machine(&h.state().await, "small").unwrap()));
    h.put(sized("large", 2, DesiredState::Deleted, 4))
        .await
        .unwrap();
    h.wait_machine("small", "running", |m| reconciled(m, 1, Phase::Running))
        .await;
}

#[tokio::test]
async fn one_that_gives_up_waiting_lets_the_next_run() {
    let mut h = Harness::with_config(no_resync()).await;
    h.import("img").await;
    run(&mut h, "a", 1, 2).await;
    queue(&mut h, "large", 1, 4).await;
    queue(&mut h, "small-1", 1, 1).await;
    queue(&mut h, "small-2", 1, 1).await;
    h.put(sized("large", 2, DesiredState::Stopped, 4))
        .await
        .unwrap();
    for id in ["small-1", "small-2"] {
        h.wait_machine(id, "running", |m| reconciled(m, 1, Phase::Running))
            .await;
    }
}

#[tokio::test]
async fn a_suspended_machine_gives_its_room_and_waits_to_come_back() {
    let mut h = Harness::with_config(no_resync()).await;
    h.import("img").await;
    run(&mut h, "a", 1, 4).await;
    h.put(sized("a", 2, DesiredState::Suspended, 4))
        .await
        .unwrap();
    h.wait_machine("a", "suspended", |m| reconciled(m, 2, Phase::Suspended))
        .await;
    run(&mut h, "b", 1, 4).await;

    queue(&mut h, "a", 3, 4).await;
    assert_eq!(h.runtime.observed("a"), Observed::Suspended, "kept whole");
    h.put(sized("b", 2, DesiredState::Stopped, 4))
        .await
        .unwrap();
    let m = h
        .wait_machine("a", "restored", |m| reconciled(m, 3, Phase::Running))
        .await;
    assert!(!m.last_restore.unwrap().cold_boot);
}

#[tokio::test]
async fn a_machine_that_crashed_takes_its_own_room_again() {
    let mut h = Harness::with_config(no_resync()).await;
    h.import("img").await;
    run(&mut h, "a", 1, 4).await;
    queue(&mut h, "b", 1, 4).await;
    let starts = h.runtime.starts();
    h.runtime.crash("a");
    let rt = h.runtime.clone();
    h.wait_for("started again", |s| {
        rt.starts() > starts && reconciled(machine(s, "a").unwrap(), 1, Phase::Running)
    })
    .await;
    assert!(waits(machine(&h.state().await, "b").unwrap()));

    // Again at once, a crash loop: the room is not kept for it while it waits.
    h.runtime.crash("a");
    h.wait_machine("b", "running", |m| reconciled(m, 1, Phase::Running))
        .await;
    h.wait_machine("a", "waiting behind it", waits).await;
}

#[tokio::test]
async fn a_start_that_fails_lets_the_next_run() {
    let mut h = Harness::with_config(no_resync()).await;
    h.import("img").await;
    run(&mut h, "a", 1, 4).await;
    queue(&mut h, "bad", 1, 4).await;
    queue(&mut h, "good", 1, 4).await;
    h.runtime
        .fail_next_start(Failure::permanent(ErrorKind::Internal, "it does not boot"));
    h.put(sized("a", 2, DesiredState::Deleted, 4))
        .await
        .unwrap();
    h.wait_machine("bad", "failed", |m| {
        m.error
            .as_ref()
            .is_some_and(|e| e.kind() == ErrorKind::Internal)
    })
    .await;
    h.wait_machine("good", "running", |m| reconciled(m, 1, Phase::Running))
        .await;
}

#[tokio::test]
async fn a_passing_error_does_not_lose_a_place() {
    let mut h = Harness::with_config(no_resync()).await;
    h.import("img").await;
    run(&mut h, "a", 1, 2).await;
    run(&mut h, "b", 1, 2).await;
    queue(&mut h, "large", 1, 4).await;
    // Held up by something else: the small one does not wait for it.
    h.runtime.set_unseen("large", true);
    h.put(sized("large", 2, DesiredState::Running, 4))
        .await
        .unwrap();
    h.wait_machine("large", "failing", |m| {
        m.error
            .as_ref()
            .is_some_and(|e| e.kind() == ErrorKind::Internal)
    })
    .await;
    h.put(sized("b", 2, DesiredState::Stopped, 2))
        .await
        .unwrap();
    run(&mut h, "small", 1, 1).await;
    queue(&mut h, "medium", 1, 2).await;
    // Back in its place, before the one that asked later.
    h.runtime.set_unseen("large", false);
    h.wait_machine("large", "waiting again", waits).await;
    h.put(sized("a", 2, DesiredState::Stopped, 2))
        .await
        .unwrap();
    h.wait_machine("a", "stopped", |m| reconciled(m, 2, Phase::Stopped))
        .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(waits(machine(&h.state().await, "medium").unwrap()));
    h.put(sized("small", 2, DesiredState::Stopped, 1))
        .await
        .unwrap();
    let m = h
        .wait_machine("large", "running", |m| reconciled(m, 2, Phase::Running))
        .await;
    assert_eq!(m.error, None);
}

#[tokio::test]
async fn memory_is_not_given_twice_even_to_a_machine_out_of_sight() {
    let mut c = no_resync();
    c.capacity.memory_bytes = 1024 << 20;
    c.max_backoff = Duration::from_millis(100);
    let mut h = Harness::with_config(c).await;
    h.import("img").await;
    let mut big = spec("big", 1, DesiredState::Running);
    big.resources.as_mut().unwrap().memory_bytes = 1024 << 20;
    h.put(big).await.unwrap();
    h.wait_machine("big", "running", |m| reconciled(m, 1, Phase::Running))
        .await;
    // A new towa-node cannot tell whether it runs.
    h.runtime.set_unseen("big", true);
    h.restart().await;
    queue(&mut h, "next", 1, 1).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(waits(machine(&h.state().await, "next").unwrap()));
    h.runtime.set_unseen("big", false);
    h.wait_machine("big", "seen", |m| reconciled(m, 1, Phase::Running))
        .await;
    assert!(waits(machine(&h.state().await, "next").unwrap()));
}

#[tokio::test]
async fn an_import_begun_before_a_restart_is_refused_on_low_storage() {
    let mut h = Harness::with_config(config()).await;
    let held = h.images.hold().await;
    h.start_op("import", import_op("img", "docker.io/library/x:1"))
        .await
        .unwrap();
    h.wait_for("running", |s| {
        op(s, "import").is_some_and(|o| o.state() == OperationState::Running)
    })
    .await;
    h.images.set_free_percent(5);
    h.restart().await;
    drop(held);
    let s = h
        .wait_for("refused", |s| {
            op(s, "import").is_some_and(|o| o.error.is_some())
        })
        .await;
    let e = op(&s, "import").unwrap().error.clone().unwrap();
    assert_eq!(e.kind(), ErrorKind::NoCapacity);
}

fn accepting(s: &NodeState) -> Option<bool> {
    let st: StorageStatus = s.node.as_ref()?.storage?;
    Some(st.accepting)
}

#[tokio::test]
async fn low_storage_takes_nothing_new_but_lets_machines_go() {
    let mut c = config();
    c.storage_poll = Duration::from_millis(20);
    let mut h = Harness::with_config(c).await;
    assert_eq!(accepting(&h.state().await), None, "the backend cannot tell");
    h.import("img").await;
    for id in ["runs", "sleeps", "stopped"] {
        h.put(spec(id, 1, DesiredState::Running)).await.unwrap();
        h.wait_machine(id, "running", |m| reconciled(m, 1, Phase::Running))
            .await;
    }
    h.put(spec("sleeps", 2, DesiredState::Suspended))
        .await
        .unwrap();
    h.wait_machine("sleeps", "suspended", |m| {
        reconciled(m, 2, Phase::Suspended)
    })
    .await;

    h.images.set_free_percent(9);
    let s = h
        .wait_for("low storage", |s| accepting(s) == Some(false))
        .await;
    assert_eq!(s.node.unwrap().storage.unwrap().data_used_percent, 91);

    // Refused: a disk, a suspend, an import, a commit.
    let low = |m: &MachineStatus| {
        m.error
            .as_ref()
            .is_some_and(|e| e.kind() == ErrorKind::NoCapacity)
    };
    h.put(spec("new", 1, DesiredState::Running)).await.unwrap();
    let m = h.wait_machine("new", "refused", low).await;
    assert_eq!(m.phase(), Phase::Absent);
    h.put(spec("runs", 2, DesiredState::Suspended))
        .await
        .unwrap();
    let m = h.wait_machine("runs", "refused", low).await;
    assert_eq!(m.phase(), Phase::Running, "it keeps running");
    h.start_op("import-2", import_op("img-2", "docker.io/library/x:1"))
        .await
        .unwrap();
    // Not refused: a stop, a restore, a deletion.
    h.put(spec("stopped", 2, DesiredState::Stopped))
        .await
        .unwrap();
    h.wait_machine("stopped", "stopped", |m| reconciled(m, 2, Phase::Stopped))
        .await;
    h.start_op(
        "commit",
        OperationSpec {
            kind: Some(operation_spec::Kind::CommitImage(CommitImage {
                image_id: "img-3".into(),
                machine_id: "stopped".into(),
                generation: 2,
                user: String::new(),
            })),
        },
    )
    .await
    .unwrap();
    for id in ["import-2", "commit"] {
        let s = h
            .wait_for("the operation refused", |s| {
                op(s, id).is_some_and(|o| o.state() == OperationState::Failed)
            })
            .await;
        let e = op(&s, id).unwrap().error.clone().unwrap();
        assert_eq!(e.kind(), ErrorKind::NoCapacity, "{id}: {e:?}");
    }
    h.put(spec("sleeps", 3, DesiredState::Running))
        .await
        .unwrap();
    h.wait_machine("sleeps", "restored", |m| reconciled(m, 3, Phase::Running))
        .await;
    h.put(spec("stopped", 3, DesiredState::Running))
        .await
        .unwrap();
    h.wait_machine("stopped", "started", |m| reconciled(m, 3, Phase::Running))
        .await;
    h.put(spec("stopped", 4, DesiredState::Deleted))
        .await
        .unwrap();
    h.wait_machine("stopped", "deleted", |m| m.phase() == Phase::Deleted)
        .await;

    h.images.set_free_percent(50);
    h.wait_machine("new", "running", |m| reconciled(m, 1, Phase::Running))
        .await;
    h.wait_machine("runs", "suspended", |m| reconciled(m, 2, Phase::Suspended))
        .await;
    assert_eq!(accepting(&h.state().await), Some(true));
}
