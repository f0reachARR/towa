//! Laying layers over a rootfs, as a process chrooted into it would see it.

use std::collections::HashSet;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command as Exec, Stdio};

use super::{MAX_ENTRIES, MAX_LINKS, MAX_UNPACKED_BYTES};

pub(super) type IoResult<T> = std::io::Result<T>;

pub(super) fn io_err(what: impl std::fmt::Display) -> std::io::Error {
    std::io::Error::other(what.to_string())
}

/// A layer that cannot be laid out: the image's fault, not the node's.
fn bad(what: impl std::fmt::Display) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, what.to_string())
}

/// What is left of the limits, across the layers of one image.
pub struct Budget {
    bytes: u64,
    entries: u64,
}

impl Default for Budget {
    fn default() -> Self {
        Budget {
            bytes: MAX_UNPACKED_BYTES,
            entries: MAX_ENTRIES,
        }
    }
}

/// `path` in `root`, as a process chrooted into `root` would find it: `..`
/// stops at the root, and a link, absolute or not, is followed inside it.
/// The last component is left alone when `follow_last` is false, which is how
/// a path that will be replaced is named. A component that is missing or not
/// a directory ends the walk: what comes after it does not exist yet.
pub(super) fn inside(root: &Path, path: &Path, follow_last: bool) -> IoResult<PathBuf> {
    let mut todo: Vec<std::ffi::OsString> = Vec::new();
    let push = |todo: &mut Vec<std::ffi::OsString>, p: &Path| {
        for c in p.components().rev() {
            match c {
                Component::Normal(n) => todo.push(n.to_os_string()),
                Component::ParentDir => todo.push("..".into()),
                _ => {}
            }
        }
    };
    push(&mut todo, path);
    let mut at = PathBuf::new();
    let mut links = 0;
    while let Some(part) = todo.pop() {
        if part == ".." {
            at.pop();
            continue;
        }
        let here = root.join(&at).join(&part);
        let last = todo.is_empty();
        match here.symlink_metadata() {
            Ok(m) if m.file_type().is_symlink() && (!last || follow_last) => {
                links += 1;
                if links > MAX_LINKS {
                    return Err(io_err(format!(
                        "too many links resolving {}",
                        path.display()
                    )));
                }
                let target = std::fs::read_link(&here)?;
                if target.is_absolute() {
                    at.clear();
                }
                push(&mut todo, &target);
            }
            _ => at.push(&part),
        }
    }
    Ok(root.join(at))
}

fn remove(path: &Path) -> IoResult<()> {
    match path.symlink_metadata() {
        Ok(m) if m.is_dir() => std::fs::remove_dir_all(path)?,
        Ok(_) => std::fs::remove_file(path)?,
        Err(_) => {}
    }
    Ok(())
}

const WHITEOUT: &str = ".wh.";
const OPAQUE: &str = ".wh..wh..opq";
const XATTR: &str = "SCHILY.xattr.";

/// The extended attributes an entry carries.
fn xattrs<R: Read>(entry: &mut tar::Entry<'_, R>) -> IoResult<Vec<(String, Vec<u8>)>> {
    let mut out = Vec::new();
    if let Some(exts) = entry.pax_extensions()? {
        for ext in exts {
            let ext = ext?;
            if let Ok(key) = ext.key()
                && let Some(name) = key.strip_prefix(XATTR)
            {
                out.push((name.to_owned(), ext.value_bytes().to_vec()));
            }
        }
    }
    Ok(out)
}

