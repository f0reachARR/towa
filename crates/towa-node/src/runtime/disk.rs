//! What the runtime classes share on the host: a machine's disk made from an
//! Image, running host tools, and machine slots in the state store.

use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use tokio::process::Command;
use towa_node_proto::v1::{ErrorKind, MachineSpec};

use super::thin::{self, ThinPool};
use super::{Failure, Result};
use crate::store::Store;

pub(crate) fn internal(what: impl std::fmt::Display) -> Failure {
    Failure::retry(ErrorKind::Internal, what.to_string())
}

pub(crate) fn store_failure(e: crate::store::StoreError) -> Failure {
    internal(format!("state store: {e}"))
}

/// The slot of `kind` machine `id` holds in the state store, if any.
pub(crate) fn slot(store: &Mutex<Store>, kind: &str, id: &str) -> Result<Option<u64>> {
    store
        .lock()
        .unwrap()
        .allocation_of(kind, id)
        .map_err(store_failure)
}

/// The slot of `kind` machine `id` holds, or else the lowest free one from 1 to `max`, taken.
pub(crate) fn take_slot(store: &Mutex<Store>, kind: &str, id: &str, max: u64) -> Result<u64> {
    if let Some(s) = slot(store, kind, id)? {
        return Ok(s);
    }
    store
        .lock()
        .unwrap()
        .write(|tx| tx.allocate(kind, id, 1, max))
        .map_err(store_failure)?
        .ok_or_else(|| Failure::retry(ErrorKind::NoCapacity, "no free machine slot"))
}

/// Frees slot `slot` of `kind`.
pub(crate) fn release_slot(store: &Mutex<Store>, kind: &str, slot: u64) -> Result<()> {
    store
        .lock()
        .unwrap()
        .write(|tx| tx.release(kind, slot))
        .map_err(store_failure)
}

/// The end of a machine's teardown, the same in every runtime class: its cgroup (empty by
/// now) removed, its disk deactivated, its slot (`kind`, `slot`) freed.
pub(crate) async fn release_machine(
    pool: &ThinPool,
    store: &Mutex<Store>,
    (kind, slot): (&str, u64),
    id: &str,
    cgroup: &super::cgroup::Cgroup,
) -> Result<()> {
    cgroup.remove()?;
    if let Some((thin_id, _)) = pool.volume(&thin::machine_owner(id))? {
        pool.deactivate(thin_id).await?;
    }
    release_slot(store, kind, slot)
}

/// Runs a host tool to completion; a failure carries its stderr.
pub(crate) async fn run(cmd: &str, args: &[&str]) -> Result<String> {
    run_within(cmd, args, Duration::from_secs(600)).await
}

/// As [`run`], killed at the deadline: for tools that can hang on a
/// machine that hangs (runsc on a stopped sandbox).
pub(crate) async fn run_within(cmd: &str, args: &[&str], within: Duration) -> Result<String> {
    let out = Command::new(cmd).args(args).kill_on_drop(true).output();
    let out = tokio::time::timeout(within, out)
        .await
        .map_err(|_| {
            internal(format!(
                "{cmd} {}: no answer within {within:?}",
                args.join(" ")
            ))
        })?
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

/// How a machine's filesystem comes to fill a disk bigger than its image.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Grow {
    /// The host grows it (`e2fsck`, `resize2fs`) before the tenant has written anything: for a
    /// class whose disks the host's kernel mounts anyway (gVisor), never given an image a guest
    /// wrote (`Image.guest_written`).
    OnHost,
    /// The guest's agent grows it online at boot: the host never reads a filesystem whose
    /// blocks a guest may have written (Firecracker).
    InGuest,
}

