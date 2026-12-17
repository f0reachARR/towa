//! The guest protocol, served by towa-guest-agent.

use std::pin::Pin;

use tokio::sync::{mpsc, oneshot, watch};
use tokio_stream::Stream;
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status, Streaming};
use towa_guest_proto::v1::guest_server::{self, GuestServer};
use towa_guest_proto::v1::{
    ConfigureRequest, ConfigureResponse, ErrorDetail, ErrorKind, ExecExit, ExecInfo, ExecRequest,
    ExecResponse, ExecStarted, ExecState, FileChunk, FileInfo, HelloRequest, HelloResponse,
    ListExecsRequest, ListExecsResponse, NotifyRestoredRequest, NotifyRestoredResponse, Output,
    OutputStream, PortRequest, PortResponse, ReadFileRequest, ShutdownRequest, ShutdownResponse,
    StatFileRequest, Tty, WriteFileRequest, WriteFileResponse, exec_exit, exec_request,
    exec_response, write_file_request,
};

use crate::exec::{self, Event, Execs, Exit};

pub struct GuestService {
    execs: Execs,
    /// PID 1 duties are ours: Shutdown powers the machine off.
    init: Option<crate::init::Machine>,
    /// Bumped to end the open exec streams (the processes go on): by Shutdown, before the
    /// processes are stopped, and before a checkpoint, which cannot keep connections to the host.
    cut: watch::Sender<u64>,
    /// One Hello at a time makes the machine's identity.
    identity: std::sync::Arc<tokio::sync::Mutex<()>>,
    /// Capabilities not reported in Hello (tests play an older agent with it).
    lacking: Vec<String>,
}

impl GuestService {
    pub fn new(execs: Execs) -> Self {
        GuestService {
            execs,
            init: None,
            cut: watch::Sender::new(0),
            identity: std::sync::Arc::new(tokio::sync::Mutex::new(())),
            lacking: vec![],
        }
    }

    /// Hello leaves out `capabilities`, as an agent from before them would (for tests: the
    /// requests still work if made).
    pub fn lacking(mut self, capabilities: &[String]) -> Self {
        self.lacking = capabilities.to_vec();
        self
    }

    /// Ends the open exec streams; their processes and output stay, to be attached again.
    pub fn cutter(&self) -> watch::Sender<u64> {
        self.cut.clone()
    }

    /// For the agent that runs as the machine's init.
    pub fn as_init(mut self, machine: crate::init::Machine) -> Self {
        self.init = Some(machine);
        self
    }

    pub fn into_server(self) -> GuestServer<Self> {
        GuestServer::new(self)
    }

    /// A server sharing this service, for an agent that serves more than once (around a
    /// checkpoint).
    pub fn shared_server(self: &std::sync::Arc<Self>) -> GuestServer<Self> {
        GuestServer::from_arc(self.clone())
    }
}

fn invalid(message: &str) -> Status {
    ErrorDetail::new(ErrorKind::InvalidArgument, message).into()
}

fn exit_message(exit: Exit) -> ExecExit {
    ExecExit {
        status: Some(match exit {
            Exit::Code(c) => exec_exit::Status::Code(c),
            Exit::Signal(s) => exec_exit::Status::Signal(s),
        }),
    }
}

fn exec_info(i: exec::Info) -> ExecInfo {
    ExecInfo {
        exec_id: i.id,
        argv: i.argv,
        argv_truncated: i.argv_truncated,
        tty: i.tty,
        user: i.user,
        cwd: i.cwd,
        state: if i.exit.is_some() {
            ExecState::Exited
        } else {
            ExecState::Running
        } as i32,
        exit: i.exit.map(exit_message),
        started_ms: i.started_ms,
        stdout_end: i.stdout_end,
        stderr_end: i.stderr_end,
    }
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
            data: data.into(),
        }),
        Event::Exit(exit) => exec_response::Msg::Exit(exit_message(exit)),
    };
    ExecResponse { msg: Some(msg) }
}

type ExecStream = Pin<Box<dyn Stream<Item = Result<ExecResponse, Status>> + Send>>;
type FileStream = Pin<Box<dyn Stream<Item = Result<FileChunk, Status>> + Send>>;
type PortStream = Pin<Box<dyn Stream<Item = Result<PortResponse, Status>> + Send>>;

