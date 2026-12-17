//! The exec contract cases that hold on every runtime class. Each takes
//! the data client and a running machine; the commands exist in real images.

use std::time::Duration;

use tonic::transport::Channel;
use towa_node_proto::v1::data_client::DataClient;
use towa_node_proto::v1::{
    CloseStdin, ErrorKind, ExecStart, ExecState, FileKind, Resize, Signal, exec_exit, exec_request,
    write_file_request,
};

use super::exec::*;

/// Every case, one after the other, on one machine.
pub async fn all(data: &mut Data, m: &str) {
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
    eprintln!("exec case: a_pty_session_resumes_where_it_was_left");
    a_pty_session_resumes_where_it_was_left(data, m).await;
    eprintln!("exec case: coming_back_to_a_terminal_redraws_it");
    coming_back_to_a_terminal_redraws_it(data, m).await;
    eprintln!("exec case: files_are_written_whole_and_read_in_parts");
    files_are_written_whole_and_read_in_parts(data, m).await;
}

pub async fn exec_runs_a_command_and_reports_its_exit(data: &mut Data, m: &str) {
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

pub async fn env_and_cwd_reach_the_process(data: &mut Data, m: &str) {
    let mut s = open(
        data,
        exec_request::Msg::Start(ExecStart {
            machine_id: m.into(),
            argv: vec!["sh".into(), "-c".into(), "echo $GREETING; pwd".into()],
            env: [("GREETING".to_string(), "hi".to_string())].into(),
            cwd: "/".into(),
            ..Default::default()
        }),
    )
    .await
    .unwrap();
    s.started().await;
    let r = s.read_to_exit().await;
    assert_eq!(r.stdout_text(), "hi\n/\n");
    assert_eq!(r.exit, Some(exec_exit::Status::Code(0)));
}

pub async fn attach_reads_on_from_the_offsets_and_shares_stdin(data: &mut Data, m: &str) {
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

pub async fn output_written_while_nobody_reads_is_kept(data: &mut Data, m: &str) {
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

pub async fn a_finished_exec_still_gives_its_output_and_exit(data: &mut Data, m: &str) {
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

pub async fn a_signal_reaches_the_process(data: &mut Data, m: &str) {
    let mut s = open(data, start(m, &["sleep", "30"])).await.unwrap();
    s.started().await;
    s.send(exec_request::Msg::Signal(Signal { number: 15 }))
        .await;
    assert_eq!(
        s.read_to_exit().await.exit,
        Some(exec_exit::Status::Signal(15))
    );
}

pub async fn closing_the_sending_side_does_not_end_the_exec(data: &mut Data, m: &str) {
    let mut s = open(data, start(m, &["sh", "-c", "sleep 0.2; echo late"]))
        .await
        .unwrap();
    s.tx = None;
    s.started().await;
    let r = s.read_to_exit().await;
    assert_eq!(r.stdout_text(), "late\n");
    assert_eq!(r.exit, Some(exec_exit::Status::Code(0)));
}

pub async fn exec_rejects_bad_requests(data: &mut Data, m: &str) {
    for token in [None, Some("wrong")] {
        let e = open_with(data, token, start(m, &["true"]))
            .await
            .err()
            .unwrap();
        assert_eq!(e.kind(), ErrorKind::Unauthenticated, "token {token:?}");
    }

    let e = open(data, exec_request::Msg::Stdin(b"x".to_vec().into()))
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

/// A PTY session: a terminal of its own, input echoed, its size settable,
/// and the output read on from where a client left it.
pub async fn a_pty_session_resumes_where_it_was_left(data: &mut Data, m: &str) {
    let mut s = open(data, start_tty(m, &["sh"], 24, 80)).await.unwrap();
    let id = s.started().await;
    s.stdin("tty; stty size; echo $TERM\n").await;
    let r = s
        .read_until(|r| r.stdout_text().contains("xterm-256color\r\n"))
        .await;
    let text = r.stdout_text();
    assert!(
        text.contains("/dev/pts/") && text.contains("24 80"),
        "{text:?}"
    );
    assert!(r.stderr.is_empty(), "a terminal has one output");
    let seen: u64 = r.stdout.iter().map(|(_, d)| d.len() as u64).sum();
    s.send(exec_request::Msg::Resize(Resize {
        rows: 40,
        cols: 120,
    }))
    .await;
    // Gone while the shell writes on (once the terminal has echoed the
    // line, so the shell has it).
    s.stdin("sleep 0.3; echo after-$((6*7))\n").await;
    let r = s.read_until(|r| r.stdout_text().contains("$((6*7))")).await;
    let seen = seen + r.stdout.iter().map(|(_, d)| d.len() as u64).sum::<u64>();
    drop(s);
    tokio::time::sleep(Duration::from_millis(600)).await;
    let mut s = open(data, attach_tty(m, &id, seen, 40, 120)).await.unwrap();
    let r = s.read_until(|r| r.stdout_text().contains("after-42")).await;
    assert_eq!(r.stdout[0].0, seen, "not read on from where it was left");
    // After the redraw (the size changes and comes back to the client's).
    tokio::time::sleep(Duration::from_millis(300)).await;
    s.stdin("stty size\n").await;
    s.read_until(|r| r.stdout_text().contains("40 120")).await;
    // The terminal's end of file ends the shell.
    s.send(exec_request::Msg::CloseStdin(CloseStdin {})).await;
    let r = s.read_to_exit().await;
    assert_eq!(r.exit, Some(exec_exit::Status::Code(0)));
}

/// Full-screen programs draw again on SIGWINCH when the size they read has
/// changed; coming back to a terminal sends them one, even at the same size.
pub async fn coming_back_to_a_terminal_redraws_it(data: &mut Data, m: &str) {
    let script = "trap 'echo winch $(stty size)' WINCH; echo ready; while :; do sleep 0.05; done";
    let mut s = open(data, start_tty(m, &["bash", "-c", script], 30, 100))
        .await
        .unwrap();
    let id = s.started().await;
    let r = s.read_until(|r| r.stdout_text().contains("ready")).await;
    let seen: u64 = r.stdout.iter().map(|(_, d)| d.len() as u64).sum();
    drop(s);
    let mut s = open(data, attach_tty(m, &id, seen, 30, 100)).await.unwrap();
    s.read_until(|r| r.stdout_text().contains("winch 30 100"))
        .await;
    s.send(exec_request::Msg::Signal(Signal { number: 9 }))
        .await;
    s.read_to_exit().await;
}

/// Files: written whole (never half), read in parts, stat'ed; a write cut
/// short leaves nothing.
pub async fn files_are_written_whole_and_read_in_parts(data: &mut Data, m: &str) {
    let dir = format!("/tmp/towa-files-{}", std::process::id());
    let mut s = open(data, start(m, &["mkdir", "-p", &dir])).await.unwrap();
    s.started().await;
    s.read_to_exit().await;
    let path = format!("{dir}/f");
    // Bigger than a chunk, with every byte value.
    let content: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    assert_eq!(
        write_file(data, m, &path, &content, 0o640).await.unwrap(),
        300_000
    );
    assert_eq!(read_file(data, m, &path, 0, 0).await.unwrap(), content);
    assert_eq!(
        read_file(data, m, &path, 1000, 10).await.unwrap(),
        content[1000..1010]
    );
    let st = stat_file(data, m, &path).await.unwrap();
    assert_eq!(
        (st.size, st.mode, st.kind()),
        (300_000, 0o640, FileKind::File)
    );
    assert_eq!(
        stat_file(data, m, &dir).await.unwrap().kind(),
        FileKind::Directory
    );
    let e = read_file(data, m, &format!("{dir}/none"), 0, 0)
        .await
        .err()
        .unwrap();
    assert_eq!(e.kind(), ErrorKind::InvalidArgument);
    let e = write_file(data, m, "relative", b"x", 0)
        .await
        .err()
        .unwrap();
    assert_eq!(e.kind(), ErrorKind::InvalidArgument);

    // Cut short: the call goes away mid-file.
    let mut client = data.client.clone();
    let token = data.token(m);
    let (tx, rx) = tokio::sync::mpsc::channel(4);
    let header = towa_node_proto::v1::WriteFileRequest {
        msg: Some(write_file_request::Msg::Header(
            towa_node_proto::v1::WriteFileHeader {
                machine_id: m.into(),
                path: path.clone(),
                mode: 0,
                user: String::new(),
                size: 300_000,
            },
        )),
    };
    tx.send(header).await.unwrap();
    tx.send(towa_node_proto::v1::WriteFileRequest {
        msg: Some(write_file_request::Msg::Data(b"partial".to_vec().into())),
    })
    .await
    .unwrap();
    let call = tokio::spawn(async move {
        let mut req = tonic::Request::new(tokio_stream::wrappers::ReceiverStream::new(rx));
        req.metadata_mut()
            .insert("authorization", format!("Bearer {token}").parse().unwrap());
        client.write_file(req).await
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    call.abort();
    let _ = call.await;
    drop(tx);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        read_file(data, m, &path, 0, 0).await.unwrap(),
        content,
        "a cut write replaced it"
    );
    let mut s = open(data, start(m, &["ls", "-A", &dir])).await.unwrap();
    s.started().await;
    assert_eq!(
        s.read_to_exit().await.stdout_text(),
        "f\n",
        "a temporary file stayed"
    );
    let mut s = open(data, start(m, &["rm", "-r", &dir])).await.unwrap();
    s.started().await;
    s.read_to_exit().await;
}

/// The listing has the running execs and the finished ones kept, the newest first, with
/// where each stream ends: attaching from there reads only what comes next. The machine may
/// hold other execs (from the other cases).
pub async fn execs_are_listed_newest_first(data: &mut Data, m: &str) {
    let mut s = open(
        data,
        start(m, &["sh", "-c", "printf done; printf e >&2; exit 5"]),
    )
    .await
    .unwrap();
    let done = s.started().await;
    s.read_to_exit().await;
    let mut s = open(
        data,
        exec_request::Msg::Start(ExecStart {
            machine_id: m.into(),
            argv: vec!["sh".into(), "-c".into(), "echo ready; exec cat".into()],
            cwd: "/".into(),
            ..Default::default()
        }),
    )
    .await
    .unwrap();
    let running = s.started().await;
    s.read_until(|r| r.stdout_text() == "ready\n").await;
    // Left without closing stdin: it runs on.
    drop(s);

    let list = list_execs(data, m).await.unwrap();
    let at = |id: &str| list.iter().position(|i| i.exec_id == id);
    let (r, d) = (at(&running).unwrap(), at(&done).unwrap());
    assert!(r < d, "the newest first: {list:?}");
    let (ri, di) = (&list[r], &list[d]);
    assert_eq!(ri.state(), ExecState::Running);
    assert!(ri.exit.is_none() && !ri.tty);
    assert_eq!(ri.argv, ["sh", "-c", "echo ready; exec cat"]);
    assert_eq!(ri.cwd, "/");
    assert_eq!((ri.stdout_end, ri.stderr_end), (6, 0));
    // Not compared: the machine's clock may be set back between them.
    assert!(ri.started_ms > 0 && di.started_ms > 0);
    assert_eq!(di.state(), ExecState::Exited);
    assert_eq!(
        di.exit.as_ref().unwrap().status,
        Some(exec_exit::Status::Code(5))
    );
    assert_eq!((di.stdout_end, di.stderr_end), (4, 1));

    // Back by the listed id, from the listed end: only what comes after.
    let mut s = open(data, attach(m, &running, ri.stdout_end, ri.stderr_end))
        .await
        .unwrap();
    s.stdin("after\n").await;
    let r = s.read_until(|r| r.stdout_text() == "after\n").await;
    assert_contiguous(&r.stdout, 6);
    s.send(exec_request::Msg::CloseStdin(CloseStdin {})).await;
    assert_eq!(
        s.read_to_exit().await.exit,
        Some(exec_exit::Status::Code(0))
    );
    let list = list_execs(data, m).await.unwrap();
    let ri = list.iter().find(|i| i.exec_id == running).unwrap();
    assert_eq!(ri.state(), ExecState::Exited);
    assert_eq!(ri.stdout_end, 12);
}
