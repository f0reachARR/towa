//! The data plane: exec in a running machine.
//!
//! towa-node keeps no exec state. It checks the token and the machine, then
//! relays the stream to towa-guest-agent, which holds the exec ids and the
//! output buffers. An exec therefore survives a towa-node restart.

use std::pin::Pin;

use tokio::sync::{mpsc, oneshot};
use tokio_stream::Stream;
use tokio_stream::wrappers::ReceiverStream;
use tonic::metadata::MetadataMap;
use tonic::{Request, Response, Status, Streaming};
use towa_guest_proto::v1 as guest;
use towa_guest_proto::v1::guest_client::GuestClient;
use towa_node_proto::v1::data_server::{self, DataServer};
use towa_node_proto::v1::{
    ErrorDetail, ErrorKind, ExecExit, ExecRequest, ExecResponse, ExecStarted, Output, Signal,
    exec_exit, exec_request, exec_response,
};

use crate::node::Node;

pub struct DataService {
    node: Node,
    /// Stage 1a: one fixed key for test clients. Stage 1d replaces it with
    /// short-lived tokens issued by towa-api.
    token: String,
}

impl DataService {
    pub fn new(node: Node, token: impl Into<String>) -> Self {
        DataService {
            node,
            token: token.into(),
        }
    }

    pub fn into_server(self) -> DataServer<Self> {
        DataServer::new(self)
    }

    fn authorize(&self, metadata: &MetadataMap) -> Result<(), Status> {
        let given = metadata
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "));
        match given {
            Some(t) if constant_time_eq(t.as_bytes(), self.token.as_bytes()) => Ok(()),
            _ => Err(
                ErrorDetail::new(ErrorKind::Unauthenticated, "a valid token is required").into(),
            ),
        }
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn invalid(message: &str) -> Status {
    ErrorDetail::new(ErrorKind::InvalidArgument, message).into()
}

/// A guest error as a node error. A status without a guest error means the
/// connection to the guest broke, most often because the machine stopped.
fn from_guest(status: Status) -> Status {
    match guest::ErrorDetail::from_status(&status) {
        Some(d) => {
            let kind = match d.kind() {
                guest::ErrorKind::InvalidArgument => ErrorKind::InvalidArgument,
                guest::ErrorKind::ExecNotFound => ErrorKind::ExecNotFound,
                guest::ErrorKind::SpawnFailed => ErrorKind::SpawnFailed,
                guest::ErrorKind::Internal | guest::ErrorKind::Unspecified => ErrorKind::Internal,
            };
            let mut e = ErrorDetail::new(kind, d.message);
            e.metadata = d.metadata;
            e.into()
        }
        None => ErrorDetail::new(
            ErrorKind::GuestUnreachable,
            format!("the connection to the guest broke: {}", status.message()),
        )
        .into(),
    }
}

fn to_guest(msg: exec_request::Msg) -> guest::exec_request::Msg {
    use guest::exec_request::Msg as G;
    match msg {
        exec_request::Msg::Start(s) => G::Start(guest::ExecStart {
            argv: s.argv,
            env: s.env,
            cwd: s.cwd,
            user: s.user,
        }),
        exec_request::Msg::Attach(a) => G::Attach(guest::ExecAttach {
            exec_id: a.exec_id,
            stdout_offset: a.stdout_offset,
            stderr_offset: a.stderr_offset,
        }),
        exec_request::Msg::Stdin(d) => G::Stdin(d),
        exec_request::Msg::CloseStdin(_) => G::CloseStdin(guest::CloseStdin {}),
        exec_request::Msg::Signal(Signal { number }) => G::Signal(guest::Signal { number }),
    }
}

fn from_guest_response(r: guest::ExecResponse) -> Option<ExecResponse> {
    use guest::exec_response::Msg as G;
    let msg = match r.msg? {
        G::Started(s) => exec_response::Msg::Started(ExecStarted { exec_id: s.exec_id }),
        // The stream numbers are the same in both protocols.
        G::Output(o) => exec_response::Msg::Output(Output {
            stream: o.stream,
            offset: o.offset,
            data: o.data,
        }),
        G::Exit(e) => exec_response::Msg::Exit(ExecExit {
            status: e.status.map(|s| match s {
                guest::exec_exit::Status::Code(c) => exec_exit::Status::Code(c),
                guest::exec_exit::Status::Signal(s) => exec_exit::Status::Signal(s),
            }),
        }),
    };
    Some(ExecResponse { msg: Some(msg) })
}

fn guest_request(msg: exec_request::Msg) -> guest::ExecRequest {
    guest::ExecRequest {
        msg: Some(to_guest(msg)),
    }
}

type ExecStream = Pin<Box<dyn Stream<Item = Result<ExecResponse, Status>> + Send>>;

#[tonic::async_trait]
impl data_server::Data for DataService {
    type ExecStream = ExecStream;

    async fn exec(
        &self,
        req: Request<Streaming<ExecRequest>>,
    ) -> Result<Response<ExecStream>, Status> {
        self.authorize(req.metadata())?;
        let mut input = req.into_inner();
        let first = input.message().await?.and_then(|m| m.msg);
        let machine_id = match &first {
            Some(exec_request::Msg::Start(s)) => s.machine_id.clone(),
            Some(exec_request::Msg::Attach(a)) => a.machine_id.clone(),
            _ => return Err(invalid("the first message must be start or attach")),
        };
        let mut first = first.expect("matched above");

        let (runtime, default_user) = self.node.running(&machine_id)?;
        if let exec_request::Msg::Start(s) = &mut first
            && s.user.is_empty()
        {
            s.user = default_user;
        }
        let channel = runtime
            .guest(&machine_id)
            .await
            .map_err(|f| Status::from(f.detail))?;
        let (to_guest_tx, to_guest_rx) = mpsc::channel(16);
        to_guest_tx.send(guest_request(first)).await.ok();
        let mut from_guest_stream = GuestClient::new(channel)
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
}
