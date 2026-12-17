//! Suspend and restore on the fake runtime (stage 1f): the node's side of it, the transitions,
//! the restore policy and a towa-node restart while suspended.
#![allow(clippy::too_many_lines, clippy::cognitive_complexity)] // a test reads as one scenario

mod common;
use common::*;
use towa_node_proto::v1::RestorePolicy;

fn with_policy(mut s: MachineSpec, p: RestorePolicy) -> MachineSpec {
    s.restore_policy = p as i32;
    s
}

/// A process in the guest, as an exec, to see whether it lives on.
fn start_sleep(h: &Harness, id: &str) -> String {
    let execs = h.runtime.execs_of(id).expect("a guest");
    let exec = execs
        .start(towa_guest_agent::exec::Spec {
            argv: vec!["sleep".into(), "1000".into()],
            env: Default::default(),
            cwd: String::new(),
            user: String::new(),
            tty: None,
            term: String::new(),
        })
        .unwrap();
    exec.id().to_owned()
}

async fn running(h: &mut Harness, id: &str, generation: u64) {
    h.put(spec(id, generation, DesiredState::Running))
        .await
        .unwrap();
    h.wait_machine(id, "running", |m| reconciled(m, generation, Phase::Running))
        .await;
}

#[tokio::test]
async fn a_suspended_machine_comes_back_as_it_was() {
    let mut h = Harness::new().await;
    h.import("img").await;
    running(&mut h, "m1", 1).await;
    let exec = start_sleep(&h, "m1");
    let starts = h.runtime.starts();

    h.put(spec("m1", 2, DesiredState::Suspended)).await.unwrap();
    h.wait_machine("m1", "suspended", |m| reconciled(m, 2, Phase::Suspended))
        .await;
    assert!(
        h.node.running("m1").is_err(),
        "a suspended machine takes no exec"
    );

    let m = {
        h.put(spec("m1", 3, DesiredState::Running)).await.unwrap();
        h.wait_machine("m1", "restored", |m| reconciled(m, 3, Phase::Running))
            .await
    };
    let r = m.last_restore.expect("the restore is reported");
    assert_eq!((r.generation, r.cold_boot), (3, false));
    assert_eq!(h.runtime.starts(), starts, "restored, not started again");
    // Once at its first start's reconcile (harmless), and once restored.
    let told = h.runtime.notified();
    assert!(
        told.len() >= 2 && told.iter().all(|m| m == "m1"),
        "the guest was told (its clock): {told:?}"
    );
    let execs = h.runtime.execs_of("m1").unwrap();
    assert!(execs.get(&exec).is_some(), "the process lives on");
}

/// A guest whose clock cannot be set after a restore is tried again soon (with the backoff),
/// not at the next resync, which is out of reach here.
#[tokio::test]
async fn a_clock_not_set_after_a_restore_is_tried_again_soon() {
    let mut h = Harness::with_config(Config {
        resync: Duration::from_secs(3600),
        ..config()
    })
    .await;
    h.import("img").await;
    running(&mut h, "m1", 1).await;
    h.put(spec("m1", 2, DesiredState::Suspended)).await.unwrap();
    h.wait_machine("m1", "suspended", |m| reconciled(m, 2, Phase::Suspended))
        .await;
    let told = h.runtime.notified().len();

    h.flaky.fail_notify_restored(3);
    h.put(spec("m1", 3, DesiredState::Running)).await.unwrap();
    h.wait_machine("m1", "restored", |m| reconciled(m, 3, Phase::Running))
        .await;
    let rt = h.runtime.clone();
    h.wait_for("the clock set after the failures", |_| {
        rt.notified().len() > told
    })
    .await;
}

#[tokio::test]
async fn a_machine_stays_suspended_across_a_towa_node_restart() {
    let mut h = Harness::new().await;
    h.import("img").await;
    running(&mut h, "m1", 1).await;
    let exec = start_sleep(&h, "m1");
    h.put(spec("m1", 2, DesiredState::Suspended)).await.unwrap();
    h.wait_machine("m1", "suspended", |m| reconciled(m, 2, Phase::Suspended))
        .await;

    h.restart().await;
    assert_eq!(
        machine(&h.state().await, "m1").unwrap().phase(),
        Phase::Suspended,
        "the phase comes from what exists"
    );
    h.wait_machine("m1", "suspended", |m| reconciled(m, 2, Phase::Suspended))
        .await;
    running(&mut h, "m1", 3).await;
    assert!(h.runtime.execs_of("m1").unwrap().get(&exec).is_some());
}

