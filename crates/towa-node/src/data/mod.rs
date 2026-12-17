//! The data plane: exec, PTY sessions, files and port forwarding in a running machine.
//!
//! towa-node keeps no exec state. It checks the token and the machine, then
//! relays the stream to towa-guest-agent, which holds the exec ids and the
//! output buffers. An exec therefore survives a towa-node restart.
//!
//! Tokens are signed by towa-api and checked here without asking it, when a
//! stream opens (docs/design/machine-ops.md).

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use tokio::sync::{mpsc, oneshot};
use tokio_stream::Stream;
use tokio_stream::wrappers::ReceiverStream;
use tonic::metadata::MetadataMap;
use tonic::transport::Channel;
use tonic::{Request, Response, Status, Streaming};
use towa_guest_proto::v1 as guest;
use towa_guest_proto::v1::guest_client::GuestClient;
use towa_node_proto::data_token;
use towa_node_proto::v1::data_server::{self, DataServer};
use towa_node_proto::v1::{
    ErrorDetail, ErrorKind, ExecRequest, ExecResponse, FileChunk, FileInfo, ListExecsRequest,
    ListExecsResponse, PortEof, PortOpened, PortRequest, PortResponse, ReadFileRequest,
    StatFileRequest, WriteFileRequest, WriteFileResponse, exec_request, port_request,
    port_response, write_file_request,
};

use crate::node::Node;

mod convert;
pub mod serve;

use convert::{
    from_guest, from_guest_exec_info, from_guest_info, from_guest_response, guest_request,
};

/// Streams one machine may have open at once (exec, files), forwarded ports apart.
pub const MAX_STREAMS: usize = 64;
/// Forwarded port connections one machine may have open at once: counted apart from the other
/// streams, so that connections a browser holds open do not keep execs out (nor the other way).
pub const MAX_PORT_STREAMS: usize = 64;

/// The HTTP/2 window of each data plane stream (what a client may send on one stream before
/// the node reads it).
pub const STREAM_WINDOW: u32 = 256 * 1024;
/// The HTTP/2 window of each data plane connection: room for 64 stalled streams' windows, so
/// that a client's stalled streams (up to a machine's bound) do not stop its others.
pub const CONNECTION_WINDOW: u32 = 64 * STREAM_WINDOW;

/// Open streams per machine.
type Counts = Arc<Mutex<HashMap<String, usize>>>;

pub struct DataService {
    node: Node,
    /// towa-api's public keys (more than one while keys are changed).
    keys: Vec<ed25519_dalek::VerifyingKey>,
    open: Counts,
    ports: Counts,
}

/// One open stream of a machine, counted while it lives.
struct Open {
    open: Counts,
    machine: String,
}

/// Counts a new stream of `machine` in `counts`, if it has room under `max`.
fn count(counts: &Counts, machine: &str, max: usize, what: &str) -> Result<Open, Status> {
    let mut open = counts.lock().unwrap();
    let n = open.entry(machine.to_owned()).or_default();
    if *n >= max {
        return Err(ErrorDetail::new(
            ErrorKind::NoCapacity,
            format!("{machine} has {max} {what} open"),
        )
        .into());
    }
    *n += 1;
    Ok(Open {
        open: counts.clone(),
        machine: machine.to_owned(),
    })
}

