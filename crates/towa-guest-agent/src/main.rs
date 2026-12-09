//! towa-guest-agent. Its role comes from its arguments:
//!
//! - no arguments: `/init` from the initramfs of a Firecracker VM (PID 1). It
//!   moves the root onto the Image and serves the guest protocol on vsock.
//! - `--sandbox-init --unix PATH`: the first process of a gVisor sandbox
//!   (PID 1). It serves on the Unix socket, which towa-node reaches through a
//!   bind mount.
//! - `--vsock PORT` or `--unix PATH`: only the server, for tests and by hand.
//!
//! As PID 1 it also reaps orphans, and Shutdown ends the machine.

use tokio_stream::wrappers::UnixListenerStream;
use tonic::transport::Server;
use towa_guest_agent::exec::{Config, Execs};
use towa_guest_agent::init::{self, Machine};
use towa_guest_agent::say;
use towa_guest_agent::service::GuestService;

const VSOCK_PORT: u32 = 52;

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

fn main() {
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
    let router = Server::builder().add_service(service.into_server());
    let result = match role.listen {
        Listen::Vsock(port) => {
            let addr = tokio_vsock::VsockAddr::new(tokio_vsock::VMADDR_CID_ANY, port);
            let listener = tokio_vsock::VsockListener::bind(addr).expect("bind vsock");
            tracing::info!(port, "listening on vsock");
            router.serve_with_incoming(listener.incoming()).await
        }
        Listen::Unix(path) => {
            let _ = std::fs::remove_file(&path);
            let listener = tokio::net::UnixListener::bind(&path).expect("bind the unix socket");
            tracing::info!(path, "listening on a unix socket");
            router
                .serve_with_incoming(UnixListenerStream::new(listener))
                .await
        }
    };
    if let Err(e) = result {
        tracing::error!(error = %e, "the server stopped");
        std::process::exit(1);
    }
}
