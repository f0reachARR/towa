//! towa-guest-agent. Its role comes from its arguments:
//!
//! - no arguments: `/init` from the initramfs of a Firecracker VM (PID 1). It
//!   moves the root onto the Image and serves the guest protocol on vsock.
//! - `--sandbox-init --unix PATH`: the first process of a gVisor sandbox
//!   (PID 1). It serves on the Unix socket, which towa-node reaches through a
//!   bind mount.
//! - `--vsock PORT` or `--unix PATH`: only the server, for tests and by hand.
//! - `--save-restore`: run by runsc inside a sandbox just before a checkpoint and just after a
//!   restore (`runsc checkpoint --save-restore-exec-argv`). gVisor cannot checkpoint a socket
//!   bound on the host, so it tells the sandbox's agent, over a socket inside the sandbox, to let
//!   go of its socket before and to serve again after (`GVISOR_SAVE_RESTORE_AUTO_EXEC_MODE`).
//!
//! As PID 1 it also reaps orphans, and Shutdown ends the machine.

use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_stream::wrappers::UnixListenerStream;
use tonic::transport::Server;
use tonic::transport::server::Router;
use towa_guest_agent::exec::{Config, Execs};
use towa_guest_agent::init::{self, Machine};
use towa_guest_agent::say;
use towa_guest_agent::service::GuestService;
use towa_guest_proto::save_restore;

const VSOCK_PORT: u32 = 52;
/// Where a sandbox's agent takes `save` and `restore`: inside the sandbox, on its own tmpfs.
const CONTROL_SOCKET: &str = "/run/towa/control.sock";
/// A sandbox's agent serves again by itself this long after `save` without `restore`: the
/// checkpoint failed and the sandbox goes on.
const SAVE_TIMEOUT: Duration = Duration::from_secs(60);
/// How long the open connections get to end before a checkpoint.
const DRAIN: Duration = Duration::from_secs(3);

enum Listen {
    Vsock(u32),
    Unix(String),
}

struct Role {
    init: Option<Machine>,
    listen: Listen,
}

fn usage() -> ! {
    say!("usage: towa-guest-agent [--sandbox-init --unix PATH | --vsock PORT | --unix PATH]");
    std::process::exit(2);
}

fn role() -> Role {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let role = match a.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        [] => Role {
            init: Some(Machine::Vm),
            listen: Listen::Vsock(VSOCK_PORT),
        },
        ["--sandbox-init", "--unix", p] => Role {
            init: Some(Machine::Sandbox),
            listen: Listen::Unix(p.into()),
        },
        ["--vsock", p] => Role {
            init: None,
            listen: Listen::Vsock(p.parse().unwrap_or_else(|_| usage())),
        },
        ["--unix", p] => Role {
            init: None,
            listen: Listen::Unix(p.into()),
        },
        _ => usage(),
    };
    if role.init.is_some() && std::process::id() != 1 {
        say!("towa-guest-agent: an init role needs PID 1");
        usage();
    }
    role
}

/// The `--save-restore` role: tells the sandbox's agent what runsc is about to do, or did.
fn save_restore() -> ! {
    let raw = std::env::var(save_restore::MODE_ENV).unwrap_or_default();
    let Some(mode) = save_restore::Mode::parse(&raw) else {
        say!("towa-guest-agent: --save-restore: unknown mode {raw:?}");
        std::process::exit(2);
    };
    let mode = mode.as_str();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a tokio runtime");
    let r: std::io::Result<String> = rt.block_on(async {
        let ask = async {
            let mut s = tokio::net::UnixStream::connect(CONTROL_SOCKET).await?;
            s.write_all(format!("{mode}\n").as_bytes()).await?;
            let mut line = String::new();
            BufReader::new(s).read_line(&mut line).await?;
            Ok(line)
        };
        tokio::time::timeout(Duration::from_secs(10), ask)
            .await
            .unwrap_or_else(|_| Err(std::io::Error::other("no answer")))
    });
    match r {
        Ok(l) if l.trim() == save_restore::OK => std::process::exit(0),
        Ok(l) => say!("towa-guest-agent: --save-restore {mode}: {}", l.trim()),
        Err(e) => say!("towa-guest-agent: --save-restore {mode}: {e}"),
    }
    std::process::exit(1);
}

