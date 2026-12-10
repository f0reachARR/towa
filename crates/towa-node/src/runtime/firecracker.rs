//! Firecracker under jailer, with disks on dm-thin and towa-guest-agent in
//! the initramfs, reached over vsock (PoC items 1 and 10).
//!
//! The VMs are not towa-node's children in any lasting sense: each runs in
//! its own session and its own cgroup (made by jailer), so it outlives a
//! towa-node restart. What runs is found again from the host itself (the
//! process with the jail's id, the volume), never from towa-node's memory.
//!
//! Host-wide names come from the node's prefix and a slot number allocated
//! in the state store (kind "slot"): jail id, netns, cgroup and uid.
//!
//! Stage 1a machines have no network device: each runs in an empty netns,
//! checked at every start to hold nothing but `lo`.
//!
//! `api` is adapted from sandstorm `crates/sandstorm-core/src/node/firecracker.rs`
//! (commit f9b5a4f, Apache-2.0; see NOTICE).

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tonic::transport::{Channel, Endpoint, Uri};
use towa_guest_proto::v1::guest_client::GuestClient;
use towa_guest_proto::v1::{HelloRequest, ShutdownRequest};
use towa_node_proto::v1::{ErrorKind, MachineSpec, RuntimeClass};

use super::console;
use super::disk::{self, internal, run, store_failure};
use super::suspend::{self, Images, Marker};
use super::thin::{self, ThinPool};
use super::{Failure, Observed, Result, Runtime};
use crate::store::Store;

/// The guest agent's vsock port.
pub const AGENT_PORT: u32 = 52;
/// Memory for the VMM on top of the guest's, in the cgroup's ceiling.
const VMM_OVERHEAD_MIB: u64 = 64;
const MIB: u64 = 1024 * 1024;

#[derive(Clone, Debug)]
pub struct Config {
    /// The runtime class name this runtime reports.
    pub class: String,
    pub firecracker: PathBuf,
    pub jailer: PathBuf,
    pub kernel: PathBuf,
    /// With towa-guest-agent as `/init`.
    pub initramfs: PathBuf,
    /// jailer's chroot base. Must be on the same filesystem as the kernel and
    /// the initramfs, which are hard-linked into each jail.
    pub chroot_base: PathBuf,
    /// Consoles of the machines.
    pub log_dir: PathBuf,
    /// Host-wide names start with this; also the parent cgroup.
    pub prefix: String,
    /// Machine slot n runs as uid and gid `uid_base + n`.
    pub uid_base: u32,
    pub max_machines: u64,
    pub boot_timeout: Duration,
    pub stop_timeout: Duration,
    /// Suspended machines' images (memory and state). On the same filesystem as
    /// `chroot_base`: they are moved and hard-linked between the two.
    pub suspend_dir: PathBuf,
    /// Firecracker's `snapshot-editor`, to merge a diff snapshot into the base. Without it,
    /// every suspend writes the whole memory.
    pub snapshot_editor: Option<PathBuf>,
    /// How long writing a snapshot may take (a Full one writes all of the guest's memory).
    pub snapshot_timeout: Duration,
}

pub struct Firecracker {
    cfg: Config,
    pool: Arc<ThinPool>,
    store: Mutex<Store>,
    images: Images,
    fingerprint: String,
}

/// In a machine's image directory (see `suspend`): the base memory, the state of the last
/// snapshot, and a diff not yet merged into the base.
const MEMORY: &str = "memory";

/// Firecracker's names for its VM's states (`GET /`, `PATCH /vm`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VmState {
    NotStarted,
    Paused,
    Resumed,
}

impl VmState {
    fn as_str(self) -> &'static str {
        match self {
            VmState::NotStarted => "Not started",
            VmState::Paused => "Paused",
            VmState::Resumed => "Resumed",
        }
    }
}

/// `PUT /snapshot/create`'s kinds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SnapshotType {
    Full,
    Diff,
}

impl SnapshotType {
    fn as_str(self) -> &'static str {
        match self {
            SnapshotType::Full => "Full",
            SnapshotType::Diff => "Diff",
        }
    }
}
const VMSTATE: &str = "vmstate";
const DIFF: &str = "diff";

/// One call to Firecracker's API over its Unix socket. Any status outside
/// 2xx is an error carrying Firecracker's own message.
async fn api(sock: &Path, method: &str, path: &str, body: &Value) -> Result<String> {
    api_within(sock, method, path, body, Duration::from_secs(10)).await
}

