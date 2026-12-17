//! Files in the machine: read, write (whole, through a temporary file and a
//! rename), stat. Done as root: the machine is the boundary. Everything else
//! (listing, removing, moving) is an exec away.
//!
//! Paths are resolved by `walk`: a symlink a guest user planted on the way is not followed
//! (only root's, and for a write those of the user written for), so a user cannot steer a
//! root's write or read elsewhere. Reads take regular files only: a FIFO or a device would
//! block or do more than read.

mod walk;

use std::ffi::{CString, OsStr, OsString};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use towa_guest_proto::v1::{ErrorDetail, ErrorKind, FileInfo, FileKind};

use crate::exec::{CHUNK, lookup_user};
use walk::{Trust, meta, open_at, resolve};

/// A new file's mode when the write names none.
const NEW_MODE: u32 = 0o644;

fn invalid(message: impl Into<String>) -> ErrorDetail {
    ErrorDetail::new(ErrorKind::InvalidArgument, message)
}

fn io_error(path: &Path, e: std::io::Error) -> ErrorDetail {
    // Not found and permission are the caller's to fix, like a bad path.
    invalid(format!("{}: {e}", path.display()))
}

fn absolute(path: &str) -> Result<PathBuf, ErrorDetail> {
    let p = PathBuf::from(path);
    if !p.is_absolute() {
        return Err(invalid(format!("{path}: not an absolute path")));
    }
    Ok(p)
}

/// A name from a path or made here: no NUL inside.
fn cstr(name: &OsStr) -> CString {
    CString::new(name.as_bytes()).unwrap_or_default()
}

/// The regular file at `path`, open for reading at `offset`. Errors are the call's, before
/// any byte is sent.
pub fn open_read(path: &str, offset: u64) -> Result<std::fs::File, ErrorDetail> {
    open_read_as(path, offset, &Trust::with(None))
}

fn open_read_as(path: &str, offset: u64, trust: &Trust) -> Result<std::fs::File, ErrorDetail> {
    let p = absolute(path)?;
    let err = |e| io_error(&p, e);
    let (dir, name) = resolve(&p, trust, true).map_err(err)?;
    // What it is before opening it: opening a device may do more than read.
    let probe = open_at(&dir, &name, libc::O_PATH | libc::O_NOFOLLOW, 0).map_err(err)?;
    let m = meta(&probe).map_err(err)?;
    if m.is_dir() {
        return Err(invalid(format!("{path}: a directory")));
    }
    if !m.is_file() {
        return Err(invalid(format!("{path}: not a regular file")));
    }
    // Non-blocking: if a FIFO took its place meanwhile, the open does not wait for a writer.
    let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY;
    let mut f = std::fs::File::from(open_at(&dir, &name, flags, 0).map_err(err)?);
    let now = f.metadata().map_err(err)?;
    if !now.is_file() || (now.dev(), now.ino()) != (m.dev(), m.ino()) {
        return Err(invalid(format!("{path}: changed while opened")));
    }
    f.seek(SeekFrom::Start(offset)).map_err(err)?;
    Ok(f)
}

/// Reads `length` bytes (0: to the end) of `f`, chunk by chunk.
pub fn read_from(
    mut f: std::fs::File,
    path: &str,
    length: u64,
    mut chunk: impl FnMut(Vec<u8>) -> bool,
) -> Result<(), ErrorDetail> {
    let mut left = if length == 0 { u64::MAX } else { length };
    while left > 0 {
        let want = left.min(CHUNK as u64);
        // Each chunk read into a buffer of its own and handed on as it is.
        let mut buf = Vec::with_capacity(want as usize);
        let n = (&mut f)
            .take(want)
            .read_to_end(&mut buf)
            .map_err(|e| io_error(Path::new(path), e))?;
        if n == 0 {
            break;
        }
        left -= n as u64;
        if !chunk(buf) {
            break;
        }
    }
    Ok(())
}

/// Reads `length` bytes from `offset` (0: to the end), chunk by chunk.
pub fn read(
    path: &str,
    offset: u64,
    length: u64,
    chunk: impl FnMut(Vec<u8>) -> bool,
) -> Result<(), ErrorDetail> {
    read_from(open_read(path, offset)?, path, length, chunk)
}

/// A file being written: a temporary file beside it, renamed over it at the
/// end, so a write cut short leaves no half file. Both are named in the directory held open.
pub struct Writer {
    path: PathBuf,
    dir: OwnedFd,
    name: OsString,
    tmp: OsString,
    file: Option<std::fs::File>,
    mode: u32,
    owner: Option<(u32, u32)>,
    size: u64,
    /// Renamed into place: nothing to remove.
    done: bool,
}

impl Writer {
    /// A write of `path`, owned by `user` (empty: the agent's user). `mode` 0 keeps an
    /// existing file's permission bits and makes a new file `NEW_MODE`.
    pub fn create(path: &str, mode: u32, user: &str) -> Result<Writer, ErrorDetail> {
        let owner = if user.is_empty() {
            None
        } else {
            let u = lookup_user(Path::new("/etc/passwd"), user).map_err(|e| invalid(e.message))?;
            Some((u.uid, u.gid))
        };
        Self::create_as(path, mode, owner, &Trust::with(owner.map(|o| o.0)))
    }

