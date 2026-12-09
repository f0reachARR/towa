//! towa-guest-agent. As `/init` from the initramfs (PID 1) it moves the root
//! onto the Image and serves the guest protocol on vsock. Run otherwise (for
//! gVisor, or by hand) it serves on the given listener only.
//!
//! Usage: towa-guest-agent [--vsock PORT | --unix PATH]

use tokio_stream::wrappers::UnixListenerStream;
use tonic::transport::Server;
use towa_guest_agent::exec::{Config, Execs};
use towa_guest_agent::init;
use towa_guest_agent::service::GuestService;

const VSOCK_PORT: u32 = 52;

enum Listen {
    Vsock(u32),
    Unix(String),
}

fn args() -> Listen {
    let a: Vec<String> = std::env::args().skip(1).collect();
    match a.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        [] => Listen::Vsock(VSOCK_PORT),
        ["--vsock", p] => Listen::Vsock(p.parse().expect("a vsock port")),
        ["--unix", p] => Listen::Unix(p.into()),
        _ => {
            eprintln!("usage: towa-guest-agent [--vsock PORT | --unix PATH]");
            std::process::exit(2);
        }
    }
}

fn main() {
    let is_init = std::process::id() == 1;
    if is_init {
        if let Err(e) = init::boot() {
            eprintln!("towa-guest-agent: boot failed: {e}");
            loop {
                std::thread::sleep(std::time::Duration::from_secs(3600));
            }
        }
        // Returns in the child; PID 1 reaps for ever.
        init::supervise();
    }
    let listen = if is_init {
        Listen::Vsock(VSOCK_PORT)
    } else {
        args()
    };
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .init();
    let rt = tokio::runtime::Runtime::new().expect("a tokio runtime");
    rt.block_on(serve(listen, is_init));
}

async fn serve(listen: Listen, is_init: bool) {
    let mut service = GuestService::new(Execs::new(Config::default()));
    if is_init {
        service = service.as_init();
    }
    let router = Server::builder().add_service(service.into_server());
    let result = match listen {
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