/// `api` with its own deadline (writing a snapshot takes long).
async fn api_within(
    sock: &Path,
    method: &str,
    path: &str,
    body: &Value,
    within: Duration,
) -> Result<String> {
    let call = async {
        let mut s = UnixStream::connect(sock)
            .await
            .map_err(|e| internal(format!("connecting to {}: {e}", sock.display())))?;
        // Firecracker refuses a GET with a body.
        let (body, head) = if method == "GET" {
            (
                Vec::new(),
                format!(
                    "GET {path} HTTP/1.1\r\nHost: localhost\r\nAccept: application/json\r\n\r\n"
                ),
            )
        } else {
            let body = serde_json::to_vec(body).expect("JSON values serialize");
            let head = format!(
                "{method} {path} HTTP/1.1\r\nHost: localhost\r\nAccept: application/json\r\n\
                 Content-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                body.len()
            );
            (body, head)
        };
        let io = |e: std::io::Error| internal(format!("{method} {path}: {e}"));
        s.write_all(head.as_bytes()).await.map_err(io)?;
        s.write_all(&body).await.map_err(io)?;

        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let (head_end, want) = loop {
            let n = s.read(&mut chunk).await.map_err(io)?;
            if n == 0 {
                return Err(internal(format!(
                    "{method} {path}: the connection closed before an answer"
                )));
            }
            buf.extend_from_slice(&chunk[..n]);
            if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buf[..i]).to_string();
                let len = head
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())?
                    })
                    .unwrap_or(0);
                break (i + 4, len);
            }
        };
        while buf.len() < head_end + want {
            let n = s.read(&mut chunk).await.map_err(io)?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        let status_line =
            String::from_utf8_lossy(&buf[..buf.iter().position(|&b| b == b'\r').unwrap_or(0)])
                .to_string();
        let code: u16 = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|c| c.parse().ok())
            .ok_or_else(|| {
                internal(format!(
                    "{method} {path}: unreadable status {status_line:?}"
                ))
            })?;
        let resp = String::from_utf8_lossy(&buf[head_end..]).to_string();
        if !(200..300).contains(&code) {
            return Err(internal(format!(
                "{method} {path} -> {code}: {}",
                resp.trim()
            )));
        }
        Ok(resp)
    };
    tokio::time::timeout(within, call)
        .await
        .map_err(|_| internal(format!("{method} {path}: no answer")))?
}

/// Opens a connection to the guest's vsock port through Firecracker's
/// hybrid vsock socket.
async fn dial_vsock(uds: &Path, port: u32) -> std::io::Result<UnixStream> {
    // A guest that hangs must not hang its stop: everything has a deadline.
    tokio::time::timeout(Duration::from_secs(2), dial_vsock_inner(uds, port))
        .await
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "vsock connect timed out"))?
}

async fn dial_vsock_inner(uds: &Path, port: u32) -> std::io::Result<UnixStream> {
    let mut s = UnixStream::connect(uds).await?;
    s.write_all(format!("CONNECT {port}\n").as_bytes()).await?;
    // One byte at a time: the guest's first HTTP/2 frame may follow the
    // acknowledgement at once, and must stay in the socket.
    let mut line = Vec::new();
    loop {
        let b = s.read_u8().await?;
        if b == b'\n' {
            break;
        }
        line.push(b);
        if line.len() > 64 {
            return Err(std::io::Error::other("an overlong vsock acknowledgement"));
        }
    }
    if !line.starts_with(b"OK ") {
        return Err(std::io::Error::other(format!(
            "vsock connect refused: {}",
            String::from_utf8_lossy(&line)
        )));
    }
    Ok(s)
}

/// The pid of the jailer or Firecracker with this jail id, if one runs.
fn find_process(jail_id: &str) -> Option<i32> {
    for e in std::fs::read_dir("/proc").ok()?.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<i32>().ok()) else {
            continue;
        };
        let Ok(cmdline) = std::fs::read(e.path().join("cmdline")) else {
            continue;
        };
        let args: Vec<&[u8]> = cmdline.split(|&b| b == 0).collect();
        let Some(argv0) = args.first() else { continue };
        let name = argv0.rsplit(|&b| b == b'/').next().unwrap_or(argv0);
        if (name == b"firecracker" || name == b"jailer")
            && args
                .windows(2)
                .any(|w| w[0] == b"--id" && w[1] == jail_id.as_bytes())
        {
            return Some(pid);
        }
    }
    None
}

