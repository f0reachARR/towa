//! gVisor (runsc), with disks on dm-thin mounted on the host and
//! towa-guest-agent as the sandbox's PID 1, reached over a Unix socket
//! (PoC item 3, ADR 1 and ADR 4).
//!
//! As with Firecracker, what runs is found from the host, never from
//! towa-node's memory: a sandbox runs while its cgroup holds processes. runsc
//! itself is never asked whether a sandbox runs: it hangs on a stopped one.
//!
//! Layout under `base_dir` (root only, 0700; the mounted disks and the
//! sockets are in it, out of reach of other host users):
//!
//! - `agents/<sha256>/towa-guest-agent`: the agent, one immutable path per
//!   version, bind-mounted read-only as `/run/towa/agent`.
//! - `runsc/`: runsc's state (`--root`).
//! - `m/<sandbox>/`: `config.json`, `rootfs/` (the disk, mounted `nosuid,nodev`)
//!   and `io/` (a tiny tmpfs, bind-mounted as `/run/towa/io`, where the agent
//!   makes its socket).
//!
//! The sandbox can write in `io/`; the socket is opened without following
//! links and checked to be a socket before towa-node connects to it.
//!
//! Stage 1b sandboxes have no network (`--network=none`: only `lo`).

use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::net::UnixStream;
use tonic::transport::{Channel, Endpoint, Uri};
use towa_guest_proto::v1::guest_client::GuestClient;
use towa_guest_proto::v1::{HelloRequest, ShutdownRequest};
use towa_node_proto::v1::{ErrorKind, MachineSpec, RuntimeClass};

use super::console;
use super::disk::{self, internal, is_mounted, run, run_within, store_failure, unmount};
use super::suspend::{self, Images, Marker};
use super::thin::{self, ThinPool};
use super::{Failure, Observed, Result, Runtime};
use crate::store::Store;

/// Memory for the Sentry and the gofer on top of the guest's, in the
/// cgroup's ceiling.
const SENTRY_OVERHEAD_MIB: u64 = 64;
const MIB: u64 = 1024 * 1024;
/// runsc calls that can meet a hung sandbox.
const RUNSC_DEADLINE: Duration = Duration::from_secs(10);
const SLOT_KIND: &str = "gvisor-slot";

/// Every capability, for the sandbox's root: in gVisor they act on the
/// Sentry's kernel, not the host's (and gVisor leaves out what it lacks,
/// such as CAP_NET_RAW without `--net-raw`).
const CAPABILITIES: &[&str] = &[
    "CAP_CHOWN",
    "CAP_DAC_OVERRIDE",
    "CAP_DAC_READ_SEARCH",
    "CAP_FOWNER",
    "CAP_FSETID",
    "CAP_KILL",
    "CAP_SETGID",
    "CAP_SETUID",
    "CAP_SETPCAP",
    "CAP_LINUX_IMMUTABLE",
    "CAP_NET_BIND_SERVICE",
    "CAP_NET_BROADCAST",
    "CAP_NET_ADMIN",
    "CAP_NET_RAW",
    "CAP_IPC_LOCK",
    "CAP_IPC_OWNER",
    "CAP_SYS_MODULE",
    "CAP_SYS_RAWIO",
    "CAP_SYS_CHROOT",
    "CAP_SYS_PTRACE",
    "CAP_SYS_PACCT",
    "CAP_SYS_ADMIN",
    "CAP_SYS_BOOT",
    "CAP_SYS_NICE",
    "CAP_SYS_RESOURCE",
    "CAP_SYS_TIME",
    "CAP_SYS_TTY_CONFIG",
    "CAP_MKNOD",
    "CAP_LEASE",
    "CAP_AUDIT_WRITE",
    "CAP_AUDIT_CONTROL",
    "CAP_SETFCAP",
    "CAP_MAC_OVERRIDE",
    "CAP_MAC_ADMIN",
    "CAP_SYSLOG",
    "CAP_WAKE_ALARM",
    "CAP_BLOCK_SUSPEND",
    "CAP_AUDIT_READ",
    "CAP_PERFMON",
    "CAP_BPF",
    "CAP_CHECKPOINT_RESTORE",
];

