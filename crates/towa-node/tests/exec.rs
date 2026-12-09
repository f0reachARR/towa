//! Contract tests of exec on the data plane. The commands (`sh`, `cat`,
//! `sleep`) exist in real images too, so these tests can run on real
//! runtime classes; only the one marked fake-only depends on the fake's
//! buffer size.

mod common;

use common::exec::*;
use common::exec_cases as cases;
use common::*;
use towa_guest_agent::exec as agent_exec;
use towa_node_proto::v1::{CloseStdin, exec_exit, exec_request};

async fn running_machine(h: &mut Harness, id: &str) {
    h.import("img").await;
    h.put(spec(id, 1, DesiredState::Running)).await.unwrap();
    h.wait_machine(id, "running", |m| reconciled(m, 1, Phase::Running))
        .await;
}

#[tokio::test]
async fn exec_runs_a_command_and_reports_its_exit() {
    let mut h = Harness::new().await;
    running_machine(&mut h, "m").await;
    cases::exec_runs_a_command_and_reports_its_exit(&mut h.data, "m").await;
}

#[tokio::test]
async fn env_and_cwd_reach_the_process() {
    let mut h = Harness::new().await;
    running_machine(&mut h, "m").await;
    cases::env_and_cwd_reach_the_process(&mut h.data, "m").await;
}

#[tokio::test]
async fn attach_reads_on_from_the_offsets_and_shares_stdin() {
    let mut h = Harness::new().await;
    running_machine(&mut h, "m").await;
    cases::attach_reads_on_from_the_offsets_and_shares_stdin(&mut h.data, "m").await;
}

#[tokio::test]
async fn output_written_while_nobody_reads_is_kept() {
    let mut h = Harness::new().await;
    running_machine(&mut h, "m").await;
    cases::output_written_while_nobody_reads_is_kept(&mut h.data, "m").await;
}

#[tokio::test]
async fn a_finished_exec_still_gives_its_output_and_exit() {
    let mut h = Harness::new().await;
    running_machine(&mut h, "m").await;
    cases::a_finished_exec_still_gives_its_output_and_exit(&mut h.data, "m").await;
}

#[tokio::test]
async fn a_signal_reaches_the_process() {
    let mut h = Harness::new().await;
    running_machine(&mut h, "m").await;
    cases::a_signal_reaches_the_process(&mut h.data, "m").await;
}

#[tokio::test]
async fn closing_the_sending_side_does_not_end_the_exec() {
    let mut h = Harness::new().await;
    running_machine(&mut h, "m").await;
    cases::closing_the_sending_side_does_not_end_the_exec(&mut h.data, "m").await;
}

#[tokio::test]
async fn exec_rejects_bad_requests() {
    let mut h = Harness::new().await;
    running_machine(&mut h, "m").await;
    cases::exec_rejects_bad_requests(&mut h.data, "m").await;
    // A machine that is not running.
    h.put(spec("m", 2, DesiredState::Stopped)).await.unwrap();
    h.wait_machine("m", "stopped", |m| reconciled(m, 2, Phase::Stopped))
        .await;
    let e = open(&mut h.data, start("m", &["true"]))
        .await
        .err()
        .unwrap();
    assert_eq!(e.kind(), ErrorKind::MachineNotRunning);
}

#[tokio::test]
async fn stopping_the_machine_ends_its_streams_and_execs() {
    let mut h = Harness::new().await;
    running_machine(&mut h, "m").await;
    let mut s = open(&mut h.data, start("m", &["cat"])).await.unwrap();
    let id = s.started().await;

    h.put(spec("m", 2, DesiredState::Stopped)).await.unwrap();
    let e = s.next().await.err().unwrap();
    assert_eq!(e.kind(), ErrorKind::GuestUnreachable);

    h.put(spec("m", 3, DesiredState::Running)).await.unwrap();
    h.wait_machine("m", "running again", |m| reconciled(m, 3, Phase::Running))
        .await;
    let e = open(&mut h.data, attach("m", &id, 0, 0))
        .await
        .err()
        .unwrap();
    assert_eq!(e.kind(), ErrorKind::ExecNotFound);
}

#[tokio::test]
async fn an_exec_outlives_a_towa_node_restart() {
    let mut h = Harness::new().await;
    running_machine(&mut h, "m").await;
    let mut s = open(&mut h.data, start("m", &["cat"])).await.unwrap();
    let id = s.started().await;
    s.stdin("x\n").await;
    s.read_until(|r| r.stdout_text() == "x\n").await;

    h.restart().await;
    h.wait_machine("m", "adopted", |m| m.phase() == Phase::Running)
        .await;
    let mut s = open(&mut h.data, attach("m", &id, 2, 0)).await.unwrap();
    s.stdin("y\n").await;
    let r = s.read_until(|r| r.stdout_text() == "y\n").await;
    assert_contiguous(&r.stdout, 2);
    s.send(exec_request::Msg::CloseStdin(CloseStdin {})).await;
    assert_eq!(
        s.read_to_exit().await.exit,
        Some(exec_exit::Status::Code(0))
    );
}

/// Fake-only: depends on the fake's buffer size.
#[tokio::test]
async fn output_that_left_the_buffer_shows_as_a_gap() {
    let mut h = Harness::new().await;
    h.runtime.set_exec_config(agent_exec::Config {
        buffer_bytes: 16,
        ..Default::default()
    });
    running_machine(&mut h, "m").await;
    let mut s = open(
        &mut h.data,
        start("m", &["printf", "0123456789abcdefghijklmnopqrstuvwxyz"]),
    )
    .await
    .unwrap();
    let id = s.started().await;
    s.read_to_exit().await;

    let mut s = open(&mut h.data, attach("m", &id, 0, 0)).await.unwrap();
    let r = s.read_to_exit().await;
    assert_eq!(r.stdout_text(), "klmnopqrstuvwxyz");
    assert_contiguous(&r.stdout, 20);
}

#[tokio::test]
async fn a_reader_that_leaves_a_silent_exec_frees_its_connection() {
    let mut h = Harness::new().await;
    running_machine(&mut h, "m").await;
    let mut s = open(&mut h.data, start("m", &["cat"])).await.unwrap();
    let id = s.started().await;
    drop(s);
    for _ in 0..3 {
        let s = open(&mut h.data, attach("m", &id, 0, 0)).await.unwrap();
        drop(s);
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while h.runtime.guest_connections("m") > 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "{} guest connections stay open",
            h.runtime.guest_connections("m")
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
