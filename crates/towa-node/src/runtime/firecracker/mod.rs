//! Firecracker under jailer, with disks on dm-thin and towa-guest-agent in
//! the initramfs, reached over vsock (PoC items 1 and 10).
//!
//! The VMs are not towa-node's children in any lasting sense: each runs in
//! its own session and its own cgroup (`<prefix>/<jail>`), so it outlives a
//! towa-node restart. What runs is found again from the host itself (the
//! jail's cgroup, the volume), never from towa-node's memory.
//!
//! The jails are out of reach of other host users: `chroot_base` is root's
//! alone (0700), as are the images of suspended machines (guest memory).
//!
//! Host-wide names come from the node's prefix and a slot number allocated
//! in the state store (kind `SLOT_KIND`): jail id, netns, cgroup and uid.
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

use super::beneath::{self, Socket};
use super::cgroup::{Cgroup, Ended};
use super::disk::{self, internal, store_failure};
use super::suspend::{self, Images, Marker};
use super::thin::{self, ThinPool};
use super::{Failure, MIB, Observed, Result, Runtime};
use crate::store::Store;

/// The runtime class name, and the first part of the fingerprint.
pub const CLASS: &str = "firecracker";
/// The guest agent's vsock port.
pub const AGENT_PORT: u32 = 52;
/// The kind of the machine slots in the state store.
const SLOT_KIND: &str = "slot";
/// Memory for the VMM on top of the guest's, in the cgroup's ceiling.
const VMM_OVERHEAD_MIB: u64 = 64;

mod api;
mod guest;
mod jail;
mod snapshot;

use api::{SnapshotType, VmState, api, api_within};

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
/// Where Firecracker writes a snapshot, in the jail's root.
const SNAP_STATE: &str = "snap.vmstate";
const SNAP_MEM: &str = "snap.mem";