#[tokio::test]
async fn an_image_from_another_runtime_restores_only_by_policy() {
    let mut h = Harness::new().await;
    h.import("img").await;
    running(&mut h, "m1", 1).await;
    let exec = start_sleep(&h, "m1");
    h.put(spec("m1", 2, DesiredState::Suspended)).await.unwrap();
    h.wait_machine("m1", "suspended", |m| reconciled(m, 2, Phase::Suspended))
        .await;
    h.runtime.set_fingerprint("fake-upgraded");

    // Required (the default): it fails, and the image stays.
    h.put(spec("m1", 3, DesiredState::Running)).await.unwrap();
    let m = h.wait_machine("m1", "refused", |m| m.error.is_some()).await;
    assert_eq!(
        m.error.as_ref().unwrap().kind(),
        ErrorKind::RestoreIncompatible
    );
    assert_eq!(m.phase(), Phase::Suspended);

    // A cold boot allowed: started from the disk, and told.
    let starts = h.runtime.starts();
    h.put(with_policy(
        spec("m1", 4, DesiredState::Running),
        RestorePolicy::ColdBoot,
    ))
    .await
    .unwrap();
    let m = h
        .wait_machine("m1", "cold booted", |m| reconciled(m, 4, Phase::Running))
        .await;
    let r = m.last_restore.expect("the cold boot is reported");
    assert!(r.cold_boot, "{r:?}");
    assert!(r.reason.contains("fake-upgraded"), "{r:?}");
    assert_eq!(h.runtime.starts(), starts + 1);
    assert!(h.runtime.execs_of("m1").unwrap().get(&exec).is_none());
}

#[tokio::test]
async fn stopping_or_deleting_a_suspended_machine_drops_its_image() {
    let mut h = Harness::new().await;
    h.import("img").await;
    running(&mut h, "m1", 1).await;
    h.put(spec("m1", 2, DesiredState::Suspended)).await.unwrap();
    h.wait_machine("m1", "suspended", |m| reconciled(m, 2, Phase::Suspended))
        .await;

    // Its resources do not change while an image holds the old ones.
    let mut bigger = spec("m1", 3, DesiredState::Suspended);
    bigger.resources.as_mut().unwrap().memory_bytes *= 2;
    let e = h.put(bigger).await.unwrap_err();
    assert_eq!(e.kind(), ErrorKind::InvalidSpec);

    h.put(spec("m1", 3, DesiredState::Stopped)).await.unwrap();
    h.wait_machine("m1", "stopped", |m| reconciled(m, 3, Phase::Stopped))
        .await;
    assert_eq!(h.runtime.observed("m1"), Observed::Stopped);
    let starts = h.runtime.starts();
    running(&mut h, "m1", 4).await;
    assert_eq!(h.runtime.starts(), starts + 1, "started from its disk");

    h.put(spec("m1", 5, DesiredState::Suspended)).await.unwrap();
    h.wait_machine("m1", "suspended", |m| reconciled(m, 5, Phase::Suspended))
        .await;
    h.put(spec("m1", 6, DesiredState::Deleted)).await.unwrap();
    h.wait_machine("m1", "deleted", |m| m.phase() == Phase::Deleted)
        .await;
    assert_eq!(h.runtime.observed("m1"), Observed::Absent);
}

#[tokio::test]
async fn a_stopped_machine_declared_suspended_stays_stopped() {
    let mut h = Harness::new().await;
    h.import("img").await;
    h.put(spec("m1", 1, DesiredState::Suspended)).await.unwrap();
    h.wait_machine("m1", "made, not run", |m| reconciled(m, 1, Phase::Stopped))
        .await;
    assert_eq!(h.runtime.starts(), 0);
}

#[tokio::test]
async fn a_guest_agent_from_before_restores_is_not_suspended() {
    let mut h = Harness::new().await;
    h.import("img").await;
    running(&mut h, "m1", 1).await;
    h.runtime.set_old_guest("m1");
    h.put(spec("m1", 2, DesiredState::Suspended)).await.unwrap();
    let m = h.wait_machine("m1", "refused", |m| m.error.is_some()).await;
    let e = m.error.clone().unwrap();
    assert_eq!(e.kind(), ErrorKind::Unsupported, "{e:?}");
    assert!(e.message.contains("too old"), "{e:?}");
    assert_eq!(m.phase(), Phase::Running, "it keeps running");
}

#[tokio::test]
async fn a_failed_suspend_leaves_the_machine_running_and_is_retried() {
    let mut h = Harness::new().await;
    h.import("img").await;
    running(&mut h, "m1", 1).await;
    h.runtime.fail_next_suspend(Failure::retry(
        ErrorKind::NoCapacity,
        "no room for the image",
    ));
    h.put(spec("m1", 2, DesiredState::Suspended)).await.unwrap();
    h.wait_machine("m1", "suspended on a retry", |m| {
        reconciled(m, 2, Phase::Suspended)
    })
    .await;
}

#[tokio::test]
async fn a_restore_that_loses_the_machine_is_told_as_a_cold_boot() {
    let mut h = Harness::new().await;
    h.import("img").await;
    running(&mut h, "m1", 1).await;
    h.put(spec("m1", 2, DesiredState::Suspended)).await.unwrap();
    h.wait_machine("m1", "suspended", |m| reconciled(m, 2, Phase::Suspended))
        .await;
    h.runtime.lose_next_restore();
    let starts = h.runtime.starts();
    h.put(spec("m1", 3, DesiredState::Running)).await.unwrap();
    let m = h
        .wait_machine("m1", "started afresh", |m| reconciled(m, 3, Phase::Running))
        .await;
    let r = m.last_restore.expect("told");
    assert!(r.cold_boot && r.reason.contains("did not answer"), "{r:?}");
    assert_eq!(h.runtime.starts(), starts + 1);
}