/// Lay one layer over `root`.
///
/// What a layer deletes it deletes from the layers under it, in no particular
/// order among its own entries, so deletions wait for the end of the layer
/// and skip what the layer itself wrote. They are kept as the layer names them
/// and resolved at the end: a link the layer wrote meanwhile on their way is
/// followed inside the root then, as any other path.
fn apply_layer<R: Read>(archive: R, root: &Path, budget: &mut Budget) -> IoResult<()> {
    let mut archive = tar::Archive::new(archive);
    let mut written: HashSet<PathBuf> = HashSet::new();
    // As named in the layer: (directory, name) whited out, and directories made opaque.
    let mut gone: Vec<(PathBuf, String)> = Vec::new();
    let mut emptied: Vec<PathBuf> = Vec::new();
    for entry in archive.entries()? {
        let mut entry = entry.map_err(bad)?;
        budget.entries = budget
            .entries
            .checked_sub(1)
            .ok_or_else(|| bad(format!("the image has more than {MAX_ENTRIES} entries")))?;
        let path = entry.path().map_err(bad)?.into_owned();
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned());
        let parent = path.parent().unwrap_or(Path::new(""));
        match name.as_deref() {
            Some(OPAQUE) => {
                emptied.push(parent.to_owned());
                continue;
            }
            Some(n) if n.starts_with(WHITEOUT) => {
                let victim = &n[WHITEOUT.len()..];
                if victim.is_empty() || victim == "." || victim == ".." {
                    return Err(bad(format!("a whiteout of {victim:?}")));
                }
                gone.push((parent.to_owned(), victim.to_owned()));
                continue;
            }
            _ => {}
        }
        let kind = entry.header().entry_type();
        // Replaced, not followed: this names the entry itself.
        let dest = inside(root, &path, kind.is_dir())?;
        if dest == root {
            continue;
        }
        if let Some(p) = dest.parent() {
            std::fs::create_dir_all(p)?;
        }
        if write_entry(&mut entry, root, &path, &dest, budget)? {
            written.insert(dest);
        }
    }
    delete_after(root, emptied, gone, &written)
}

/// Writes one entry of a layer at `dest`, with its owner, mode and extended attributes.
/// Whether it was written: devices and pipes are not.
fn write_entry<R: Read>(
    entry: &mut tar::Entry<'_, R>,
    root: &Path,
    path: &Path,
    dest: &Path,
    budget: &mut Budget,
) -> IoResult<bool> {
    let kind = entry.header().entry_type();
    let (uid, gid) = (entry.header().uid()? as u32, entry.header().gid()? as u32);
    let mode = entry.header().mode()? & 0o7777;
    let attrs = xattrs(entry)?;
    let set_attrs = |dest: &Path| -> IoResult<()> {
        for (name, value) in &attrs {
            xattr::set(dest, name, value)
                .map_err(|e| io_err(format!("xattr {name} on {}: {e}", path.display())))?;
        }
        Ok(())
    };
    match kind {
        k if k.is_dir() => {
            if !dest.symlink_metadata().is_ok_and(|m| m.is_dir()) {
                remove(dest)?;
                std::fs::create_dir(dest)?;
            }
            std::os::unix::fs::chown(dest, Some(uid), Some(gid)).ok();
            std::fs::set_permissions(dest, std::fs::Permissions::from_mode(mode))?;
            set_attrs(dest)?;
        }
        k if k.is_symlink() => {
            let Some(target) = entry.link_name()? else {
                return Err(io_err(format!("a link with no target: {}", path.display())));
            };
            remove(dest)?;
            std::os::unix::fs::symlink(target.as_ref(), dest)?;
            std::os::unix::fs::lchown(dest, Some(uid), Some(gid)).ok();
        }
        k if k.is_hard_link() => {
            let Some(target) = entry.link_name()? else {
                return Err(io_err(format!("a link with no target: {}", path.display())));
            };
            let from = inside(root, target.as_ref(), false)?;
            remove(dest)?;
            std::fs::hard_link(&from, dest)
                .map_err(|e| io_err(format!("linking {}: {e}", path.display())))?;
        }
        k if k.is_file() || k.is_gnu_sparse() => {
            remove(dest)?;
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(dest)?;
            // At most what is left, plus one byte to tell it went over.
            let n = std::io::copy(&mut (&mut *entry).take(budget.bytes + 1), &mut f)?;
            if n > budget.bytes {
                return Err(bad(format!(
                    "the image unpacks to more than {} GiB",
                    MAX_UNPACKED_BYTES >> 30
                )));
            }
            budget.bytes -= n;
            std::os::unix::fs::chown(dest, Some(uid), Some(gid)).ok();
            // After the chown, which clears setuid and capabilities.
            std::fs::set_permissions(dest, std::fs::Permissions::from_mode(mode))?;
            set_attrs(dest)?;
        }
        // Devices and pipes: the machine's /dev is mounted over whatever
        // an image brings, and it has no business making any others.
        _ => return Ok(false),
    }
    Ok(true)
}