impl Firecracker {
    pub fn new(cfg: Config, pool: Arc<ThinPool>, db: &Path) -> Result<Self> {
        let store = Store::open(db).map_err(store_failure)?;
        {
            use std::os::unix::fs::PermissionsExt;
            // Guest memory is in the jails (a restored VM's): root's alone.
            let base = &cfg.chroot_base;
            let io = |e: std::io::Error| internal(format!("{}: {e}", base.display()));
            std::fs::create_dir_all(base).map_err(io)?;
            std::fs::set_permissions(base, std::fs::Permissions::from_mode(0o700)).map_err(io)?;
        }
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

    /// Firecracker's API socket, in the jail (which the VM's user can write).
    fn sock(&self, jail: &str) -> Socket {
        Socket::new(self.jail_root(jail), "run/firecracker.socket")
    }

    fn cgroup(&self, jail: &str) -> Cgroup {
        Cgroup::of(&self.cfg.prefix, jail)
    }

    fn uid(&self, slot: u64) -> u32 {
        self.cfg.uid_base + slot as u32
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
        disk::slot(&self.store, SLOT_KIND, id)
    }

    fn take_slot(&self, id: &str) -> Result<u64> {
        disk::take_slot(&self.store, SLOT_KIND, id, self.cfg.max_machines)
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
        if let Some(r) = self.running_jail(id).await? {
            if r.state.as_deref() == Some(VmState::Paused.as_str()) {
                self.resume_abandoned(id, &r.jail).await?;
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
        // Leftovers of a VM that died, or that never finished starting.
        if let Some(old) = self.slot(&spec.id)? {
            self.kill_and_teardown(&spec.id, old).await?;
        }
        // And the base of a VM restored before: this one boots afresh.
        self.images.remove(&spec.id)?;
        let slot = self.take_slot(&spec.id)?;
        let jail = self.jail_id(slot);
        let uid = self.uid(slot);

        let boot = async {
            self.make_jail(&jail, uid, net, (thin_id, sectors)).await?;
            let sock = self.run_jailer(&jail, uid, spec).await?;
            self.configure_and_boot(&sock, spec, net.is_some()).await?;
            self.wait_for_agent(&jail, &spec.id, &crate::runtime::hostname_of(spec))
                .await
        };
        match boot.await {
            Ok(()) => Ok(()),
            Err(e) => {
                self.clean_up_failed(&spec.id, slot, crate::runtime::Attempt::Start)
                    .await;
                Err(e)
            }
        }
    }

    async fn stop(&self, id: &str) -> Result<()> {
        let Some(slot) = self.slot(id)? else {
            return Ok(());
        };
        let jail = self.jail_id(slot);
        let cg = self.cgroup(&jail);
        if cg.populated()? {
            // The agent cuts its exec streams before stopping processes.
            if let Ok(ch) = self.channel(&jail).await {
                let mut client = GuestClient::new(ch);
                let shutdown = client.shutdown(ShutdownRequest {});
                let _ = tokio::time::timeout(Duration::from_secs(2), shutdown).await;
            }
            if !cg.wait_empty(self.cfg.stop_timeout).await {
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
        let Some(running) = self.running_jail(id).await? else {
            return Err(Failure::retry(
                ErrorKind::Internal,
                "suspend while not running",
            ));
        };
        let (jail, uid) = (running.jail, self.uid(running.slot));
        let sock = self.sock(&jail);
        let root = self.jail_root(&jail);
        let config: Value =
            serde_json::from_str(&api(&sock, "GET", "/machine-config", &json!({})).await?)
                .map_err(|e| internal(format!("machine-config: {e}")))?;
        let memory_bytes = config["mem_size_mib"].as_u64().unwrap_or(0) * MIB;
        let _room = self.images.hold_room(memory_bytes)?;
        let dir = self.images.make(id)?;
        // Diff only on top of the base this VM was restored from (a cold start removes it).
        let diff = self.cfg.snapshot_editor.is_some() && dir.join(MEMORY).exists();
        let (snap_state, snap_mem) = (root.join(SNAP_STATE), root.join(SNAP_MEM));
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
                    "snapshot_path": format!("/{SNAP_STATE}"),
                    "mem_file_path": format!("/{SNAP_MEM}"),
                }),
                self.cfg.snapshot_timeout,
            )
            .await?;
            // Written by the VM's user, in its jail: taken out as nothing but its own files.
            let io = |e: std::io::Error| internal(format!("keeping the snapshot: {e}"));
            beneath::take_out(&root, SNAP_STATE, uid, &dir.join(VMSTATE)).map_err(io)?;
            let mem_to = dir.join(if diff { DIFF } else { MEMORY });
            beneath::take_out(&root, SNAP_MEM, uid, &mem_to).map_err(io)?;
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
        if let Some(old) = self.slot(id)? {
            self.kill_and_teardown(id, old).await?;
        }
        let slot = self.take_slot(id)?;
        let jail = self.jail_id(slot);
        let uid = self.uid(slot);
        let dir = self.images.of(id);

        let load = async {
            let root = self.make_jail(&jail, uid, net, (thin_id, sectors)).await?;
            let io = |what: &str, e: std::io::Error| internal(format!("{what}: {e}"));
            for name in [MEMORY, VMSTATE] {
                beneath::give_in(&dir.join(name), &root, name, uid).map_err(|e| io(name, e))?;
            }
            let sock = self.run_jailer(&jail, uid, spec).await?;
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
            self.clean_up_failed(id, slot, crate::runtime::Attempt::Restore)
                .await;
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
            self.wait_for_agent(&jail, id, "").await
        };
        if let Err(e) = run.await {
            tracing::warn!(machine = %id, error = %e.detail.message, "a restored VM did not come back; it is lost");
            self.clean_up_failed(id, slot, crate::runtime::Attempt::Restore)
                .await;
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
        let Some(r) = self.running_jail(id).await? else {
            return Err(Failure::retry(
                ErrorKind::GuestUnreachable,
                "the machine is not running",
            ));
        };
        self.channel(&r.jail).await
    }

    async fn ended(&self, id: &str) -> Result<Option<Ended>> {
        let Some(slot) = self.slot(id)? else {
            return Ok(None);
        };
        let cg = self.cgroup(&self.jail_id(slot));
        Ok(Some(if cg.populated()? {
            cg.ended()
        } else {
            // Ended already (the caller saw it running).
            Box::pin(std::future::ready(()))
        }))
    }
}