    fn create_as(
        path: &str,
        mode: u32,
        owner: Option<(u32, u32)>,
        trust: &Trust,
    ) -> Result<Writer, ErrorDetail> {
        let p = absolute(path)?;
        if p.file_name().is_none() {
            return Err(invalid(format!("{path}: no file name")));
        }
        let err = |e| io_error(&p, e);
        // The last name is not followed: the rename replaces a link there, not its target.
        let (dir, name) = resolve(&p, trust, false).map_err(err)?;
        let existing = match open_at(&dir, &name, libc::O_PATH | libc::O_NOFOLLOW, 0) {
            Ok(fd) => Some(meta(&fd).map_err(err)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(err(e)),
        };
        if existing.as_ref().is_some_and(|m| m.is_dir()) {
            return Err(invalid(format!("{path}: a directory")));
        }
        // Kept from a file replaced: its permissions, not setuid, setgid or sticky.
        let mode = match (mode, existing) {
            (0, Some(m)) if m.is_file() => m.mode() & 0o777,
            (0, _) => NEW_MODE,
            (m, _) => m & 0o7777,
        };
        let tmp = OsString::from(format!(
            ".{}.towa-{}",
            name.to_string_lossy(),
            uuid::Uuid::new_v4()
        ));
        let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW;
        let fd = open_at(&dir, &tmp, flags, 0o600).map_err(err)?;
        Ok(Writer {
            path: p,
            dir,
            name,
            tmp,
            file: Some(std::fs::File::from(fd)),
            mode,
            owner,
            size: 0,
            done: false,
        })
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn write(&mut self, data: &[u8]) -> Result<(), ErrorDetail> {
        let f = self.file.as_mut().expect("open until finished");
        f.write_all(data).map_err(|e| io_error(&self.path, e))?;
        self.size += data.len() as u64;
        Ok(())
    }

    /// Owner, mode, fsync, then the rename. Returns the size. If any step
    /// fails, the temporary file goes (on drop).
    pub fn finish(mut self) -> Result<u64, ErrorDetail> {
        let f = self.file.take().expect("open until finished");
        let path = self.path.clone();
        let err = |e| io_error(&path, e);
        // The owner first: chown clears the setuid and setgid bits.
        if let Some((uid, gid)) = self.owner {
            std::os::unix::fs::fchown(&f, Some(uid), Some(gid)).map_err(err)?;
        }
        f.set_permissions(std::fs::Permissions::from_mode(self.mode))
            .map_err(err)?;
        f.sync_all().map_err(err)?;
        drop(f);
        let (tmp, name) = (cstr(&self.tmp), cstr(&self.name));
        let d = self.dir.as_raw_fd();
        // SAFETY: both names NUL-terminated, both in the directory held open.
        if unsafe { libc::renameat(d, tmp.as_ptr(), d, name.as_ptr()) } != 0 {
            return Err(err(std::io::Error::last_os_error()));
        }
        self.done = true;
        // The rename itself, durable.
        let flags = libc::O_RDONLY | libc::O_DIRECTORY;
        if let Ok(d) = open_at(&self.dir, OsStr::new("."), flags, 0) {
            let _ = std::fs::File::from(d).sync_all();
        }
        Ok(self.size)
    }
}

impl Drop for Writer {
    /// A write that did not finish leaves nothing.
    fn drop(&mut self) {
        if !self.done {
            let tmp = cstr(&self.tmp);
            // SAFETY: a NUL-terminated name in the directory held open.
            unsafe { libc::unlinkat(self.dir.as_raw_fd(), tmp.as_ptr(), 0) };
        }
    }
}

pub fn stat(path: &str) -> Result<FileInfo, ErrorDetail> {
    stat_as(path, &Trust::with(None))
}

fn stat_as(path: &str, trust: &Trust) -> Result<FileInfo, ErrorDetail> {
    let p = absolute(path)?;
    let err = |e| io_error(&p, e);
    // The last name as it is (a symlink is reported as one), the way there resolved.
    let (dir, name) = resolve(&p, trust, false).map_err(err)?;
    let fd = open_at(&dir, &name, libc::O_PATH | libc::O_NOFOLLOW, 0).map_err(err)?;
    let m = meta(&fd).map_err(err)?;
    let ft = m.file_type();
    let kind = if ft.is_symlink() {
        FileKind::Symlink
    } else if ft.is_dir() {
        FileKind::Directory
    } else if ft.is_file() {
        FileKind::File
    } else {
        FileKind::Other
    };
    Ok(FileInfo {
        size: m.len(),
        kind: kind as i32,
        mode: m.mode() & 0o7777,
        uid: m.uid(),
        gid: m.gid(),
        mtime_ms: m.mtime() * 1000 + m.mtime_nsec() / 1_000_000,
    })
}

#[cfg(test)]
mod tests;
