//! Contract tests of the node protocol, over gRPC, with the fake runtime.
//! They need no KVM. The same checks run against real runtime classes later.
#![allow(clippy::too_many_lines, clippy::cognitive_complexity)] // a test reads as one scenario

mod common;

use common::*;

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

    // Only on a class that reports suspend.
    h.runtime.disable_suspend();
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
    // The hostname too (and m1 was declared without one: the node makes it from the id).
    let mut s = spec("m1", 2, DesiredState::Running);
    s.hostname = "other".into();
    let e = h.put(s).await.unwrap_err();
    assert_eq!(e.kind(), ErrorKind::InvalidSpec);
    assert_eq!(e.metadata["field"], "hostname");
    for bad in ["Dev", "a_b", "-a", "a-", &"a".repeat(64)] {
        let mut s = spec("m8", 1, DesiredState::Running);
        s.hostname = bad.into();
        let e = h.put(s).await.unwrap_err();
        assert_eq!(e.kind(), ErrorKind::InvalidSpec, "{bad}");
        assert_eq!(e.metadata["field"], "hostname", "{bad}");
    }

    // Managed egress needs a runtime class that offers it.
    let mut s = spec("m9", 1, DesiredState::Running);
    s.network = Some(NetworkSpec {
        mode: EgressMode::Managed as i32,
    });
    let e = h.put(s).await.unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Unsupported);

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

    // The disk size never changes, stopped or not.
    let mut s = spec("m1", 4, DesiredState::Stopped);
    s.resources.as_mut().unwrap().vcpus = 2;
    h.put(s.clone()).await.unwrap();
    h.wait_machine("m1", "stopped", |m| reconciled(m, 4, Phase::Stopped))
        .await;
    s.generation = 5;
    s.resources.as_mut().unwrap().disk_bytes *= 2;
    let e = h.put(s).await.unwrap_err();
    assert_eq!(e.kind(), ErrorKind::InvalidSpec);
    assert_eq!(e.metadata["field"], "resources.disk_bytes");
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

/// A machine whose VM dies is seen when it dies (`Runtime::ended`), not at the next resync,
/// which is out of reach here.
#[tokio::test]
async fn a_machine_that_dies_is_seen_without_waiting_for_the_resync() {
    let mut h = Harness::with_config(Config {
        resync: Duration::from_secs(3600),
        ..config()
    })
    .await;
    h.import("img").await;
    h.put(spec("m1", 1, DesiredState::Running)).await.unwrap();
    h.wait_machine("m1", "running", |m| reconciled(m, 1, Phase::Running))
        .await;
    // The reconciler waits on the machine's end now (it took it after its last step).
    tokio::time::sleep(Duration::from_millis(100)).await;
    let starts = h.runtime.starts();
    h.runtime.crash("m1");
    let rt = h.runtime.clone();
    h.wait_for("a restart", |_| rt.starts() > starts).await;
    h.wait_machine("m1", "running", |m| reconciled(m, 1, Phase::Running))
        .await;
    // And again: the end of the new run is watched too.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let starts = h.runtime.starts();
    h.runtime.crash("m1");
    let rt = h.runtime.clone();
    h.wait_for("a second restart", |_| rt.starts() > starts)
        .await;
}

/// A machine that dies after its reconcile saw it running, before its end is watched, is
/// looked at again at once (its end is already resolved), not at the resync.
#[tokio::test]
async fn a_machine_that_dies_before_its_end_is_watched_is_seen_at_once() {
    let mut h = Harness::with_config(Config {
        resync: Duration::from_secs(3600),
        ..config()
    })
    .await;
    h.import("img").await;
    h.flaky.crash_when_next_watched();
    h.put(spec("m1", 1, DesiredState::Running)).await.unwrap();
    let rt = h.runtime.clone();
    h.wait_for("started, died, and started again", |_| rt.starts() >= 2)
        .await;
    h.wait_machine("m1", "running", |m| reconciled(m, 1, Phase::Running))
        .await;
}

