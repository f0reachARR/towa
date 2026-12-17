//! `MachineStatus.running_execs`: the running execs of a machine (PTY sessions included),
//! which towa-api counts as an implicit Lease (ADR 3). Detached execs count; a machine that is
//! not running counts 0.
#![allow(clippy::too_many_lines, clippy::cognitive_complexity)] // a test reads as one scenario

mod common;

use std::time::Duration;

use common::exec::*;
use common::*;
use towa_node_proto::capability;

fn quick() -> towa_node::node::Config {
    towa_node::node::Config {
        exec_poll: Duration::from_millis(100),
        ..config()
    }
}

async fn running_machine(h: &mut Harness, id: &str, generation: u64) {
    h.put(spec(id, generation, DesiredState::Running))
        .await
        .unwrap();
    h.wait_machine(id, "running", |m| reconciled(m, generation, Phase::Running))
        .await;
}

async fn execs_are(h: &mut Harness, id: &str, n: u32) -> MachineStatus {
    h.wait_machine(id, &format!("{n} running execs"), |m| m.running_execs == n)
        .await
}

#[tokio::test]
async fn running_execs_are_counted_detached_too_until_they_end() {
    let mut h = Harness::with_config(quick()).await;
    assert!(
        h.node
            .hello()
            .capabilities
            .iter()
            .any(|c| c == capability::MACHINE_EXECS)
    );
    h.import("img").await;
    running_machine(&mut h, "m", 1).await;
    execs_are(&mut h, "m", 0).await;

    // An exec and a PTY session.
    let mut a = open(&mut h.data, start("m", &["sleep", "1.5"]))
        .await
        .unwrap();
    a.started().await;
    let mut b = open(&mut h.data, start_tty("m", &["sleep", "1.5"], 24, 80))
        .await
        .unwrap();
    b.started().await;
    execs_are(&mut h, "m", 2).await;

    // Detached: they run on, and still count.
    drop(a);
    drop(b);
    tokio::time::sleep(Duration::from_millis(600)).await;
    let s = h.state().await;
    assert_eq!(machine(&s, "m").unwrap().running_execs, 2);

    // Ended with nobody attached: seen at a poll.
    execs_are(&mut h, "m", 0).await;

    // One that ends while attached is seen at its end.
    let mut c = open(&mut h.data, start("m", &["sh", "-c", "sleep 0.3"]))
        .await
        .unwrap();
    c.started().await;
    execs_are(&mut h, "m", 1).await;
    c.read_to_exit().await;
    execs_are(&mut h, "m", 0).await;
}

/// A suspended machine counts 0; restored, its execs (kept in the checkpoint) count again. A
/// stopped machine counts 0.
#[tokio::test]
async fn a_machine_not_running_counts_no_execs() {
    let mut h = Harness::with_config(quick()).await;
    h.import("img").await;
    running_machine(&mut h, "m", 1).await;
    let mut a = open(&mut h.data, start("m", &["sleep", "30"]))
        .await
        .unwrap();
    a.started().await;
    drop(a);
    execs_are(&mut h, "m", 1).await;

    h.put(spec("m", 2, DesiredState::Suspended)).await.unwrap();
    let s = h
        .wait_machine("m", "suspended", |m| reconciled(m, 2, Phase::Suspended))
        .await;
    assert_eq!(s.running_execs, 0);
    running_machine(&mut h, "m", 3).await;
    execs_are(&mut h, "m", 1).await;

    h.put(spec("m", 4, DesiredState::Stopped)).await.unwrap();
    let s = h
        .wait_machine("m", "stopped", |m| reconciled(m, 4, Phase::Stopped))
        .await;
    assert_eq!(s.running_execs, 0);
}

/// Execs that ran on while towa-node was away are counted once it is back.
#[tokio::test]
async fn execs_are_counted_after_a_restart_of_the_node() {
    let mut h = Harness::with_config(quick()).await;
    h.import("img").await;
    running_machine(&mut h, "m", 1).await;
    let mut a = open(&mut h.data, start("m", &["sleep", "30"]))
        .await
        .unwrap();
    a.started().await;
    drop(a);
    execs_are(&mut h, "m", 1).await;
    h.restart().await;
    execs_are(&mut h, "m", 1).await;
}

/// A guest that stops answering: its last list is kept for a few polls, then dropped (open
/// streams count alone), so that it does not hold its machine off idle suspend for ever. It is
/// asked again while it fails, the count being 0 meanwhile, and counted again once it answers.
#[tokio::test]
async fn a_guest_that_stops_answering_is_asked_again_and_not_trusted_for_ever() {
    let mut h = Harness::with_config(quick()).await;
    h.import("img").await;
    running_machine(&mut h, "m", 1).await;
    let mut a = open(&mut h.data, start("m", &["sleep", "30"]))
        .await
        .unwrap();
    a.started().await;
    drop(a);
    execs_are(&mut h, "m", 1).await;

    h.flaky.set_guest_unreachable(true);
    h.node.forget_guest("m");
    execs_are(&mut h, "m", 0).await;

    h.flaky.set_guest_unreachable(false);
    execs_are(&mut h, "m", 1).await;
}

/// A guest agent that cannot list its execs: only the exec streams open through the node
/// count (a detached exec is not seen).
#[tokio::test]
async fn a_guest_that_cannot_list_counts_open_streams() {
    let mut h = Harness::with_config(quick()).await;
    h.import("img").await;
    h.runtime
        .set_guest_lacking("m", towa_guest_proto::capability::EXEC_LIST);
    running_machine(&mut h, "m", 1).await;
    let mut a = open(&mut h.data, start("m", &["sleep", "30"]))
        .await
        .unwrap();
    a.started().await;
    execs_are(&mut h, "m", 1).await;
    drop(a);
    execs_are(&mut h, "m", 0).await;
}
