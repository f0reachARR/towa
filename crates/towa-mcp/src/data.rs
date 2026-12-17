//! Into a machine through the node's data plane, with a token towa-api issued for the MCP
//! client's token (docs/design/machine-ops.md). Unlike the CLI, nothing here is interactive:
//! an exec is run until it exits or a time passes, and its output is kept up to a size.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;
use tonic::transport::Channel;
use towa_client::data::{self as client, Access, Header, Listed, WriteError, status_text};
use towa_node_proto::v1::data_client::DataClient;
use towa_node_proto::v1::{
    CloseStdin, ExecRequest, ExecState, OutputStream, exec_exit, exec_request, exec_response,
};

/// How long reaching the node, and a call's first answer, may take: a node that does not
/// answer does not hold a tool past its wait.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// The most nodes whose connections are kept; past it, all are let go and made again.
const MAX_CHANNELS: usize = 64;

/// How often a kept connection is pinged, and how long its answer may take.
const KEEPALIVE: Duration = Duration::from_secs(30);
const KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(10);

/// One HTTP/2 connection per node, shared by the tool calls (a Channel reconnects by itself).
/// Only the connections: the data plane tokens are asked for at every call (mcp.md).
#[derive(Clone, Default)]
pub struct Channels(Arc<Mutex<HashMap<String, Channel>>>);

impl Channels {
    async fn client(&self, a: &Access) -> Result<DataClient<Channel>, String> {
        let kept = self.0.lock().unwrap().get(&a.endpoint).cloned();
        if let Some(ch) = kept {
            return Ok(DataClient::new(ch));
        }
        let ch = tonic::transport::Endpoint::from_shared(a.endpoint.clone())
            .map_err(|e| format!("the node's data plane at {}: {e}", a.endpoint))?
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(Duration::from_secs(super::MAX_WAIT_SECS) + CONNECT_TIMEOUT)
            // A kept connection whose node went away without closing it (a node restarted,
            // a NAT entry gone) is found out in seconds, not when TCP gives up.
            .http2_keep_alive_interval(KEEPALIVE)
            .keep_alive_timeout(KEEPALIVE_TIMEOUT)
            .keep_alive_while_idle(true)
            .tcp_keepalive(Some(KEEPALIVE))
            .connect()
            .await
            .map_err(|e| format!("the node's data plane at {}: {e}", a.endpoint))?;
        let mut kept = self.0.lock().unwrap();
        if kept.len() >= MAX_CHANNELS {
            kept.clear();
        }
        kept.insert(a.endpoint.clone(), ch.clone());
        Ok(DataClient::new(ch))
    }

    /// Lets the node's connection go, to be made again at the next call: it did not answer,
    /// or the transport failed.
    fn forget(&self, a: &Access) {
        self.0.lock().unwrap().remove(&a.endpoint);
    }

    /// The text of a call's failure; a failure of the connection lets it go.
    fn failed(&self, a: &Access, s: &tonic::Status) -> String {
        if s.code() == tonic::Code::Unavailable {
            self.forget(a);
        }
        status_text(s)
    }

    /// `f`'s answer if it comes in time; a node that does not answer has its connection let go.
    async fn bounded<T>(
        &self,
        a: &Access,
        what: &str,
        f: impl std::future::Future<Output = Result<T, tonic::Status>>,
    ) -> Result<T, String> {
        match tokio::time::timeout(CONNECT_TIMEOUT, f).await {
            Ok(r) => r.map_err(|s| self.failed(a, &s)),
            Err(_) => {
                self.forget(a);
                Err(format!("the node did not answer {what} in time"))
            }
        }
    }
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
    buf: VecDeque<u8>,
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

    /// The bytes at `offset` (from the guest: arithmetic on it saturates). The oldest go from
    /// the front of the ring, not by moving the rest.
    fn push(&mut self, offset: u64, data: &[u8], limit: usize) {
        let end = offset.saturating_add(data.len() as u64);
        let data = &data[data.len().saturating_sub(limit)..];
        let excess = (self.buf.len() + data.len()).saturating_sub(limit);
        self.buf.drain(..excess);
        self.buf.extend(data);
        self.offset = self.offset.max(end);
        self.omitted = self
            .offset
            .saturating_sub(self.from)
            .saturating_sub(self.buf.len() as u64);
    }