/// A terminal size from the wire: within reason, 24x80 when unset.
fn tty_size(t: &Tty) -> exec::TtySize {
    let clamp = |v: u32, unset: u16| if v == 0 { unset } else { v.min(1000) as u16 };
    exec::TtySize {
        rows: clamp(t.rows, 24),
        cols: clamp(t.cols, 80),
    }
}

/// Configure's network, DNS, CA and files.
fn apply_settings(r: &ConfigureRequest) -> Result<(), Status> {
    let root = std::path::Path::new("/");
    let failed = |e: String| Status::failed_precondition(e);
    if let Some(n) = &r.network
        && !n.address_cidr.is_empty()
    {
        crate::egress::configure_network("eth0", &n.address_cidr, &n.gateway, n.mtu)
            .map_err(failed)?;
    }
    if let Some(d) = &r.dns
        && !d.nameservers.is_empty()
    {
        crate::egress::write_resolv(root, &d.nameservers, &d.search).map_err(failed)?;
    }
    if let Some(ca) = &r.ca
        && !ca.pem.is_empty()
    {
        crate::egress::install_ca(root, &ca.pem).map_err(failed)?;
    }
    for f in &r.files {
        if !f.path.starts_with("/run/") || f.path.contains("/../") {
            return Err(Status::invalid_argument(format!(
                "{}: files go under /run only",
                f.path
            )));
        }
        let mut w = crate::files::Writer::create(&f.path, f.mode, &f.owner)
            .map_err(|e| Status::invalid_argument(e.message))?;
        w.write(&f.content)
            .map_err(|e| Status::internal(e.message))?;
        w.finish().map_err(|e| Status::internal(e.message))?;
    }
    Ok(())
}

/// What this agent can do, for towa-node to check before asking.
pub const CAPABILITIES: &[&str] = {
    use towa_guest_proto::capability::*;
    &[
        EXEC,
        EXEC_TTY,
        EXEC_LIST,
        FILES,
        CONFIGURE,
        EGRESS,
        RESTORE,
        IDENTITY,
        PORT_CONNECT,
        HOSTNAME,
    ]
};

#[tonic::async_trait]
impl guest_server::Guest for GuestService {
    /// With a machine id the disk has not run as, the machine's identity is made first
    /// (`identity`); towa-node says Hello with the id before anything else runs in a machine,
    /// and with its hostname at every start (`hostname`).
    async fn hello(&self, req: Request<HelloRequest>) -> Result<Response<HelloResponse>, Status> {
        let HelloRequest {
            machine_id: machine,
            hostname,
            ..
        } = req.into_inner();
        let boot_id = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .map(|s| s.trim().to_owned())
            .unwrap_or_default();
        let previous = {
            // In a task of its own, which holds the lock: a Hello whose caller gives up (towa-node
            // waits a few seconds, and new SSH host keys can take longer) does not cut it short,
            // and the next Hello waits for it, then finds it done.
            let lock = self.identity.clone();
            // Only as the machine's init: an agent run by hand (tests) has no disk of its own.
            let init = self.init.is_some();
            let m = machine.clone();
            let (previous, made) = tokio::spawn(async move {
                let _one = lock.lock_owned().await;
                tokio::task::spawn_blocking(move || {
                    let root = std::path::Path::new("/");
                    let previous = crate::identity::previous(root).unwrap_or_default();
                    // The hostname first: new SSH host keys take it as their comment.
                    if init && !hostname.is_empty() {
                        let failed = crate::hostname::apply(root, &hostname, true);
                        if !failed.is_empty() {
                            crate::say!("towa-guest-agent: hostname {hostname}: {failed:?}");
                        }
                    }
                    let made = if init {
                        crate::identity::ensure(root, &m)
                    } else {
                        None
                    };
                    (previous, made)
                })
                .await
            })
            .await
            .map_err(|e| Status::internal(e.to_string()))?
            .map_err(|e| Status::internal(e.to_string()))?;
            if let Some(done) = made {
                crate::say!(
                    "towa-guest-agent: first boot of {machine} on this disk (it was {previous:?}): {done:?}"
                );
            }
            previous
        };
        Ok(Response::new(HelloResponse {
            agent_version: env!("CARGO_PKG_VERSION").into(),
            capabilities: CAPABILITIES
                .iter()
                .filter(|c| !self.lacking.iter().any(|l| l == *c))
                .map(|c| c.to_string())
                .collect(),
            previous_machine_id: previous,
            boot_id,
        }))
    }

