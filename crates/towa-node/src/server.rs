//! The gRPC face of [`Node`].

use std::pin::Pin;

use tokio::sync::{broadcast, mpsc};
use tokio_stream::Stream;
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status};
use towa_node_proto::v1::node_server::{self, NodeServer};
use towa_node_proto::v1::{
    ErrorDetail, ErrorKind, Event, ForgetMachineRequest, ForgetMachineResponse, GetStateRequest,
    HelloRequest, HelloResponse, NodeState, Operation, PutEgressRequest, PutEgressResponse,
    PutMachineRequest, PutMachineResponse, ReadDenialsRequest, ReadDenialsResponse,
    StartOperationRequest, WatchRequest,
};

use crate::node::Node;

pub struct NodeService {
    node: Node,
}

impl NodeService {
    pub fn new(node: Node) -> Self {
        NodeService { node }
    }

    pub fn into_server(self) -> NodeServer<Self> {
        NodeServer::new(self).max_decoding_message_size(MESSAGE_MAX)
    }
}

/// The largest message towa-api may send: an egress configuration holds every machine of the
/// node with egress (tonic's default, 4 MiB, would cap their number).
pub const MESSAGE_MAX: usize = 16 * 1024 * 1024;

fn missing(field: &str) -> Status {
    ErrorDetail::new(ErrorKind::InvalidSpec, format!("{field} is missing"))
        .with("field", field)
        .into()
}

type EventStream = Pin<Box<dyn Stream<Item = Result<Event, Status>> + Send>>;

#[tonic::async_trait]
impl node_server::Node for NodeService {
    async fn put_egress(
        &self,
        req: Request<PutEgressRequest>,
    ) -> Result<Response<PutEgressResponse>, Status> {
        let config = req.into_inner().config.ok_or_else(|| missing("config"))?;
        let version = self.node.put_egress(config)?;
        Ok(Response::new(PutEgressResponse { version }))
    }

    async fn read_denials(
        &self,
        req: Request<ReadDenialsRequest>,
    ) -> Result<Response<ReadDenialsResponse>, Status> {
        Ok(Response::new(
            self.node.read_denials(req.into_inner()).await?,
        ))
    }

    async fn hello(&self, _req: Request<HelloRequest>) -> Result<Response<HelloResponse>, Status> {
        Ok(Response::new(self.node.hello()))
    }

    async fn put_machine(
        &self,
        req: Request<PutMachineRequest>,
    ) -> Result<Response<PutMachineResponse>, Status> {
        let spec = req.into_inner().spec.ok_or_else(|| missing("spec"))?;
        let accepted_generation = self.node.put_machine(spec)?;
        Ok(Response::new(PutMachineResponse {
            accepted_generation,
        }))
    }

    async fn forget_machine(
        &self,
        req: Request<ForgetMachineRequest>,
    ) -> Result<Response<ForgetMachineResponse>, Status> {
        self.node.forget_machine(&req.into_inner().id)?;
        Ok(Response::new(ForgetMachineResponse {}))
    }

    async fn get_state(
        &self,
        _req: Request<GetStateRequest>,
    ) -> Result<Response<NodeState>, Status> {
        Ok(Response::new(self.node.get_state()?))
    }

    type WatchStream = EventStream;

    async fn watch(&self, req: Request<WatchRequest>) -> Result<Response<EventStream>, Status> {
        let sub = self.node.subscribe(req.into_inner().from_revision)?;
        let (tx, rx) = mpsc::channel(64);
        tokio::spawn(async move {
            let mut last = 0;
            for ev in sub.backlog {
                last = ev.revision;
                if tx.send(Ok(ev)).await.is_err() {
                    return;
                }
            }
            let mut live = sub.live;
            loop {
                match live.recv().await {
                    Ok(ev) if ev.revision <= last => continue,
                    Ok(ev) => {
                        last = ev.revision;
                        if tx.send(Ok(ev)).await.is_err() {
                            return;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        // The watcher fell behind: it must start again from GetState.
                        let status = ErrorDetail::new(
                            ErrorKind::RevisionExpired,
                            "the watcher fell behind; start again from GetState",
                        )
                        .into();
                        let _ = tx.send(Err(status)).await;
                        return;
                    }
                    Err(broadcast::error::RecvError::Closed) => return,
                }
            }
        });
        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }

    async fn start_operation(
        &self,
        req: Request<StartOperationRequest>,
    ) -> Result<Response<Operation>, Status> {
        let req = req.into_inner();
        let spec = req.spec.ok_or_else(|| missing("spec"))?;
        Ok(Response::new(self.node.start_operation(req.id, spec)?))
    }
}
