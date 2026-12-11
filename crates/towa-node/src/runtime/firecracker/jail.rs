//! The jail: jailer, its netns, chroot and cgroup, found again from the host and torn down.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};
use towa_node_proto::v1::{ErrorKind, MachineSpec};

use super::api::{VmState, api};
use super::{Firecracker, SLOT_KIND, VMM_OVERHEAD_MIB};
use crate::runtime::console;
use crate::runtime::disk::{self, internal, run};
use crate::runtime::thin;
use crate::runtime::{Failure, MIB, Result};

/// The pid of the jailer or Firecracker with this jail id, if one runs.
pub(super) fn find_process(jail_id: &str) -> Option<i32> {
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
    /// Makes the jail `jail` for a VM to run in as `uid`: its netns (with `net`'s device), the
    /// parent cgroup, the machine's disk (`thin_id`, `sectors`) active and the chroot filled. Its root.
    pub(super) async fn make_jail(
        &self,
        jail: &str,
        uid: u32,
        net: Option<&crate::runtime::Net>,
        (thin_id, sectors): (u64, u64),
    ) -> Result<PathBuf> {
        self.ensure_netns(jail).await?;
        if let Some(n) = net {
            crate::runtime::net::attach_firecracker(jail, &n.link_prefix, n.addr, uid).await?;
        }
        disk::ensure_parent_cgroup(&self.cfg.prefix)?;
        let disk = self.pool.activate(thin_id, sectors).await?;
        let root = self.jail_root(jail);
        self.fill_jail(&root, &disk, uid)?;
        Ok(root)
    }

    /// Spawns jailer in the jail made by `make_jail`, waits for Firecracker's API socket and
    /// checks the jail is isolated. The socket.
    pub(super) async fn run_jailer(
        &self,
        jail: &str,
        uid: u32,
        spec: &MachineSpec,
    ) -> Result<PathBuf> {
        self.spawn_jailer(jail, uid, spec)?;
        let sock = self.sock(jail);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !sock.exists() {
            if tokio::time::Instant::now() > deadline {
                return Err(internal("Firecracker's API socket did not appear"));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        self.check_isolated(jail)?;
        Ok(sock)
    }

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

    /// The running VM's jail, if one runs.
    /// The jail of a VM that runs: its process exists, and Firecracker does
    /// not say the instance has not started. A VM left half-started
    /// (towa-node died between starting jailer and InstanceStart) is not
    /// running; one whose API does not answer is, so that stopping it kills
    /// it.
    pub(super) async fn running_jail(&self, id: &str) -> Result<Option<(String, i32)>> {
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

    pub(super) async fn ensure_netns(&self, jail: &str) -> Result<()> {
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
    pub(super) fn check_isolated(&self, jail: &str) -> Result<()> {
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
    pub(super) fn fill_jail(&self, root: &Path, disk: &Path, uid: u32) -> Result<()> {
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

    pub(super) fn spawn_jailer(&self, jail: &str, uid: u32, spec: &MachineSpec) -> Result<()> {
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
        disk::release_slot(&self.store, SLOT_KIND, slot)
    }

    /// Kills and tears down what a failed `what` (start, restore) left of the machine; if that
    /// fails too, the failure is only logged.
    pub(super) async fn clean_up_failed(&self, id: &str, slot: u64, what: crate::runtime::Attempt) {
        if let Err(t) = self.kill_and_teardown(id, slot).await {
            tracing::warn!(machine = %id, error = %t.detail.message, "cleaning up a failed {what}");
        }
    }

    pub(super) async fn kill_and_teardown(&self, id: &str, slot: u64) -> Result<()> {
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

    pub(super) async fn wait_gone(&self, jail: &str, within: Duration) -> bool {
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