/// Makes the machine's disk: a snapshot of its Image, of `disk_bytes`, its filesystem grown
/// as `grow` says. Idempotent.
pub async fn create_machine_disk(pool: &ThinPool, spec: &MachineSpec, grow: Grow) -> Result<()> {
    let owner = thin::machine_owner(&spec.id);
    if pool.volume(&owner)?.is_some() {
        return Ok(());
    }
    pool.check_health().await?;
    let Some((image, image_sectors)) = pool.volume(&thin::image_owner(&spec.image_id))? else {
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
    let thin_id = pool.make(&owner, Some(image)).await?;
    if sectors > image_sectors && grow == Grow::OnHost {
        let dev = pool.activate(thin_id, sectors).await?;
        let grown = grow_on_host(&dev.to_string_lossy()).await;
        pool.deactivate(thin_id).await?;
        grown?;
    }
    pool.complete(&owner, thin_id, sectors)
}

/// Grows the filesystem on `dev` to the device. resize2fs refuses a filesystem that is not
/// clean, or was mounted since it was last checked; an imported image was checked once, when
/// it was made, so a disk made of it is not checked again. Only a refusal (a committed image,
/// one made before images were checked) costs a full check, then a second try.
async fn grow_on_host(dev: &str) -> Result<()> {
    if run("resize2fs", &[dev]).await.is_ok() {
        return Ok(());
    }
    let fsck = Command::new("e2fsck")
        .args(["-f", "-p", dev])
        .output()
        .await
        .map_err(|e| internal(format!("e2fsck: {e}")))?;
    // 0: clean, 1: fixed.
    if fsck.status.code().is_none_or(|c| c > 1) {
        return Err(internal(format!(
            "e2fsck of the new disk: {}",
            String::from_utf8_lossy(&fsck.stdout).trim()
        )));
    }
    run("resize2fs", &[dev]).await.map(|_| ())
}

/// Lets the cgroup controllers through the root and `prefix`, the parent of
/// every machine's cgroup.
pub(crate) fn ensure_parent_cgroup(prefix: &str) -> Result<()> {
    let root = std::path::Path::new("/sys/fs/cgroup");
    let parent = root.join(prefix);
    std::fs::create_dir_all(&parent).map_err(|e| internal(format!("cgroup: {e}")))?;
    for (dir, what) in [(root, "root"), (parent.as_path(), "parent")] {
        std::fs::write(dir.join("cgroup.subtree_control"), "+memory +cpu +pids")
            .map_err(|e| internal(format!("enabling controllers in the {what} cgroup: {e}")))?;
    }
    Ok(())
}

/// Mounts `src` (a device, or a name for a tmpfs) of `fstype` at `target` with `flags` and
/// the filesystem's `data`, by the system call: no process.
pub(crate) fn mount(
    src: &str,
    target: &Path,
    fstype: &str,
    flags: libc::c_ulong,
    data: &str,
) -> Result<()> {
    let c = |s: &[u8]| {
        std::ffi::CString::new(s).map_err(|_| internal(format!("mount: a NUL in {s:?}")))
    };
    let (src_c, target_c) = (
        c(src.as_bytes())?,
        c(target.as_os_str().as_encoded_bytes())?,
    );
    let (fstype_c, data_c) = (c(fstype.as_bytes())?, c(data.as_bytes())?);
    // SAFETY: NUL-terminated strings that outlive the call.
    let rc = unsafe {
        libc::mount(
            src_c.as_ptr(),
            target_c.as_ptr(),
            fstype_c.as_ptr(),
            flags,
            data_c.as_ptr().cast(),
        )
    };
    if rc != 0 {
        return Err(internal(format!(
            "mounting {src} ({fstype}) at {}: {}",
            target.display(),
            std::io::Error::last_os_error()
        )));
    }
    Ok(())
}

/// Whether something is mounted at `path` (another device than its parent).
pub(crate) fn is_mounted(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let (Ok(me), Some(Ok(parent))) = (
        std::fs::symlink_metadata(path),
        path.parent().map(std::fs::symlink_metadata),
    ) else {
        return false;
    };
    me.dev() != parent.dev()
}

/// Unmounts `path` if something is mounted there, retrying while the gofer
/// lets go. Never lazily: what was mounted is released when this returns.
pub(crate) async fn unmount(path: &Path) -> Result<()> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while is_mounted(path) {
        match run("umount", &[&path.to_string_lossy()]).await {
            Ok(_) => {}
            Err(e) if tokio::time::Instant::now() > deadline => return Err(e),
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
    Ok(())
}
