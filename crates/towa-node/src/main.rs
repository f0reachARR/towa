//! towa-node. Usage: `towa-node CONFIG.toml`
//!
//! Everything comes from the one file: no environment variables, no flags
//! that override it, no layers. See `config.example.toml`.
//!
//! Stopping towa-node (any signal, or a crash) leaves the machines running;
//! the next start adopts them.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use tokio_stream::wrappers::TcpListenerStream;
use towa_node::data::DataService;
use towa_node::node::{self, MIB, Node};
use towa_node::runtime::firecracker::{self, Firecracker};
use towa_node::runtime::gvisor::{self, Gvisor};
use towa_node::runtime::oci::Oci;
use towa_node::runtime::thin::ThinPool;
use towa_node::runtime::thin_images::ThinImages;
use towa_node::runtime::{ImageBackend, Runtime};
use towa_node::server::NodeService;
use towa_node::store::Store;
use towa_node_proto::v1::Capacity;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    /// The state store and the image work area live here.
    state_dir: PathBuf,
    /// The node protocol, for towa-api. No mTLS until there are several
    /// nodes (stage 4): a loopback address only.
    listen: SocketAddr,
    /// The data plane (exec, PTY sessions, files).
    data_listen: SocketAddr,
    /// Where clients reach the data plane, as towa-api tells them
    /// (default: http://data_listen; give it when that is 0.0.0.0).
    data_endpoint: Option<String>,
    /// towa-api's public keys for data plane tokens (`towa-api keygen`
    /// prints one). More than one while keys are changed.
    data_public_keys: Vec<String>,
    /// Host-wide names (dm devices, jails, netns, cgroup) start with this.
    prefix: String,
    capacity: CapacityConfig,
    thin: ThinConfig,
    /// The runtime classes: at least one.
    firecracker: Option<FirecrackerConfig>,
    gvisor: Option<GvisorConfig>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CapacityConfig {
    vcpus: u32,
    memory_mib: u64,
    disk_gib: u64,
    machines: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ThinConfig {
    /// The device-mapper name of the thin pool, made by the operator.
    pool: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FirecrackerConfig {
    firecracker: PathBuf,
    jailer: PathBuf,
    kernel: PathBuf,
    initramfs: PathBuf,
    chroot_base: PathBuf,
    log_dir: PathBuf,
    uid_base: u32,
    #[serde(default = "default_boot_timeout")]
    boot_timeout_secs: u64,
    #[serde(default = "default_stop_timeout")]
    stop_timeout_secs: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GvisorConfig {
    runsc: PathBuf,
    /// A static towa-guest-agent (the one in the initramfs will do).
    agent: PathBuf,
    /// Root only: runsc's state, the mounted disks, the agents' sockets.
    base_dir: PathBuf,
    log_dir: PathBuf,
    #[serde(default = "default_boot_timeout")]
    boot_timeout_secs: u64,
    #[serde(default = "default_stop_timeout")]
    stop_timeout_secs: u64,
}

fn default_boot_timeout() -> u64 {
    20
}
fn default_stop_timeout() -> u64 {
    10
}

fn fail(what: impl std::fmt::Display) -> ! {
    eprintln!("towa-node: {what}");
    std::process::exit(1);
}

/// Every exec and attach holds a connection to its guest: the soft limit on
/// open files (often 1024) goes up to the hard one.
fn raise_nofile() {
    let mut l = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit and setrlimit only read and write `l`.
    unsafe {
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut l) == 0 && l.rlim_cur < l.rlim_max {
            l.rlim_cur = l.rlim_max;
            if libc::setrlimit(libc::RLIMIT_NOFILE, &l) != 0 {
                tracing::warn!("could not raise the open file limit");
            }
        }
    }
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .init();
    raise_nofile();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [path] = &args[..] else {
        eprintln!("usage: towa-node CONFIG.toml");
        std::process::exit(2);
    };
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| fail(format!("{path}: {e}")));
    let cfg: Config = toml::from_str(&text).unwrap_or_else(|e| fail(format!("{path}: {e}")));
    // The node protocol has no authentication until mTLS (stage 4).
    if !cfg.listen.ip().is_loopback() {
        fail("listen must be a loopback address until the node protocol has mTLS");
    }
    let keys: Vec<_> = cfg
        .data_public_keys
        .iter()
        .map(|k| {
            towa_node_proto::data_token::parse_public_key(k)
                .unwrap_or_else(|| fail(format!("data_public_keys: {k:?} is not a public key")))
        })
        .collect();
    if keys.is_empty() {
        fail("data_public_keys: at least one key (towa-api keygen prints one)");
    }

    if cfg.firecracker.is_none() && cfg.gvisor.is_none() {
        fail("no runtime class: configure [firecracker], [gvisor] or both");
    }
    std::fs::create_dir_all(&cfg.state_dir)
        .unwrap_or_else(|e| fail(format!("{}: {e}", cfg.state_dir.display())));
    let db = cfg.state_dir.join("state.db");
    let store = Store::open(&db).unwrap_or_else(|e| fail(format!("{}: {e}", db.display())));
    let node_id = store.node_id().unwrap_or_else(|e| fail(e));
    let pool = Arc::new(
        ThinPool::open(&cfg.thin.pool, &cfg.prefix, &db)
            .await
            .unwrap_or_else(|f| fail(f.detail.message)),
    );
    let mut runtimes: Vec<Arc<dyn Runtime>> = vec![];
    if let Some(fc) = &cfg.firecracker {
        for d in [&fc.chroot_base, &fc.log_dir] {
            std::fs::create_dir_all(d).unwrap_or_else(|e| fail(format!("{}: {e}", d.display())));
        }
        runtimes.push(Arc::new(
            Firecracker::new(
                firecracker::Config {
                    class: "firecracker".into(),
                    firecracker: fc.firecracker.clone(),
                    jailer: fc.jailer.clone(),
                    kernel: fc.kernel.clone(),
                    initramfs: fc.initramfs.clone(),
                    chroot_base: fc.chroot_base.clone(),
                    log_dir: fc.log_dir.clone(),
                    prefix: cfg.prefix.clone(),
                    uid_base: fc.uid_base,
                    max_machines: cfg.capacity.machines as u64,
                    boot_timeout: Duration::from_secs(fc.boot_timeout_secs),
                    stop_timeout: Duration::from_secs(fc.stop_timeout_secs),
                },
                pool.clone(),
                &db,
            )
            .unwrap_or_else(|f| fail(f.detail.message)),
        ));
    }
    if let Some(gv) = &cfg.gvisor {
        runtimes.push(Arc::new(
            Gvisor::new(
                gvisor::Config {
                    class: "gvisor".into(),
                    runsc: gv.runsc.clone(),
                    agent: gv.agent.clone(),
                    base_dir: gv.base_dir.clone(),
                    log_dir: gv.log_dir.clone(),
                    prefix: cfg.prefix.clone(),
                    max_machines: cfg.capacity.machines as u64,
                    boot_timeout: Duration::from_secs(gv.boot_timeout_secs),
                    stop_timeout: Duration::from_secs(gv.stop_timeout_secs),
                },
                pool.clone(),
                &db,
            )
            .unwrap_or_else(|f| fail(f.detail.message)),
        ));
    }
    let images: Arc<dyn ImageBackend> = Arc::new(ThinImages::new(
        pool,
        Arc::new(Oci),
        cfg.state_dir.join("work"),
    ));
    let node_cfg = node::Config {
        capacity: Capacity {
            vcpus: cfg.capacity.vcpus,
            memory_bytes: cfg.capacity.memory_mib * MIB,
            disk_bytes: cfg.capacity.disk_gib * 1024 * MIB,
            machines: cfg.capacity.machines,
        },
        data_endpoint: cfg
            .data_endpoint
            .clone()
            .unwrap_or_else(|| format!("http://{}", cfg.data_listen)),
        ..node::Config::default()
    };
    let node = Node::start(store, runtimes, images, node_cfg)
        .await
        .unwrap_or_else(|e| fail(format!("{e:?}")));
    tracing::info!(%node_id, listen = %cfg.listen, data = %cfg.data_listen, "towa-node started");

    let control = tokio::net::TcpListener::bind(cfg.listen)
        .await
        .unwrap_or_else(|e| fail(format!("{}: {e}", cfg.listen)));
    let data = tokio::net::TcpListener::bind(cfg.data_listen)
        .await
        .unwrap_or_else(|e| fail(format!("{}: {e}", cfg.data_listen)));
    let control = tonic::transport::Server::builder()
        .add_service(NodeService::new(node.clone()).into_server())
        .serve_with_incoming(TcpListenerStream::new(control));
    let data = tonic::transport::Server::builder()
        .add_service(DataService::new(node.clone(), keys).into_server())
        .serve_with_incoming(TcpListenerStream::new(data));
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .unwrap_or_else(|e| fail(e));
    tokio::select! {
        r = control => if let Err(e) = r { fail(format!("node protocol: {e}")) },
        r = data => if let Err(e) = r { fail(format!("data plane: {e}")) },
        _ = term.recv() => tracing::info!("stopping; the machines keep running"),
        _ = tokio::signal::ctrl_c() => tracing::info!("stopping; the machines keep running"),
    }
    node.shutdown();
}