    /// The machine's settings from towa-node: network, DNS, the egress proxy's CA, variables
    /// for later execs; with `egress_proxy`, who kanata says this machine is and its
    /// placeholders as variables. Called at every start; repeating it is harmless.
    async fn configure(
        &self,
        req: Request<ConfigureRequest>,
    ) -> Result<Response<ConfigureResponse>, Status> {
        let r = req.into_inner();
        // Disk and ioctls: off the runtime's threads.
        let r = tokio::task::spawn_blocking(move || apply_settings(&r).map(|()| r))
            .await
            .map_err(|e| Status::internal(e.to_string()))??;
        let mut env: std::collections::HashMap<String, String> = r.env.into_iter().collect();
        let mut reply = ConfigureResponse::default();
        if !r.egress_proxy.is_empty() {
            let proxy = r.egress_proxy.clone();
            let (client, placeholders) =
                tokio::task::spawn_blocking(move || crate::egress::read_proxy(&proxy))
                    .await
                    .map_err(|e| Status::internal(e.to_string()))?
                    .map_err(Status::unavailable)?;
            reply.egress_client = client;
            for (k, v) in placeholders {
                reply.egress_env.push(k.clone());
                env.entry(k).or_insert(v);
            }
            reply.egress_env.sort();
        }
        self.execs.set_extra_env(env);
        Ok(Response::new(reply))
    }

