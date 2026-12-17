//! The ext4 file made of an unpacked rootfs.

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

/// Makes an empty ext4 file and copies the tree in through the kernel.
/// `mkfs.ext4 -d` would do it in one step, but takes minutes for a
/// directory of 100 000 files (5 minutes measured); the copy takes seconds.
/// The filesystem is one this function just made, so mounting it is safe.
pub(super) fn make_ext4(rootfs: &Path, to: &Path) -> IoResult<()> {
    // The guest agent mounts over these.
    for d in ["proc", "dev", "sys", "tmp", "run"] {
        std::fs::create_dir_all(inside(rootfs, Path::new(d), true)?)?;
    }
    let (bytes, entries) = tree_size(rootfs);
    let size = (bytes / 4 * 5 + EXT4_ROOM).div_ceil(1 << 20) << 20;
    // mke2fs gives one inode per 16 KiB; an image of many small files
    // (node_modules) needs more.
    let inodes = (size / 16384).max(entries / 4 * 5 + 16384);
    std::fs::File::create(to)?.set_len(size)?;
    let os = |s: &str| std::ffi::OsString::from(s);
    run_tool(
        "mkfs.ext4",
        &[
            &os("-q"),
            &os("-F"),
            &os("-N"),
            &os(&inodes.to_string()),
            to.as_os_str(),
        ],
    )?;
    let mnt = to.with_extension("mnt");
    std::fs::create_dir_all(&mnt)?;
    run_tool(
        "mount",
        &[
            &os("-o"),
            &os("loop,nosuid,nodev,noexec"),
            to.as_os_str(),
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
    let _ = std::fs::remove_dir(&mnt);
    copied?;
    unmounted?;
    checked(to)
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
