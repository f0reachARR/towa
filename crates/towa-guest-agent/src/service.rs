//! The guest protocol, served by towa-guest-agent.

use std::pin::Pin;

use tokio::sync::{mpsc, oneshot, watch};
use tokio_stream::Stream;
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status, Streaming};
use towa_guest_proto::v1::guest_server::{self, GuestServer};
use towa_guest_proto::v1::{
    ConfigureRequest, ConfigureResponse, ErrorDetail, ErrorKind, ExecExit, ExecRequest,
    ExecResponse, ExecStarted, HelloRequest, HelloResponse, NotifyRestoredRequest,
    NotifyRestoredResponse, Output, OutputStream, ShutdownRequest, ShutdownResponse, exec_exit,
    exec_request, exec_response,
};

use crate::exec::{self, Event, Execs, Exit};

pub struct GuestService {
    execs: Execs,
    /// PID 1 duties are ours: Shutdown powers the machine off.
    init: Option<crate::init::Machine>,
    /// Set by Shutdown: open exec streams end before processes are stopped.
    closing: watch::Sender<bool>,
}

impl GuestService {
    pub fn new(execs: Execs) -> Self {
        GuestService {
            execs,
            init: None,
            closing: watch::Sender::new(false),
        }
    }

    /// For the agent that runs as the machine's init.
    pub fn as_init(mut self, machine: crate::init::Machine) -> Self {
        self.init = Some(machine);
        self
    }

    pub fn into_server(self) -> GuestServer<Self> {
        GuestServer::new(self)
    }
}

fn invalid(message: &str) -> Status {
    ErrorDetail::new(ErrorKind::InvalidArgument, message).into()
}

fn response(ev: Event) -> ExecResponse {
    let msg = match ev {
        Event::Output {
            stream,
            offset,
            data,
        } => exec_response::Msg::Output(Output {
            stream: match stream {
                exec::Stream::Stdout => OutputStream::Stdout,
                exec::Stream::Stderr => OutputStream::Stderr,
            } as i32,
            offset,
            data,
        }),
        Event::Exit(exit) => exec_response::Msg::Exit(ExecExit {
            status: Some(match exit {
                Exit::Code(c) => exec_exit::Status::Code(c),
                Exit::Signal(s) => exec_exit::Status::Signal(s),
            }),
        }),
    };
    ExecResponse { msg: Some(msg) }
}

type ExecStream = Pin<Box<dyn Stream<Item = Result<ExecResponse, Status>> + Send>>;

#[tonic::async_trait]
impl guest_server::Guest for GuestService {
    async fn hello(&self, _req: Request<HelloRequest>) -> Result<Response<HelloResponse>, Status> {
        let boot_id = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .map(|s| s.trim().to_owned())
            .unwrap_or_default();
        Ok(Response::new(HelloResponse {
            agent_version: env!("CARGO_PKG_VERSION").into(),
            capabilities: vec!["exec".into()],
            previous_machine_id: String::new(),
            boot_id,
        }))
    }

    async fn configure(
        &self,
        _req: Request<ConfigureRequest>,
    ) -> Result<Response<ConfigureResponse>, Status> {
        Err(Status::unimplemented("configure is not implemented yet"))
    }

    async fn notify_restored(
        &self,
        _req: Request<NotifyRestoredRequest>,
    ) -> Result<Response<NotifyRestoredResponse>, Status> {
        Err(Status::unimplemented(
            "notify_restored is not implemented yet",
        ))
    }

    type ExecStream = ExecStream;

    async fn exec(
        &self,
        req: Request<Streaming<ExecRequest>>,
    ) -> Result<Response<ExecStream>, Status> {
        let mut input = req.into_inner();
        let first = input.message().await?.and_then(|m| m.msg);
        let (tx, rx) = mpsc::channel(16);
        let (exec, reader) = match first {
            Some(exec_request::Msg::Start(s)) => {
                let exec = self.execs.start(exec::Spec {
                    argv: s.argv,
                    env: s.env.into_iter().collect(),
                    cwd: s.cwd,
                    user: s.user,
                })?;
                let reader = exec.reader(0, 0)?;
                let started = ExecResponse {
                    msg: Some(exec_response::Msg::Started(ExecStarted {
                        exec_id: exec.id().to_owned(),
                    })),
                };
                tx.send(Ok(started)).await.ok();
                (exec, reader)
            }
            Some(exec_request::Msg::Attach(a)) => {
                let exec = self.execs.get(&a.exec_id).ok_or_else(|| {
                    Status::from(ErrorDetail::new(
                        ErrorKind::ExecNotFound,
                        format!("no exec {}", a.exec_id),
                    ))
                })?;
                let reader = exec.reader(a.stdout_offset, a.stderr_offset)?;
                (exec, reader)
            }
            _ => return Err(invalid("the first message must be start or attach")),
        };

        // Output ends the response; the input side follows it. The input
        // side only holds a weak sender, so a client that keeps its side open
        // does not keep the response open past the exit.
        let (done_tx, mut done_rx) = oneshot::channel::<()>();
        let weak = tx.downgrade();
        tokio::spawn(async move {
            loop {
                let msg = tokio::select! {
                    m = input.message() => m,
                    _ = &mut done_rx => return,
                };
                // The end of the input is not the end of the exec: the
                // process runs on, and stdin stays open until closed.
                let Ok(Some(msg)) = msg else { return };
                match msg.msg {
                    Some(exec_request::Msg::Stdin(data)) => exec.write_stdin(&data).await,
                    Some(exec_request::Msg::CloseStdin(_)) => exec.close_stdin().await,
                    Some(exec_request::Msg::Signal(s)) => {
                        if let Err(e) = exec.signal(s.number) {
                            if let Some(tx) = weak.upgrade() {
                                tx.send(Err(e.into())).await.ok();
                            }
                            return;
                        }
                    }
                    Some(exec_request::Msg::Start(_) | exec_request::Msg::Attach(_)) => {
                        if let Some(tx) = weak.upgrade() {
                            tx.send(Err(invalid("start or attach after the first message")))
                                .await
                                .ok();
                        }
                        return;
                    }
                    None => {}
                }
            }
        });
        let mut closing = self.closing.subscribe();
        tokio::spawn(async move {
            let _done = done_tx;
            let mut reader = reader;
            loop {
                // A reader that went away is noticed even while the exec
                // is silent.
                let ev = tokio::select! {
                    ev = reader.next() => ev,
                    _ = tx.closed() => return,
                    _ = async { closing.wait_for(|c| *c).await.map(|_| ()) } => {
                        // Not a guest error: towa-node reports it as the
                        // guest going away.
                        tx.send(Err(Status::unavailable("the machine is shutting down"))).await.ok();
                        return;
                    }
                };
                let Some(ev) = ev else { return };
                if tx.send(Ok(response(ev))).await.is_err() {
                    return;
                }
            }
        });
        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }

    async fn shutdown(
        &self,
        _req: Request<ShutdownRequest>,
    ) -> Result<Response<ShutdownResponse>, Status> {
        let Some(machine) = self.init else {
            return Err(Status::failed_precondition(
                "this agent is not the machine's init",
            ));
        };
        self.closing.send_replace(true);
        // Answer first; the connection goes with the machine.
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            crate::init::power_off(machine).await;
        });
        Ok(Response::new(ShutdownResponse {}))
    }
}
