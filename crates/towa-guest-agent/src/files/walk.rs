//! Resolving a path the way the guest's users cannot steer.
//!
//! The agent works as root, so a symlink an unprivileged user plants on the way (`~/dir ->
//! /etc`) would turn a write meant for the user's home into one over `/etc/shadow`, owned by
//! the user. The path is walked one component at a time from a directory held open
//! (`openat` with `O_PATH | O_NOFOLLOW`), so nothing can be swapped in behind the walk, and a
//! symlink is followed only when it is trusted:
//!
//! - its owner is root or the agent's own user, or it is the user a write is for, and
//! - the directory holding it is root's or belongs to the link's owner (a link of root's that a
//!   user hard-linked into their own directory is not followed; systemd's `chase()` has the
//!   same rule).
//!
//! A write that went through a link of the user it is for must end in a directory of that
//! user's: the file is the user's, so a link to `/etc/profile.d` would otherwise hand the user
//! a file there. Reads and stat have no user and follow root's links only.
//!
//! The image's own links (`/bin -> usr/bin`, `/var/run -> /run`, `/home -> /var/home`) are
//! root's in root's directories and keep working, and so do a user's links within their own
//! directories for a write as that user. Refusing every symlink (`openat2` with
//! `RESOLVE_NO_SYMLINKS`) would break the image's links, and doing the work with the user's
//! credentials (`setfsuid`) would change what `user` means (the owner of the result, not who
//! may write there).

use std::collections::VecDeque;
use std::ffi::{CString, OsStr, OsString};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path};

/// How many symlinks one path may lead through (the kernel's own limit).
const MAX_LINKS: usize = 40;

/// Whose symlinks are followed.
pub(super) struct Trust {
    /// Followed anywhere: root and the agent's own user.
    full: Vec<u32>,
    /// The user a write is for: followed, but the write must end in their directory.
    user: Option<u32>,
}

impl Trust {
    /// Root, the agent's own user, and `user` if any.
    pub(super) fn with(user: Option<u32>) -> Trust {
        // SAFETY: geteuid has no failure and no preconditions.
        let me = unsafe { libc::geteuid() };
        Trust {
            full: vec![0, me],
            user,
        }
    }

    #[cfg(test)]
    pub(super) fn only(full: &[u32], user: Option<u32>) -> Trust {
        Trust {
            full: full.to_vec(),
            user,
        }
    }

    fn is_full(&self, uid: u32) -> bool {
        self.full.contains(&uid)
    }

    pub(super) fn follows(&self, link_uid: u32, dir_uid: u32) -> bool {
        (self.is_full(link_uid) || self.user == Some(link_uid))
            && (dir_uid == 0 || dir_uid == link_uid)
    }
}

fn cstr(name: &OsStr) -> io::Result<CString> {
    CString::new(name.as_bytes()).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))
}

