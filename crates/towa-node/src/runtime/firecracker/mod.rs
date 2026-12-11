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
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tonic::transport::Channel;
use towa_guest_proto::v1::ShutdownRequest;
use towa_guest_proto::v1::guest_client::GuestClient;
use towa_node_proto::v1::{ErrorKind, MachineSpec, RuntimeClass};

use super::disk::{self, internal, store_failure};
use super::suspend::{self, Images, Marker};
use super::thin::{self, ThinPool};
use super::{Failure, Observed, Result, Runtime};
use crate::store::Store;

/// The runtime class name, and the first part of the fingerprint.
pub const CLASS: &str = "firecracker";
/// The guest agent's vsock port.
pub const AGENT_PORT: u32 = 52;
/// Memory for the VMM on top of the guest's, in the cgroup's ceiling.
const VMM_OVERHEAD_MIB: u64 = 64;
const MIB: u64 = 1024 * 1024;

mod api;
mod guest;
mod jail;
mod snapshot;

use api::{SnapshotType, VmState, api, api_within};
use jail::find_process;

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

const VMSTATE: &str = "vmstate";
const DIFF: &str = "diff";

impl Firecracker {
    pub fn new(cfg: Config, pool: Arc<ThinPool>, db: &Path) -> Result<Self> {
        let store = Store::open(db).map_err(store_failure)?;
        // A snapshot restores with the same Firecracker, guest kernel, host kernel and CPU.
        let fingerprint = suspend::fingerprint(
            CLASS,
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