#[derive(Clone, Debug)]
pub struct Config {
    /// The runtime class name this runtime reports.
    pub class: String,
    pub runsc: PathBuf,
    /// A static towa-guest-agent; installed under `base_dir` by its hash.
    pub agent: PathBuf,
    /// Root only; see the module's documentation.
    pub base_dir: PathBuf,
    /// Consoles of the sandboxes (the agent's log).
    pub log_dir: PathBuf,
    /// Host-wide names start with this; also the parent cgroup.
    pub prefix: String,
    pub max_machines: u64,
    pub boot_timeout: Duration,
    pub stop_timeout: Duration,
    /// How long a checkpoint or a restore may take.
    pub snapshot_timeout: Duration,
}

pub struct Gvisor {
    cfg: Config,
    pool: Arc<ThinPool>,
    store: Mutex<Store>,
    /// The installed agent.
    agent: PathBuf,
    /// Suspended machines' checkpoints, under `base_dir/suspended`.
    images: Images,
    fingerprint: String,
}

/// In a machine's image directory: runsc's checkpoint, and the agent the sandbox ran (a
/// restored sandbox runs it again, whatever agent new sandboxes get).
const IMAGE: &str = "image";
const AGENT_OF: &str = "agent";
/// Where a checkpoint is written; renamed to `IMAGE` with the marker. One found here with no
/// marker and no sandbox is a checkpoint that finished (the sandbox ends with it) before the
/// marker was written, and is taken as the image.
const IMAGE_NEW: &str = "image.new";
/// runsc runs this in the sandbox before a checkpoint and after a restore (see the agent).
const SAVE_RESTORE_ARGV: &str = "/run/towa/agent --save-restore";

/// Opens the socket without following a link the sandbox may have put in its
/// place, and connects to that very inode.
async fn dial_socket(path: &Path) -> std::io::Result<UnixStream> {
    use std::os::unix::fs::FileTypeExt;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    if !file.metadata()?.file_type().is_socket() {
        return Err(std::io::Error::other(format!(
            "{} is not a socket",
            path.display()
        )));
    }
    let via = format!("/proc/self/fd/{}", file.as_raw_fd());
    // A hung sandbox must not hang its stop.
    let s = tokio::time::timeout(Duration::from_secs(2), UnixStream::connect(via))
        .await
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "connect timed out"))??;
    drop(file);
    Ok(s)
}

/// Whether something is mounted on `path`: it is on another filesystem than
/// its parent. (Comparing with the kernel's mount table would miss a path
/// with a link or an escaped character in it.)
fn sha256_file(path: &Path) -> std::io::Result<String> {
    Ok(hex::encode(Sha256::digest(std::fs::read(path)?)))
}

