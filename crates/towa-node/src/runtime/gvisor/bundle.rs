//! The sandbox's OCI bundle: its config.json and the mounts under it.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use serde_json::{Value, json};
use towa_node_proto::v1::MachineSpec;

use super::Gvisor;
use crate::runtime::Result;
use crate::runtime::disk::{self, internal, is_mounted, run};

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

impl Gvisor {
    fn bundle(&self, sandbox: &str, spec: &MachineSpec, net: bool, agent: &Path) -> Value {
        // With egress, the sandbox's netns made by `net::attach_gvisor`; without, a new empty
        // one.
        let netns = if net {
            json!({"type": "network", "path": format!("/var/run/netns/{}", crate::runtime::net::sandbox_netns(sandbox))})
        } else {
            json!({"type": "network"})
        };
        let res = spec.resources.unwrap_or_default();
        let dir = self.dir(sandbox);
        let caps = CAPABILITIES;
        let nosuid = ["nosuid", "noexec", "nodev"];
        json!({
            "ociVersion": "1.0.0",
            // The sandbox's own UTS namespace starts with it; the agent sets it again at Hello.
            "hostname": crate::runtime::hostname_of(spec),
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

    /// Makes what the sandbox `sandbox` runs in: the parent cgroup, `net`'s device, the
    /// machine's disk (`thin_id`, `sectors`) active, then mounted with the bundle written (`prepare`), with
    /// the guest agent `agent`.
    pub(super) async fn make_sandbox(
        &self,
        sandbox: &str,
        spec: &MachineSpec,
        net: Option<&crate::runtime::Net>,
        (thin_id, sectors): (u64, u64),
        agent: &Path,
    ) -> Result<()> {
        disk::ensure_parent_cgroup(&self.cfg.prefix)?;
        if let Some(n) = net {
            crate::runtime::net::attach_gvisor(sandbox, &n.link_prefix, n.addr).await?;
        }
        let disk = self.pool.activate(thin_id, sectors).await?;
        self.prepare(sandbox, &disk, spec, net.is_some(), agent)
            .await
    }

    /// Mounts the disk and writes the bundle.
    pub(super) async fn prepare(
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
}
