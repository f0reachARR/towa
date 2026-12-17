//! Paths inside a directory a machine can write (a jail's root, a sandbox's `io/`), opened by
//! root without following any link the machine may have put there, in any component.
//!
//! Every path is resolved with `openat2(RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS)` from the
//! directory itself, and the inode found is checked for what it should be before root acts on
//! it: a socket before connecting, a regular file of the jail's user before taking it out.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::net::UnixStream;

fn cstr(p: &Path) -> std::io::Result<std::ffi::CString> {
    std::ffi::CString::new(p.as_os_str().as_encoded_bytes())
        .map_err(|_| std::io::Error::other("a path with a NUL"))
}

/// `openat2(dir, rel, flags)` resolved beneath `dir`, through no link.
fn openat2(dir: &OwnedFd, rel: &Path, flags: libc::c_int) -> std::io::Result<OwnedFd> {
    let c = cstr(rel)?;
    // SAFETY: zeroed is a valid open_how (all fields are integers).
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags = (flags | libc::O_CLOEXEC) as u64;
    how.resolve = libc::RESOLVE_BENEATH | libc::RESOLVE_NO_SYMLINKS | libc::RESOLVE_NO_MAGICLINKS;
    // SAFETY: a NUL-terminated path and a struct of the size given, both outliving the call.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            dir.as_raw_fd(),
            c.as_ptr(),
            &how as *const libc::open_how,
            std::mem::size_of::<libc::open_how>(),
        )
    };
    if fd < 0 {
        let e = std::io::Error::last_os_error();
        if e.raw_os_error() == Some(libc::ENOSYS) {
            return Err(std::io::Error::other(
                "openat2 is not there: towa-node needs Linux 5.6 or later",
            ));
        }
        return Err(e);
    }
    // SAFETY: a fresh fd nothing else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(fd as libc::c_int) })
}

/// The directory itself, not through a link at its last component (its parents belong to
/// root).
fn open_dir(dir: &Path) -> std::io::Result<OwnedFd> {
    let c = cstr(dir)?;
    // SAFETY: a NUL-terminated path.
    let fd = unsafe {
        libc::open(
            c.as_ptr(),
            libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: a fresh fd nothing else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn fstat(fd: &OwnedFd) -> std::io::Result<std::fs::Metadata> {
    // The O_PATH fd's own inode, through its magic link.
    std::fs::metadata(format!("/proc/self/fd/{}", fd.as_raw_fd()))
}

/// A Unix socket at `rel` beneath `dir`, a directory the machine can write.
#[derive(Clone, Debug)]
pub(crate) struct Socket {
    pub(crate) dir: PathBuf,
    pub(crate) rel: PathBuf,
}

impl Socket {
    pub(crate) fn new(dir: PathBuf, rel: impl Into<PathBuf>) -> Self {
        Socket {
            dir,
            rel: rel.into(),
        }
    }

    pub(crate) fn display(&self) -> String {
        self.dir.join(&self.rel).display().to_string()
    }

    /// The socket's inode, checked to be a socket.
    fn open(&self) -> std::io::Result<OwnedFd> {
        use std::os::unix::fs::FileTypeExt;
        let fd = openat2(&open_dir(&self.dir)?, &self.rel, libc::O_PATH)?;
        if !fstat(&fd)?.file_type().is_socket() {
            return Err(std::io::Error::other(format!(
                "{} is not a socket",
                self.display()
            )));
        }
        Ok(fd)
    }

    /// Whether the socket is there (and is a socket).
    pub(crate) fn exists(&self) -> bool {
        self.open().is_ok()
    }

    /// Connects to that very inode, within 2 seconds (a hung machine must not hang its stop).
    pub(crate) async fn connect(&self) -> std::io::Result<UnixStream> {
        let fd = self.open()?;
        let via = format!("/proc/self/fd/{}", fd.as_raw_fd());
        let s = tokio::time::timeout(Duration::from_secs(2), UnixStream::connect(via))
            .await
            .map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::TimedOut, "connect timed out")
            })??;
        drop(fd);
        Ok(s)
    }
}