fn main() {
    if std::env::args().nth(1).as_deref() == Some("--save-restore") {
        save_restore();
    }
    let role = role();
    match role.init {
        Some(Machine::Vm) => {
            if let Err(e) = init::boot() {
                say!("towa-guest-agent: boot failed: {e}");
                loop {
                    std::thread::sleep(std::time::Duration::from_secs(3600));
                }
            }
        }
        Some(Machine::Sandbox) => init::boot_sandbox(),
        None => {}
    }
    if role.init.is_some() {
        // Returns in the child; PID 1 reaps for ever.
        init::supervise();
    }
    // Write errors (a full console) are dropped, not reported on the same
    // console with a panic.
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .log_internal_errors(false)
        .init();
    let rt = tokio::runtime::Runtime::new().expect("a tokio runtime");
    rt.block_on(serve(role));
}

async fn serve(role: Role) {
    let mut service = GuestService::new(Execs::new(Config::default()));
    if let Some(machine) = role.init {
        service = service.as_init(machine);
    }
    if let (Some(Machine::Sandbox), Listen::Unix(path)) = (role.init, &role.listen) {
        serve_sandbox(Arc::new(service), path.clone()).await;
        return;
    }
    let router = Server::builder().add_service(service.into_server());
    let result = match role.listen {
        Listen::Vsock(port) => serve_vsock(router, port).await,
        Listen::Unix(path) => serve_unix(router, path).await,
    };
    if let Err(e) = result {
        tracing::error!(error = %e, "the server stopped");
        std::process::exit(1);
    }
}

async fn serve_vsock(router: Router, port: u32) -> Result<(), tonic::transport::Error> {
    let addr = tokio_vsock::VsockAddr::new(tokio_vsock::VMADDR_CID_ANY, port);
    let listener = tokio_vsock::VsockListener::bind(addr).expect("bind vsock");
    tracing::info!(port, "listening on vsock");
    router.serve_with_incoming(listener.incoming()).await
}

async fn serve_unix(router: Router, path: String) -> Result<(), tonic::transport::Error> {
    let _ = std::fs::remove_file(&path);
    let listener = tokio::net::UnixListener::bind(&path).expect("bind the unix socket");
    private(&path);
    tracing::info!(path, "listening on a unix socket");
    router
        .serve_with_incoming(UnixListenerStream::new(listener))
        .await
}

/// The socket at `path` for its owner only, whatever the umask: anyone who reaches the guest
/// protocol or the control socket acts as root in the machine.
fn private(path: &str) {
    use std::os::unix::fs::PermissionsExt;
    if let Err(e) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)) {
        tracing::error!(error = %e, path, "making the socket private");
    }
}

/// What the control socket asks of the server loop, with where to answer.
enum Control {
    Save(oneshot::Sender<()>),
    Restore(oneshot::Sender<()>),
}

/// A sandbox's server, serving until it stops.
type Serving = JoinHandle<Result<(), tonic::transport::Error>>;

/// A sandbox's server: serves on `path` until told `save`, then lets go of the socket (and of
/// every connection through it) until told `restore`, or for `SAVE_TIMEOUT`.
async fn serve_sandbox(service: Arc<GuestService>, path: String) {
    let (tx, mut rx) = mpsc::channel::<Control>(4);
    tokio::spawn(control(tx));
    loop {
        let listener = bind(&path).await;
        tracing::info!(path, "listening on a unix socket");
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let router = Server::builder().add_service(service.shared_server());
        let mut server = tokio::spawn(router.serve_with_incoming_shutdown(
            UnixListenerStream::new(listener),
            async {
                let _ = stop_rx.await;
            },
        ));
        // Serving until `save`.
        let done = until_save(&mut server, &mut rx).await;
        let_go(&service, stop_tx, server, &path).await;
        let _ = done.send(());
        // Until `restore` (or a checkpoint that failed).
        if let Ok(Some(done)) = tokio::time::timeout(SAVE_TIMEOUT, until_restore(&mut rx)).await {
            let _ = done.send(());
        }
    }
}

