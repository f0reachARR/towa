//! The jail: jailer, its netns, chroot and cgroup, found again from the host and torn down.
//!
//! What runs of a VM is what its cgroup (`<prefix>/<jail>`) holds: jailer is put in it before
//! it runs (and Firecracker is jailer, exec'd), so there is no moment a VM runs outside it.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};
use towa_node_proto::v1::{ErrorKind, MachineSpec};

use super::api::{VmState, api};
use super::{Firecracker, SLOT_KIND, VMM_OVERHEAD_MIB};
use crate::runtime::beneath::Socket;
use crate::runtime::console;
use crate::runtime::disk::{self, internal, run};
use crate::runtime::{Failure, MIB, Result};

/// A VM that runs: its slot and jail, and what Firecracker says of its state (`GET /`), if
/// it answered.
pub(super) struct Running {
    pub(super) slot: u64,
    pub(super) jail: String,
    pub(super) state: Option<String>,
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
        // Empty but for `lo`, checked here: what `attach_firecracker` starts from.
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
    ) -> Result<Socket> {
        self.spawn_jailer(jail, uid, spec)?;
        let sock = self.sock(jail);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !sock.exists() {
            if tokio::time::Instant::now() > deadline {
                return Err(internal("Firecracker's API socket did not appear"));
            }
            if !self.cgroup(jail).populated()? {
                return Err(internal(format!(
                    "jailer ended before Firecracker's API socket appeared (see {jail}.console)"
                )));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        self.check_isolated(jail)?;
        Ok(sock)
    }

    /// No host swap beyond the memory ceiling, where the kernel has swap
    /// (without it, the cgroup has no such file and the jailer would fail).
    fn no_swap(&self) -> Vec<String> {
        let parent = Path::new(crate::runtime::cgroup::ROOT).join(&self.cfg.prefix);
        if parent.join("memory.swap.max").exists() {
            vec!["--cgroup".into(), "memory.swap.max=0".into()]
        } else {
            vec![]
        }
    }

    /// The VM that runs: its cgroup holds a process, and Firecracker does not say the instance
    /// has not started. A VM left half-started (towa-node died between starting jailer and
    /// InstanceStart) is not running; one whose API does not answer is, so that stopping it
    /// kills it.
    pub(super) async fn running_jail(&self, id: &str) -> Result<Option<Running>> {
        let Some(slot) = self.slot(id)? else {
            return Ok(None);
        };
        let jail = self.jail_id(slot);
        if !self.cgroup(&jail).populated()? {
            return Ok(None);
        }
        let info = tokio::time::timeout(
            Duration::from_secs(2),
            api(&self.sock(&jail), "GET", "/", &json!({})),
        )
        .await
        .ok()
        .and_then(|r| r.ok());
        let state = info
            .and_then(|i| serde_json::from_str::<Value>(&i).ok())
            .and_then(|v| v["state"].as_str().map(str::to_owned));
        if state.as_deref() == Some(VmState::NotStarted.as_str()) {
            return Ok(None);
        }
        Ok(Some(Running { slot, jail, state }))
    }

    pub(super) async fn ensure_netns(&self, jail: &str) -> Result<()> {
        if !Path::new("/var/run/netns").join(jail).exists() {
            run("ip", &["netns", "add", jail]).await?;
        }
        // Isolation, checked at every start: nothing but the loopback.
        crate::runtime::net::check_devices(jail, &[]).await
    }

    /// The VM runs in its own empty netns, not the host's: checked on its processes
    /// themselves at every start, not only on the netns. Fails closed: at least one is checked.
    pub(super) fn check_isolated(&self, jail: &str) -> Result<()> {
        use std::os::unix::fs::MetadataExt;
        let unhealthy = |m: String| Failure::retry(ErrorKind::NodeUnhealthy, m);
        let ns = |p: &Path| std::fs::metadata(p).map(|m| (m.dev(), m.ino()));
        let want = ns(&Path::new("/var/run/netns").join(jail))
            .map_err(|e| internal(format!("netns {jail}: {e}")))?;
        let host = ns(Path::new("/proc/1/ns/net"))
            .map_err(|e| internal(format!("the host's netns: {e}")))?;
        let mut checked = 0;
        for pid in self.cgroup(jail).procs()? {
            let vm = match ns(Path::new(&format!("/proc/{pid}/ns/net"))) {
                Ok(n) => n,
                Err(_) if !Path::new(&format!("/proc/{pid}")).exists() => continue,
                Err(e) => return Err(unhealthy(format!("{jail}: process {pid}'s netns: {e}"))),
            };
            if vm != want || vm == host {
                return Err(unhealthy(format!("{jail} does not run in its own netns")));
            }
            checked += 1;
        }
        if checked == 0 {
            return Err(internal(format!("{jail} is gone")));
        }
        Ok(())
    }

    /// Puts what the VM opens inside its chroot. The jail is root's alone (0700) until jailer
    /// gives its root to the VM's user (0700 too).
    pub(super) fn fill_jail(&self, root: &Path, disk: &Path, uid: u32) -> Result<()> {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt, chown};
        let io = |what: &str, e: std::io::Error| internal(format!("{what}: {e}"));
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(root)
            .map_err(|e| io("making the jail", e))?;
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

    /// Starts jailer in the jail's cgroup: it joins it before it runs (jailer then sets the
    /// limits on it and finds itself there already).
    pub(super) fn spawn_jailer(&self, jail: &str, uid: u32, spec: &MachineSpec) -> Result<()> {
        use std::os::fd::AsRawFd;
        let res = spec.resources.unwrap_or_default();
        let mem_mib = res.memory_bytes / MIB;
        let (console, err) = console::open(&self.cfg.log_dir, jail)?;
        let cg = self.cgroup(jail);
        std::fs::create_dir_all(cg.path())
            .map_err(|e| internal(format!("{jail}'s cgroup: {e}")))?;
        let procs = std::fs::OpenOptions::new()
            .write(true)
            .open(cg.path().join("cgroup.procs"))
            .map_err(|e| internal(format!("{jail}'s cgroup: {e}")))?;
        let procs_fd = procs.as_raw_fd();
        let uid_s = uid.to_string();
        let mut cmd = tokio::process::Command::new(&self.cfg.jailer);
        cmd.args(["--id", jail, "--exec-file"])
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
            .process_group(0);
        // SAFETY: between fork and exec only write(2), which is async-signal-safe, on an fd
        // that outlives the spawn ("0" is the writer itself).
        unsafe {
            cmd.pre_exec(move || {
                let b = b"0\n";
                if libc::write(procs_fd, b.as_ptr().cast(), b.len()) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| internal(format!("starting jailer: {e}")))?;
        drop(procs);
        // Reaped while this towa-node lives; after a restart, init does.
        tokio::spawn(async move {
            let _ = child.wait().await;
        });
        Ok(())
    }

    /// Removes what a stopped VM leaves: jail, netns, cgroup, active disk,
    /// slot. Idempotent.
    async fn teardown(&self, id: &str, slot: u64) -> Result<()> {
        let jail = self.jail_id(slot);
        let cg = self.cgroup(&jail);
        if cg.populated()? {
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
        disk::release_machine(&self.pool, &self.store, (SLOT_KIND, slot), id, &cg).await
    }

    /// Kills and tears down what a failed `what` (start, restore) left of the machine; if that
    /// fails too, the failure is only logged.
    pub(super) async fn clean_up_failed(&self, id: &str, slot: u64, what: crate::runtime::Attempt) {
        what.warn_if_failed(id, self.kill_and_teardown(id, slot).await);
    }

    pub(super) async fn kill_and_teardown(&self, id: &str, slot: u64) -> Result<()> {
        let jail = self.jail_id(slot);
        let cg = self.cgroup(&jail);
        if cg.populated()? {
            cg.kill()?;
            if !cg.wait_empty(Duration::from_secs(5)).await {
                return Err(internal(format!("{jail} survived cgroup.kill")));
            }
        }
        self.teardown(id, slot).await
    }
}
