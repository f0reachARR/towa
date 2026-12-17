//! Exec over the data plane, for tests on any runtime.

use std::time::Duration;

use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::Streaming;
use tonic::transport::Channel;
use towa_node_proto::v1::data_client::DataClient;
use towa_node_proto::v1::{
    ErrorDetail, ExecAttach, ExecInfo, ExecRequest, ExecResponse, ExecStart, FileInfo,
    ListExecsRequest, OutputStream, ReadFileRequest, StatFileRequest, Tty, WriteFileHeader,
    WriteFileRequest, exec_exit, exec_request, exec_response, write_file_request,
};

use ed25519_dalek::SigningKey;
use towa_node_proto::data_token::{self, Op};

/// The test's stand-in for towa-api's signing key.
pub fn signing_key() -> SigningKey {
    SigningKey::from_bytes(&[42; 32])
}

pub fn public_key() -> ed25519_dalek::VerifyingKey {
    signing_key().verifying_key()
}

/// A data plane token, as towa-api would sign it.
pub fn token(node_id: &str, machine: &str, ops: &[Op]) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    data_token::sign(
        &signing_key(),
        &data_token::Claims::new(machine, node_id, ops, now, 60_000),
    )
}

/// The data plane as the tests use it: the client, and the node's id for
/// the tokens.
#[derive(Clone)]
pub struct Data {
    pub client: DataClient<Channel>,
    pub node_id: String,
}

impl Data {
    pub fn token(&self, machine: &str) -> String {
        token(&self.node_id, machine, &[Op::Exec, Op::Files])
    }
}

pub struct Session {
    pub tx: Option<mpsc::Sender<ExecRequest>>,
    pub rx: Streaming<ExecResponse>,
}

pub fn status_error(s: tonic::Status) -> ErrorDetail {
    ErrorDetail::from_status(&s).unwrap_or_else(|| panic!("an untyped error: {s:?}"))
}

pub async fn open_with(
    data: &mut Data,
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
    let rx = data
        .client
        .exec(req)
        .await
        .map_err(status_error)?
        .into_inner();
    Ok(Session { tx: Some(tx), rx })
}

/// Opens an exec stream with a token for the machine the first message
/// names.
pub async fn open(data: &mut Data, first: exec_request::Msg) -> Result<Session, ErrorDetail> {
    let machine = match &first {
        exec_request::Msg::Start(s) => s.machine_id.clone(),
        exec_request::Msg::Attach(a) => a.machine_id.clone(),
        _ => String::new(),
    };
    let t = data.token(&machine);
    open_with(data, Some(&t), first).await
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
        tty: None,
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
    pub fn stdout_text_lossy(&self) -> String {
        String::from_utf8_lossy(
            &self
                .stdout
                .iter()
                .flat_map(|(_, d)| d.clone())
                .collect::<Vec<_>>(),
        )
        .into_owned()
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
        self.send(exec_request::Msg::Stdin(data.as_bytes().to_vec().into()))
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
            let next = match tokio::time::timeout(Duration::from_secs(30), self.rx.message()).await
            {
                Err(_) => panic!(
                    "timed out waiting for exec output; read so far: {r:?} ({:?})",
                    r.stdout_text_lossy()
                ),
                Ok(Ok(m)) => Ok(m.and_then(|m| m.msg)),
                Ok(Err(s)) => Err(status_error(s)),
            };
            match next.unwrap() {
                Some(exec_response::Msg::Output(o)) => {
                    let chunks = match o.stream() {
                        OutputStream::Stdout => &mut r.stdout,
                        OutputStream::Stderr => &mut r.stderr,
                        OutputStream::Unspecified => panic!("output without a stream"),
                    };
                    chunks.push((o.offset, o.data.to_vec()));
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

/// A PTY session's start.
pub fn start_tty(machine: &str, argv: &[&str], rows: u32, cols: u32) -> exec_request::Msg {
    exec_request::Msg::Start(ExecStart {
        machine_id: machine.into(),
        argv: argv.iter().map(|s| s.to_string()).collect(),
        tty: Some(Tty {
            rows,
            cols,
            term: String::new(),
        }),
        ..Default::default()
    })
}

/// Back to a PTY session, at `offset`, with the client's size.
pub fn attach_tty(
    machine: &str,
    exec_id: &str,
    offset: u64,
    rows: u32,
    cols: u32,
) -> exec_request::Msg {
    exec_request::Msg::Attach(ExecAttach {
        machine_id: machine.into(),
        exec_id: exec_id.into(),
        stdout_offset: offset,
        stderr_offset: 0,
        tty: Some(Tty {
            rows,
            cols,
            term: String::new(),
        }),
    })
}

fn authorized<T>(data: &Data, machine: &str, msg: T) -> tonic::Request<T> {
    let mut req = tonic::Request::new(msg);
    req.metadata_mut().insert(
        "authorization",
        format!("Bearer {}", data.token(machine)).parse().unwrap(),
    );
    req
}

/// Writes a whole file.
pub async fn write_file(
    data: &mut Data,
    machine: &str,
    path: &str,
    content: &[u8],
    mode: u32,
) -> Result<u64, ErrorDetail> {
    let mut msgs = vec![WriteFileRequest {
        msg: Some(write_file_request::Msg::Header(WriteFileHeader {
            machine_id: machine.into(),
            path: path.into(),
            mode,
            user: String::new(),
            size: content.len() as u64,
        })),
    }];
    for c in content.chunks(towa_node_proto::DATA_CHUNK_MAX) {
        msgs.push(WriteFileRequest {
            msg: Some(write_file_request::Msg::Data(c.to_vec().into())),
        });
    }
    let req = authorized(data, machine, tokio_stream::iter(msgs));
    Ok(data
        .client
        .write_file(req)
        .await
        .map_err(status_error)?
        .into_inner()
        .size)
}

pub async fn read_file(
    data: &mut Data,
    machine: &str,
    path: &str,
    offset: u64,
    length: u64,
) -> Result<Vec<u8>, ErrorDetail> {
    let req = authorized(
        data,
        machine,
        ReadFileRequest {
            machine_id: machine.into(),
            path: path.into(),
            offset,
            length,
        },
    );
    let mut s = data
        .client
        .read_file(req)
        .await
        .map_err(status_error)?
        .into_inner();
    let mut out = vec![];
    while let Some(c) = s.message().await.map_err(status_error)? {
        out.extend(c.data);
    }
    Ok(out)
}

pub async fn stat_file(
    data: &mut Data,
    machine: &str,
    path: &str,
) -> Result<FileInfo, ErrorDetail> {
    let req = authorized(
        data,
        machine,
        StatFileRequest {
            machine_id: machine.into(),
            path: path.into(),
        },
    );
    Ok(data
        .client
        .stat_file(req)
        .await
        .map_err(status_error)?
        .into_inner())
}

pub async fn list_execs(data: &mut Data, machine: &str) -> Result<Vec<ExecInfo>, ErrorDetail> {
    let req = authorized(
        data,
        machine,
        ListExecsRequest {
            machine_id: machine.into(),
        },
    );
    Ok(data
        .client
        .list_execs(req)
        .await
        .map_err(status_error)?
        .into_inner()
        .execs)
}