/// The unix socket at `path`, bound afresh.
async fn bind(path: &str) -> tokio::net::UnixListener {
    let _ = std::fs::remove_file(path);
    // Not given up on: as PID 1, the agent ending would end the machine.
    loop {
        match tokio::net::UnixListener::bind(path) {
            Ok(l) => {
                private(path);
                break l;
            }
            Err(e) => {
                tracing::error!(error = %e, path, "binding the unix socket; trying again");
                tokio::time::sleep(Duration::from_secs(1)).await;
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

/// Serves until `save`, answering a `restore` meanwhile at once; where to answer the `save`.
async fn until_save(server: &mut Serving, rx: &mut mpsc::Receiver<Control>) -> oneshot::Sender<()> {
    loop {
        tokio::select! {
            r = &mut *server => {
                tracing::error!(result = ?r, "the server stopped");
                std::process::exit(1);
            }
            c = rx.recv() => match c {
                Some(Control::Save(done)) => break done,
                Some(Control::Restore(done)) => { let _ = done.send(()); }
                None => std::process::exit(1),
            },
        }
    }
}

/// Cuts the open connections, stops the server (after `DRAIN` at most) and removes its socket.
async fn let_go(
    service: &GuestService,
    stop_tx: oneshot::Sender<()>,
    mut server: Serving,
    path: &str,
) {
    service.cutter().send_modify(|n| *n += 1);
    let _ = stop_tx.send(());
    if tokio::time::timeout(DRAIN, &mut server).await.is_err() {
        server.abort();
        let _ = server.await;
    }
    let _ = std::fs::remove_file(path);
    tracing::info!("let go of the socket for a checkpoint");
}

/// Waits for `restore`, answering a `save` meanwhile at once; where to answer it.
async fn until_restore(rx: &mut mpsc::Receiver<Control>) -> Option<oneshot::Sender<()>> {
    loop {
        match rx.recv().await {
            Some(Control::Restore(done)) => return Some(done),
            Some(Control::Save(done)) => {
                let _ = done.send(());
            }
            None => std::process::exit(1),
        }
    }
}

/// Takes `save` and `restore` on the control socket, inside the sandbox.
async fn control(tx: mpsc::Sender<Control>) {
    let _ = std::fs::remove_file(CONTROL_SOCKET);
    let listener = match tokio::net::UnixListener::bind(CONTROL_SOCKET) {
        Ok(l) => {
            private(CONTROL_SOCKET);
            l
        }
        Err(e) => {
            tracing::warn!(error = %e, "no control socket: checkpoints will fail");
            return;
        }
    };
    loop {
        let Ok((s, _)) = listener.accept().await else {
            continue;
        };
        let tx = tx.clone();
        tokio::spawn(async move {
            let (r, mut w) = s.into_split();
            let mut line = String::new();
            if BufReader::new(r).read_line(&mut line).await.is_err() {
                return;
            }
            let (done_tx, done_rx) = oneshot::channel();
            let c = match save_restore::Mode::parse(line.trim()) {
                Some(save_restore::Mode::Save) => Control::Save(done_tx),
                Some(save_restore::Mode::Restore) => Control::Restore(done_tx),
                None => {
                    let _ = w
                        .write_all(format!("unknown {:?}\n", line.trim()).as_bytes())
                        .await;
                    return;
                }
            };
            if tx.send(c).await.is_ok() && done_rx.await.is_ok() {
                let _ = w
                    .write_all(format!("{}\n", save_restore::OK).as_bytes())
                    .await;
            }
        });
    }
}
