//! A node's data plane (docs/design/machine-ops.md), with a token from `/connect`.

use std::sync::{Arc, Mutex};

use serde::Serialize;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tokio_stream::{Stream, StreamExt};
use tonic::transport::Channel;
use towa_node_proto::v1::data_client::DataClient;
use towa_node_proto::v1::{
    ErrorDetail, ExecAttach, ExecInfo, ExecRequest, ExecResponse, ExecStart, FileChunk,
    ListExecsRequest, ReadFileRequest, Tty, WriteFileHeader, WriteFileRequest, exec_exit,
    exec_request, write_file_request,
};

/// The most of a file sent in one message.
pub const FILE_CHUNK: usize = 64 * 1024;

/// What `POST /v1/machines/{id}/connect` answered.
#[derive(Clone, Debug)]
pub struct Access {
    pub machine: String,
    pub endpoint: String,
    pub token: String,
}

/// A data plane status as the caller reads it: the guest's or node's kind and message, or
/// the status's own message.
pub fn status_text(s: &tonic::Status) -> String {
    match ErrorDetail::from_status(s) {
        Some(d) => format!("{:?}: {}", d.kind(), d.message),
        None => s.message().to_owned(),
    }
}

/// `msg` with the data plane token as its authorization.
pub fn authorized<T>(token: &str, msg: T) -> Result<tonic::Request<T>, tonic::Status> {
    let mut req = tonic::Request::new(msg);
    let value = format!("Bearer {token}")
        .parse()
        .map_err(|_| tonic::Status::invalid_argument("a data plane token that is not ASCII"))?;
    req.metadata_mut().insert("authorization", value);
    Ok(req)
}

/// What an exec runs.
#[derive(Default)]
pub struct Start {
    pub argv: Vec<String>,
    pub env: std::collections::HashMap<String, String>,
    pub cwd: String,
    pub user: String,
    pub tty: Option<Tty>,
}

pub fn start(machine: &str, s: Start) -> exec_request::Msg {
    exec_request::Msg::Start(ExecStart {
        machine_id: machine.to_owned(),
        argv: s.argv,
        env: s.env,
        cwd: s.cwd,
        user: s.user,
        tty: s.tty,
    })
}

pub fn attach(
    machine: &str,
    exec_id: &str,
    stdout_offset: u64,
    stderr_offset: u64,
    tty: Option<Tty>,
) -> exec_request::Msg {
    exec_request::Msg::Attach(ExecAttach {
        machine_id: machine.to_owned(),
        exec_id: exec_id.to_owned(),
        stdout_offset,
        stderr_offset,
        tty,
    })
}

/// An exec opened with `first` (a start or an attach): where to send its input (stdin,
/// resizes, signals) and its answers. Dropping the sender's every clone ends the call's input;
/// the exec runs on in the machine.
pub async fn open_exec(
    c: &mut DataClient<Channel>,
    token: &str,
    first: exec_request::Msg,
    buffer: usize,
) -> Result<(mpsc::Sender<ExecRequest>, tonic::Streaming<ExecResponse>), tonic::Status> {
    let (tx, rx) = mpsc::channel(buffer);
    tx.send(ExecRequest { msg: Some(first) }).await.ok();
    let out = c
        .exec(authorized(token, ReceiverStream::new(rx))?)
        .await?
        .into_inner();
    Ok((tx, out))
}

/// One exec as a listing tells it.
#[derive(Debug, Serialize)]
pub struct Listed {
    pub exec_id: String,
    /// At most 4 KiB of it.
    pub argv: Vec<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub argv_truncated: bool,
    pub tty: bool,
    pub user: String,
    pub cwd: String,
    /// running or exited.
    pub state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
    /// When it started, in milliseconds since the epoch by the machine's clock.
    pub started_ms: i64,
    /// Where each stream ends now: reading on from here reads only what comes next.
    pub stdout_end: u64,
    pub stderr_end: u64,
}

impl From<ExecInfo> for Listed {
    fn from(i: ExecInfo) -> Listed {
        let state = i.state().name();
        let (exit_code, signal) = match i.exit.and_then(|e| e.status) {
            Some(exec_exit::Status::Code(c)) => (Some(c), None),
            Some(exec_exit::Status::Signal(s)) => (None, Some(s)),
            None => (None, None),
        };
        Listed {
            exec_id: i.exec_id,
            argv: i.argv,
            argv_truncated: i.argv_truncated,
            tty: i.tty,
            user: i.user,
            cwd: i.cwd,
            state,
            exit_code,
            signal,
            started_ms: i.started_ms,
            stdout_end: i.stdout_end,
            stderr_end: i.stderr_end,
        }
    }
}

