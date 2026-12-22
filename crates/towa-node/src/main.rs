//! towa-node. Usage: `towa-node CONFIG.toml`
//!
//! Everything comes from the one file: no environment variables, no flags
//! that override it, no layers. See `config.example.toml`.
//!
//! Stopping towa-node (any signal, or a crash) leaves the machines running;
//! the next start adopts them.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use tokio_stream::wrappers::TcpListenerStream;
use towa_node::data::{DataService, serve};
use towa_node::node::{self, MIB, Node};
use towa_node::runtime::firecracker::{self, Firecracker};
use towa_node::runtime::gvisor::{self, Gvisor};
use towa_node::runtime::oci::Oci;
use towa_node::runtime::thin::ThinPool;
use towa_node::runtime::thin_images::ThinImages;
use towa_node::runtime::{ImageBackend, Runtime};
use towa_node::server::NodeService;
use towa_node::store::{SharedStore, Store};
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
    /// Machines that go out through kanata (stage 1e). Without it, they cannot.
    egress: Option<EgressConfig>,
}

/// kanata runs as a service of its own (docs/design/egress.md). Its settings must declare the
/// machines' range (`private.own = ["10.77.0.0/16"]`) and keep denials (`log.denials`).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EgressConfig {
    /// kanata's admin socket.
    kanata_socket: PathBuf,
    /// kanata's CA certificate (PEM), put in each guest's trust stores.
    kanata_ca: PathBuf,
    /// kanata and its settings: towa-node loads `kanata nft-rules` at start.
    kanata: PathBuf,
    kanata_settings: PathBuf,
    /// kanata's listening ports that the interception sends machines' traffic to (its
    /// transparent, HTTP, HTTPS and DNS listeners).
    kanata_ports: Vec<u16>,
    #[serde(default = "default_internal_host")]
    internal_host: String,
    /// The machines' host-side links are `<link_prefix><n>`: at most 11 bytes.
    #[serde(default = "default_link_prefix")]
    link_prefix: String,
}

