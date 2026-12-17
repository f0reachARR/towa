//! The ext4 made of an unpacked rootfs, directly on the image's new thin volume.

use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::Command as Exec;

use super::EXT4_ROOM;
use super::unpack::{IoResult, inside, io_err};

/// Bytes the tree takes (with a block per entry for its inode and name),
/// and the number of entries.
fn tree_size(dir: &Path) -> (u64, u64) {
    let (mut bytes, mut entries) = (0, 0);
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let Ok(m) = e.path().symlink_metadata() else {
            continue;
        };
        bytes += m.blocks() * 512 + 4096;
        entries += 1;
        if m.is_dir() {
            let (b, n) = tree_size(&e.path());
            bytes += b;
            entries += n;
        }
    }
    (bytes, entries)
}

fn run_tool(cmd: &str, args: &[&std::ffi::OsStr]) -> IoResult<()> {
    let out = Exec::new(cmd)
        .args(args)
        .output()
        .map_err(|e| io_err(format!("running {cmd}: {e}")))?;
    if !out.status.success() {
        return Err(io_err(format!(
            "{cmd}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(())
}

/// What the filesystem of a tree needs.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Plan {
    /// Bytes, whole MiB.
    pub(crate) size: u64,
    pub(crate) inodes: u64,
}

/// Sizes the filesystem for `rootfs`, with the directories the guest agent mounts over made
/// in it.
pub(crate) fn plan(rootfs: &Path) -> IoResult<Plan> {
    for d in ["proc", "dev", "sys", "tmp", "run"] {
        std::fs::create_dir_all(inside(rootfs, Path::new(d), true)?)?;
    }
    let (bytes, entries) = tree_size(rootfs);
    let size = (bytes / 4 * 5 + EXT4_ROOM).div_ceil(1 << 20) << 20;
    // mke2fs gives one inode per 16 KiB; an image of many small files
    // (node_modules) needs more.
    let inodes = (size / 16384).max(entries / 4 * 5 + 16384);
    Ok(Plan { size, inodes })
}

/// Makes an ext4 on `dev` (a new thin volume of at least `plan.size`; `zeroed` if it reads as
/// zeros, its pool zeroing new blocks) and
/// copies the tree in through the kernel, mounted at `mnt`. `mkfs.ext4 -d` would do it in
/// one step, but takes minutes for a directory of 100 000 files (5 minutes measured); the copy
/// takes seconds. The filesystem is one this function just made, so mounting it is safe.
pub(crate) fn make_on(
    rootfs: &Path,
    dev: &Path,
    plan: Plan,
    zeroed: bool,
    mnt: &Path,
) -> IoResult<()> {
    let os = |s: &str| std::ffi::OsString::from(s);
    let inodes = os(&plan.inodes.to_string());
    let (q, f, n, e_opt) = (os("-q"), os("-F"), os("-N"), os("-E"));
    let mkfs = |extra: &[&std::ffi::OsStr]| {
        let mut args: Vec<&std::ffi::OsStr> = vec![&q, &f, &n, &inodes];
        args.extend_from_slice(extra);
        args.push(dev.as_os_str());
        run_tool("mkfs.ext4", &args)
    };
    // A volume reading as zeros: mke2fs need not write its inode tables (nor the kernel later),
    // which would take room in the pool. Never otherwise: the tables would hold what a removed
    // volume left. e2fsprogs before 1.47 does not know the option.
    let prezeroed = os("assume_storage_prezeroed=1");
    if !zeroed {
        mkfs(&[])?;
    } else if let Err(e) = mkfs(&[&e_opt, &prezeroed]) {
        tracing::debug!(error = %e, "mkfs.ext4 -E assume_storage_prezeroed; making it without");
        mkfs(&[])?;
    }
    std::fs::create_dir_all(mnt)?;
    run_tool(
        "mount",
        &[
            &os("-o"),
            &os("nosuid,nodev,noexec"),
            dev.as_os_str(),
            mnt.as_os_str(),
        ],
    )?;
    let mut src = rootfs.as_os_str().to_owned();
    src.push("/.");
    let copied = run_tool(
        "cp",
        &[
            &os("-dR"),
            &os("--preserve=mode,ownership,timestamps,links,xattr"),
            &src,
            mnt.as_os_str(),
        ],
    );
    // Whatever happened, the mount goes.
    let unmounted = run_tool("umount", &[mnt.as_os_str()]);
    let _ = std::fs::remove_dir(mnt);
    copied?;
    unmounted?;
    checked(dev)
}

/// Checks the new filesystem once, after its only mount: resize2fs then grows the disks made
/// of it without a full check each (it demands one of a filesystem mounted since its last).
fn checked(fs: &Path) -> IoResult<()> {
    let out = Exec::new("e2fsck")
        .args([
            std::ffi::OsStr::new("-f"),
            std::ffi::OsStr::new("-p"),
            fs.as_os_str(),
        ])
        .output()
        .map_err(|e| io_err(format!("running e2fsck: {e}")))?;
    // 0: clean, 1: fixed.
    match out.status.code() {
        Some(0 | 1) => Ok(()),
        _ => Err(io_err(format!(
            "e2fsck of the new image: {}",
            String::from_utf8_lossy(&out.stdout).trim()
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plan_has_room_and_the_mount_points() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("f"), vec![1u8; 1 << 20]).unwrap();
        let p = plan(d.path()).unwrap();
        assert!(p.size >= EXT4_ROOM + (1 << 20) && p.size.is_multiple_of(1 << 20));
        assert!(p.inodes >= 16384);
        assert!(d.path().join("proc").is_dir() && d.path().join("run").is_dir());
    }
}
