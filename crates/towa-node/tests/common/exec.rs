//! Exec over the data plane, for tests on any runtime.

use std::time::Duration;

use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::Streaming;
use tonic::transport::Channel;
use towa_node_proto::v1::data_client::DataClient;
use towa_node_proto::v1::{
    ErrorDetail, ExecAttach, ExecRequest, ExecResponse, ExecStart, OutputStream, exec_exit,
    exec_request, exec_response,
};

use super::TOKEN;

pub struct Session {
    pub tx: Option<mpsc::Sender<ExecRequest>>,
    pub rx: Streaming<ExecResponse>,
}

pub fn status_error(s: tonic::Status) -> ErrorDetail {
    ErrorDetail::from_status(&s).unwrap_or_else(|| panic!("an untyped error: {s:?}"))
}

pub async fn open_with(
    data: &mut DataClient<Channel>,
    token: Option<&str>,
    first: exec_request::Msg,
) -> Result<Session, ErrorDetail> {
    let (tx, rx) = mpsc::channel(16);
    tx.send(ExecRequest { msg: Some(first) }).await.unwrap();
    let mut req = tonic::Request::new(ReceiverStream::new(rx));
    if let Some(t) = token {
        req.metadata_mut()
            .insert("authorization", format!("Bearer {t}").parse().unwrap());
    }
    let rx = data.exec(req).await.map_err(status_error)?.into_inner();
    Ok(Session { tx: Some(tx), rx })
}

pub async fn open(
    data: &mut DataClient<Channel>,
    first: exec_request::Msg,
) -> Result<Session, ErrorDetail> {
    open_with(data, Some(TOKEN), first).await
}

pub fn start(machine: &str, argv: &[&str]) -> exec_request::Msg {
    exec_request::Msg::Start(ExecStart {
        machine_id: machine.into(),
        argv: argv.iter().map(|s| s.to_string()).collect(),
        ..Default::default()
    })
}

pub fn attach(machine: &str, exec_id: &str, stdout: u64, stderr: u64) -> exec_request::Msg {
    exec_request::Msg::Attach(ExecAttach {
        machine_id: machine.into(),
        exec_id: exec_id.into(),
        stdout_offset: stdout,
        stderr_offset: stderr,
    })
}

#[derive(Debug, Default)]
pub struct Read {
    /// (offset, bytes) per stream, in arrival order.
    pub stdout: Vec<(u64, Vec<u8>)>,
    pub stderr: Vec<(u64, Vec<u8>)>,
    pub exit: Option<exec_exit::Status>,
}

impl Read {
    pub fn text(chunks: &[(u64, Vec<u8>)]) -> String {
        String::from_utf8(chunks.iter().flat_map(|(_, d)| d.clone()).collect()).unwrap()
    }
    pub fn stdout_text(&self) -> String {
        Self::text(&self.stdout)
    }
    pub fn stderr_text(&self) -> String {
        Self::text(&self.stderr)
    }
}

impl Session {
    pub async fn send(&mut self, msg: exec_request::Msg) {
        self.tx
            .as_ref()
            .expect("the sending side is open")
            .send(ExecRequest { msg: Some(msg) })
            .await
            .unwrap();
    }

    pub async fn stdin(&mut self, data: &str) {
        self.send(exec_request::Msg::Stdin(data.as_bytes().to_vec()))
            .await;
    }

    pub async fn next(&mut self) -> Result<Option<exec_response::Msg>, ErrorDetail> {
        // A hang, not a pause: Firecracker serves vsock on the thread that
        // also does the disk's synchronous writes, and a large write can
        // hold the guest silent for seconds (docs/design/runtime-classes.md).
        match tokio::time::timeout(Duration::from_secs(30), self.rx.message()).await {
            Err(_) => panic!("timed out waiting for exec output"),
            Ok(Ok(m)) => Ok(m.and_then(|m| m.msg)),
            Ok(Err(s)) => Err(status_error(s)),
        }
    }

    pub async fn started(&mut self) -> String {
        match self.next().await.unwrap() {
            Some(exec_response::Msg::Started(s)) => s.exec_id,
            other => panic!("expected started, got {other:?}"),
        }
    }

    /// Reads until `done` holds for what was read, or the exit.
    pub async fn read_until(&mut self, done: impl Fn(&Read) -> bool) -> Read {
        let mut r = Read::default();
        while !done(&r) {
            match self.next().await.unwrap() {
                Some(exec_response::Msg::Output(o)) => {
                    let chunks = match o.stream() {
                        OutputStream::Stdout => &mut r.stdout,
                        OutputStream::Stderr => &mut r.stderr,
                        OutputStream::Unspecified => panic!("output without a stream"),
                    };
                    chunks.push((o.offset, o.data));
                }
                Some(exec_response::Msg::Exit(e)) => {
                    r.exit = e.status;
                    assert!(
                        self.next().await.unwrap().is_none(),
                        "exit is the last message"
                    );
                    return r;
                }
                other => panic!("unexpected {other:?}"),
            }
        }
        r
    }

    pub async fn read_to_exit(&mut self) -> Read {
        self.read_until(|_| false).await
    }
}

/// Offsets within one stream follow each other with no gap.
pub fn assert_contiguous(chunks: &[(u64, Vec<u8>)], from: u64) {
    let mut at = from;
    for (offset, data) in chunks {
        assert_eq!(*offset, at, "a gap in the output: {chunks:?}");
        at += data.len() as u64;
    }
}
