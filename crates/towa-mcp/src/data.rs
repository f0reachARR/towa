//! Into a machine through the node's data plane, with a token towa-api issued for the MCP
//! client's token (docs/design/machine-ops.md). Unlike the CLI, nothing here is interactive:
//! an exec is run until it exits or a time passes, and its output is kept up to a size.

use std::time::Duration;

use serde::Serialize;
use tokio_stream::wrappers::ReceiverStream;
use tonic::transport::Channel;
use towa_node_proto::v1::data_client::DataClient;
use towa_node_proto::v1::{
    CloseStdin, ErrorDetail, ExecAttach, ExecInfo, ExecRequest, ExecStart, ExecState,
    ListExecsRequest, OutputStream, ReadFileRequest, WriteFileHeader, WriteFileRequest, exec_exit,
    exec_request, exec_response, write_file_request,
};

/// What `POST /v1/machines/{id}/connect` answered.
pub struct Access {
    pub endpoint: String,
    pub token: String,
}

fn status(s: tonic::Status) -> String {
    match ErrorDetail::from_status(&s) {
        Some(d) => format!("{:?}: {}", d.kind(), d.message),
        None => s.message().to_owned(),
    }
}

/// How long reaching the node, and a call's first answer, may take: a node that does not
/// answer does not hold a tool past its wait.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

async fn client(a: &Access) -> Result<DataClient<Channel>, String> {
    let ch = tonic::transport::Endpoint::from_shared(a.endpoint.clone())
        .map_err(|e| format!("the node's data plane at {}: {e}", a.endpoint))?
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(Duration::from_secs(super::MAX_WAIT_SECS) + CONNECT_TIMEOUT)
        .connect()
        .await
        .map_err(|e| format!("the node's data plane at {}: {e}", a.endpoint))?;
    Ok(DataClient::new(ch))
}

async fn bounded<T>(
    what: &str,
    f: impl std::future::Future<Output = Result<T, tonic::Status>>,
) -> Result<T, String> {
    match tokio::time::timeout(CONNECT_TIMEOUT, f).await {
        Ok(r) => r.map_err(status),
        Err(_) => Err(format!("the node did not answer {what} in time")),
    }
}

fn authorized<T>(a: &Access, msg: T) -> Result<tonic::Request<T>, String> {
    let mut req = tonic::Request::new(msg);
    req.metadata_mut().insert(
        "authorization",
        format!("Bearer {}", a.token)
            .parse()
            .map_err(|_| "a data plane token that is not ASCII".to_owned())?,
    );
    Ok(req)
}

/// One output stream as kept: its last `limit` bytes.
#[derive(Default, Serialize)]
pub struct Stream {
    /// UTF-8, with what is not replaced.
    pub text: String,
    /// Where the next byte will be: give it to exec_output to read on.
    pub offset: u64,
    /// Bytes between where reading started and `text` that are not in it: cut to keep the
    /// last ones, or gone from the machine's buffer before they were read.
    pub omitted: u64,
    #[serde(skip)]
    buf: Vec<u8>,
    #[serde(skip)]
    from: u64,
}

impl Stream {
    fn at(offset: u64) -> Stream {
        Stream {
            offset,
            from: offset,
            ..Default::default()
        }
    }

    fn push(&mut self, offset: u64, data: &[u8], limit: usize) {
        self.buf.extend_from_slice(data);
        self.offset = self.offset.max(offset + data.len() as u64);
        if self.buf.len() > limit {
            let cut = self.buf.len() - limit;
            self.buf.drain(..cut);
        }
        self.omitted = self.offset - self.from - self.buf.len() as u64;
    }

    fn finish(&mut self) {
        self.text = String::from_utf8_lossy(&self.buf).into_owned();
    }
}