impl Firecracker {
    /// No host swap beyond the memory ceiling, where the kernel has swap
    /// (without it, the cgroup has no such file and the jailer would fail).
    fn no_swap(&self) -> Vec<String> {
        let parent = Path::new("/sys/fs/cgroup").join(&self.cfg.prefix);
        if parent.join("memory.swap.max").exists() {
            vec!["--cgroup".into(), "memory.swap.max=0".into()]
        } else {
            vec![]
        }
    }

    pub fn new(cfg: Config, pool: Arc<ThinPool>, db: &Path) -> Result<Self> {
        let store = Store::open(db).map_err(store_failure)?;
        // A snapshot restores with the same Firecracker, guest kernel, host kernel and CPU.
        let fingerprint = suspend::fingerprint(
            "firecracker",
            &[
                &suspend::file_hash(&cfg.firecracker)?,
                &suspend::file_hash(&cfg.kernel)?,
                &suspend::host_identity(),
            ],
        );
        let images = Images::new(cfg.suspend_dir.clone())?;
        Ok(Firecracker {
            cfg,
            pool,
            store: Mutex::new(store),
            images,
            fingerprint,
        })
    }

    fn sock(&self, jail: &str) -> PathBuf {
        self.jail_root(jail).join("run/firecracker.socket")
    }

    /// What Firecracker says of its VM (`Running`, `Paused`, `Not started`), if it answers.
    async fn vm_state(&self, jail: &str) -> Option<String> {
        let info = tokio::time::timeout(
            Duration::from_secs(2),
            api(&self.sock(jail), "GET", "/", &json!({})),
        )
        .await
        .ok()?
        .ok()?;
        let v: Value = serde_json::from_str(&info).ok()?;
        v["state"].as_str().map(str::to_owned)
    }