/// Moves the file `name` out of `dir` (a jail's root, which the jail's user `uid` can write)
/// to `to` (in a directory only root can reach), then makes it root's and 0600. Refused
/// unless it is a regular file of `uid` with no other link: never a link, a FIFO, a device,
/// or a hard link to a file the jail may only read (the kernel, the initramfs).
pub(crate) fn take_out(dir: &Path, name: &str, uid: u32, to: &Path) -> std::io::Result<()> {
    let d = open_dir(dir)?;
    let fd = openat2(&d, Path::new(name), libc::O_PATH | libc::O_NOFOLLOW)?;
    let m = fstat(&fd)?;
    if !m.file_type().is_file() || m.uid() != uid || m.nlink() != 1 {
        return Err(std::io::Error::other(format!(
            "{name} in {} is not a regular file of uid {uid} with one link",
            dir.display()
        )));
    }
    // Root's and 0600 first, then linked at `to`: the checked inode itself, not whatever the
    // name holds by then (the jail can swap it in between; a rename would move the swapped-in
    // thing, a directory of the jail's, into root's directory).
    // SAFETY: an empty path with AT_EMPTY_PATH names the fd's own inode.
    let me = unsafe { libc::geteuid() };
    if unsafe { libc::fchownat(fd.as_raw_fd(), c"".as_ptr(), me, me, libc::AT_EMPTY_PATH) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    use std::os::unix::fs::PermissionsExt;
    let via = cstr(Path::new(&format!("/proc/self/fd/{}", fd.as_raw_fd())))?;
    std::fs::set_permissions(
        Path::new(&format!("/proc/self/fd/{}", fd.as_raw_fd())),
        std::fs::Permissions::from_mode(0o600),
    )?;
    // Linked at a fresh name beside `to`, then renamed over it: `to` (a diff's base) is never
    // missing, whatever fails.
    let mut tmp = to.as_os_str().to_owned();
    // One take per machine at a time: a fixed name, which one left by a crash is removed at.
    tmp.push(".taking");
    let tmp = PathBuf::from(tmp);
    let _ = std::fs::remove_file(&tmp);
    let dst = cstr(&tmp)?;
    // SAFETY: NUL-terminated paths that outlive the call. Following the fd's magic link
    // links its inode (an O_PATH fd included), with no capability needed.
    if unsafe {
        libc::linkat(
            libc::AT_FDCWD,
            via.as_ptr(),
            libc::AT_FDCWD,
            dst.as_ptr(),
            libc::AT_SYMLINK_FOLLOW,
        )
    } != 0
    {
        return Err(std::io::Error::last_os_error());
    }
    let changed = |why: String| {
        let _ = std::fs::remove_file(&tmp);
        std::io::Error::other(format!(
            "{name} in {} changed while it was taken: {why}",
            dir.display()
        ))
    };
    // The jail's name goes. If it no longer names the file (swapped), what is there now goes
    // or stays in the jail, and the file must have no name left in the jail: it has two links
    // (`tmp` and one the jail made) otherwise.
    let from = cstr(Path::new(name))?;
    // SAFETY: a NUL-terminated path that outlives the call.
    if unsafe { libc::unlinkat(d.as_raw_fd(), from.as_ptr(), 0) } != 0 {
        return Err(changed(std::io::Error::last_os_error().to_string()));
    }
    let links = fstat(&fd).map_err(|e| changed(e.to_string()))?.nlink();
    if links != 1 {
        return Err(changed(format!("{links} links")));
    }
    std::fs::rename(&tmp, to).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// Hard-links the image file `from` (root's, in a directory only root can reach) as `name` in
/// the fresh jail root `dir`, and gives it to the jail's user `uid`, 0600.
pub(crate) fn give_in(from: &Path, dir: &Path, name: &str, uid: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let to = dir.join(name);
    std::fs::hard_link(from, &to)?;
    std::os::unix::fs::lchown(&to, Some(uid), Some(uid))?;
    // The link was just made by root in a jail nothing runs in yet: a regular file.
    std::fs::set_permissions(&to, std::fs::Permissions::from_mode(0o600))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn me() -> u32 {
        // SAFETY: no pointers.
        unsafe { libc::geteuid() }
    }

    #[test]
    fn a_regular_file_of_the_jail_is_taken_out_as_roots_0600() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let (jail, keep) = (d.path().join("jail"), d.path().join("keep"));
        std::fs::create_dir_all(&jail).unwrap();
        std::fs::create_dir_all(&keep).unwrap();
        std::fs::write(jail.join("snap.mem"), b"memory").unwrap();
        take_out(&jail, "snap.mem", me(), &keep.join("memory")).unwrap();
        assert!(!jail.join("snap.mem").exists());
        let m = std::fs::metadata(keep.join("memory")).unwrap();
        assert_eq!(m.permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::read(keep.join("memory")).unwrap(), b"memory");
    }

    #[test]
    fn what_is_at_the_destination_is_replaced_or_kept_whole() {
        let d = tempfile::tempdir().unwrap();
        let (jail, keep) = (d.path().join("jail"), d.path().join("keep"));
        std::fs::create_dir_all(&jail).unwrap();
        std::fs::create_dir_all(&keep).unwrap();
        std::fs::write(keep.join("vmstate"), b"base").unwrap();
        // Refused: the base stays.
        std::fs::write(jail.join("snap.vmstate"), b"new").unwrap();
        assert!(take_out(&jail, "snap.vmstate", me() + 1, &keep.join("vmstate")).is_err());
        assert_eq!(std::fs::read(keep.join("vmstate")).unwrap(), b"base");
        // Taken: replaced, nothing else left beside it.
        take_out(&jail, "snap.vmstate", me(), &keep.join("vmstate")).unwrap();
        assert_eq!(std::fs::read(keep.join("vmstate")).unwrap(), b"new");
        assert_eq!(std::fs::read_dir(&keep).unwrap().count(), 1);
    }

    #[test]
    fn links_fifos_and_shared_files_are_refused() {
        let d = tempfile::tempdir().unwrap();
        let (jail, keep) = (d.path().join("jail"), d.path().join("keep"));
        std::fs::create_dir_all(&jail).unwrap();
        std::fs::create_dir_all(&keep).unwrap();
        let shared = d.path().join("vmlinux");
        std::fs::write(&shared, b"kernel").unwrap();
        // A symlink to the kernel in place of the snapshot.
        std::os::unix::fs::symlink(&shared, jail.join("snap.vmstate")).unwrap();
        assert!(take_out(&jail, "snap.vmstate", me(), &keep.join("vmstate")).is_err());
        // A hard link to it.
        std::fs::hard_link(&shared, jail.join("snap.mem")).unwrap();
        assert!(take_out(&jail, "snap.mem", me(), &keep.join("memory")).is_err());
        // A FIFO (an open for reading would block).
        let fifo = cstr(&jail.join("fifo")).unwrap();
        // SAFETY: a NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        assert!(take_out(&jail, "fifo", me(), &keep.join("fifo")).is_err());
        // A file of another user.
        std::fs::write(jail.join("other"), b"x").unwrap();
        assert!(take_out(&jail, "other", me() + 1, &keep.join("other")).is_err());
        // Through a linked directory.
        std::os::unix::fs::symlink(&keep, jail.join("run")).unwrap();
        std::fs::write(keep.join("x"), b"x").unwrap();
        assert!(take_out(&jail, "run/x", me(), &keep.join("y")).is_err());
        assert!(!keep.join("memory").exists() && !keep.join("vmstate").exists());
        assert_eq!(std::fs::read(&shared).unwrap(), b"kernel");
    }

    #[tokio::test]
    async fn sockets_are_reached_through_no_link() {
        let d = tempfile::tempdir().unwrap();
        let (jail, other) = (d.path().join("jail"), d.path().join("other"));
        std::fs::create_dir_all(jail.join("run")).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let _real = std::os::unix::net::UnixListener::bind(jail.join("run/api.sock")).unwrap();
        let _elsewhere = std::os::unix::net::UnixListener::bind(other.join("api.sock")).unwrap();
        let ok = Socket::new(jail.clone(), "run/api.sock");
        assert!(ok.exists());
        ok.connect().await.unwrap();
        // A link at the last component, or at a directory on the way.
        std::os::unix::fs::symlink(other.join("api.sock"), jail.join("v.sock")).unwrap();
        assert!(Socket::new(jail.clone(), "v.sock").connect().await.is_err());
        std::fs::rename(jail.join("run"), jail.join("run.old")).unwrap();
        std::os::unix::fs::symlink(&other, jail.join("run")).unwrap();
        assert!(!Socket::new(jail.clone(), "run/api.sock").exists());
        // Not a socket.
        std::fs::write(jail.join("file"), b"").unwrap();
        assert!(!Socket::new(jail, "file").exists());
    }
}