    fn finish(&mut self) {
        self.text = String::from_utf8_lossy(self.buf.make_contiguous()).into_owned();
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
    pub env: HashMap<String, String>,
    pub cwd: String,
    pub user: String,
    pub stdin: Option<Vec<u8>>,
}

/// Starts an exec, or comes back to one (`attach`), and reads it until it exits or `wait`
/// passes; an exec left running goes on in the machine. The wait starts once the exec is
/// known, so that a short one never loses its ID.
pub async fn exec(
    ch: &Channels,
    a: &Access,
    start: Result<Run, (String, u64, u64)>,
    wait: Duration,
    limit: usize,
) -> Result<ExecReport, String> {
    let mut c = ch.client(a).await?;
    let (mut exec_id, mut out, mut err, first, input) = opening(&a.machine, start);
    let (tx, mut responses) = ch
        .bounded(a, "the exec", client::open_exec(&mut c, &a.token, first, 8))
        .await?;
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
                error = Some(ch.failed(a, &e));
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

/// The machine's execs, the newest first; with `running`, only those still running.
pub async fn list_execs(ch: &Channels, a: &Access, running: bool) -> Result<Vec<Listed>, String> {
    let mut c = ch.client(a).await?;
    let listing = client::list_execs(&mut c, &a.token, &a.machine);
    let execs = match ch
        .bounded(a, "the listing", async {
            match listing.await {
                Err(s) if s.code() == tonic::Code::Unimplemented => Ok(None),
                r => r.map(Some),
            }
        })
        .await?
    {
        Some(execs) => execs,
        None => {
            return Err("the machine's node cannot list execs (it predates ListExecs)".into());
        }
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
            client::start(
                machine,
                client::Start {
                    argv: run.argv,
                    env: run.env,
                    cwd: run.cwd,
                    user: run.user,
                    tty: None,
                },
            ),
            Some(run.stdin),
        ),
        Err((id, so, se)) => (
            id.clone(),
            Stream::at(so),
            Stream::at(se),
            client::attach(machine, &id, so, se, None),
            None,
        ),
    }
}

/// Sends a start's standard input, then holds the stream open.
async fn feed(tx: tokio::sync::mpsc::Sender<ExecRequest>, input: Option<Option<Vec<u8>>>) {
    if let Some(input) = input {
        for chunk in input.unwrap_or_default().chunks(client::FILE_CHUNK) {
            let m = exec_request::Msg::Stdin(chunk.to_vec().into());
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
    ch: &Channels,
    a: &Access,
    path: &str,
    offset: u64,
    limit: usize,
) -> Result<(Vec<u8>, bool), String> {
    let mut c = ch.client(a).await?;
    // One more byte tells whether there is more.
    let s = client::read_file(&mut c, &a.token, &a.machine, path, offset, limit as u64 + 1);
    let mut s = ch.bounded(a, "the read", s).await?;
    let mut data = Vec::new();
    while let Some(chunk) = s.message().await.map_err(|s| ch.failed(a, &s))? {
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
    ch: &Channels,
    a: &Access,
    h: Header,
    data: Vec<u8>,
) -> Result<u64, String> {
    let mut c = ch.client(a).await?;
    let size = data.len() as u64;
    let content = client::chunks(data);
    match client::write_file(&mut c, &a.token, &a.machine, h, size, content).await {
        Ok(n) => Ok(n),
        Err(WriteError::Status(s)) => Err(ch.failed(a, &s)),
        Err(WriteError::Read(e)) => Err(e.to_string()),
    }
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
        // More than the limit in one chunk: its end.
        s.push(23, b"0123456789", 4);
        s.finish();
        assert_eq!((s.text.as_str(), s.offset, s.omitted), ("6789", 33, 19));
    }

    /// Offsets come from the guest: absurd ones do not overflow.
    #[test]
    fn a_guests_offsets_do_not_overflow() {
        let mut s = Stream::at(10);
        s.push(u64::MAX - 1, b"abc", 100);
        assert_eq!(s.offset, u64::MAX);
        let mut s = Stream::at(100);
        s.push(0, b"abc", 100);
        assert_eq!((s.offset, s.omitted), (100, 0));
    }
}