#[derive(Serialize)]
pub struct ExecReport {
    pub exec_id: String,
    /// Still running when the wait ended: it goes on in the machine; read on with
    /// exec_output.
    pub running: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
    pub stdout: Stream,
    pub stderr: Stream,
    /// Reading stopped on an error; what came before it is above.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

pub struct Run {
    pub argv: Vec<String>,
    pub env: std::collections::HashMap<String, String>,
    pub cwd: String,
    pub user: String,
    pub stdin: Option<Vec<u8>>,
}

/// Starts an exec, or comes back to one (`attach`), and reads it until it exits or `wait`
/// passes; an exec left running goes on in the machine. The wait starts once the exec is
/// known, so that a short one never loses its ID.
pub async fn exec(
    a: &Access,
    machine: &str,
    start: Result<Run, (String, u64, u64)>,
    wait: Duration,
    limit: usize,
) -> Result<ExecReport, String> {
    let mut c = client(a).await?;
    let (tx, rx) = tokio::sync::mpsc::channel(8);
    let (mut exec_id, mut out, mut err, first, input) = opening(machine, start);
    tx.send(ExecRequest { msg: Some(first) }).await.ok();
    let mut responses = bounded("the exec", c.exec(authorized(a, ReceiverStream::new(rx))?))
        .await?
        .into_inner();
    // Standard input after the call is open, so that more than the channel holds still goes.
    let feeder = tokio::spawn(feed(tx, input));
    let (mut exit_code, mut signal, mut error) = (None, None, None);
    let mut running = true;
    let mut deadline = tokio::time::Instant::now()
        + if exec_id.is_empty() {
            CONNECT_TIMEOUT
        } else {
            wait
        };
    loop {
        let m = tokio::select! {
            biased;
            m = responses.message() => m,
            _ = tokio::time::sleep_until(deadline) => break,
        };
        let m = match m {
            Ok(m) => m,
            Err(e) => {
                error = Some(status(e));
                break;
            }
        };
        match m.and_then(|r| r.msg) {
            Some(exec_response::Msg::Started(s)) => {
                exec_id = s.exec_id;
                deadline = tokio::time::Instant::now() + wait;
            }
            Some(exec_response::Msg::Output(o)) => {
                let s = if o.stream() == OutputStream::Stderr {
                    &mut err
                } else {
                    &mut out
                };
                s.push(o.offset, &o.data, limit);
            }
            Some(exec_response::Msg::Exit(e)) => {
                running = false;
                match e.status {
                    Some(exec_exit::Status::Code(c)) => exit_code = Some(c),
                    Some(exec_exit::Status::Signal(s)) => signal = Some(s),
                    None => {}
                }
                break;
            }
            None => {
                running = false;
                error = Some("the exec's stream ended without an exit".into());
                break;
            }
        }
    }
    // Dropping the stream leaves an exec still running as it is.
    feeder.abort();
    if exec_id.is_empty() {
        return Err(error.unwrap_or_else(|| "the node did not start the exec in time".into()));
    }
    out.finish();
    err.finish();
    Ok(ExecReport {
        exec_id,
        running,
        exit_code,
        signal,
        stdout: out,
        stderr: err,
        error,
    })
}

/// One exec as list_execs tells it.
#[derive(Serialize)]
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
    /// Where each stream ends now: exec_output from here reads only what comes next.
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

/// The machine's execs, the newest first; with `running`, only those still running.
pub async fn list_execs(a: &Access, machine: &str, running: bool) -> Result<Vec<Listed>, String> {
    let mut c = client(a).await?;
    let req = authorized(
        a,
        ListExecsRequest {
            machine_id: machine.to_owned(),
        },
    )?;
    let execs = match tokio::time::timeout(CONNECT_TIMEOUT, c.list_execs(req)).await {
        Err(_) => return Err("the node did not answer the listing in time".into()),
        Ok(Err(s)) if s.code() == tonic::Code::Unimplemented => {
            return Err("the machine's node cannot list execs (it predates ListExecs)".into());
        }
        Ok(r) => r.map_err(status)?.into_inner().execs,
    };
    Ok(execs
        .into_iter()
        .filter(|i| !running || i.state() == ExecState::Running)
        .map(Listed::from)
        .collect())
}

/// An exec's first message, a start or an attach, with the exec's ID if known, where each
/// stream is read from, and for a start its standard input.
fn opening(
    machine: &str,
    start: Result<Run, (String, u64, u64)>,
) -> (
    String,
    Stream,
    Stream,
    exec_request::Msg,
    Option<Option<Vec<u8>>>,
) {
    match start {
        Ok(run) => (
            String::new(),
            Stream::at(0),
            Stream::at(0),
            exec_request::Msg::Start(ExecStart {
                machine_id: machine.to_owned(),
                argv: run.argv,
                env: run.env,
                cwd: run.cwd,
                user: run.user,
                tty: None,
            }),
            Some(run.stdin),
        ),
        Err((id, so, se)) => (
            id.clone(),
            Stream::at(so),
            Stream::at(se),
            exec_request::Msg::Attach(ExecAttach {
                machine_id: machine.to_owned(),
                exec_id: id,
                stdout_offset: so,
                stderr_offset: se,
                tty: None,
            }),
            None,
        ),
    }
}

/// Sends a start's standard input, then holds the stream open.
async fn feed(tx: tokio::sync::mpsc::Sender<ExecRequest>, input: Option<Option<Vec<u8>>>) {
    if let Some(input) = input {
        for chunk in input.unwrap_or_default().chunks(64 * 1024) {
            let m = exec_request::Msg::Stdin(chunk.to_vec());
            if tx.send(ExecRequest { msg: Some(m) }).await.is_err() {
                return;
            }
        }
        let m = exec_request::Msg::CloseStdin(CloseStdin {});
        tx.send(ExecRequest { msg: Some(m) }).await.ok();
    }
    // Holding tx keeps the stream open until the reader is done with it.
    std::future::pending::<()>().await;
}

/// Up to `limit` bytes of a file from `offset`; whether there was more.
pub async fn read_file(
    a: &Access,
    machine: &str,
    path: &str,
    offset: u64,
    limit: usize,
) -> Result<(Vec<u8>, bool), String> {
    let mut c = client(a).await?;
    let s = c.read_file(authorized(
        a,
        ReadFileRequest {
            machine_id: machine.to_owned(),
            path: path.to_owned(),
            offset,
            // One more byte tells whether there is more.
            length: limit as u64 + 1,
        },
    )?);
    let mut s = bounded("the read", s).await?.into_inner();
    let mut data = Vec::new();
    while let Some(chunk) = s.message().await.map_err(status)? {
        data.extend_from_slice(&chunk.data);
        if data.len() > limit {
            break;
        }
    }
    let more = data.len() > limit;
    data.truncate(limit);
    Ok((data, more))
}

pub async fn write_file(
    a: &Access,
    machine: &str,
    path: &str,
    mode: u32,
    user: &str,
    data: Vec<u8>,
) -> Result<u64, String> {
    let mut c = client(a).await?;
    let mut msgs = vec![WriteFileRequest {
        msg: Some(write_file_request::Msg::Header(WriteFileHeader {
            machine_id: machine.to_owned(),
            path: path.to_owned(),
            mode,
            user: user.to_owned(),
            size: data.len() as u64,
        })),
    }];
    for chunk in data.chunks(64 * 1024) {
        msgs.push(WriteFileRequest {
            msg: Some(write_file_request::Msg::Data(chunk.to_vec())),
        });
    }
    let r = c
        .write_file(authorized(a, tokio_stream::iter(msgs))?)
        .await
        .map_err(status)?;
    Ok(r.into_inner().size)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_left_out_is_counted_whether_cut_or_gone() {
        // Reading from 10, the machine still had only from 15: 5 gone, then 3 kept.
        let mut s = Stream::at(10);
        s.push(15, b"abc", 100);
        assert_eq!((s.offset, s.omitted), (18, 5));
        // Kept to the last 4 bytes.
        s.push(18, b"defgh", 4);
        s.finish();
        assert_eq!((s.text.as_str(), s.offset, s.omitted), ("efgh", 23, 9));
    }
}