/// Polls `f` for `within` at most.
async fn within(within: Duration, f: impl Fn() -> bool) -> bool {
    tokio::time::timeout(within, async {
        while !f() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .is_ok()
}

/// A machine whose runs end soon after they start (a crash loop) is started again after a
/// wait that grows with each such end; a run that lasts `stable_run` resets it.
#[tokio::test]
async fn a_crash_loop_is_started_again_after_a_growing_wait() {
    let mut h = Harness::with_config(Config {
        resync: Duration::from_secs(3600),
        max_backoff: Duration::from_secs(2),
        stable_run: Duration::from_millis(1500),
        ..config()
    })
    .await;
    h.import("img").await;
    h.put(spec("m1", 1, DesiredState::Running)).await.unwrap();
    h.wait_machine("m1", "running", |m| reconciled(m, 1, Phase::Running))
        .await;
    let rt = h.runtime.clone();
    let crash = |rt: &FakeRuntime| {
        let starts = rt.starts();
        rt.crash("m1");
        starts
    };

    // A first early end: started again at once.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let starts = crash(&rt);
    assert!(
        within(Duration::from_millis(700), || rt.starts() > starts).await,
        "a first crash is started again at once"
    );
    h.wait_machine("m1", "running", |m| reconciled(m, 1, Phase::Running))
        .await;

    // A second one: after a wait (1 s); the phase shows the end meanwhile.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let starts = crash(&rt);
    assert!(
        !within(Duration::from_millis(500), || rt.starts() > starts).await,
        "a second early end is not started again at once"
    );
    let m = machine(&h.state().await, "m1").unwrap().clone();
    assert_eq!(m.phase(), Phase::Stopped, "the phase is true while waiting");
    assert!(
        m.conditions
            .iter()
            .any(|c| c.r#type == "Reconciling" && c.status && c.reason == "Retrying"),
        "and the condition says it waits: {m:?}"
    );
    h.wait_for("a restart after the wait", |_| rt.starts() > starts)
        .await;
    h.wait_machine("m1", "running", |m| reconciled(m, 1, Phase::Running))
        .await;

    // A run that lasted: started again at once.
    tokio::time::sleep(Duration::from_millis(2000)).await;
    let starts = crash(&rt);
    assert!(
        within(Duration::from_millis(700), || rt.starts() > starts).await,
        "a run that lasted resets the wait"
    );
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
async fn a_machine_being_deleted_is_not_declared_back() {
    let mut h = Harness::new().await;
    h.import("img").await;
    h.put(spec("m1", 1, DesiredState::Running)).await.unwrap();
    h.wait_machine("m1", "running", |m| reconciled(m, 1, Phase::Running))
        .await;

    // Both before the reconciler can act on the deletion.
    h.node
        .put_machine(spec("m1", 2, DesiredState::Deleted))
        .unwrap();
    for desired in [
        DesiredState::Running,
        DesiredState::Stopped,
        DesiredState::Suspended,
    ] {
        let e = h.node.put_machine(spec("m1", 3, desired)).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::InvalidSpec, "{desired:?}: {e:?}");
    }
    // A newer deletion is still taken.
    assert_eq!(
        h.node
            .put_machine(spec("m1", 3, DesiredState::Deleted))
            .unwrap(),
        3
    );
    h.wait_machine("m1", "deleted", |m| reconciled(m, 3, Phase::Deleted))
        .await;
    assert_eq!(h.runtime.observed("m1"), Observed::Absent);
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

/// A machine keeps its runtime class: the classes share the disk's name, and
/// another class would take the disk over.
#[tokio::test]
async fn the_runtime_class_cannot_change() {
    let dir = tempfile::tempdir().unwrap();
    let a = Arc::new(FakeRuntime::new(CLASS));
    let b = Arc::new(FakeRuntime::new("fake-b"));
    let images = Arc::new(FakeImages::new());
    let (_node, _server, mut client, _data) =
        serve_any(&db(dir.path()), vec![a, b], images.clone(), config()).await;
    client
        .start_operation(StartOperationRequest {
            id: "import".into(),
            spec: Some(import_op("img", "registry.example/img:1")),
        })
        .await
        .unwrap();
    client
        .put_machine(PutMachineRequest {
            spec: Some(spec("m1", 1, DesiredState::Stopped)),
        })
        .await
        .unwrap();
    let mut s = spec("m1", 2, DesiredState::Stopped);
    s.runtime_class = "fake-b".into();
    let e = client
        .put_machine(PutMachineRequest { spec: Some(s) })
        .await
        .unwrap_err();
    let e = ErrorDetail::from_status(&e).expect("a typed error");
    assert_eq!(e.kind(), ErrorKind::InvalidSpec);
    assert_eq!(e.metadata["field"], "runtime_class");
}

/// A watcher that falls behind the live events ends with REVISION_EXPIRED, after the events it
/// did get.
#[tokio::test]
async fn a_watcher_that_falls_behind_is_told_to_start_again() {
    use towa_node_proto::v1::node_server::Node as _;
    let h = Harness::with_config(Config {
        event_history: 16,
        ..config()
    })
    .await;
    let svc = NodeService::new(h.node.clone());
    let from = h.node.get_state().unwrap().revision;
    let mut stream = svc
        .watch(tonic::Request::new(WatchRequest {
            from_revision: from,
        }))
        .await
        .unwrap()
        .into_inner();
    // Tombstones at once: one event each, nothing else happens.
    for i in 0..40 {
        h.node
            .put_machine(spec(&format!("gone-{i}"), 1, DesiredState::Deleted))
            .unwrap();
    }
    let mut seen = 0;
    let e = loop {
        match stream.next().await.expect("an error before the end") {
            Ok(_) => seen += 1,
            Err(e) => break e,
        }
    };
    assert!(seen < 40, "{seen} events");
    assert_eq!(
        ErrorDetail::from_status(&e).unwrap().kind(),
        ErrorKind::RevisionExpired
    );
}