fn default_internal_host() -> String {
    "proxy.internal".into()
}
fn default_link_prefix() -> String {
    "tw".into()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CapacityConfig {
    vcpus: u32,
    /// Running machines may have this many times `vcpus` between them (at least 1): their
    /// vCPUs then share the node's. Memory is never given out twice.
    #[serde(default = "default_vcpu_ratio")]
    vcpu_ratio: f64,
    memory_mib: u64,
    disk_gib: u64,
    machines: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ThinConfig {
    /// The device-mapper name of the thin pool, made by the operator.
    pool: String,
    /// New machines, images and suspends are refused while less than this much of the pool's
    /// data or metadata is free: a full pool stops every machine's writes.
    #[serde(default = "default_min_free_percent")]
    min_free_percent: u32,
}

fn default_vcpu_ratio() -> f64 {
    1.0
}
fn default_min_free_percent() -> u32 {
    10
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
    /// Suspended machines' images (default: `<chroot_base>/suspended`). On the same filesystem
    /// as `chroot_base`, with room for the memory of the machines suspended at once.
    suspend_dir: Option<PathBuf>,
    /// Firecracker's `snapshot-editor`: with it, a suspend after the first writes only what
    /// changed.
    snapshot_editor: Option<PathBuf>,
    #[serde(default = "default_snapshot_timeout")]
    snapshot_timeout_secs: u64,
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
    #[serde(default = "default_snapshot_timeout")]
    snapshot_timeout_secs: u64,
}

fn default_snapshot_timeout() -> u64 {
    300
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
    let cfg = read_config();
    let keys = data_keys(&cfg);

    if cfg.firecracker.is_none() && cfg.gvisor.is_none() {
        fail("no runtime class: configure [firecracker], [gvisor] or both");
    }
    std::fs::create_dir_all(&cfg.state_dir)
        .unwrap_or_else(|e| fail(format!("{}: {e}", cfg.state_dir.display())));
    let db = cfg.state_dir.join("state.db");
    // One connection for the node and its egress; the runtimes open their own.
    let store = SharedStore::new(
        Store::open(&db).unwrap_or_else(|e| fail(format!("{}: {e}", db.display()))),
    );
    let node_id = store.lock().node_id().unwrap_or_else(|e| fail(e));
    let pool = Arc::new(
        ThinPool::open(&cfg.thin.pool, &cfg.prefix, &db)
            .await
            .unwrap_or_else(|f| fail(f.detail.message)),
    );
    let mut runtimes: Vec<Arc<dyn Runtime>> = vec![];
    if let Some(fc) = &cfg.firecracker {
        runtimes.push(firecracker_runtime(&cfg, fc, &pool, &db));
    }
    if let Some(gv) = &cfg.gvisor {
        runtimes.push(gvisor_runtime(&cfg, gv, &pool, &db));
    }
    let images: Arc<dyn ImageBackend> = Arc::new(ThinImages::new(
        pool,
        Arc::new(Oci),
        cfg.state_dir.join("work"),
    ));
    let egress = match &cfg.egress {
        None => None,
        Some(e) => Some(egress_settings(&cfg, e, &store).await),
    };
    let node = Node::start(store, runtimes, images, node_config(&cfg, egress))
        .await
        .unwrap_or_else(|e| fail(format!("{e:?}")));
    tracing::info!(%node_id, listen = %cfg.listen, data = %cfg.data_listen, "towa-node started");
    serve(&cfg, &node, keys).await;
    node.shutdown();
}

/// The configuration named by the one argument.
fn read_config() -> Config {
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
    if !(1.0..=64.0).contains(&cfg.capacity.vcpu_ratio) {
        fail("capacity.vcpu_ratio: from 1 to 64");
    }
    if cfg.thin.min_free_percent > 90 {
        fail("thin.min_free_percent: from 0 to 90");
    }
    cfg
}

/// towa-api's public keys for data plane tokens: at least one.
fn data_keys(cfg: &Config) -> Vec<ed25519_dalek::VerifyingKey> {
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
    keys
}

fn firecracker_runtime(
    cfg: &Config,
    fc: &FirecrackerConfig,
    pool: &Arc<ThinPool>,
    db: &Path,
) -> Arc<dyn Runtime> {
    for d in [&fc.chroot_base, &fc.log_dir] {
        std::fs::create_dir_all(d).unwrap_or_else(|e| fail(format!("{}: {e}", d.display())));
    }
    Arc::new(
        Firecracker::new(
            firecracker::Config {
                class: firecracker::CLASS.into(),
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
                suspend_dir: fc
                    .suspend_dir
                    .clone()
                    .unwrap_or_else(|| fc.chroot_base.join("suspended")),
                snapshot_editor: fc.snapshot_editor.clone(),
                snapshot_timeout: Duration::from_secs(fc.snapshot_timeout_secs),
            },
            pool.clone(),
            db,
        )
        .unwrap_or_else(|f| fail(f.detail.message)),
    )
}

fn gvisor_runtime(
    cfg: &Config,
    gv: &GvisorConfig,
    pool: &Arc<ThinPool>,
    db: &Path,
) -> Arc<dyn Runtime> {
    Arc::new(
        Gvisor::new(
            gvisor::Config {
                class: gvisor::CLASS.into(),
                runsc: gv.runsc.clone(),
                agent: gv.agent.clone(),
                base_dir: gv.base_dir.clone(),
                log_dir: gv.log_dir.clone(),
                prefix: cfg.prefix.clone(),
                max_machines: cfg.capacity.machines as u64,
                boot_timeout: Duration::from_secs(gv.boot_timeout_secs),
                stop_timeout: Duration::from_secs(gv.stop_timeout_secs),
                snapshot_timeout: Duration::from_secs(gv.snapshot_timeout_secs),
            },
            pool.clone(),
            db,
        )
        .unwrap_or_else(|f| fail(f.detail.message)),
    )
}

/// kanata, checked to have what towa-node needs, and the host's rules for it loaded.
async fn egress_settings(
    cfg: &Config,
    e: &EgressConfig,
    store: &SharedStore,
) -> node::EgressSettings {
    if e.link_prefix.is_empty() || e.link_prefix.len() > 11 {
        fail("egress.link_prefix: 1 to 11 bytes");
    }
    let kanata: Arc<dyn towa_node::egress::Kanata> =
        Arc::new(towa_node::egress::HttpKanata::new(e.kanata_socket.clone()));
    let features = kanata
        .features()
        .await
        .unwrap_or_else(|err| fail(format!("egress: {err}")));
    let missing: Vec<_> = towa_node::egress::KANATA_FEATURES
        .iter()
        .filter(|f| !features.iter().any(|h| h == *f))
        .collect();
    if !missing.is_empty() {
        fail(format!("egress: kanata lacks {missing:?}"));
    }
    let ca_pem = std::fs::read(&e.kanata_ca)
        .unwrap_or_else(|err| fail(format!("{}: {err}", e.kanata_ca.display())));
    let tables = towa_node::runtime::net::load_host_rules(
        &e.kanata,
        &e.kanata_settings,
        &e.link_prefix,
        &e.kanata_ports,
        &format!("{}-egress", cfg.prefix),
    )
    .await
    .unwrap_or_else(|err| fail(format!("egress: {err}")));
    let egress = towa_node::egress::Egress::open(kanata, store.clone())
        .unwrap_or_else(|err| fail(format!("egress: {err}")));
    node::EgressSettings {
        egress,
        link_prefix: e.link_prefix.clone(),
        ca_pem,
        internal_host: e.internal_host.clone(),
        tables,
    }
}

/// The vCPUs running machines may have between them: what the node reports as its capacity.
fn vcpus_for_machines(c: &CapacityConfig) -> u32 {
    // 100 * 1.15 is a hair under 115 in floating point.
    (f64::from(c.vcpus) * c.vcpu_ratio + 1e-6) as u32
}

fn node_config(cfg: &Config, egress: Option<node::EgressSettings>) -> node::Config {
    node::Config {
        egress,
        capacity: Capacity {
            vcpus: vcpus_for_machines(&cfg.capacity),
            memory_bytes: cfg.capacity.memory_mib * MIB,
            disk_bytes: cfg.capacity.disk_gib * 1024 * MIB,
            machines: cfg.capacity.machines,
        },
        data_endpoint: cfg
            .data_endpoint
            .clone()
            .unwrap_or_else(|| format!("http://{}", cfg.data_listen)),
        min_free_percent: cfg.thin.min_free_percent,
        ..node::Config::default()
    }
}

/// Serves the node protocol and the data plane until either fails or towa-node is told to
/// stop.
async fn serve(cfg: &Config, node: &Node, keys: Vec<ed25519_dalek::VerifyingKey>) {
    let control = tokio::net::TcpListener::bind(cfg.listen)
        .await
        .unwrap_or_else(|e| fail(format!("{}: {e}", cfg.listen)));
    let data = tokio::net::TcpListener::bind(cfg.data_listen)
        .await
        .unwrap_or_else(|e| fail(format!("{}: {e}", cfg.data_listen)));
    let control = tonic::transport::Server::builder()
        .add_service(NodeService::new(node.clone()).into_server())
        .serve_with_incoming(TcpListenerStream::new(control));
    let data_service = DataService::new(node.clone(), keys);
    let data = serve::builder(data_service.admission())
        .add_service(data_service.into_server())
        .serve_with_incoming(serve::incoming(data, serve::MAX_CONNECTIONS));
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .unwrap_or_else(|e| fail(e));
    tokio::select! {
        r = control => if let Err(e) = r { fail(format!("node protocol: {e}")) },
        r = data => if let Err(e) = r { fail(format!("data plane: {e}")) },
        _ = term.recv() => tracing::info!("stopping; the machines keep running"),
        _ = tokio::signal::ctrl_c() => tracing::info!("stopping; the machines keep running"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ratio_multiplies_vcpus_whole() {
        let of = |vcpus, vcpu_ratio| {
            vcpus_for_machines(&CapacityConfig {
                vcpus,
                vcpu_ratio,
                memory_mib: 1,
                disk_gib: 1,
                machines: 1,
            })
        };
        assert_eq!(of(8, 1.0), 8);
        assert_eq!(of(100, 1.15), 115);
        assert_eq!(of(3, 1.5), 4);
    }
}