    /// Merges a pending diff into the base memory. The VM is gone: the base is not mapped.
    /// Redoing it after a crash writes the same pages again.
    async fn merge_diff(&self, id: &str) -> Result<()> {
        let dir = self.images.of(id);
        let Some(editor) = &self.cfg.snapshot_editor else {
            return Err(internal("a diff snapshot without snapshot-editor"));
        };
        let (memory, diff) = (dir.join(MEMORY), dir.join(DIFF));
        if diff.exists() {
            run(
                &editor.to_string_lossy(),
                &[
                    "edit-memory",
                    "rebase",
                    "--memory-path",
                    &memory.to_string_lossy(),
                    "--diff-path",
                    &diff.to_string_lossy(),
                ],
            )
            .await?;
        }
        self.images.commit(
            id,
            &Marker {
                fingerprint: self
                    .images
                    .marker(id)?
                    .map(|m| m.fingerprint)
                    .unwrap_or_default(),
                diff_pending: false,
            },
        )?;
        match std::fs::remove_file(&diff) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(internal(format!("removing {}: {e}", diff.display()))),
        }
    }

    /// Puts a paused VM back to running, after a suspend that did not finish, and drops what
    /// it left: the next suspend writes the whole memory again.
    async fn resume_abandoned(&self, id: &str, jail: &str) -> Result<()> {
        tracing::warn!(machine = %id, "resuming a VM a suspend or restore left paused");
        self.images.remove(id)?;
        api(
            &self.sock(jail),
            "PATCH",
            "/vm",
            &json!({"state": VmState::Resumed.as_str()}),
        )
        .await
        .map(|_| ())
    }

    fn jail_id(&self, slot: u64) -> String {
        format!("{}-m{slot}", self.cfg.prefix)
    }

    fn jail_root(&self, jail: &str) -> PathBuf {
        self.cfg
            .chroot_base
            .join("firecracker")
            .join(jail)
            .join("root")
    }

    fn slot(&self, id: &str) -> Result<Option<u64>> {
        self.store
            .lock()
            .unwrap()
            .allocation_of("slot", id)
            .map_err(store_failure)
    }

    fn take_slot(&self, id: &str) -> Result<u64> {
        if let Some(s) = self.slot(id)? {
            return Ok(s);
        }
        self.store
            .lock()
            .unwrap()
            .write(|tx| tx.allocate("slot", id, 1, self.cfg.max_machines))
            .map_err(store_failure)?
            .ok_or_else(|| Failure::retry(ErrorKind::NoCapacity, "no free machine slot"))
    }

    /// The running VM's jail, if one runs.
    /// The jail of a VM that runs: its process exists, and Firecracker does
    /// not say the instance has not started. A VM left half-started
    /// (towa-node died between starting jailer and InstanceStart) is not
    /// running; one whose API does not answer is, so that stopping it kills
    /// it.
    async fn running_jail(&self, id: &str) -> Result<Option<(String, i32)>> {
        let Some(slot) = self.slot(id)? else {
            return Ok(None);
        };
        let jail = self.jail_id(slot);
        let Some(pid) = find_process(&jail) else {
            return Ok(None);
        };
        let sock = self.jail_root(&jail).join("run/firecracker.socket");
        let info = tokio::time::timeout(Duration::from_secs(2), api(&sock, "GET", "/", &json!({})))
            .await
            .ok()
            .and_then(|r| r.ok());
        let Some(info) = info else {
            return Ok(Some((jail, pid)));
        };
        let state: Value = serde_json::from_str(&info).unwrap_or_default();
        if state["state"] == VmState::NotStarted.as_str() {
            Ok(None)
        } else {
            Ok(Some((jail, pid)))
        }
    }

    async fn ensure_netns(&self, jail: &str) -> Result<()> {
        if !Path::new("/var/run/netns").join(jail).exists() {
            run("ip", &["netns", "add", jail]).await?;
        }
        // Isolation, checked at every start: nothing but the loopback.
        let links = run("ip", &["-n", jail, "-o", "link", "show"]).await?;
        let others: Vec<&str> = links
            .lines()
            .filter_map(|l| l.split(':').nth(1).map(str::trim))
            .filter(|n| *n != "lo")
            .collect();
        if !others.is_empty() {
            return Err(Failure::retry(
                ErrorKind::NodeUnhealthy,
                format!("netns {jail} is not empty: {}", others.join(", ")),
            ));
        }
        Ok(())
    }

    /// The VM runs in its own empty netns, not the host's: checked on the
    /// process itself at every start, not only on the netns.
    fn check_isolated(&self, jail: &str) -> Result<()> {
        use std::os::unix::fs::MetadataExt;
        let unhealthy = |m: String| Failure::retry(ErrorKind::NodeUnhealthy, m);
        let pid = find_process(jail).ok_or_else(|| internal(format!("{jail} is gone")))?;
        let ns = |p: &Path| std::fs::metadata(p).map(|m| (m.dev(), m.ino()));
        let vm = ns(Path::new(&format!("/proc/{pid}/ns/net")))
            .map_err(|e| internal(format!("the netns of {jail}: {e}")))?;
        let want = ns(&Path::new("/var/run/netns").join(jail))
            .map_err(|e| internal(format!("netns {jail}: {e}")))?;
        let host = ns(Path::new("/proc/1/ns/net"))
            .map_err(|e| internal(format!("the host's netns: {e}")))?;
        if vm != want || vm == host {
            return Err(unhealthy(format!("{jail} does not run in its own netns")));
        }
        Ok(())
    }

    /// Puts what the VM opens inside its chroot.
    fn fill_jail(&self, root: &Path, disk: &Path, uid: u32) -> Result<()> {
        use std::os::unix::fs::{MetadataExt, chown};
        let io = |what: &str, e: std::io::Error| internal(format!("{what}: {e}"));
        std::fs::create_dir_all(root).map_err(|e| io("making the jail", e))?;
        for (src, name) in [
            (&self.cfg.kernel, "vmlinux"),
            (&self.cfg.initramfs, "initrd"),
        ] {
            let dst = root.join(name);
            if std::fs::hard_link(src, &dst).is_err() {
                std::fs::copy(src, &dst).map_err(|e| io(name, e))?;
            }
        }
        let rdev = std::fs::metadata(disk)
            .map_err(|e| io("the disk", e))?
            .rdev();
        let path = std::ffi::CString::new(root.join("disk").into_os_string().into_encoded_bytes())
            .expect("no NUL in paths");
        // SAFETY: a NUL-terminated path; mknod takes no other pointers.
        let rc = unsafe { libc::mknod(path.as_ptr(), libc::S_IFBLK | 0o600, rdev as libc::dev_t) };
        if rc != 0 {
            return Err(io("mknod the disk", std::io::Error::last_os_error()));
        }
        chown(root.join("disk"), Some(uid), Some(uid)).map_err(|e| io("chown the disk", e))?;
        Ok(())
    }

    fn spawn_jailer(&self, jail: &str, uid: u32, spec: &MachineSpec) -> Result<()> {
        let res = spec.resources.unwrap_or_default();
        let mem_mib = res.memory_bytes / MIB;
        let (console, err) = console::open(&self.cfg.log_dir, jail)?;
        use std::os::unix::process::CommandExt;
        let uid_s = uid.to_string();
        let mut child = std::process::Command::new(&self.cfg.jailer)
            .args(["--id", jail, "--exec-file"])
            .arg(&self.cfg.firecracker)
            .args(["--uid", &uid_s, "--gid", &uid_s, "--chroot-base-dir"])
            .arg(&self.cfg.chroot_base)
            .arg("--netns")
            .arg(Path::new("/var/run/netns").join(jail))
            .args(["--cgroup-version", "2", "--parent-cgroup", &self.cfg.prefix])
            .arg("--cgroup")
            .arg(format!("memory.max={}", (mem_mib + VMM_OVERHEAD_MIB) * MIB))
            .arg("--cgroup")
            .arg(format!("cpu.max={} 100000", res.vcpus.max(1) * 100_000))
            .args(self.no_swap())
            .args(["--", "--api-sock", "/run/firecracker.socket"])
            .stdin(Stdio::null())
            .stdout(console)
            .stderr(err)
            // Its own process group: signals to towa-node do not reach it.
            .process_group(0)
            .spawn()
            .map_err(|e| internal(format!("starting jailer: {e}")))?;
        // Reap it while this towa-node lives; after a restart, init does.
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(())
    }

    async fn configure_and_boot(&self, sock: &Path, spec: &MachineSpec, net: bool) -> Result<()> {
        let res = spec.resources.unwrap_or_default();
        api(
            sock,
            "PUT",
            "/boot-source",
            &json!({
                "kernel_image_path": "/vmlinux",
                "initrd_path": "/initrd",
                "boot_args": "console=ttyS0 reboot=k panic=1 pci=off rdinit=/init",
            }),
        )
        .await?;
        api(
            sock,
            "PUT",
            "/drives/vda",
            &json!({
                "drive_id": "vda",
                "path_on_host": "/disk",
                "is_root_device": false,
                "is_read_only": false,
                "io_engine": "Sync",
                "discard": true,
            }),
        )
        .await?;
        api(
            sock,
            "PUT",
            "/machine-config",
            &json!({
                "vcpu_count": res.vcpus.max(1),
                "mem_size_mib": res.memory_bytes / MIB,
                "track_dirty_pages": true,
            }),
        )
        .await?;
        api(sock, "PUT", "/entropy", &json!({})).await?;
        if net {
            api(
                sock,
                "PUT",
                "/network-interfaces/eth0",
                &json!({
                    "iface_id": "eth0",
                    "host_dev_name": super::net::TAP,
                    "guest_mac": super::net::GUEST_MAC,
                }),
            )
            .await?;
        }
        api(
            sock,
            "PUT",
            "/vsock",
            &json!({"guest_cid": 3, "uds_path": "/v.sock"}),
        )
        .await?;
        api(
            sock,
            "PUT",
            "/actions",
            &json!({"action_type": "InstanceStart"}),
        )
        .await?;
        Ok(())
    }

    async fn wait_for_agent(&self, jail: &str, machine_id: &str) -> Result<()> {
        let deadline = tokio::time::Instant::now() + self.cfg.boot_timeout;
        let mut last = String::new();
        while tokio::time::Instant::now() < deadline {
            match self.channel(jail).await {
                Ok(ch) => {
                    let mut client = GuestClient::new(ch);
                    let hello = client.hello(HelloRequest {
                        machine_id: machine_id.into(),
                    });
                    match tokio::time::timeout(Duration::from_secs(2), hello).await {
                        Ok(Ok(_)) => return Ok(()),
                        Ok(Err(e)) => last = e.to_string(),
                        Err(_) => last = "hello timed out".into(),
                    }
                }
                Err(e) => last = e.detail.message,
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Err(Failure::retry(
            ErrorKind::GuestUnreachable,
            format!("the guest agent did not answer: {last}"),
        ))
    }

    async fn channel(&self, jail: &str) -> Result<Channel> {
        let uds = self.jail_root(jail).join("v.sock");
        Endpoint::from_static("http://guest")
            .connect_with_connector(tower::service_fn(move |_: Uri| {
                let uds = uds.clone();
                async move { dial_vsock(&uds, AGENT_PORT).await.map(TokioIo::new) }
            }))
            .await
            .map_err(|e| Failure::retry(ErrorKind::GuestUnreachable, format!("{e:?}")))
    }

    /// Removes what a stopped VM leaves: jail, netns, cgroup, active disk,
    /// slot. Idempotent.
    async fn teardown(&self, id: &str, slot: u64) -> Result<()> {
        let jail = self.jail_id(slot);
        if find_process(&jail).is_some() {
            return Err(internal(format!("{jail} still runs")));
        }
        console::close(&self.cfg.log_dir, &jail).await?;
        let jail_dir = self.cfg.chroot_base.join("firecracker").join(&jail);
        if jail_dir.exists() {
            std::fs::remove_dir_all(&jail_dir)
                .map_err(|e| internal(format!("removing {}: {e}", jail_dir.display())))?;
        }
        if Path::new("/var/run/netns").join(&jail).exists() {
            run("ip", &["netns", "del", &jail]).await?;
        }
        let cg = Path::new("/sys/fs/cgroup")
            .join(&self.cfg.prefix)
            .join(&jail);
        if cg.exists() {
            std::fs::remove_dir(&cg)
                .map_err(|e| internal(format!("removing {}: {e}", cg.display())))?;
        }
        if let Some((thin_id, _)) = self.pool.volume(&thin::machine_owner(id))? {
            self.pool.deactivate(thin_id).await?;
        }
        self.store
            .lock()
            .unwrap()
            .write(|tx| tx.release("slot", slot))
            .map_err(store_failure)
    }

    async fn kill_and_teardown(&self, id: &str, slot: u64) -> Result<()> {
        let jail = self.jail_id(slot);
        if let Some(pid) = find_process(&jail) {
            // SAFETY: kill takes no pointers.
            unsafe {
                libc::kill(pid, libc::SIGKILL);
            }
            self.wait_gone(&jail, Duration::from_secs(5)).await;
        }
        self.teardown(id, slot).await
    }

    async fn wait_gone(&self, jail: &str, within: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + within;
        while tokio::time::Instant::now() < deadline {
            if find_process(jail).is_none() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        find_process(jail).is_none()
    }
}

#[async_trait]
impl Runtime for Firecracker {
    fn class(&self) -> RuntimeClass {
        RuntimeClass {
            name: self.cfg.class.clone(),
            capabilities: vec![
                crate::node::CAP_EGRESS_MANAGED.into(),
                towa_node_proto::capability::CLASS_SUSPEND.into(),
                towa_node_proto::capability::CLASS_GUEST_BLOCKS.into(),
            ],
            fingerprint: self.fingerprint.clone(),
        }
    }

    async fn observe(&self, id: &str) -> Result<Observed> {
        if self.images.marker(id)?.is_some() {
            // The image is the machine: a VM still there (a suspend that wrote the marker but
            // did not kill it, a restore that did not get as far as removing it) goes.
            if let Some(slot) = self.slot(id)? {
                self.kill_and_teardown(id, slot).await?;
            }
            if self.pool.volume(&thin::machine_owner(id))?.is_some() {
                return Ok(Observed::Suspended);
            }
            self.images.remove(id)?;
            return Ok(Observed::Absent);
        }
        if let Some((jail, _)) = self.running_jail(id).await? {
            if self.vm_state(&jail).await.as_deref() == Some(VmState::Paused.as_str()) {
                self.resume_abandoned(id, &jail).await?;
            }
            return Ok(Observed::Running);
        }
        // What a VM that died or never started leaves (jail, netns, cgroup,
        // active disk, a "Not started" Firecracker, the slot) goes before the
        // machine is called stopped: a stopped machine holds only its disk.
        if let Some(slot) = self.slot(id)? {
            self.kill_and_teardown(id, slot).await?;
        }
        if self.pool.volume(&thin::machine_owner(id))?.is_some() {
            return Ok(Observed::Stopped);
        }
        Ok(Observed::Absent)
    }

    async fn create(&self, spec: &MachineSpec) -> Result<()> {
        disk::create_machine_disk(&self.pool, spec, disk::Grow::InGuest).await
    }

    async fn start(&self, spec: &MachineSpec, net: Option<&super::Net>) -> Result<()> {
        if self.running_jail(&spec.id).await?.is_some() {
            return Ok(());
        }
        self.pool.check_health().await?;
        let Some((thin_id, sectors)) = self.pool.volume(&thin::machine_owner(&spec.id))? else {
            return Err(internal("start before create"));
        };
        let slot = self.take_slot(&spec.id)?;
        // Leftovers of a VM that died, or that never finished starting.
        self.kill_and_teardown(&spec.id, slot).await?;
        // And the base of a VM restored before: this one boots afresh.
        self.images.remove(&spec.id)?;
        let slot = self.take_slot(&spec.id)?;
        let jail = self.jail_id(slot);
        let uid = self.cfg.uid_base + slot as u32;

        let boot = async {
            self.ensure_netns(&jail).await?;
            if let Some(n) = net {
                super::net::attach_firecracker(&jail, &n.link_prefix, n.addr, uid).await?;
            }
            disk::ensure_parent_cgroup(&self.cfg.prefix)?;
            let disk = self.pool.activate(thin_id, sectors).await?;
            let root = self.jail_root(&jail);
            self.fill_jail(&root, &disk, uid)?;
            self.spawn_jailer(&jail, uid, spec)?;
            let sock = root.join("run/firecracker.socket");
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            while !sock.exists() {
                if tokio::time::Instant::now() > deadline {
                    return Err(internal("Firecracker's API socket did not appear"));
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            self.check_isolated(&jail)?;
            self.configure_and_boot(&sock, spec, net.is_some()).await?;
            self.wait_for_agent(&jail, &spec.id).await
        };
        match boot.await {
            Ok(()) => Ok(()),
            Err(e) => {
                if let Err(t) = self.kill_and_teardown(&spec.id, slot).await {
                    tracing::warn!(machine = %spec.id, error = %t.detail.message, "cleaning up a failed start");
                }
                Err(e)
            }
        }
    }

    async fn stop(&self, id: &str) -> Result<()> {
        let Some(slot) = self.slot(id)? else {
            return Ok(());
        };
        let jail = self.jail_id(slot);
        if find_process(&jail).is_some() {
            // The agent cuts its exec streams before stopping processes.
            if let Ok(ch) = self.channel(&jail).await {
                let mut client = GuestClient::new(ch);
                let shutdown = client.shutdown(ShutdownRequest {});
                let _ = tokio::time::timeout(Duration::from_secs(2), shutdown).await;
            }
            if !self.wait_gone(&jail, self.cfg.stop_timeout).await {
                tracing::warn!(machine = %id, "the guest did not power off; killing it");
            }
        }
        self.kill_and_teardown(id, slot).await?;
        // The base memory of a VM restored before (guest memory, at rest): a start boots afresh.
        self.images.remove(id)
    }

    async fn delete(&self, id: &str) -> Result<()> {
        if self.images.marker(id)?.is_none() && self.running_jail(id).await?.is_some() {
            return Err(internal("delete while running"));
        }
        if let Some(slot) = self.slot(id)? {
            // A half-started VM may still be there.
            self.kill_and_teardown(id, slot).await?;
        }
        self.images.remove(id)?;
        self.pool.remove(&thin::machine_owner(id)).await
    }

    /// Pauses the VM, writes a snapshot (the first one whole, then what changed since the VM
    /// was restored), and once the marker is written kills the VM and merges the diff. Until
    /// the marker, any failure resumes the VM: it is left running, never killed.
    async fn suspend(&self, id: &str) -> Result<()> {
        let Some((jail, _)) = self.running_jail(id).await? else {
            return Err(Failure::retry(
                ErrorKind::Internal,
                "suspend while not running",
            ));
        };
        let sock = self.sock(&jail);
        let root = self.jail_root(&jail);
        let config: Value =
            serde_json::from_str(&api(&sock, "GET", "/machine-config", &json!({})).await?)
                .map_err(|e| internal(format!("machine-config: {e}")))?;
        let memory_bytes = config["mem_size_mib"].as_u64().unwrap_or(0) * MIB;
        self.images.check_room(memory_bytes)?;
        let dir = self.images.make(id)?;
        // Diff only on top of the base this VM was restored from (a cold start removes it).
        let diff = self.cfg.snapshot_editor.is_some() && dir.join(MEMORY).exists();
        let (snap_state, snap_mem) = (root.join("snap.vmstate"), root.join("snap.mem"));
        let write = async {
            api(
                &sock,
                "PATCH",
                "/vm",
                &json!({"state": VmState::Paused.as_str()}),
            )
            .await?;
            api_within(
                &sock,
                "PUT",
                "/snapshot/create",
                &json!({
                    "snapshot_type": if diff { SnapshotType::Diff } else { SnapshotType::Full }.as_str(),
                    "snapshot_path": "/snap.vmstate",
                    "mem_file_path": "/snap.mem",
                }),
                self.cfg.snapshot_timeout,
            )
            .await?;
            let io = |e: std::io::Error| internal(format!("keeping the snapshot: {e}"));
            std::fs::rename(&snap_state, dir.join(VMSTATE)).map_err(io)?;
            std::fs::rename(&snap_mem, dir.join(if diff { DIFF } else { MEMORY })).map_err(io)?;
            self.images.commit(
                id,
                &Marker {
                    fingerprint: self.fingerprint.clone(),
                    diff_pending: diff,
                },
            )
        };
        if let Err(e) = write.await {
            let _ = std::fs::remove_file(&snap_state);
            let _ = std::fs::remove_file(&snap_mem);
            if let Err(r) = self.resume_abandoned(id, &jail).await {
                tracing::warn!(machine = %id, error = %r.detail.message, "resuming after a failed suspend");
            }
            return Err(e);
        }
        // The image is the machine now.
        if let Some(slot) = self.slot(id)? {
            self.kill_and_teardown(id, slot).await?;
        }
        if diff {
            self.merge_diff(id).await?;
        }
        Ok(())
    }

    async fn image_fingerprint(&self, id: &str) -> Result<Option<String>> {
        Ok(self.images.marker(id)?.map(|m| m.fingerprint))
    }

    /// Loads the snapshot in a new jail (paused), removes the marker, then resumes it. The base
    /// memory stays: the VM maps it for as long as it runs, and the next diff goes on top.
    async fn restore(&self, spec: &MachineSpec, net: Option<&super::Net>) -> Result<()> {
        let id = &spec.id;
        let Some(marker) = self.images.marker(id)? else {
            return Err(internal("restore without an image"));
        };
        if marker.diff_pending {
            self.merge_diff(id).await?;
        }
        self.pool.check_health().await?;
        let Some((thin_id, sectors)) = self.pool.volume(&thin::machine_owner(id))? else {
            return Err(internal("restore without a disk"));
        };
        let slot = self.take_slot(id)?;
        self.kill_and_teardown(id, slot).await?;
        let slot = self.take_slot(id)?;
        let jail = self.jail_id(slot);
        let uid = self.cfg.uid_base + slot as u32;
        let dir = self.images.of(id);

        let load = async {
            self.ensure_netns(&jail).await?;
            if let Some(n) = net {
                super::net::attach_firecracker(&jail, &n.link_prefix, n.addr, uid).await?;
            }
            disk::ensure_parent_cgroup(&self.cfg.prefix)?;
            let disk = self.pool.activate(thin_id, sectors).await?;
            let root = self.jail_root(&jail);
            self.fill_jail(&root, &disk, uid)?;
            let io = |what: &str, e: std::io::Error| internal(format!("{what}: {e}"));
            for name in [MEMORY, VMSTATE] {
                std::fs::hard_link(dir.join(name), root.join(name)).map_err(|e| io(name, e))?;
                std::os::unix::fs::chown(root.join(name), Some(uid), Some(uid))
                    .map_err(|e| io(name, e))?;
            }
            self.spawn_jailer(&jail, uid, spec)?;
            let sock = self.sock(&jail);
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            while !sock.exists() {
                if tokio::time::Instant::now() > deadline {
                    return Err(internal("Firecracker's API socket did not appear"));
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            self.check_isolated(&jail)?;
            api_within(
                &sock,
                "PUT",
                "/snapshot/load",
                &json!({
                    "snapshot_path": format!("/{VMSTATE}"),
                    "mem_backend": {"backend_type": "File", "backend_path": format!("/{MEMORY}")},
                    "track_dirty_pages": true,
                    "resume_vm": false,
                }),
                self.cfg.snapshot_timeout,
            )
            .await
            .map(|_| ())
        };
        if let Err(e) = load.await {
            if let Err(t) = self.kill_and_teardown(id, slot).await {
                tracing::warn!(machine = %id, error = %t.detail.message, "cleaning up a failed restore");
            }
            return Err(e);
        }
        // From here the disk changes: the image no longer holds.
        self.images.uncommit(id)?;
        let _ = std::fs::remove_file(dir.join(VMSTATE));
        let run = async {
            api(
                &self.sock(&jail),
                "PATCH",
                "/vm",
                &json!({"state": VmState::Resumed.as_str()}),
            )
            .await?;
            self.wait_for_agent(&jail, id).await
        };
        if let Err(e) = run.await {
            tracing::warn!(machine = %id, error = %e.detail.message, "a restored VM did not come back; it is lost");
            if let Err(t) = self.kill_and_teardown(id, slot).await {
                tracing::warn!(machine = %id, error = %t.detail.message, "cleaning up a failed restore");
            }
            self.images.remove(id)?;
            return Err(e);
        }
        Ok(())
    }

    async fn discard(&self, id: &str) -> Result<()> {
        if self.images.marker(id)?.is_some()
            && let Some(slot) = self.slot(id)?
        {
            self.kill_and_teardown(id, slot).await?;
        }
        self.images.remove(id)
    }

    async fn guest(&self, id: &str) -> Result<Channel> {
        let Some((jail, _)) = self.running_jail(id).await? else {
            return Err(Failure::retry(
                ErrorKind::GuestUnreachable,
                "the machine is not running",
            ));
        };
        self.channel(&jail).await
    }
}
