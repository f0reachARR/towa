//! The sandbox: runsc, the processes in its cgroup, its isolation, and its teardown.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;
use towa_node_proto::v1::{ErrorKind, MachineSpec};

use super::{Gvisor, RUNSC_DEADLINE, SENTRY_OVERHEAD_MIB, SLOT_KIND};
use crate::runtime::console;
use crate::runtime::disk::{self, internal, run_within, unmount};
use crate::runtime::thin;
use crate::runtime::{Failure, MIB, Result};

impl Gvisor {
    /// The processes in the sandbox's cgroup: the Sentry and the gofer. A
    /// cgroup that is not there has none; any other failure to read it is
    /// an error, never "none" (which would tear down a live sandbox).
    pub(super) fn processes(&self, sandbox: &str) -> Result<Vec<i32>> {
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

    pub(super) async fn runsc(&self, rest: &[&str]) -> Result<String> {
        self.runsc_within(rest, RUNSC_DEADLINE).await
    }

    pub(super) async fn runsc_within(&self, rest: &[&str], within: Duration) -> Result<String> {
        let root = self.cfg.base_dir.join("runsc");
        let root = root.to_string_lossy();
        let runsc = self.cfg.runsc.to_string_lossy();
        run_within(&runsc, &self.runsc_args(&root, rest), within).await
    }

    /// The sandbox of a machine that runs: its cgroup holds processes and
    /// runsc does not call it merely created. One whose runsc does not
    /// answer runs, so that stopping it kills it.
    pub(super) async fn running_sandbox(&self, id: &str) -> Result<Option<String>> {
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
    pub(super) fn check_isolated(&self, sandbox: &str, net: bool) -> Result<()> {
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

    /// Runs the sandbox, or with `image` restores it from a checkpoint.
    pub(super) async fn spawn(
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

    pub(super) async fn wait_empty(&self, sandbox: &str, within: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + within;
        while tokio::time::Instant::now() < deadline {
            if self.processes(sandbox).is_ok_and(|p| p.is_empty()) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        self.processes(sandbox).is_ok_and(|p| p.is_empty())
    }

    /// Runs the sandbox made by `make_sandbox` (with `image`, restored from it), checks it is
    /// isolated and waits for the guest agent.
    pub(super) async fn run_sandbox(
        &self,
        sandbox: &str,
        spec: &MachineSpec,
        net: bool,
        image: Option<&Path>,
    ) -> Result<()> {
        self.spawn(sandbox, spec, net, image).await?;
        self.check_isolated(sandbox, net)?;
        let hostname = match image {
            None => crate::runtime::hostname_of(spec),
            Some(_) => String::new(),
        };
        self.wait_for_agent(sandbox, &spec.id, &hostname).await
    }

    /// Kills and tears down what a failed `what` (start, restore) left of the machine; if that
    /// fails too, the failure is only logged.
    pub(super) async fn clean_up_failed(&self, id: &str, slot: u64, what: crate::runtime::Attempt) {
        if let Err(t) = self.kill_and_teardown(id, slot).await {
            tracing::warn!(machine = %id, error = %t.detail.message, "cleaning up a failed {what}");
        }
    }

    /// Kills whatever the sandbox has left and removes the rest: runsc's
    /// state, the mount, the bundle, the active disk, the slot. Idempotent.
    pub(super) async fn kill_and_teardown(&self, id: &str, slot: u64) -> Result<()> {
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
        crate::runtime::net::detach(&sandbox).await?;
        if cg.exists() {
            std::fs::remove_dir(&cg)
                .map_err(|e| internal(format!("removing {}: {e}", cg.display())))?;
        }
        if let Some((thin_id, _)) = self.pool.volume(&thin::machine_owner(id))? {
            self.pool.deactivate(thin_id).await?;
        }
        disk::release_slot(&self.store, SLOT_KIND, slot)
    }
}
