//! The data plane: exec, PTY sessions, files and port forwarding in a running machine.
//!
//! towa-node keeps no exec state. It checks the token and the machine, then
//! relays the stream to towa-guest-agent, which holds the exec ids and the
//! output buffers. An exec therefore survives a towa-node restart.
//!
//! Tokens are signed by towa-api and checked here without asking it, when a
//! stream opens (docs/design/machine-ops.md).

use std::pin::Pin;

use tokio::sync::{mpsc, oneshot};
use tokio_stream::Stream;
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status, Streaming};
use towa_guest_proto::capability as cap;
use towa_guest_proto::v1 as guest;
use towa_node_proto::data_token::Op;
use towa_node_proto::v1::data_server::{self, DataServer};
use towa_node_proto::v1::{
    ExecRequest, ExecResponse, FileChunk, FileInfo, ListExecsRequest, ListExecsResponse,
    PortRequest, PortResponse, ReadFileRequest, StatFileRequest, WriteFileRequest,
    WriteFileResponse, exec_request, port_request, write_file_request,
};

use crate::node::Node;

mod admit;
mod convert;
mod layer;
mod relay;
pub mod serve;

pub use admit::{Admission, AdmitLayer};
use admit::{Conn, Pool, first_message, invalid, same_machine};
pub(crate) use convert::from_guest;
use convert::{from_guest_exec_info, from_guest_info, from_guest_response, guest_request};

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

pub struct DataService {
    node: Node,
    admission: Admission,
}

impl DataService {
    /// The data plane of `node`, taking tokens signed by any of `keys` (towa-api's; more than
    /// one while keys are changed).
    pub fn new(node: Node, keys: Vec<ed25519_dalek::VerifyingKey>) -> Self {
        let admission = Admission::new(keys, node.node_id().to_owned());
        DataService { node, admission }
    }

    pub fn into_server(self) -> DataServer<Self> {
        DataServer::new(self).max_decoding_message_size(serve::MESSAGE_MAX)
    }
}

type ExecStream = Pin<Box<dyn Stream<Item = Result<ExecResponse, Status>> + Send>>;
type FileStream = Pin<Box<dyn Stream<Item = Result<FileChunk, Status>> + Send>>;
type PortStream = Pin<Box<dyn Stream<Item = Result<PortResponse, Status>> + Send>>;

#[tonic::async_trait]
impl data_server::Data for DataService {
    type ExecStream = ExecStream;

    async fn exec(
        &self,
        req: Request<Streaming<ExecRequest>>,
    ) -> Result<Response<ExecStream>, Status> {
        let (claims, opened) = self.admit_stream(&req, Op::Exec, Pool::Streams)?;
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
            .ready(&machine_id, tty.then_some(cap::EXEC_TTY), Conn::Own)
            .await?;
        if let exec_request::Msg::Start(s) = &mut first
            && s.user.is_empty()
        {
            s.user = default_user;
        }
        let (to_guest, to_guest_rx) = mpsc::channel(16);
        to_guest.send(guest_request(first)).await.ok();
        let from = client
            .exec(ReceiverStream::new(to_guest_rx))
            .await
            .map_err(|s| self.guest_failed(&machine_id, from_guest(s)))?
            .into_inner();
        // Counted while relayed (an implicit Lease); the guest's list says once it ends.
        let counted = self.node.exec_stream(&machine_id);
        // The output ends the response when the guest's ends, and the input with it.
        let (done_tx, done_rx) = oneshot::channel::<()>();
        let (tx, rx) = mpsc::channel(16);
        tokio::spawn(relay::exec_up(input, to_guest, tx.downgrade(), done_rx));
        relay::down(from, from_guest_response, tx, (done_tx, opened, counted));
        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }

    type ReadFileStream = FileStream;

    async fn read_file(
        &self,
        req: Request<ReadFileRequest>,
    ) -> Result<Response<FileStream>, Status> {
        let opened = self.admit_call(&req, Op::Files, |r| &r.machine_id)?;
        let r = req.into_inner();
        let (mut client, _) = self
            .ready(&r.machine_id, Some(cap::FILES), Conn::Own)
            .await?;
        let from = client
            .read_file(guest::ReadFileRequest {
                path: r.path,
                offset: r.offset,
                length: r.length,
            })
            .await
            .map_err(|s| self.guest_failed(&r.machine_id, from_guest(s)))?
            .into_inner();
        let (tx, rx) = mpsc::channel(4);
        relay::down(from, |c| Some(FileChunk { data: c.data }), tx, opened);
        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }

    async fn write_file(
        &self,
        req: Request<Streaming<WriteFileRequest>>,
    ) -> Result<Response<WriteFileResponse>, Status> {
        let (claims, _opened) = self.admit_stream(&req, Op::Files, Pool::Streams)?;
        let mut input = req.into_inner();
        let Some(write_file_request::Msg::Header(h)) =
            first_message(&mut input).await?.and_then(|m| m.msg)
        else {
            return Err(invalid("the first message must be the header"));
        };
        same_machine(&claims, &h.machine_id)?;
        let (mut client, default_user) = self
            .ready(&h.machine_id, Some(cap::FILES), Conn::Own)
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
        let mut pump = tokio::spawn(relay::write_up(input, tx));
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
        let _opened = self.admit_call(&req, Op::Files, |r| &r.machine_id)?;
        let r = req.into_inner();
        let (mut client, _) = self
            .ready(&r.machine_id, Some(cap::FILES), Conn::Kept)
            .await?;
        let info = client
            .stat_file(guest::StatFileRequest { path: r.path })
            .await
            .map_err(|s| self.guest_failed(&r.machine_id, from_guest(s)))?
            .into_inner();
        Ok(Response::new(from_guest_info(info)))
    }

    /// Every exec of the machine, whoever started it: whoever may attach to an exec by its id
    /// may list them.
    async fn list_execs(
        &self,
        req: Request<ListExecsRequest>,
    ) -> Result<Response<ListExecsResponse>, Status> {
        let _opened = self.admit_call(&req, Op::Exec, |r| &r.machine_id)?;
        let r = req.into_inner();
        let (mut client, _) = self
            .ready(&r.machine_id, Some(cap::EXEC_LIST), Conn::Kept)
            .await?;
        let execs = client
            .list_execs(guest::ListExecsRequest {})
            .await
            .map_err(|s| self.guest_failed(&r.machine_id, from_guest(s)))?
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
        let (claims, opened) = self.admit_stream(&req, Op::Port, Pool::Ports)?;
        let mut input = req.into_inner();
        let Some(port_request::Msg::Open(open)) =
            first_message(&mut input).await?.and_then(|m| m.msg)
        else {
            return Err(invalid("the first message must be open"));
        };
        // The token's error before the message's.
        same_machine(&claims, &open.machine_id)?;
        if !(1..=u32::from(u16::MAX)).contains(&open.port) {
            return Err(invalid(&format!("port {}: not 1 to 65535", open.port)));
        }
        let (mut client, _) = self
            .ready(&open.machine_id, Some(cap::PORT_CONNECT), Conn::Own)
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
            .map_err(|s| self.guest_failed(&open.machine_id, from_guest(s)))?
            .into_inner();
        let (tx, rx) = mpsc::channel(4);
        tokio::spawn(relay::port(input, to_guest, from, tx, opened));
        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }
}
