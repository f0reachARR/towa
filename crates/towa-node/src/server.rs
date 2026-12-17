//! The gRPC face of [`Node`].

use std::pin::Pin;

use tokio_stream::wrappers::BroadcastStream;
use tokio_stream::wrappers::errors::BroadcastStreamRecvError;
use tokio_stream::{Stream, StreamExt};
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

/// Runs a call of the node that writes the store durably on a blocking thread, so that no
/// async thread waits for the disk.
async fn blocking<T: Send + 'static>(
    node: &Node,
    f: impl FnOnce(&Node) -> Result<T, ErrorDetail> + Send + 'static,
) -> Result<T, Status> {
    let node = node.clone();
    tokio::task::spawn_blocking(move || f(&node))
        .await
        .map_err(|e| Status::internal(e.to_string()))?
        .map_err(Status::from)
}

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
        let version = blocking(&self.node, move |n| n.put_egress(config)).await?;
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
        let accepted_generation = blocking(&self.node, move |n| n.put_machine(spec)).await?;
        Ok(Response::new(PutMachineResponse {
            accepted_generation,
        }))
    }

    async fn forget_machine(
        &self,
        req: Request<ForgetMachineRequest>,
    ) -> Result<Response<ForgetMachineResponse>, Status> {
        let id = req.into_inner().id;
        blocking(&self.node, move |n| n.forget_machine(&id)).await?;
        Ok(Response::new(ForgetMachineResponse {}))
    }

    async fn get_state(
        &self,
        _req: Request<GetStateRequest>,
    ) -> Result<Response<NodeState>, Status> {
        Ok(Response::new(
            blocking(&self.node, |n| n.get_state()).await?,
        ))
    }

    type WatchStream = EventStream;

    /// The events after the revision, then the live ones, read by the response itself (no task
    /// per watcher). A watcher that falls behind the live stream ends with REVISION_EXPIRED.
    async fn watch(&self, req: Request<WatchRequest>) -> Result<Response<EventStream>, Status> {
        let sub = self.node.subscribe(req.into_inner().from_revision)?;
        let last = sub.backlog.last().map_or(0, |e| e.revision);
        let backlog = tokio_stream::iter(sub.backlog).map(|ev| Ok(Event::clone(&ev)));
        let live = BroadcastStream::new(sub.live).filter_map(move |r| match r {
            Ok(ev) if ev.revision <= last => None,
            Ok(ev) => Some(Ok(Event::clone(&ev))),
            Err(BroadcastStreamRecvError::Lagged(_)) => Some(Err(ErrorDetail::new(
                ErrorKind::RevisionExpired,
                "the watcher fell behind; start again from GetState",
            )
            .into())),
        });
        // tonic ends the response at its first error: nothing goes after it.
        Ok(Response::new(Box::pin(backlog.chain(live))))
    }

    async fn start_operation(
        &self,
        req: Request<StartOperationRequest>,
    ) -> Result<Response<Operation>, Status> {
        let req = req.into_inner();
        let spec = req.spec.ok_or_else(|| missing("spec"))?;
        let op = blocking(&self.node, move |n| n.start_operation(req.id, spec)).await?;
        Ok(Response::new(op))
    }
}
