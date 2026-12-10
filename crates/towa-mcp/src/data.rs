//! Into a machine through the node's data plane, with a token towa-api issued for the MCP
//! client's token (docs/design/machine-ops.md). Unlike the CLI, nothing here is interactive:
//! an exec is run until it exits or a time passes, and its output is kept up to a size.

use std::time::Duration;

use serde::Serialize;
use tokio_stream::wrappers::ReceiverStream;
use tonic::transport::Channel;
use towa_node_proto::v1::data_client::DataClient;
use towa_node_proto::v1::{
    CloseStdin, ErrorDetail, ExecAttach, ExecRequest, ExecStart, OutputStream, ReadFileRequest,
    WriteFileHeader, WriteFileRequest, exec_exit, exec_request, exec_response, write_file_request,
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

async fn client(a: &Access) -> Result<DataClient<Channel>, String> {
    DataClient::connect(a.endpoint.clone())
        .await
        .map_err(|e| format!("the node's data plane at {}: {e}", a.endpoint))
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
    /// Bytes before `text` that were not kept (read them with an earlier offset, while the
    /// machine still has them).
    pub omitted: u64,
    #[serde(skip)]
    buf: Vec<u8>,
    #[serde(skip)]
    start: Option<u64>,
}

impl Stream {
    fn at(offset: u64) -> Stream {
        Stream {
            offset,
            ..Default::default()
        }
    }

    fn push(&mut self, offset: u64, data: &[u8], limit: usize) {
        self.start.get_or_insert(offset);
        self.buf.extend_from_slice(data);
        self.offset = offset + data.len() as u64;
        if self.buf.len() > limit {
            let cut = self.buf.len() - limit;
            self.buf.drain(..cut);
            self.omitted += cut as u64;
        }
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
}

pub struct Run {
    pub argv: Vec<String>,
    pub env: std::collections::HashMap<String, String>,
    pub cwd: String,
    pub user: String,
    pub stdin: Option<Vec<u8>>,
}

/// Starts an exec, or comes back to one (`attach`), and reads it until it exits or `wait`
/// passes; an exec left running goes on in the machine.
pub async fn exec(
    a: &Access,
    machine: &str,
    start: Result<Run, (String, u64, u64)>,
    wait: Duration,
    limit: usize,
) -> Result<ExecReport, String> {
    let mut c = client(a).await?;
    let (tx, rx) = tokio::sync::mpsc::channel(8);
    let (mut exec_id, mut out, mut err, stdin) = match start {
        Ok(run) => {
            let first = exec_request::Msg::Start(ExecStart {
                machine_id: machine.to_owned(),
                argv: run.argv,
                env: run.env,
                cwd: run.cwd,
                user: run.user,
                tty: None,
            });
            (
                String::new(),
                Stream::at(0),
                Stream::at(0),
                Some((first, run.stdin)),
            )
        }
        Err((id, so, se)) => {
            let first = exec_request::Msg::Attach(ExecAttach {
                machine_id: machine.to_owned(),
                exec_id: id.clone(),
                stdout_offset: so,
                stderr_offset: se,
                tty: None,
            });
            tx.send(ExecRequest { msg: Some(first) }).await.ok();
            (id, Stream::at(so), Stream::at(se), None)
        }
    };
    if let Some((first, input)) = stdin {
        tx.send(ExecRequest { msg: Some(first) }).await.ok();
        if let Some(data) = input {
            for chunk in data.chunks(64 * 1024) {
                tx.send(ExecRequest {
                    msg: Some(exec_request::Msg::Stdin(chunk.to_vec())),
                })
                .await
                .ok();
            }
        }
        tx.send(ExecRequest {
            msg: Some(exec_request::Msg::CloseStdin(CloseStdin {})),
        })
        .await
        .ok();
    }
    let mut responses = c
        .exec(authorized(a, ReceiverStream::new(rx))?)
        .await
        .map_err(status)?
        .into_inner();
    let deadline = tokio::time::Instant::now() + wait;
    let (mut exit_code, mut signal) = (None, None);
    let mut running = true;
    loop {
        let m = tokio::select! {
            m = responses.message() => m.map_err(status)?,
            _ = tokio::time::sleep_until(deadline) => break,
        };
        match m.and_then(|r| r.msg) {
            Some(exec_response::Msg::Started(s)) => exec_id = s.exec_id,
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
                // The stream ended without an exit: the exec was lost with its machine.
                running = false;
                break;
            }
        }
    }
    // Dropping the stream leaves an exec still running as it is.
    drop(tx);
    out.finish();
    err.finish();
    Ok(ExecReport {
        exec_id,
        running,
        exit_code,
        signal,
        stdout: out,
        stderr: err,
    })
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
    let mut s = c
        .read_file(authorized(
            a,
            ReadFileRequest {
                machine_id: machine.to_owned(),
                path: path.to_owned(),
                offset,
                // One more byte tells whether there is more.
                length: limit as u64 + 1,
            },
        )?)
        .await
        .map_err(status)?
        .into_inner();
    let mut data = Vec::new();
    while let Some(chunk) = s.message().await.map_err(status)? {
        data.extend_from_slice(&chunk.data);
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
