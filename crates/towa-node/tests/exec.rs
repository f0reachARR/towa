//! Contract tests of exec on the data plane. The commands (`sh`, `cat`,
//! `sleep`) exist in real images too, so these tests can run on real
//! runtime classes; only the one marked fake-only depends on the fake's
//! buffer size.

mod common;

use common::exec::*;
use common::*;
use towa_guest_agent::exec as agent_exec;
use towa_node_proto::v1::{CloseStdin, ExecStart, Signal, exec_exit, exec_request};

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
    let mut s = open(
        &mut h.data,
        start("m", &["sh", "-c", "echo out; echo err >&2; exit 3"]),
    )
    .await
    .unwrap();
    assert!(!s.started().await.is_empty());
    let r = s.read_to_exit().await;
    assert_eq!(r.stdout_text(), "out\n");
    assert_eq!(r.stderr_text(), "err\n");
    assert_contiguous(&r.stdout, 0);
    assert_contiguous(&r.stderr, 0);
    assert_eq!(r.exit, Some(exec_exit::Status::Code(3)));
}

#[tokio::test]
async fn env_and_cwd_reach_the_process() {
    let mut h = Harness::new().await;
    running_machine(&mut h, "m").await;
    let mut s = open(
        &mut h.data,
        exec_request::Msg::Start(ExecStart {
            machine_id: "m".into(),
            argv: vec!["sh".into(), "-c".into(), "echo $GREETING; pwd".into()],
            env: [("GREETING".to_string(), "hi".to_string())].into(),
            cwd: "/".into(),
            user: String::new(),
        }),
    )
    .await
    .unwrap();
    s.started().await;
    let r = s.read_to_exit().await;
    assert_eq!(r.stdout_text(), "hi\n/\n");
    assert_eq!(r.exit, Some(exec_exit::Status::Code(0)));
}

#[tokio::test]
async fn attach_reads_on_from_the_offsets_and_shares_stdin() {
    let mut h = Harness::new().await;
    running_machine(&mut h, "m").await;
    let mut s = open(&mut h.data, start("m", &["cat"])).await.unwrap();
    let id = s.started().await;
    s.stdin("one\n").await;
    let r = s.read_until(|r| r.stdout_text() == "one\n").await;
    assert_contiguous(&r.stdout, 0);
    drop(s);

    // The process runs on without a connection.
    let mut s = open(&mut h.data, attach("m", &id, 4, 0)).await.unwrap();
    s.stdin("two\n").await;
    let r = s.read_until(|r| r.stdout_text() == "two\n").await;
    assert_contiguous(&r.stdout, 4);
    s.send(exec_request::Msg::CloseStdin(CloseStdin {})).await;
    let r = s.read_to_exit().await;
    assert!(r.stdout.is_empty());
    assert_eq!(r.exit, Some(exec_exit::Status::Code(0)));
}

#[tokio::test]
async fn output_written_while_nobody_reads_is_kept() {
    let mut h = Harness::new().await;
    running_machine(&mut h, "m").await;
    let mut s = open(
        &mut h.data,
        start("m", &["sh", "-c", "echo early; exec cat"]),
    )
    .await
    .unwrap();
    let id = s.started().await;
    drop(s);

    let mut s = open(&mut h.data, attach("m", &id, 0, 0)).await.unwrap();
    let r = s.read_until(|r| r.stdout_text() == "early\n").await;
    assert_contiguous(&r.stdout, 0);
    s.send(exec_request::Msg::CloseStdin(CloseStdin {})).await;
    assert_eq!(
        s.read_to_exit().await.exit,
        Some(exec_exit::Status::Code(0))
    );
}

#[tokio::test]
async fn a_finished_exec_still_gives_its_output_and_exit() {
    let mut h = Harness::new().await;
    running_machine(&mut h, "m").await;
    let mut s = open(&mut h.data, start("m", &["sh", "-c", "echo done"]))
        .await
        .unwrap();
    let id = s.started().await;
    s.read_to_exit().await;

    let mut s = open(&mut h.data, attach("m", &id, 0, 0)).await.unwrap();
    let r = s.read_to_exit().await;
    assert_eq!(r.stdout_text(), "done\n");
    assert_eq!(r.exit, Some(exec_exit::Status::Code(0)));

    // From the end: only the exit.
    let mut s = open(&mut h.data, attach("m", &id, 5, 0)).await.unwrap();
    let r = s.read_to_exit().await;
    assert!(r.stdout.is_empty());
    assert_eq!(r.exit, Some(exec_exit::Status::Code(0)));

    // Past the end: a mistake of the client.
    let e = open(&mut h.data, attach("m", &id, 6, 0))
        .await
        .err()
        .unwrap();
    assert_eq!(e.kind(), ErrorKind::InvalidArgument);
}

#[tokio::test]
async fn a_signal_reaches_the_process() {
    let mut h = Harness::new().await;
    running_machine(&mut h, "m").await;
    let mut s = open(&mut h.data, start("m", &["sleep", "30"]))
        .await
        .unwrap();
    s.started().await;
    s.send(exec_request::Msg::Signal(Signal { number: 15 }))
        .await;
    assert_eq!(
        s.read_to_exit().await.exit,
        Some(exec_exit::Status::Signal(15))
    );
}

#[tokio::test]
async fn closing_the_sending_side_does_not_end_the_exec() {
    let mut h = Harness::new().await;
    running_machine(&mut h, "m").await;
    let mut s = open(
        &mut h.data,
        start("m", &["sh", "-c", "sleep 0.2; echo late"]),
    )
    .await
    .unwrap();
    s.tx = None;
    s.started().await;
    let r = s.read_to_exit().await;
    assert_eq!(r.stdout_text(), "late\n");
    assert_eq!(r.exit, Some(exec_exit::Status::Code(0)));
}

#[tokio::test]
async fn exec_rejects_bad_requests() {
    let mut h = Harness::new().await;
    running_machine(&mut h, "m").await;

    for token in [None, Some("wrong")] {
        let e = open_with(&mut h.data, token, start("m", &["true"]))
            .await
            .err()
            .unwrap();
        assert_eq!(e.kind(), ErrorKind::Unauthenticated, "token {token:?}");
    }

    let e = open(&mut h.data, exec_request::Msg::Stdin(b"x".to_vec()))
        .await
        .err()
        .unwrap();
    assert_eq!(e.kind(), ErrorKind::InvalidArgument);

    let e = open(&mut h.data, start("nope", &["true"]))
        .await
        .err()
        .unwrap();
    assert_eq!(e.kind(), ErrorKind::MachineNotFound);

    let e = open(&mut h.data, attach("m", "no-such-exec", 0, 0))
        .await
        .err()
        .unwrap();
    assert_eq!(e.kind(), ErrorKind::ExecNotFound);

    let e = open(&mut h.data, start("m", &["/no/such/program"]))
        .await
        .err()
        .unwrap();
    assert_eq!(e.kind(), ErrorKind::SpawnFailed);

    let e = open(&mut h.data, start("m", &[])).await.err().unwrap();
    assert_eq!(e.kind(), ErrorKind::InvalidArgument);

    // A second start on the same stream ends it.
    let mut s = open(&mut h.data, start("m", &["cat"])).await.unwrap();
    s.started().await;
    s.send(start("m", &["true"])).await;
    let e = s.next().await.err().unwrap();
    assert_eq!(e.kind(), ErrorKind::InvalidArgument);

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