/// What a layer deleted, at its end: the contents of the directories it made opaque and the
/// paths it whited out, except what it wrote itself. Each path is resolved inside `root` now,
/// so a link written by the layer after the deletion was named is followed inside the root.
fn delete_after(
    root: &Path,
    emptied: Vec<PathBuf>,
    gone: Vec<(PathBuf, String)>,
    written: &HashSet<PathBuf>,
) -> IoResult<()> {
    if !emptied.is_empty() {
        // What was written and every directory on its way: a child of an opaque directory
        // stays if it is one of them.
        let mut kept: HashSet<&Path> = HashSet::new();
        for w in written {
            for a in w.ancestors() {
                if !kept.insert(a) {
                    break;
                }
            }
        }
        for dir in emptied {
            let dir = inside(root, &dir, true)?;
            for child in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                let p = child.path();
                if !kept.contains(p.as_path()) {
                    remove(&p)?;
                }
            }
        }
    }
    for (dir, name) in gone {
        let path = inside(root, &dir, true)?.join(name);
        if !written.contains(&path) {
            remove(&path)?;
        }
    }
    Ok(())
}

/// Decompress with what a node has already, `gzip` and `zstd`: the same
/// work, outside this process.
pub(super) fn unpack(
    blob: &Path,
    media_type: &str,
    root: &Path,
    budget: &mut Budget,
) -> IoResult<()> {
    let mut magic = [0u8; 4];
    let got = std::fs::File::open(blob)?.read(&mut magic)?;
    let tool = match (&magic[..got], media_type) {
        ([0x1f, 0x8b, ..], _) => Some("gzip"),
        ([0x28, 0xb5, 0x2f, 0xfd], _) => Some("zstd"),
        _ if media_type.ends_with("gzip") => Some("gzip"),
        _ => None,
    };
    let Some(tool) = tool else {
        return apply_layer(std::fs::File::open(blob)?, root, budget);
    };
    let mut child = Exec::new(tool)
        .args(["-dc"])
        .stdin(std::fs::File::open(blob)?)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| io_err(format!("running {tool}: {e}")))?;
    let out = child.stdout.take().expect("piped");
    let applied = apply_layer(out, root, budget);
    let status = child.wait_with_output()?;
    applied?;
    if !status.status.success() {
        return Err(io_err(format!(
            "{tool}: {}",
            String::from_utf8_lossy(&status.stderr).trim()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layer(build: impl FnOnce(&mut tar::Builder<Vec<u8>>)) -> Vec<u8> {
        let mut b = tar::Builder::new(Vec::new());
        build(&mut b);
        b.into_inner().unwrap()
    }

    fn file(b: &mut tar::Builder<Vec<u8>>, path: &str, data: &[u8]) {
        let mut h = tar::Header::new_gnu();
        h.set_size(data.len() as u64);
        h.set_mode(0o644);
        h.set_uid(0);
        h.set_gid(0);
        h.set_entry_type(tar::EntryType::Regular);
        b.append_data(&mut h, path, data).unwrap();
    }

    fn symlink(b: &mut tar::Builder<Vec<u8>>, path: &str, target: &str) {
        let mut h = tar::Header::new_gnu();
        h.set_size(0);
        h.set_mode(0o777);
        h.set_uid(0);
        h.set_gid(0);
        h.set_entry_type(tar::EntryType::Symlink);
        b.append_link(&mut h, path, target).unwrap();
    }

    #[test]
    fn a_link_from_an_earlier_layer_cannot_lead_out() {
        let host = tempfile::tempdir().unwrap();
        let root = host.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let outside = host.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        // Layer 1: x -> the host directory, absolute and relative.
        let l1 = layer(|b| {
            symlink(b, "x", outside.to_str().unwrap());
            symlink(b, "y", "../outside");
        });
        apply_layer(&l1[..], &root, &mut Budget::default()).unwrap();
        // Layer 2 writes through them.
        let l2 = layer(|b| {
            file(b, "x/passwd", b"owned");
            file(b, "y/shadow", b"owned");
        });
        apply_layer(&l2[..], &root, &mut Budget::default()).unwrap();
        assert_eq!(
            std::fs::read_dir(&outside).unwrap().count(),
            0,
            "wrote outside the root"
        );
        // Followed inside the root instead.
        assert!(
            root.join(outside.strip_prefix("/").unwrap())
                .join("passwd")
                .exists()
        );
    }

    #[test]
    fn whiteouts_remove_what_lower_layers_wrote() {
        let host = tempfile::tempdir().unwrap();
        let root = host.path();
        apply_layer(
            &layer(|b| {
                file(b, "a/1", b"1");
                file(b, "a/2", b"2");
                file(b, "b", b"b");
            })[..],
            root,
            &mut Budget::default(),
        )
        .unwrap();
        apply_layer(
            &layer(|b| {
                file(b, ".wh.b", b"");
                file(b, "a/.wh..wh..opq", b"");
                file(b, "a/3", b"3");
            })[..],
            root,
            &mut Budget::default(),
        )
        .unwrap();
        assert!(!root.join("b").exists());
        assert!(!root.join("a/1").exists());
        assert!(root.join("a/3").exists());
    }

    #[test]
    fn a_link_written_after_a_whiteout_cannot_lead_its_deletion_out() {
        let host = tempfile::tempdir().unwrap();
        let root = host.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let outside = host.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("keep"), b"host").unwrap();
        std::fs::write(outside.join("passwd"), b"host").unwrap();
        let to = outside.to_str().unwrap();
        // The deletions of a layer come at its end, after the links it wrote to the paths
        // they name: an opaque directory, and a whiteout, each then replaced by a link out.
        apply_layer(
            &layer(|b| {
                file(b, "a/.wh..wh..opq", b"");
                symlink(b, "a", to);
                file(b, "b/.wh.passwd", b"");
                symlink(b, "b", "../outside");
            })[..],
            &root,
            &mut Budget::default(),
        )
        .unwrap();
        assert!(
            outside.join("keep").exists(),
            "emptied a directory outside the root"
        );
        assert!(
            outside.join("passwd").exists(),
            "deleted a file outside the root"
        );
    }

    #[test]
    fn layers_that_unpack_too_far_are_refused() {
        let host = tempfile::tempdir().unwrap();
        let mut budget = Budget {
            bytes: 10,
            entries: 100,
        };
        apply_layer(
            &layer(|b| file(b, "a", b"12345"))[..],
            host.path(),
            &mut budget,
        )
        .unwrap();
        // The budget spans layers: 5 bytes are left.
        let e = apply_layer(
            &layer(|b| file(b, "b", b"123456"))[..],
            host.path(),
            &mut budget,
        )
        .unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidData);
        let mut budget = Budget {
            bytes: 100,
            entries: 1,
        };
        let e = apply_layer(
            &layer(|b| {
                file(b, "a", b"");
                file(b, "b", b"");
            })[..],
            host.path(),
            &mut budget,
        )
        .unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidData);
        let e = apply_layer(
            &layer(|b| file(b, "x/.wh...", b""))[..],
            host.path(),
            &mut Budget::default(),
        )
        .unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn extended_attributes_are_kept() {
        let host = tempfile::tempdir().unwrap();
        let root = host.path();
        let l = layer(|b| {
            b.append_pax_extensions([("SCHILY.xattr.user.towa", &b"yes"[..])])
                .unwrap();
            file(b, "f", b"x");
        });
        apply_layer(&l[..], root, &mut Budget::default()).unwrap();
        match xattr::get(root.join("f"), "user.towa") {
            Ok(v) => assert_eq!(v.as_deref(), Some(&b"yes"[..])),
            // Some filesystems under a tempdir refuse user xattrs.
            Err(e) => eprintln!("skipped: {e}"),
        }
    }
}