impl Gvisor {
    pub fn new(cfg: Config, pool: Arc<ThinPool>, db: &Path) -> Result<Self> {
        let store = Store::open(db).map_err(store_failure)?;
        let io = |what: &str, e: std::io::Error| internal(format!("{what}: {e}"));
        for d in [&cfg.base_dir, &cfg.log_dir] {
            std::fs::create_dir_all(d).map_err(|e| io(&d.display().to_string(), e))?;
        }
        std::fs::set_permissions(&cfg.base_dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| io("base_dir", e))?;
        let mut cfg = cfg;
        cfg.base_dir = cfg.base_dir.canonicalize().map_err(|e| io("base_dir", e))?;
        for d in ["agents", "runsc", "m"] {
            std::fs::create_dir_all(cfg.base_dir.join(d)).map_err(|e| io(d, e))?;
        }
        let agent_hash = sha256_file(&cfg.agent).map_err(|e| io("the guest agent", e))?;
        // A checkpoint restores with the same runsc, host kernel and CPU.
        let fingerprint = suspend::fingerprint(
            "gvisor",
            &[&suspend::file_hash(&cfg.runsc)?, &suspend::host_identity()],
        );
        let images = Images::new(cfg.base_dir.join("suspended"))?;
        let dir = cfg.base_dir.join("agents").join(&agent_hash);
        let agent = dir.join("towa-guest-agent");
        if !agent.exists() {
            std::fs::create_dir_all(&dir).map_err(|e| io("agents", e))?;
            let tmp = dir.join(".towa-guest-agent.new");
            std::fs::copy(&cfg.agent, &tmp).map_err(|e| io("installing the guest agent", e))?;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o555))
                .map_err(|e| io("installing the guest agent", e))?;
            std::fs::rename(&tmp, &agent).map_err(|e| io("installing the guest agent", e))?;
        }
        Ok(Gvisor {
            cfg,
            pool,
            store: Mutex::new(store),
            agent,
            images,
            fingerprint,
        })
    }

    fn sandbox_id(&self, slot: u64) -> String {
        format!("{}-g{slot}", self.cfg.prefix)
    }

    fn dir(&self, sandbox: &str) -> PathBuf {
        self.cfg.base_dir.join("m").join(sandbox)
    }

    fn cgroup(&self, sandbox: &str) -> PathBuf {
        Path::new("/sys/fs/cgroup")
            .join(&self.cfg.prefix)
            .join(sandbox)
    }

    fn socket(&self, sandbox: &str) -> PathBuf {
        self.dir(sandbox).join("io/agent.sock")
    }

    fn slot(&self, id: &str) -> Result<Option<u64>> {
        self.store
            .lock()
            .unwrap()
            .allocation_of(SLOT_KIND, id)
            .map_err(store_failure)
    }

    fn take_slot(&self, id: &str) -> Result<u64> {
        if let Some(s) = self.slot(id)? {
            return Ok(s);
        }
        self.store
            .lock()
            .unwrap()
            .write(|tx| tx.allocate(SLOT_KIND, id, 1, self.cfg.max_machines))
            .map_err(store_failure)?
            .ok_or_else(|| Failure::retry(ErrorKind::NoCapacity, "no free machine slot"))
    }

    /// The processes in the sandbox's cgroup: the Sentry and the gofer. A
    /// cgroup that is not there has none; any other failure to read it is
    /// an error, never "none" (which would tear down a live sandbox).
    fn processes(&self, sandbox: &str) -> Result<Vec<i32>> {
        match std::fs::read_to_string(self.cgroup(sandbox).join("cgroup.procs")) {
            Ok(s) => Ok(s.lines().filter_map(|l| l.trim().parse().ok()).collect()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
            Err(e) => Err(internal(format!("reading {sandbox}'s processes: {e}"))),
        }
    }

    fn runsc_args<'a>(&'a self, root: &'a str, rest: &[&'a str]) -> Vec<&'a str> {
        let mut a = vec![
            "--root",
            root,
            "--overlay2=none",
            "--network=none",
            // The agent's socket, made inside, reached from the host. Not
            // "open" or "all": those let the sandbox reach host sockets.
            "--host-uds=create",
            // setuid binaries (sudo) work as on a Linux machine.
            "--allow-suid",
        ];
        a.extend_from_slice(rest);
        a
    }

    async fn runsc(&self, rest: &[&str]) -> Result<String> {
        self.runsc_within(rest, RUNSC_DEADLINE).await
    }

    async fn runsc_within(&self, rest: &[&str], within: Duration) -> Result<String> {
        let root = self.cfg.base_dir.join("runsc");
        let root = root.to_string_lossy();
        let runsc = self.cfg.runsc.to_string_lossy();
        run_within(&runsc, &self.runsc_args(&root, rest), within).await
    }

    /// The sandbox of a machine that runs: its cgroup holds processes and
    /// runsc does not call it merely created. One whose runsc does not
    /// answer runs, so that stopping it kills it.
    async fn running_sandbox(&self, id: &str) -> Result<Option<String>> {
        let Some(slot) = self.slot(id)? else {
            return Ok(None);
        };
        let sandbox = self.sandbox_id(slot);
        if self.processes(&sandbox)?.is_empty() {
            return Ok(None);
        }
        let state = self
            .runsc_within(&["state", &sandbox], Duration::from_secs(2))
            .await
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok());
        if state.is_some_and(|s| s["status"] == "created") {
            return Ok(None);
        }
        Ok(Some(sandbox))
    }

    /// Every process of the sandbox is out of the host's netns: checked at
    /// every start. With egress, a process may see the sandbox's `eth0`, and
    /// nothing else; without, nothing but the loopback.
    fn check_isolated(&self, sandbox: &str, net: bool) -> Result<()> {
        let allowed: &[&str] = if net { &["eth0"] } else { &[] };
        use std::os::unix::fs::MetadataExt;
        let ns = |p: &str| std::fs::metadata(p).map(|m| (m.dev(), m.ino()));
        let host = ns("/proc/1/ns/net").map_err(|e| internal(format!("the host's netns: {e}")))?;
        let pids = self.processes(sandbox)?;
        let unhealthy = |m: String| Failure::retry(ErrorKind::NodeUnhealthy, m);
        // Fails closed: a process whose netns cannot be read counts against
        // the sandbox unless it is gone, and at least one must be checked.
        let gone = |pid: i32| !Path::new(&format!("/proc/{pid}")).exists();
        let mut checked = 0;
        for pid in pids {
            let n = match ns(&format!("/proc/{pid}/ns/net")) {
                Ok(n) => n,
                Err(_) if gone(pid) => continue,
                Err(e) => return Err(unhealthy(format!("{sandbox}: process {pid}'s netns: {e}"))),
            };
            if n == host {
                return Err(unhealthy(format!(
                    "{sandbox}: process {pid} is in the host's netns"
                )));
            }
            // And its netns holds nothing but the loopback (and with egress,
            // the sandbox's eth0).
            let dev = match std::fs::read_to_string(format!("/proc/{pid}/net/dev")) {
                Ok(d) => d,
                Err(_) if gone(pid) => continue,
                Err(e) => {
                    return Err(unhealthy(format!(
                        "{sandbox}: process {pid}'s interfaces: {e}"
                    )));
                }
            };
            checked += 1;
            let others: Vec<&str> = dev
                .lines()
                .skip(2)
                .filter_map(|l| l.split(':').next().map(str::trim))
                .filter(|n| *n != "lo" && !allowed.contains(n))
                .collect();
            if !others.is_empty() {
                return Err(unhealthy(format!(
                    "{sandbox}: process {pid} sees interfaces: {}",
                    others.join(", ")
                )));
            }
        }
        if checked == 0 {
            return Err(internal(format!("{sandbox} is gone")));
        }
        Ok(())
    }

    fn bundle(&self, sandbox: &str, spec: &MachineSpec, net: bool, agent: &Path) -> Value {
        // With egress, the sandbox's netns made by `net::attach_gvisor`; without, a new empty
        // one.
        let netns = if net {
            json!({"type": "network", "path": format!("/var/run/netns/{}", super::net::sandbox_netns(sandbox))})
        } else {
            json!({"type": "network"})
        };
        let res = spec.resources.unwrap_or_default();
        let dir = self.dir(sandbox);
        let caps = CAPABILITIES;
        let nosuid = ["nosuid", "noexec", "nodev"];
        json!({
            "ociVersion": "1.0.0",
            "process": {
                "terminal": false,
                "user": {"uid": 0, "gid": 0},
                "args": ["/run/towa/agent", "--sandbox-init", "--unix", "/run/towa/io/agent.sock"],
                "env": ["PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"],
                "cwd": "/",
                "capabilities": {"bounding": caps, "effective": caps, "permitted": caps},
                "noNewPrivileges": false,
                "rlimits": [{"type": "RLIMIT_NOFILE", "hard": 1048576, "soft": 1048576}],
            },
            "root": {"path": dir.join("rootfs"), "readonly": false},
            "mounts": [
                {"destination": "/proc", "type": "proc", "source": "proc"},
                {"destination": "/dev", "type": "tmpfs", "source": "tmpfs",
                 "options": ["nosuid", "strictatime", "mode=755", "size=65536k"]},
                {"destination": "/dev/pts", "type": "devpts", "source": "devpts",
                 "options": ["nosuid", "noexec", "newinstance", "ptmxmode=0666", "mode=0620", "gid=5"]},
                {"destination": "/dev/shm", "type": "tmpfs", "source": "shm",
                 "options": ["nosuid", "noexec", "nodev", "mode=1777"]},
                {"destination": "/dev/mqueue", "type": "mqueue", "source": "mqueue", "options": nosuid},
                {"destination": "/sys", "type": "sysfs", "source": "sysfs", "options": nosuid},
                {"destination": "/run", "type": "tmpfs", "source": "tmpfs",
                 "options": ["nosuid", "nodev", "mode=755"]},
                {"destination": "/run/towa/agent", "type": "bind", "source": agent,
                 "options": ["rbind", "ro"]},
                {"destination": "/run/towa/io", "type": "bind", "source": dir.join("io"),
                 "options": ["rbind", "rw"]},
            ],
            "linux": {
                "namespaces": [
                    {"type": "pid"}, netns, {"type": "ipc"},
                    {"type": "uts"}, {"type": "mount"},
                ],
                "cgroupsPath": format!("/{}/{sandbox}", self.cfg.prefix),
                "resources": {
                    // The guest's memory as declared: the Sentry tells the
                    // guest this much. Its own overhead is added to the
                    // cgroup once it runs (see `spawn`).
                    "memory": {"limit": res.memory_bytes},
                    "cpu": {"quota": res.vcpus.max(1) * 100_000, "period": 100_000},
                    "pids": {"limit": 32768},
                },
            },
        })
    }

    /// Mounts the disk and writes the bundle.
    async fn prepare(
        &self,
        sandbox: &str,
        disk: &Path,
        spec: &MachineSpec,
        net: bool,
        agent: &Path,
    ) -> Result<()> {
        let io = |what: &str, e: std::io::Error| internal(format!("{what}: {e}"));
        let dir = self.dir(sandbox);
        for d in [dir.clone(), dir.join("rootfs"), dir.join("io")] {
            std::fs::create_dir_all(&d).map_err(|e| io("making the bundle", e))?;
            std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700))
                .map_err(|e| io("making the bundle", e))?;
        }
        // The socket's directory, writable from the sandbox: a tiny tmpfs, so
        // the sandbox cannot fill the host's disk through it.
        let io_dir = dir.join("io");
        if !is_mounted(&io_dir) {
            run(
                "mount",
                &[
                    "-t",
                    "tmpfs",
                    "-o",
                    "size=64k,nr_inodes=16,mode=700,nosuid,nodev,noexec",
                    "towa-io",
                    &io_dir.to_string_lossy(),
                ],
            )
            .await?;
        }
        let rootfs = dir.join("rootfs");
        if !is_mounted(&rootfs) {
            run(
                "mount",
                &[
                    "-t",
                    "ext4",
                    "-o",
                    "nosuid,nodev,discard",
                    &disk.to_string_lossy(),
                    &rootfs.to_string_lossy(),
                ],
            )
            .await?;
        }
        let config =
            serde_json::to_vec_pretty(&self.bundle(sandbox, spec, net, agent)).expect("JSON");
        std::fs::write(dir.join("config.json"), config).map_err(|e| io("config.json", e))
    }

    /// Runs the sandbox, or with `image` restores it from a checkpoint.
    async fn spawn(
        &self,
        sandbox: &str,
        spec: &MachineSpec,
        net: bool,
        image: Option<&Path>,
    ) -> Result<()> {
        use std::os::unix::process::CommandExt;
        let (console, err) = console::open(&self.cfg.log_dir, sandbox)?;
        let root = self.cfg.base_dir.join("runsc");
        let root = root.to_string_lossy();
        let bundle = self.dir(sandbox);
        let bundle = bundle.to_string_lossy();
        let image = image.map(|p| p.to_string_lossy().into_owned());
        let mut args = match &image {
            None => self.runsc_args(&root, &["run", "--detach", "--bundle", &bundle, sandbox]),
            Some(i) => self.runsc_args(
                &root,
                &[
                    "restore",
                    "--detach",
                    "--bundle",
                    &bundle,
                    "--image-path",
                    i,
                    sandbox,
                ],
            ),
        };
        if net {
            // The sandbox's own network stack on the netns's eth0.
            for a in args.iter_mut() {
                if *a == "--network=none" {
                    *a = "--network=sandbox";
                }
            }
        }
        let mut cmd = std::process::Command::new(&self.cfg.runsc);
        cmd.args(&args)
            .stdin(Stdio::null())
            // The sandbox keeps these: the agent's log.
            .stdout(console)
            .stderr(err)
            // Its own process group: signals to towa-node do not reach it.
            .process_group(0);
        let mut child = tokio::process::Command::from(cmd)
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| internal(format!("starting runsc: {e}")))?;
        let within = if image.is_some() {
            self.cfg.snapshot_timeout
        } else {
            Duration::from_secs(30)
        };
        let status = tokio::time::timeout(within, child.wait())
            .await
            .map_err(|_| internal("runsc did not return"))?
            .map_err(|e| internal(format!("runsc: {e}")))?;
        if !status.success() {
            return Err(internal(format!(
                "runsc {}: {status} (see {sandbox}.console)",
                if image.is_some() { "restore" } else { "run" }
            )));
        }
        // Room for the Sentry and the gofer above the guest's memory, which
        // the Sentry has read from the limit at its start.
        let res = spec.resources.unwrap_or_default();
        std::fs::write(
            self.cgroup(sandbox).join("memory.max"),
            (res.memory_bytes + SENTRY_OVERHEAD_MIB * MIB).to_string(),
        )
        .map_err(|e| internal(format!("raising {sandbox}'s memory ceiling: {e}")))?;
        // No host swap beyond the ceiling (a kernel without swap has no
        // such file, and nothing to limit).
        match std::fs::write(self.cgroup(sandbox).join("memory.swap.max"), "0") {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(internal(format!("limiting {sandbox}'s swap: {e}")));
            }
            _ => {}
        }
        Ok(())
    }

    async fn wait_for_agent(&self, sandbox: &str, machine_id: &str) -> Result<()> {
        let deadline = tokio::time::Instant::now() + self.cfg.boot_timeout;
        let mut last = String::new();
        while tokio::time::Instant::now() < deadline {
            match self.channel(sandbox).await {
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
            if self.processes(sandbox).is_ok_and(|p| p.is_empty()) {
                return Err(Failure::retry(
                    ErrorKind::GuestUnreachable,
                    format!("the sandbox ended while starting (see {sandbox}.console)"),
                ));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Err(Failure::retry(
            ErrorKind::GuestUnreachable,
            format!("the guest agent did not answer: {last}"),
        ))
    }

    async fn channel(&self, sandbox: &str) -> Result<Channel> {
        let sock = self.socket(sandbox);
        Endpoint::from_static("http://guest")
            .connect_with_connector(tower::service_fn(move |_: Uri| {
                let sock = sock.clone();
                async move { dial_socket(&sock).await.map(TokioIo::new) }
            }))
            .await
            .map_err(|e| Failure::retry(ErrorKind::GuestUnreachable, format!("{e:?}")))
    }

    async fn wait_empty(&self, sandbox: &str, within: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + within;
        while tokio::time::Instant::now() < deadline {
            if self.processes(sandbox).is_ok_and(|p| p.is_empty()) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        self.processes(sandbox).is_ok_and(|p| p.is_empty())
    }

    /// Kills whatever the sandbox has left and removes the rest: runsc's
    /// state, the mount, the bundle, the active disk, the slot. Idempotent.
    async fn kill_and_teardown(&self, id: &str, slot: u64) -> Result<()> {
        let sandbox = self.sandbox_id(slot);
        let cg = self.cgroup(&sandbox);
        if !self.processes(&sandbox)?.is_empty() {
            // Works on a stopped (SIGSTOP) sandbox too, where runsc hangs.
            std::fs::write(cg.join("cgroup.kill"), "1")
                .map_err(|e| internal(format!("killing {sandbox}: {e}")))?;
            if !self.wait_empty(&sandbox, Duration::from_secs(5)).await {
                return Err(internal(format!("{sandbox} survived cgroup.kill")));
            }
        }
        // Idempotent: runsc answers 0 for a sandbox it does not know.
        self.runsc(&["delete", "--force", &sandbox]).await?;
        console::close(&self.cfg.log_dir, &sandbox).await?;
        let dir = self.dir(&sandbox);
        unmount(&dir.join("io")).await?;
        unmount(&dir.join("rootfs")).await?;
        // Not recursively: if a mount were still there, removing would go
        // into the tenant's disk. A directory that is not empty stops it.
        let rm = |p: PathBuf, file: bool| {
            let r = if file {
                std::fs::remove_file(&p)
            } else {
                std::fs::remove_dir(&p)
            };
            match r {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(internal(format!("removing {}: {e}", p.display()))),
            }
        };
        rm(dir.join("config.json"), true)?;
        rm(dir.join("io"), false)?;
        rm(dir.join("rootfs"), false)?;
        rm(dir.clone(), false)?;
        super::net::detach(&sandbox).await?;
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
            .write(|tx| tx.release(SLOT_KIND, slot))
            .map_err(store_failure)
    }
}

impl Gvisor {
    /// A finished checkpoint (`IMAGE_NEW` with runsc's state file) becomes the machine's image:
    /// renamed and committed. Whether there was one.
    fn adopt_checkpoint(&self, id: &str) -> Result<bool> {
        let dir = self.images.of(id);
        if !dir.join(IMAGE_NEW).join("checkpoint.img").exists() {
            return Ok(false);
        }
        let _ = std::fs::remove_dir_all(dir.join(IMAGE));
        std::fs::rename(dir.join(IMAGE_NEW), dir.join(IMAGE))
            .map_err(|e| internal(format!("keeping the checkpoint: {e}")))?;
        self.images.commit(
            id,
            &Marker {
                fingerprint: self.fingerprint.clone(),
                diff_pending: false,
            },
        )?;
        Ok(true)
    }
}

#[async_trait]
impl Runtime for Gvisor {
    fn guest_sets_network(&self) -> bool {
        false
    }

    fn class(&self) -> RuntimeClass {
        RuntimeClass {
            name: self.cfg.class.clone(),
            capabilities: vec![
                crate::node::CAP_EGRESS_MANAGED.into(),
                towa_node_proto::capability::CLASS_SUSPEND.into(),
            ],
            fingerprint: self.fingerprint.clone(),
        }
    }

    async fn observe(&self, id: &str) -> Result<Observed> {
        if self.images.marker(id)?.is_none() && self.running_sandbox(id).await?.is_none() {
            self.adopt_checkpoint(id)?;
        }
        if self.images.marker(id)?.is_some() {
            if let Some(slot) = self.slot(id)? {
                self.kill_and_teardown(id, slot).await?;
            }
            if self.pool.volume(&thin::machine_owner(id))?.is_some() {
                return Ok(Observed::Suspended);
            }
            self.images.remove(id)?;
            return Ok(Observed::Absent);
        }
        if self.running_sandbox(id).await?.is_some() {
            return Ok(Observed::Running);
        }
        // An image whose marker is gone was restored from, or never finished.
        self.images.remove(id)?;
        // What a sandbox that ended or never started leaves goes before the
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
        disk::create_machine_disk(&self.pool, spec, disk::Grow::OnHost).await
    }

    async fn start(&self, spec: &MachineSpec, net: Option<&super::Net>) -> Result<()> {
        if self.running_sandbox(&spec.id).await?.is_some() {
            return Ok(());
        }
        self.pool.check_health().await?;
        let Some((thin_id, sectors)) = self.pool.volume(&thin::machine_owner(&spec.id))? else {
            return Err(internal("start before create"));
        };
        let slot = self.take_slot(&spec.id)?;
        // Leftovers of a sandbox that ended, or that never finished starting.
        self.kill_and_teardown(&spec.id, slot).await?;
        let slot = self.take_slot(&spec.id)?;
        let sandbox = self.sandbox_id(slot);

        let boot = async {
            disk::ensure_parent_cgroup(&self.cfg.prefix)?;
            if let Some(n) = net {
                super::net::attach_gvisor(&sandbox, &n.link_prefix, n.addr).await?;
            }
            let disk = self.pool.activate(thin_id, sectors).await?;
            self.prepare(&sandbox, &disk, spec, net.is_some(), &self.agent)
                .await?;
            self.spawn(&sandbox, spec, net.is_some(), None).await?;
            self.check_isolated(&sandbox, net.is_some())?;
            self.wait_for_agent(&sandbox, &spec.id).await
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
        let sandbox = self.sandbox_id(slot);
        if !self.processes(&sandbox)?.is_empty() {
            // The agent cuts its exec streams before stopping processes.
            if let Ok(ch) = self.channel(&sandbox).await {
                let mut client = GuestClient::new(ch);
                let shutdown = client.shutdown(ShutdownRequest {});
                let _ = tokio::time::timeout(Duration::from_secs(2), shutdown).await;
            }
            if !self.wait_empty(&sandbox, self.cfg.stop_timeout).await {
                tracing::warn!(machine = %id, "the sandbox did not end; killing it");
            }
        }
        self.kill_and_teardown(id, slot).await
    }

    async fn delete(&self, id: &str) -> Result<()> {
        if self.images.marker(id)?.is_none() && self.running_sandbox(id).await?.is_some() {
            return Err(internal("delete while running"));
        }
        if let Some(slot) = self.slot(id)? {
            self.kill_and_teardown(id, slot).await?;
        }
        self.images.remove(id)?;
        self.pool.remove(&thin::machine_owner(id)).await
    }

    /// Checkpoints the sandbox (which then ends) through the agent's save/restore hook, writes
    /// the marker and removes what is left. A failed checkpoint leaves the sandbox running; its
    /// agent is told to serve again.
    async fn suspend(&self, id: &str) -> Result<()> {
        let Some(sandbox) = self.running_sandbox(id).await? else {
            return Err(Failure::retry(
                ErrorKind::Internal,
                "suspend while not running",
            ));
        };
        let limit = std::fs::read_to_string(self.cgroup(&sandbox).join("memory.max"))
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0);
        self.images.check_room(limit)?;
        let dir = self.images.make(id)?;
        let image = dir.join(IMAGE_NEW);
        let _ = std::fs::remove_dir_all(dir.join(IMAGE));
        let _ = std::fs::remove_dir_all(&image);
        std::fs::create_dir(&image).map_err(|e| internal(format!("{}: {e}", image.display())))?;
        // The agent this sandbox runs, from its bundle.
        let agent = std::fs::read(self.dir(&sandbox).join("config.json"))
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .and_then(|c| {
                c["mounts"].as_array()?.iter().find_map(|m| {
                    (m["destination"] == "/run/towa/agent")
                        .then(|| m["source"].as_str().map(str::to_owned))?
                })
            })
            .unwrap_or_else(|| self.agent.to_string_lossy().into_owned());
        std::fs::write(dir.join(AGENT_OF), &agent)
            .map_err(|e| internal(format!("keeping the agent's path: {e}")))?;
        let image_s = image.to_string_lossy();
        let checkpoint = self
            .runsc_within(
                &[
                    "checkpoint",
                    "--image-path",
                    &image_s,
                    "--save-restore-exec-argv",
                    SAVE_RESTORE_ARGV,
                    &sandbox,
                ],
                self.cfg.snapshot_timeout,
            )
            .await;
        if let Err(e) = checkpoint {
            if self.processes(&sandbox)?.is_empty() {
                // It ended all the same: what it wrote is all there is of it.
                tracing::warn!(machine = %id, error = %e.detail.message, "a checkpoint failed and the sandbox ended; keeping what it wrote");
                if !self.adopt_checkpoint(id)? {
                    return Err(e);
                }
            } else {
                let _ = self.images.remove(id);
                // Serving again at once, not after the agent's own timeout.
                let env = format!(
                    "{}={}",
                    towa_guest_proto::save_restore::MODE_ENV,
                    towa_guest_proto::save_restore::Mode::Restore.as_str()
                );
                let back = self
                    .runsc(&[
                        "exec",
                        "--env",
                        &env,
                        &sandbox,
                        "/run/towa/agent",
                        "--save-restore",
                    ])
                    .await;
                if let Err(b) = back {
                    tracing::warn!(machine = %id, error = %b.detail.message, "telling the agent to serve again");
                }
                return Err(e);
            }
        } else {
            self.adopt_checkpoint(id)?;
        }
        if let Some(slot) = self.slot(id)? {
            self.kill_and_teardown(id, slot).await?;
        }
        Ok(())
    }

    async fn image_fingerprint(&self, id: &str) -> Result<Option<String>> {
        Ok(self.images.marker(id)?.map(|m| m.fingerprint))
    }

    async fn restore(&self, spec: &MachineSpec, net: Option<&super::Net>) -> Result<()> {
        let id = &spec.id;
        if self.images.marker(id)?.is_none() {
            return Err(internal("restore without an image"));
        }
        self.pool.check_health().await?;
        let Some((thin_id, sectors)) = self.pool.volume(&thin::machine_owner(id))? else {
            return Err(internal("restore without a disk"));
        };
        let slot = self.take_slot(id)?;
        self.kill_and_teardown(id, slot).await?;
        let slot = self.take_slot(id)?;
        let sandbox = self.sandbox_id(slot);
        let dir = self.images.of(id);
        let agent = std::fs::read_to_string(dir.join(AGENT_OF))
            .map(PathBuf::from)
            .unwrap_or_else(|_| self.agent.clone());
        let prepare = async {
            disk::ensure_parent_cgroup(&self.cfg.prefix)?;
            if let Some(n) = net {
                super::net::attach_gvisor(&sandbox, &n.link_prefix, n.addr).await?;
            }
            let disk = self.pool.activate(thin_id, sectors).await?;
            self.prepare(&sandbox, &disk, spec, net.is_some(), &agent)
                .await
        };
        if let Err(e) = prepare.await {
            if let Err(t) = self.kill_and_teardown(id, slot).await {
                tracing::warn!(machine = %id, error = %t.detail.message, "cleaning up a failed restore");
            }
            return Err(e);
        }
        // The sandbox writes its disk from the moment it runs: from here the image no longer
        // holds, whatever happens.
        self.images.uncommit(id)?;
        let run = async {
            self.spawn(&sandbox, spec, net.is_some(), Some(&dir.join(IMAGE)))
                .await?;
            self.check_isolated(&sandbox, net.is_some())?;
            self.wait_for_agent(&sandbox, id).await
        };
        let r = run.await;
        if let Err(e) = &r {
            tracing::warn!(machine = %id, error = %e.detail.message, "a restored sandbox did not come up; it is lost");
            if let Err(t) = self.kill_and_teardown(id, slot).await {
                tracing::warn!(machine = %id, error = %t.detail.message, "cleaning up a failed restore");
            }
        }
        self.images.remove(id)?;
        r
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
        let Some(sandbox) = self.running_sandbox(id).await? else {
            return Err(Failure::retry(
                ErrorKind::GuestUnreachable,
                "the machine is not running",
            ));
        };
        self.channel(&sandbox).await
    }
}