/// `openat(dir, name, flags)`, `O_CLOEXEC` always.
pub(super) fn open_at(dir: &OwnedFd, name: &OsStr, flags: i32, mode: u32) -> io::Result<OwnedFd> {
    let c = cstr(name)?;
    // SAFETY: a valid directory fd and a NUL-terminated name; the fd returned is ours.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            c.as_ptr(),
            flags | libc::O_CLOEXEC,
            mode as libc::c_uint,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a new fd that nothing else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// What `fd` (opened with `O_PATH | O_NOFOLLOW`) is, a symlink included.
pub(super) fn meta(fd: &OwnedFd) -> io::Result<std::fs::Metadata> {
    // A borrowed File: fstat on the fd, which stays open.
    let f = std::mem::ManuallyDrop::new(unsafe {
        // SAFETY: the fd is valid for as long as `fd` lives, and the File is never dropped.
        std::fs::File::from_raw_fd(fd.as_raw_fd())
    });
    f.metadata()
}

/// The target of the symlink `fd` refers to (opened with `O_PATH | O_NOFOLLOW`): read from the
/// fd itself, so the link read is the link checked.
fn read_link(fd: &OwnedFd) -> io::Result<OsString> {
    let mut buf = vec![0u8; libc::PATH_MAX as usize];
    // SAFETY: an empty path reads the link the fd refers to; the buffer is as long as said.
    let n = unsafe {
        libc::readlinkat(
            fd.as_raw_fd(),
            c"".as_ptr(),
            buf.as_mut_ptr().cast(),
            buf.len(),
        )
    };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    buf.truncate(n as usize);
    Ok(OsString::from_vec(buf))
}

fn root() -> io::Result<OwnedFd> {
    let flags = libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC;
    // SAFETY: a NUL-terminated path; the fd returned is ours.
    let fd = unsafe { libc::open(c"/".as_ptr(), flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a new fd that nothing else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn push_front(parts: &mut VecDeque<OsString>, path: &Path) {
    for c in path.components().rev() {
        match c {
            Component::Normal(n) => parts.push_front(n.to_owned()),
            Component::ParentDir => parts.push_front("..".into()),
            Component::CurDir | Component::RootDir | Component::Prefix(_) => {}
        }
    }
}

fn refused(link_uid: u32, dir_uid: u32) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!(
            "a symlink owned by uid {link_uid} in a directory of uid {dir_uid}: not followed \
             (only root's links, and for a write those of the user written for, are)"
        ),
    )
}

/// The directory `path` (absolute) ends in and its last name, every symlink on the way
/// resolved as trusted. With `follow_last`, a symlink at the end is resolved too, so the name
/// returned was no symlink when looked at; it is opened with `O_NOFOLLOW` all the same. A path
/// with no last name (`/`) gives the root and `.`.
pub(super) fn resolve(
    path: &Path,
    trust: &Trust,
    follow_last: bool,
) -> io::Result<(OwnedFd, OsString)> {
    let mut dir = root()?;
    let mut dir_uid = meta(&dir)?.uid();
    let mut parts = VecDeque::new();
    push_front(&mut parts, path);
    let mut links = 0;
    // The user whose link was followed, if any: the end must be in their directory.
    let mut via_user = None;
    let end = |dir: OwnedFd, dir_uid: u32, name: OsString, via_user: Option<u32>| match via_user {
        Some(uid) if dir_uid != uid => Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "a symlink of uid {uid} leads to a directory of uid {dir_uid}: \
                 a file of uid {uid} is not put there"
            ),
        )),
        _ => Ok((dir, name)),
    };
    while let Some(name) = parts.pop_front() {
        let last = parts.is_empty();
        if last && !follow_last {
            return end(dir, dir_uid, name, via_user);
        }
        let fd = open_at(&dir, &name, libc::O_PATH | libc::O_NOFOLLOW, 0)?;
        let m = meta(&fd)?;
        let ft = m.file_type();
        if ft.is_symlink() {
            if !trust.follows(m.uid(), dir_uid) {
                return Err(refused(m.uid(), dir_uid));
            }
            // A link with a second name: someone hard-linked it here (PID 1 is the agent, not
            // systemd, so fs.protected_hardlinks may be 0 and a guest user could hard-link
            // root's link into a directory of root's that anyone may write, such as /tmp).
            if m.nlink() > 1 {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "a symlink with more than one name is not followed",
                ));
            }
            if !trust.is_full(m.uid()) {
                via_user = Some(m.uid());
            }
            links += 1;
            if links > MAX_LINKS {
                return Err(io::Error::from_raw_os_error(libc::ELOOP));
            }
            let target = read_link(&fd)?;
            let target = Path::new(&target);
            if target.is_absolute() {
                dir = root()?;
                dir_uid = meta(&dir)?.uid();
            }
            push_front(&mut parts, target);
            if parts.is_empty() {
                // A link to "/" (or to "."): its directory is the end.
                return end(dir, dir_uid, ".".into(), via_user);
            }
            continue;
        }
        if last {
            return end(dir, dir_uid, name, via_user);
        }
        if !ft.is_dir() {
            return Err(io::Error::from_raw_os_error(libc::ENOTDIR));
        }
        // ".." from here is the real parent; whose it is decides as for any directory.
        dir_uid = m.uid();
        dir = fd;
    }
    end(dir, dir_uid, ".".into(), via_user)
}
