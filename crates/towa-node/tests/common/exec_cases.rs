//! The exec contract cases that hold on every runtime class. Each takes
//! the data client and a running machine; the commands exist in real images.

use std::time::Duration;

use tonic::transport::Channel;
use towa_node_proto::v1::data_client::DataClient;
use towa_node_proto::v1::{CloseStdin, ErrorKind, ExecStart, Signal, exec_exit, exec_request};

use super::exec::*;

/// Every case, one after the other, on one machine.
pub async fn all(data: &mut DataClient<Channel>, m: &str) {
    eprintln!("exec case: exec_runs_a_command_and_reports_its_exit");
    exec_runs_a_command_and_reports_its_exit(data, m).await;
    eprintln!("exec case: env_and_cwd_reach_the_process");
    env_and_cwd_reach_the_process(data, m).await;
    eprintln!("exec case: attach_reads_on_from_the_offsets_and_shares_stdin");
    attach_reads_on_from_the_offsets_and_shares_stdin(data, m).await;
    eprintln!("exec case: output_written_while_nobody_reads_is_kept");
    output_written_while_nobody_reads_is_kept(data, m).await;
    eprintln!("exec case: a_finished_exec_still_gives_its_output_and_exit");
    a_finished_exec_still_gives_its_output_and_exit(data, m).await;
    eprintln!("exec case: a_signal_reaches_the_process");
    a_signal_reaches_the_process(data, m).await;
    eprintln!("exec case: closing_the_sending_side_does_not_end_the_exec");
    closing_the_sending_side_does_not_end_the_exec(data, m).await;
    eprintln!("exec case: exec_rejects_bad_requests");
    exec_rejects_bad_requests(data, m).await;
}

pub async fn exec_runs_a_command_and_reports_its_exit(data: &mut DataClient<Channel>, m: &str) {
    let mut s = open(
        data,
        start(m, &["sh", "-c", "echo out; echo err >&2; exit 3"]),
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

pub async fn env_and_cwd_reach_the_process(data: &mut DataClient<Channel>, m: &str) {
    let mut s = open(
        data,
        exec_request::Msg::Start(ExecStart {
            machine_id: m.into(),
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

pub async fn attach_reads_on_from_the_offsets_and_shares_stdin(
    data: &mut DataClient<Channel>,
    m: &str,
) {
    let mut s = open(data, start(m, &["cat"])).await.unwrap();
    let id = s.started().await;
    s.stdin("one\n").await;
    let r = s.read_until(|r| r.stdout_text() == "one\n").await;
    assert_contiguous(&r.stdout, 0);
    drop(s);

    // The process runs on without a connection.
    let mut s = open(data, attach(m, &id, 4, 0)).await.unwrap();
    s.stdin("two\n").await;
    let r = s.read_until(|r| r.stdout_text() == "two\n").await;
    assert_contiguous(&r.stdout, 4);
    s.send(exec_request::Msg::CloseStdin(CloseStdin {})).await;
    let r = s.read_to_exit().await;
    assert!(r.stdout.is_empty());
    assert_eq!(r.exit, Some(exec_exit::Status::Code(0)));
}

pub async fn output_written_while_nobody_reads_is_kept(data: &mut DataClient<Channel>, m: &str) {
    let mut s = open(data, start(m, &["sh", "-c", "echo early; exec cat"]))
        .await
        .unwrap();
    let id = s.started().await;
    drop(s);

    let mut s = open(data, attach(m, &id, 0, 0)).await.unwrap();
    let r = s.read_until(|r| r.stdout_text() == "early\n").await;
    assert_contiguous(&r.stdout, 0);
    s.send(exec_request::Msg::CloseStdin(CloseStdin {})).await;
    assert_eq!(
        s.read_to_exit().await.exit,
        Some(exec_exit::Status::Code(0))
    );
}

pub async fn a_finished_exec_still_gives_its_output_and_exit(
    data: &mut DataClient<Channel>,
    m: &str,
) {
    let mut s = open(data, start(m, &["sh", "-c", "echo done"]))
        .await
        .unwrap();
    let id = s.started().await;
    s.read_to_exit().await;

    let mut s = open(data, attach(m, &id, 0, 0)).await.unwrap();
    let r = s.read_to_exit().await;
    assert_eq!(r.stdout_text(), "done\n");
    assert_eq!(r.exit, Some(exec_exit::Status::Code(0)));

    // From the end: only the exit.
    let mut s = open(data, attach(m, &id, 5, 0)).await.unwrap();
    let r = s.read_to_exit().await;
    assert!(r.stdout.is_empty());
    assert_eq!(r.exit, Some(exec_exit::Status::Code(0)));

    // Past the end: a mistake of the client.
    let e = open(data, attach(m, &id, 6, 0)).await.err().unwrap();
    assert_eq!(e.kind(), ErrorKind::InvalidArgument);
}

pub async fn a_signal_reaches_the_process(data: &mut DataClient<Channel>, m: &str) {
    let mut s = open(data, start(m, &["sleep", "30"])).await.unwrap();
    s.started().await;
    s.send(exec_request::Msg::Signal(Signal { number: 15 }))
        .await;
    assert_eq!(
        s.read_to_exit().await.exit,
        Some(exec_exit::Status::Signal(15))
    );
}

pub async fn closing_the_sending_side_does_not_end_the_exec(
    data: &mut DataClient<Channel>,
    m: &str,
) {
    let mut s = open(data, start(m, &["sh", "-c", "sleep 0.2; echo late"]))
        .await
        .unwrap();
    s.tx = None;
    s.started().await;
    let r = s.read_to_exit().await;
    assert_eq!(r.stdout_text(), "late\n");
    assert_eq!(r.exit, Some(exec_exit::Status::Code(0)));
}

pub async fn exec_rejects_bad_requests(data: &mut DataClient<Channel>, m: &str) {
    for token in [None, Some("wrong")] {
        let e = open_with(data, token, start(m, &["true"]))
            .await
            .err()
            .unwrap();
        assert_eq!(e.kind(), ErrorKind::Unauthenticated, "token {token:?}");
    }

    let e = open(data, exec_request::Msg::Stdin(b"x".to_vec()))
        .await
        .err()
        .unwrap();
    assert_eq!(e.kind(), ErrorKind::InvalidArgument);

    let e = open(data, start("nope", &["true"])).await.err().unwrap();
    assert_eq!(e.kind(), ErrorKind::MachineNotFound);

    let e = open(data, attach(m, "no-such-exec", 0, 0))
        .await
        .err()
        .unwrap();
    assert_eq!(e.kind(), ErrorKind::ExecNotFound);

    let e = open(data, start(m, &["/no/such/program"]))
        .await
        .err()
        .unwrap();
    assert_eq!(e.kind(), ErrorKind::SpawnFailed);

    let e = open(data, start(m, &[])).await.err().unwrap();
    assert_eq!(e.kind(), ErrorKind::InvalidArgument);

    // A second start on the same stream ends it.
    let mut s = open(data, start(m, &["cat"])).await.unwrap();
    s.started().await;
    s.send(start(m, &["true"])).await;
    let e = s.next().await.err().unwrap();
    assert_eq!(e.kind(), ErrorKind::InvalidArgument);
}
