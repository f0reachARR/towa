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
use tokio::process::Command;
use tonic::transport::{Channel, Endpoint, Uri};
use towa_guest_proto::v1::guest_client::GuestClient;
use towa_guest_proto::v1::{HelloRequest, ShutdownRequest};
use towa_node_proto::v1::{ErrorKind, MachineSpec, RuntimeClass};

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
}

pub struct Firecracker {
    cfg: Config,
    pool: Arc<ThinPool>,
    store: Mutex<Store>,
}

fn internal(what: impl std::fmt::Display) -> Failure {
    Failure::retry(ErrorKind::Internal, what.to_string())
}

fn store_failure(e: crate::store::StoreError) -> Failure {
    internal(format!("state store: {e}"))
}

async fn run(cmd: &str, args: &[&str]) -> Result<String> {
    let out = Command::new(cmd)
        .args(args)
        .output()
        .await
        .map_err(|e| internal(format!("{cmd}: {e}")))?;
    if !out.status.success() {
        return Err(internal(format!(
            "{cmd} {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// One call to Firecracker's API over its Unix socket. Any status outside
/// 2xx is an error carrying Firecracker's own message.
async fn api(sock: &Path, method: &str, path: &str, body: &Value) -> Result<String> {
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
    tokio::time::timeout(Duration::from_secs(10), call)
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
    pub fn new(cfg: Config, pool: Arc<ThinPool>, db: &Path) -> Result<Self> {
        let store = Store::open(db).map_err(store_failure)?;
        Ok(Firecracker {
            cfg,
            pool,
            store: Mutex::new(store),
        })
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
        if state["state"] == "Not started" {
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

    fn ensure_parent_cgroup(&self) -> Result<()> {
        let parent = Path::new("/sys/fs/cgroup").join(&self.cfg.prefix);
        std::fs::create_dir_all(&parent).map_err(|e| internal(format!("cgroup: {e}")))?;
        for (dir, what) in [
            (Path::new("/sys/fs/cgroup"), "root"),
            (parent.as_path(), "parent"),
        ] {
            std::fs::write(dir.join("cgroup.subtree_control"), "+memory +cpu")
                .map_err(|e| internal(format!("enabling controllers in the {what} cgroup: {e}")))?;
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
        let console = std::fs::File::create(self.cfg.log_dir.join(format!("{jail}.console")))
            .map_err(|e| internal(format!("console log: {e}")))?;
        let err = console
            .try_clone()
            .map_err(|e| internal(format!("console log: {e}")))?;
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

    async fn configure_and_boot(&self, sock: &Path, spec: &MachineSpec) -> Result<()> {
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
            capabilities: vec![],
            fingerprint: format!("firecracker:{}", self.cfg.firecracker.display()),
        }
    }

    async fn observe(&self, id: &str) -> Result<Observed> {
        if self.running_jail(id).await?.is_some() {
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
        let owner = thin::machine_owner(&spec.id);
        if self.pool.volume(&owner)?.is_some() {
            return Ok(());
        }
        self.pool.check_health().await?;
        let Some((image, image_sectors)) = self.pool.volume(&thin::image_owner(&spec.image_id))?
        else {
            return Err(Failure::retry(
                ErrorKind::ImageNotFound,
                format!("image {} is not on this node", spec.image_id),
            ));
        };
        let disk = spec.resources.as_ref().map_or(0, |r| r.disk_bytes);
        let sectors = thin::sectors_for(disk).max(image_sectors);
        if disk < image_sectors * 512 {
            return Err(Failure::permanent(
                ErrorKind::InvalidSpec,
                format!(
                    "disk_bytes {disk} is smaller than the image ({} bytes)",
                    image_sectors * 512
                ),
            ));
        }
        let thin_id = self.pool.make(&owner, Some(image)).await?;
        if sectors > image_sectors {
            // Grown once, here, before the tenant has written anything.
            let dev = self.pool.activate(thin_id, sectors).await?;
            let dev_s = dev.to_string_lossy().into_owned();
            let fsck = Command::new("e2fsck")
                .args(["-f", "-p", &dev_s])
                .output()
                .await
                .map_err(|e| internal(format!("e2fsck: {e}")))?;
            // 0: clean, 1: fixed.
            if fsck.status.code().is_none_or(|c| c > 1) {
                self.pool.deactivate(thin_id).await?;
                return Err(internal(format!(
                    "e2fsck of the new disk: {}",
                    String::from_utf8_lossy(&fsck.stdout).trim()
                )));
            }
            let grown = run("resize2fs", &[&dev_s]).await;
            self.pool.deactivate(thin_id).await?;
            grown?;
        }
        self.pool.complete(&owner, thin_id, sectors)
    }

    async fn start(&self, spec: &MachineSpec) -> Result<()> {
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
        let slot = self.take_slot(&spec.id)?;
        let jail = self.jail_id(slot);
        let uid = self.cfg.uid_base + slot as u32;

        let boot = async {
            self.ensure_netns(&jail).await?;
            self.ensure_parent_cgroup()?;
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
            self.configure_and_boot(&sock, spec).await?;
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
        self.kill_and_teardown(id, slot).await
    }

    async fn delete(&self, id: &str) -> Result<()> {
        if self.running_jail(id).await?.is_some() {
            return Err(internal("delete while running"));
        }
        if let Some(slot) = self.slot(id)? {
            // A half-started VM may still be there.
            self.kill_and_teardown(id, slot).await?;
        }
        self.pool.remove(&thin::machine_owner(id)).await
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