/// The machine's execs, the newest first.
pub async fn list_execs(
    c: &mut DataClient<Channel>,
    token: &str,
    machine: &str,
) -> Result<Vec<ExecInfo>, tonic::Status> {
    let req = ListExecsRequest {
        machine_id: machine.to_owned(),
    };
    Ok(c.list_execs(authorized(token, req)?)
        .await?
        .into_inner()
        .execs)
}

/// `length` bytes of a file from `offset` (0: to the end), as they come.
pub async fn read_file(
    c: &mut DataClient<Channel>,
    token: &str,
    machine: &str,
    path: &str,
    offset: u64,
    length: u64,
) -> Result<tonic::Streaming<FileChunk>, tonic::Status> {
    let req = ReadFileRequest {
        machine_id: machine.to_owned(),
        path: path.to_owned(),
        offset,
        length,
    };
    Ok(c.read_file(authorized(token, req)?).await?.into_inner())
}

/// What a file is written as, but its size: that comes with the content.
pub struct Header {
    pub path: String,
    pub mode: u32,
    pub user: String,
}

/// Why a write failed: reading the content, or the call.
#[derive(Debug)]
pub enum WriteError {
    Read(std::io::Error),
    Status(tonic::Status),
}

/// `data` in messages of at most `FILE_CHUNK`, each copied out when sent.
pub fn chunks(data: Vec<u8>) -> impl Stream<Item = std::io::Result<Vec<u8>>> + Send + 'static {
    let n = data.len().div_ceil(FILE_CHUNK);
    tokio_stream::iter(0..n).map(move |i| {
        let end = data.len().min((i + 1) * FILE_CHUNK);
        Ok(data[i * FILE_CHUNK..end].to_vec())
    })
}

/// `size` bytes read from `r` as they are sent, in messages of at most `FILE_CHUNK`.
pub fn read_chunks<R: AsyncRead + Unpin + Send + 'static>(
    r: R,
    size: u64,
) -> impl Stream<Item = std::io::Result<Vec<u8>>> + Send + 'static {
    pump(r.take(size))
}

fn pump<R: AsyncRead + Unpin + Send + 'static>(
    r: R,
) -> impl Stream<Item = std::io::Result<Vec<u8>>> + Send + 'static {
    let (tx, rx) = mpsc::channel(2);
    tokio::spawn(async move {
        let mut r = r;
        loop {
            let mut buf = Vec::with_capacity(FILE_CHUNK);
            match (&mut r).take(FILE_CHUNK as u64).read_to_end(&mut buf).await {
                Ok(0) => return,
                Ok(_) => {
                    if tx.send(Ok(buf)).await.is_err() {
                        return;
                    }
                }
                Err(e) => {
                    let _ = tx.send(Err(e)).await;
                    return;
                }
            }
        }
    });
    ReceiverStream::new(rx)
}

/// Writes a file of `size` bytes, its content from `content`; the size written. A content
/// that fails or comes short ends the call, and the guest leaves the file as it was.
pub async fn write_file(
    c: &mut DataClient<Channel>,
    token: &str,
    machine: &str,
    h: Header,
    size: u64,
    content: impl Stream<Item = std::io::Result<Vec<u8>>> + Send + 'static,
) -> Result<u64, WriteError> {
    let failed: Arc<Mutex<Option<std::io::Error>>> = Arc::default();
    let header = WriteFileRequest {
        msg: Some(write_file_request::Msg::Header(WriteFileHeader {
            machine_id: machine.to_owned(),
            path: h.path,
            mode: h.mode,
            user: h.user,
            size,
        })),
    };
    let slot = failed.clone();
    let data = content
        .map_while(move |r| match r {
            Ok(d) => Some(d),
            Err(e) => {
                *slot.lock().unwrap() = Some(e);
                None
            }
        })
        .map(|d| WriteFileRequest {
            msg: Some(write_file_request::Msg::Data(d.into())),
        });
    let msgs = tokio_stream::once(header).chain(data);
    let req = authorized(token, msgs).map_err(WriteError::Status)?;
    let r = c.write_file(req).await;
    if let Some(e) = failed.lock().unwrap().take() {
        return Err(WriteError::Read(e));
    }
    Ok(r.map_err(WriteError::Status)?.into_inner().size)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn content_in_chunks() {
        let data: Vec<u8> = (0..FILE_CHUNK * 2 + 5).map(|i| i as u8).collect();
        let got: Vec<_> = chunks(data.clone()).map(|r| r.unwrap()).collect().await;
        assert_eq!(
            got.iter().map(Vec::len).collect::<Vec<_>>(),
            [FILE_CHUNK, FILE_CHUNK, 5]
        );
        assert_eq!(got.concat(), data);
        assert_eq!(chunks(vec![]).collect::<Vec<_>>().await.len(), 0);
        let read: Vec<_> = read_chunks(std::io::Cursor::new(data.clone()), 70_000)
            .map(|r| r.unwrap())
            .collect()
            .await;
        assert_eq!(read.concat(), data[..70_000]);
    }
}