    /// After a restore: the clock is set to towa-node's (a VM's clock stood still while it was
    /// suspended). A clock that cannot be set but is already right (gVisor's is the host's) is
    /// fine.
    async fn notify_restored(
        &self,
        req: Request<NotifyRestoredRequest>,
    ) -> Result<Response<NotifyRestoredResponse>, Status> {
        let want = req.into_inner().wall_clock_unix_nanos;
        if want > 0 {
            crate::init::set_clock(want).map_err(Status::failed_precondition)?;
        }
        Ok(Response::new(NotifyRestoredResponse {}))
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
                    tty: s.tty.as_ref().map(tty_size),
                    term: s.tty.map(|t| t.term).unwrap_or_default(),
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
                // Back to a terminal: its size, and a redraw.
                if let Some(t) = &a.tty
                    && exec.is_tty()
                {
                    let (e, size) = (exec.clone(), tty_size(t));
                    tokio::spawn(async move { e.redraw(size).await });
                }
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
                    Some(exec_request::Msg::Resize(r)) => exec.resize(tty_size(&Tty {
                        rows: r.rows,
                        cols: r.cols,
                        term: String::new(),
                    })),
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
        let mut cut = self.cut.subscribe();
        tokio::spawn(async move {
            let _done = done_tx;
            let mut reader = reader;
            loop {
                // A reader that went away is noticed even while the exec
                // is silent.
                let ev = tokio::select! {
                    ev = reader.next() => ev,
                    _ = tx.closed() => return,
                    _ = cut.changed() => {
                        // Not a guest error: towa-node reports it as the
                        // guest going away.
                        tx.send(Err(Status::unavailable("the machine is shutting down or being suspended"))).await.ok();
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

    type ReadFileStream = FileStream;

    async fn read_file(
        &self,
        req: Request<ReadFileRequest>,
    ) -> Result<Response<FileStream>, Status> {
        let r = req.into_inner();
        // Errors before the first byte are the call's; open it here.
        let (path, offset) = (r.path.clone(), r.offset);
        let file = tokio::task::spawn_blocking(move || crate::files::open_read(&path, offset))
            .await
            .map_err(|e| Status::internal(e.to_string()))??;
        let (tx, rx) = mpsc::channel(4);
        tokio::task::spawn_blocking(move || {
            let res = crate::files::read_from(file, &r.path, r.length, |data| {
                tx.blocking_send(Ok(FileChunk { data: data.into() }))
                    .is_ok()
            });
            if let Err(e) = res {
                let _ = tx.blocking_send(Err(e.into()));
            }
        });
        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }

    async fn write_file(
        &self,
        req: Request<Streaming<WriteFileRequest>>,
    ) -> Result<Response<WriteFileResponse>, Status> {
        let mut input = req.into_inner();
        let Some(write_file_request::Msg::Header(h)) = input.message().await?.and_then(|m| m.msg)
        else {
            return Err(invalid("the first message must be the header"));
        };
        let stopped = |e: tokio::task::JoinError| invalid(&format!("the write stopped: {e}"));
        let (path, mode, user) = (h.path.clone(), h.mode, h.user.clone());
        let w =
            tokio::task::spawn_blocking(move || crate::files::Writer::create(&path, mode, &user))
                .await
                .map_err(stopped)??;
        // One blocking writer for the whole file, a few chunks behind: a disk write may block,
        // and the exec and PTY pumps go on. Dropping `tx` ends it; a write that failed ends it
        // early, and its error is the call's.
        let (tx, mut rx) = mpsc::channel::<bytes::Bytes>(4);
        let declared = h.size;
        let writer = tokio::task::spawn_blocking(move || {
            let mut w = w;
            while let Some(d) = rx.blocking_recv() {
                // More than the header said: stop now, not when the disk is full.
                if w.size().saturating_add(d.len() as u64) > declared {
                    return Err(ErrorDetail::new(
                        ErrorKind::InvalidArgument,
                        format!(
                            "more than the {declared} bytes declared came: the file is left as it was"
                        ),
                    ));
                }
                w.write(&d)?;
            }
            Ok::<_, ErrorDetail>(w)
        });
        while let Some(m) = input.message().await? {
            match m.msg {
                Some(write_file_request::Msg::Data(d)) => {
                    if tx.send(d).await.is_err() {
                        break;
                    }
                }
                Some(write_file_request::Msg::Header(_)) => {
                    return Err(invalid("a header after the first message"));
                }
                None => {}
            }
        }
        drop(tx);
        let w = writer.await.map_err(stopped)??;
        // The client closed its side; the file is whole only if all of it
        // came (a stream cut short may still end cleanly on this side).
        if w.size() != h.size {
            return Err(invalid(&format!(
                "{} bytes came of {}: the file is left as it was",
                w.size(),
                h.size
            )));
        }
        let size = tokio::task::spawn_blocking(move || w.finish())
            .await
            .map_err(|e| Status::internal(e.to_string()))??;
        Ok(Response::new(WriteFileResponse { size }))
    }

    async fn stat_file(&self, req: Request<StatFileRequest>) -> Result<Response<FileInfo>, Status> {
        Ok(Response::new(crate::files::stat(&req.into_inner().path)?))
    }

    async fn list_execs(
        &self,
        _req: Request<ListExecsRequest>,
    ) -> Result<Response<ListExecsResponse>, Status> {
        let execs = self.execs.list().into_iter().map(exec_info).collect();
        Ok(Response::new(ListExecsResponse { execs }))
    }

    type ConnectPortStream = PortStream;

    /// One TCP connection to a port on the guest's loopback (`crate::port`). The connection is
    /// made before the call is answered, so a refusal is the call's error.
    async fn connect_port(
        &self,
        req: Request<Streaming<PortRequest>>,
    ) -> Result<Response<PortStream>, Status> {
        let mut input = req.into_inner();
        let Some(towa_guest_proto::v1::port_request::Msg::Open(open)) =
            input.message().await?.and_then(|m| m.msg)
        else {
            return Err(invalid("the first message must be open"));
        };
        let port = crate::port::number(open.port)?;
        let stream = crate::port::connect(port).await?;
        let (tx, rx) = mpsc::channel(4);
        tokio::spawn(crate::port::relay(stream, input, tx, self.cut.subscribe()));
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
        self.cut.send_modify(|n| *n += 1);
        // Answer first; the connection goes with the machine.
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            crate::init::power_off(machine).await;
        });
        Ok(Response::new(ShutdownResponse {}))
    }
}