impl Drop for Open {
    fn drop(&mut self) {
        let mut open = self.open.lock().unwrap();
        if let Some(n) = open.get_mut(&self.machine) {
            *n -= 1;
            if *n == 0 {
                open.remove(&self.machine);
            }
        }
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

impl DataService {
    pub fn new(node: Node, keys: Vec<ed25519_dalek::VerifyingKey>) -> Self {
        DataService {
            node,
            keys,
            open: Arc::default(),
            ports: Arc::default(),
        }
    }

    pub fn into_server(self) -> DataServer<Self> {
        DataServer::new(self).max_decoding_message_size(serve::MESSAGE_MAX)
    }

    /// The token allows `op` on `machine` of this node.
    fn authorize(
        &self,
        metadata: &MetadataMap,
        machine: &str,
        op: data_token::Op,
    ) -> Result<(), Status> {
        let claims = self.token(metadata, op)?;
        same_machine(&claims, machine)
    }

    /// The token allows `op` on this node, for the machine it names. For a stream, whose
    /// machine is named by its first message: checked before that is read.
    fn token(
        &self,
        metadata: &MetadataMap,
        op: data_token::Op,
    ) -> Result<data_token::Claims, Status> {
        let given = metadata
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .ok_or_else(|| unauthenticated("a token is required".into()))?;
        let claims =
            data_token::verify_any_machine(&self.keys, given, self.node.node_id(), op, now_ms())
                .map_err(|r| unauthenticated(r.to_string()))?;
        tracing::info!(machine = %claims.machine, op = %op, token = %claims.token, authority = %claims.authority, "data plane stream");
        Ok(claims)
    }

    /// Counts a new stream of `machine`, if it has room.
    fn open(&self, machine: &str) -> Result<Open, Status> {
        count(&self.open, machine, MAX_STREAMS, "streams")
    }

    /// The machine's guest, if it can do `capability` (an older agent
    /// would silently ignore what it does not know), and the Image's user.
    async fn guest(
        &self,
        machine: &str,
        capability: Option<&str>,
    ) -> Result<(GuestClient<Channel>, String), Status> {
        let (runtime, default_user) = self.node.running(machine)?;
        let channel = runtime
            .guest(machine)
            .await
            .map_err(|f| Status::from(f.detail))?;
        let mut client = GuestClient::new(channel);
        if let Some(cap) = capability {
            let hello = client
                .hello(guest::HelloRequest {
                    machine_id: machine.into(),
                    // Left as the start set it.
                    hostname: String::new(),
                })
                .await
                .map_err(from_guest)?
                .into_inner();
            if !hello.capabilities.iter().any(|c| c == cap) {
                return Err(ErrorDetail::new(
                    ErrorKind::Unsupported,
                    format!("the machine's guest agent cannot do {cap}"),
                )
                .into());
            }
        }
        Ok((client, default_user))
    }
}

/// How long a stream may stay open before its first message. Its token was checked and it is
/// counted against the machine the token names meanwhile.
const FIRST_MESSAGE: std::time::Duration = std::time::Duration::from_secs(10);

fn unauthenticated(message: String) -> Status {
    ErrorDetail::new(ErrorKind::Unauthenticated, message).into()
}

/// The machine a stream's first message names is the one its token is for.
fn same_machine(claims: &data_token::Claims, machine: &str) -> Result<(), Status> {
    if claims.machine != machine {
        return Err(unauthenticated(
            data_token::Refusal::OtherMachine.to_string(),
        ));
    }
    Ok(())
}

/// Data towards the machine, in one message: at most `DATA_CHUNK_MAX`.
fn check_chunk(len: usize) -> Result<(), Status> {
    if len > towa_node_proto::DATA_CHUNK_MAX {
        return Err(invalid(&format!(
            "data of {len} bytes: at most {} in one message",
            towa_node_proto::DATA_CHUNK_MAX
        )));
    }
    Ok(())
}

async fn first_message<T>(input: &mut Streaming<T>) -> Result<Option<T>, Status> {
    match tokio::time::timeout(FIRST_MESSAGE, input.message()).await {
        Err(_) => Err(invalid("no first message within 10 s")),
        Ok(r) => r,
    }
}

fn invalid(message: &str) -> Status {
    ErrorDetail::new(ErrorKind::InvalidArgument, message).into()
}

type ExecStream = Pin<Box<dyn Stream<Item = Result<ExecResponse, Status>> + Send>>;
type FileStream = Pin<Box<dyn Stream<Item = Result<FileChunk, Status>> + Send>>;
type PortStream = Pin<Box<dyn Stream<Item = Result<PortResponse, Status>> + Send>>;

/// Why one direction of a forwarded port stopped short: an error for the client, or none when
/// the client is gone.
type Stop = Option<Status>;

/// The client's side to the guest's, until `close_write` (passed on). The client's side ending
/// without it means the client went away: the guest call is dropped, and the guest, which also
/// sees no `close_write`, drops its connection.
async fn port_up(
    mut input: Streaming<PortRequest>,
    to_guest: mpsc::Sender<guest::PortRequest>,
) -> Result<(), Stop> {
    use guest::port_request::Msg as G;
    loop {
        let m = match input.message().await {
            Ok(Some(PortRequest { msg: Some(m) })) => m,
            Ok(Some(_)) => continue,
            Ok(None) | Err(_) => return Err(None),
        };
        let (m, last) = match m {
            port_request::Msg::Data(d) if d.len() > towa_node_proto::DATA_CHUNK_MAX => {
                return Err(check_chunk(d.len()).err());
            }
            port_request::Msg::Data(d) => (G::Data(d), false),
            port_request::Msg::CloseWrite(_) => (G::CloseWrite(guest::PortCloseWrite {}), true),
            port_request::Msg::Open(_) => {
                return Err(Some(invalid("open after the first message")));
            }
        };
        // A guest call that ended is reported by the other direction: this one ends without an
        // error of its own, so that the guest's status reaches the client.
        if to_guest
            .send(guest::PortRequest { msg: Some(m) })
            .await
            .is_err()
        {
            return Ok(());
        }
        if last {
            return Ok(());
        }
    }
}

/// The guest's side to the client's, until the guest's ends: it ends cleanly once both
/// directions have.
async fn port_down(
    mut from: Streaming<guest::PortResponse>,
    tx: mpsc::Sender<Result<PortResponse, Status>>,
) -> Result<(), Stop> {
    use guest::port_response::Msg as G;
    loop {
        let r = match from.message().await {
            Ok(Some(r)) => r,
            Ok(None) => return Ok(()),
            Err(s) => return Err(Some(from_guest(s))),
        };
        let msg = match r.msg {
            Some(G::Opened(_)) => port_response::Msg::Opened(PortOpened {}),
            Some(G::Data(d)) => port_response::Msg::Data(d),
            Some(G::Eof(_)) => port_response::Msg::Eof(PortEof {}),
            None => continue,
        };
        if tx.send(Ok(PortResponse { msg: Some(msg) })).await.is_err() {
            return Err(None);
        }
    }
}

/// Relays a forwarded port's streams both ways until both ended, one broke, or the client went
/// away; the stream stays counted against its machine until then.
async fn port_relay(
    input: Streaming<PortRequest>,
    to_guest: mpsc::Sender<guest::PortRequest>,
    from: Streaming<guest::PortResponse>,
    tx: mpsc::Sender<Result<PortResponse, Status>>,
    opened: Open,
) {
    let _opened = opened;
    let both = async { tokio::try_join!(port_up(input, to_guest), port_down(from, tx.clone())) };
    let stop = tokio::select! {
        r = both => r.err().flatten(),
        _ = tx.closed() => None,
    };
    if let Some(s) = stop {
        tx.send(Err(s)).await.ok();
    }
}

#[tonic::async_trait]
impl data_server::Data for DataService {
    type ExecStream = ExecStream;

    async fn exec(
        &self,
        req: Request<Streaming<ExecRequest>>,
    ) -> Result<Response<ExecStream>, Status> {
        let claims = self.token(req.metadata(), data_token::Op::Exec)?;
        let opened = self.open(&claims.machine)?;
        let mut input = req.into_inner();
        let first = first_message(&mut input).await?.and_then(|m| m.msg);
        let (machine_id, tty) = match &first {
            Some(exec_request::Msg::Start(s)) => (s.machine_id.clone(), s.tty.is_some()),
            Some(exec_request::Msg::Attach(a)) => (a.machine_id.clone(), a.tty.is_some()),
            _ => return Err(invalid("the first message must be start or attach")),
        };
        same_machine(&claims, &machine_id)?;
        let mut first = first.expect("matched above");

        let (mut client, default_user) = self
            .guest(
                &machine_id,
                tty.then_some(towa_guest_proto::capability::EXEC_TTY),
            )
            .await?;
        if let exec_request::Msg::Start(s) = &mut first
            && s.user.is_empty()
        {
            s.user = default_user;
        }
        let (to_guest_tx, to_guest_rx) = mpsc::channel(16);
        to_guest_tx.send(guest_request(first)).await.ok();
        let mut from_guest_stream = client
            .exec(ReceiverStream::new(to_guest_rx))
            .await
            .map_err(from_guest)?
            .into_inner();

        let (tx, rx) = mpsc::channel(16);
        let (done_tx, mut done_rx) = oneshot::channel::<()>();
        let weak = tx.downgrade();
        // Input: the end of the client's side is passed on as the end of
        // ours, which the guest does not take as the end of the exec.
        tokio::spawn(async move {
            loop {
                let msg = tokio::select! {
                    m = input.message() => m,
                    _ = &mut done_rx => return,
                };
                let Ok(Some(msg)) = msg else { return };
                match msg.msg {
                    Some(exec_request::Msg::Start(_) | exec_request::Msg::Attach(_)) => {
                        if let Some(tx) = weak.upgrade() {
                            tx.send(Err(invalid("start or attach after the first message")))
                                .await
                                .ok();
                        }
                        return;
                    }
                    Some(exec_request::Msg::Stdin(d))
                        if d.len() > towa_node_proto::DATA_CHUNK_MAX =>
                    {
                        if let (Some(tx), Err(e)) = (weak.upgrade(), check_chunk(d.len())) {
                            tx.send(Err(e)).await.ok();
                        }
                        return;
                    }
                    Some(m) => {
                        if to_guest_tx.send(guest_request(m)).await.is_err() {
                            return;
                        }
                    }
                    None => {}
                }
            }
        });
        // Output: ends the response when the guest's ends.
        tokio::spawn(async move {
            let _done = done_tx;
            let _opened = opened;
            loop {
                let next = tokio::select! {
                    m = from_guest_stream.message() => m,
                    // The client went away: drop the guest connection too.
                    _ = tx.closed() => return,
                };
                let item = match next {
                    Ok(Some(r)) => match from_guest_response(r) {
                        Some(r) => Ok(r),
                        None => continue,
                    },
                    Ok(None) => return,
                    Err(status) => Err(from_guest(status)),
                };
                let last = item.is_err();
                if tx.send(item).await.is_err() || last {
                    return;
                }
            }
        });
        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }

    type ReadFileStream = FileStream;

    async fn read_file(
        &self,
        req: Request<ReadFileRequest>,
    ) -> Result<Response<FileStream>, Status> {
        let metadata = req.metadata().clone();
        let r = req.into_inner();
        self.authorize(&metadata, &r.machine_id, data_token::Op::Files)?;
        let opened = self.open(&r.machine_id)?;
        let (mut client, _) = self
            .guest(&r.machine_id, Some(towa_guest_proto::capability::FILES))
            .await?;
        let mut from = client
            .read_file(guest::ReadFileRequest {
                path: r.path,
                offset: r.offset,
                length: r.length,
            })
            .await
            .map_err(from_guest)?
            .into_inner();
        let (tx, rx) = mpsc::channel(4);
        tokio::spawn(async move {
            let _opened = opened;
            loop {
                let next = tokio::select! {
                    m = from.message() => m,
                    _ = tx.closed() => return,
                };
                let item = match next {
                    Ok(Some(c)) => Ok(FileChunk { data: c.data }),
                    Ok(None) => return,
                    Err(s) => Err(from_guest(s)),
                };
                let last = item.is_err();
                if tx.send(item).await.is_err() || last {
                    return;
                }
            }
        });
        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }

    async fn write_file(
        &self,
        req: Request<Streaming<WriteFileRequest>>,
    ) -> Result<Response<WriteFileResponse>, Status> {
        let claims = self.token(req.metadata(), data_token::Op::Files)?;
        let _opened = self.open(&claims.machine)?;
        let mut input = req.into_inner();
        let Some(write_file_request::Msg::Header(h)) =
            first_message(&mut input).await?.and_then(|m| m.msg)
        else {
            return Err(invalid("the first message must be the header"));
        };
        same_machine(&claims, &h.machine_id)?;
        let (mut client, default_user) = self
            .guest(&h.machine_id, Some(towa_guest_proto::capability::FILES))
            .await?;
        let (tx, rx) = mpsc::channel(4);
        tx.send(guest::WriteFileRequest {
            msg: Some(guest::write_file_request::Msg::Header(
                guest::WriteFileHeader {
                    path: h.path,
                    mode: h.mode,
                    // As for an exec: the image's user unless one is named (then root, if the
                    // image names none).
                    user: if h.user.is_empty() {
                        default_user
                    } else {
                        h.user
                    },
                    size: h.size,
                },
            )),
        })
        .await
        .ok();
        // The client's chunks go on to the guest. Only the clean end of the
        // client's side ends the guest's: on a broken input, the guest call
        // is dropped unfinished, and the guest leaves nothing.
        let mut pump = tokio::spawn(async move {
            loop {
                match input.message().await {
                    Ok(Some(WriteFileRequest {
                        msg: Some(write_file_request::Msg::Data(d)),
                    })) => {
                        // Too much at once: cancelled like a broken input, the guest keeps
                        // nothing.
                        if let Err(e) = check_chunk(d.len()) {
                            return Err((e, tx));
                        }
                        let m = guest::WriteFileRequest {
                            msg: Some(guest::write_file_request::Msg::Data(d)),
                        };
                        if tx.send(m).await.is_err() {
                            return Ok(tx);
                        }
                    }
                    Ok(Some(WriteFileRequest {
                        msg: Some(write_file_request::Msg::Header(_)),
                    })) => return Err((invalid("a header after the first message"), tx)),
                    Ok(Some(_)) => {}
                    Ok(None) => return Ok(tx),
                    // The sender goes back with the error, so the guest does
                    // not see a clean end before its call is cancelled.
                    Err(s) => return Err((s, tx)),
                }
            }
        });
        let mut written = Box::pin(client.write_file(ReceiverStream::new(rx)));
        tokio::select! {
            r = &mut pump => match r.map_err(|e| Status::internal(e.to_string()))? {
                // The sender is dropped here: the guest sees the end.
                Ok(tx) => drop(tx),
                Err((status, tx)) => {
                    // The call first (cancelled, the guest keeps nothing),
                    // then the sender.
                    drop(written);
                    drop(tx);
                    return Err(status);
                }
            },
            r = &mut written => {
                // The guest answered before the input ended: its error.
                pump.abort();
                let r = r.map_err(from_guest)?;
                return Ok(Response::new(WriteFileResponse { size: r.into_inner().size }));
            }
        }
        let r = written.await.map_err(from_guest)?.into_inner();
        Ok(Response::new(WriteFileResponse { size: r.size }))
    }

    async fn stat_file(&self, req: Request<StatFileRequest>) -> Result<Response<FileInfo>, Status> {
        let metadata = req.metadata().clone();
        let r = req.into_inner();
        self.authorize(&metadata, &r.machine_id, data_token::Op::Files)?;
        let _opened = self.open(&r.machine_id)?;
        let (mut client, _) = self
            .guest(&r.machine_id, Some(towa_guest_proto::capability::FILES))
            .await?;
        let info = client
            .stat_file(guest::StatFileRequest { path: r.path })
            .await
            .map_err(from_guest)?
            .into_inner();
        Ok(Response::new(from_guest_info(info)))
    }

    /// Every exec of the machine, whoever started it: whoever may attach to an exec by its id
    /// may list them.
    async fn list_execs(
        &self,
        req: Request<ListExecsRequest>,
    ) -> Result<Response<ListExecsResponse>, Status> {
        let metadata = req.metadata().clone();
        let r = req.into_inner();
        self.authorize(&metadata, &r.machine_id, data_token::Op::Exec)?;
        let _opened = self.open(&r.machine_id)?;
        let (mut client, _) = self
            .guest(&r.machine_id, Some(towa_guest_proto::capability::EXEC_LIST))
            .await?;
        let execs = client
            .list_execs(guest::ListExecsRequest {})
            .await
            .map_err(from_guest)?
            .into_inner()
            .execs;
        Ok(Response::new(ListExecsResponse {
            execs: execs.into_iter().map(from_guest_exec_info).collect(),
        }))
    }

    type ConnectPortStream = PortStream;

    /// One TCP connection to a port on the machine's loopback, relayed to the guest agent,
    /// which connects in the machine. The guest's refusal is the call's error.
    async fn connect_port(
        &self,
        req: Request<Streaming<PortRequest>>,
    ) -> Result<Response<PortStream>, Status> {
        let claims = self.token(req.metadata(), data_token::Op::Port)?;
        let opened = count(
            &self.ports,
            &claims.machine,
            MAX_PORT_STREAMS,
            "forwarded port connections",
        )?;
        let mut input = req.into_inner();
        let Some(port_request::Msg::Open(open)) =
            first_message(&mut input).await?.and_then(|m| m.msg)
        else {
            return Err(invalid("the first message must be open"));
        };
        if !(1..=u32::from(u16::MAX)).contains(&open.port) {
            return Err(invalid(&format!("port {}: not 1 to 65535", open.port)));
        }
        same_machine(&claims, &open.machine_id)?;
        let (mut client, _) = self
            .guest(
                &open.machine_id,
                Some(towa_guest_proto::capability::PORT_CONNECT),
            )
            .await?;
        let (to_guest, to_guest_rx) = mpsc::channel(4);
        let first = guest::port_request::Msg::Open(guest::PortOpen { port: open.port });
        to_guest
            .send(guest::PortRequest { msg: Some(first) })
            .await
            .ok();
        let from = client
            .connect_port(ReceiverStream::new(to_guest_rx))
            .await
            .map_err(from_guest)?
            .into_inner();
        let (tx, rx) = mpsc::channel(4);
        tokio::spawn(port_relay(input, to_guest, from, tx, opened));
        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }
}
