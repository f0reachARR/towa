//! Files in the machine: read, write (whole, through a temporary file and a
//! rename), stat. Done as root: the machine is the boundary. Everything else
//! (listing, removing, moving) is an exec away.

use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use towa_guest_proto::v1::{ErrorDetail, ErrorKind, FileInfo, FileKind};

use crate::exec::{CHUNK, lookup_user};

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

/// Reads `length` bytes from `offset` (0: to the end), chunk by chunk.
pub fn read(
    path: &str,
    offset: u64,
    length: u64,
    mut chunk: impl FnMut(Vec<u8>) -> bool,
) -> Result<(), ErrorDetail> {
    let p = absolute(path)?;
    let mut f = std::fs::File::open(&p).map_err(|e| io_error(&p, e))?;
    if f.metadata().map_err(|e| io_error(&p, e))?.is_dir() {
        return Err(invalid(format!("{path}: a directory")));
    }
    f.seek(SeekFrom::Start(offset))
        .map_err(|e| io_error(&p, e))?;
    let mut left = if length == 0 { u64::MAX } else { length };
    let mut buf = vec![0; CHUNK];
    while left > 0 {
        let want = (left.min(CHUNK as u64)) as usize;
        let n = f.read(&mut buf[..want]).map_err(|e| io_error(&p, e))?;
        if n == 0 {
            break;
        }
        left -= n as u64;
        if !chunk(buf[..n].to_vec()) {
            break;
        }
    }
    Ok(())
}

/// A file being written: a temporary file beside it, renamed over it at the
/// end, so a write cut short leaves no half file.
pub struct Writer {
    path: PathBuf,
    tmp: PathBuf,
    file: Option<std::fs::File>,
    mode: u32,
    owner: Option<(u32, u32)>,
    size: u64,
    /// Renamed into place: nothing to remove.
    done: bool,
}

impl Writer {
    pub fn create(path: &str, mode: u32, user: &str) -> Result<Writer, ErrorDetail> {
        let p = absolute(path)?;
        let name = p
            .file_name()
            .ok_or_else(|| invalid(format!("{path}: no file name")))?
            .to_string_lossy()
            .into_owned();
        let dir = p.parent().unwrap_or(Path::new("/"));
        if !dir.is_dir() {
            return Err(invalid(format!("{}: no such directory", dir.display())));
        }
        if p.is_dir() {
            return Err(invalid(format!("{path}: a directory")));
        }
        let owner = if user.is_empty() {
            None
        } else {
            let u = lookup_user(Path::new("/etc/passwd"), user).map_err(|e| invalid(e.message))?;
            Some((u.uid, u.gid))
        };
        let tmp = dir.join(format!(".{name}.towa-{}", uuid::Uuid::new_v4()));
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| io_error(&tmp, e))?;
        Ok(Writer {
            path: p,
            tmp,
            file: Some(file),
            mode: if mode == 0 { 0o644 } else { mode & 0o7777 },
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
        f.write_all(data).map_err(|e| io_error(&self.tmp, e))?;
        self.size += data.len() as u64;
        Ok(())
    }

    /// Owner, mode, fsync, then the rename. Returns the size. If any step
    /// fails, the temporary file goes (on drop).
    pub fn finish(mut self) -> Result<u64, ErrorDetail> {
        let f = self.file.take().expect("open until finished");
        // The owner first: chown clears the setuid and setgid bits.
        if let Some((uid, gid)) = self.owner {
            std::os::unix::fs::fchown(&f, Some(uid), Some(gid))
                .map_err(|e| io_error(&self.tmp, e))?;
        }
        f.set_permissions(std::fs::Permissions::from_mode(self.mode))
            .map_err(|e| io_error(&self.tmp, e))?;
        f.sync_all().map_err(|e| io_error(&self.tmp, e))?;
        drop(f);
        std::fs::rename(&self.tmp, &self.path).map_err(|e| io_error(&self.path, e))?;
        self.done = true;
        // The rename itself, durable.
        if let Some(dir) = self.path.parent()
            && let Ok(d) = std::fs::File::open(dir)
        {
            let _ = d.sync_all();
        }
        Ok(self.size)
    }
}

impl Drop for Writer {
    /// A write that did not finish leaves nothing.
    fn drop(&mut self) {
        if !self.done {
            let _ = std::fs::remove_file(&self.tmp);
        }
    }
}

pub fn stat(path: &str) -> Result<FileInfo, ErrorDetail> {
    let p = absolute(path)?;
    let m = std::fs::symlink_metadata(&p).map_err(|e| io_error(&p, e))?;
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
mod tests {
    use super::*;

    /// A finish that fails (here the rename: the target became a directory)
    /// leaves no temporary file behind.
    #[test]
    fn a_failed_finish_leaves_nothing() {
        let dir = std::env::temp_dir().join(format!("towa-files-fail-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("t");
        let mut w = Writer::create(target.to_str().unwrap(), 0o644, "").unwrap();
        w.write(b"data").unwrap();
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("keep"), b"").unwrap();
        assert!(w.finish().is_err());
        let left: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left, vec![std::ffi::OsString::from("t")]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn written_whole_read_in_parts_and_never_half() {
        let dir = std::env::temp_dir().join(format!("towa-files-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("f");
        let p = path.to_str().unwrap();
        let mut w = Writer::create(p, 0o640, "").unwrap();
        w.write(b"hello ").unwrap();
        w.write(b"world").unwrap();
        assert!(!path.exists(), "visible before it was finished");
        assert_eq!(w.finish().unwrap(), 11);
        let mut got = vec![];
        read(p, 6, 3, |c| {
            got.extend(c);
            true
        })
        .unwrap();
        assert_eq!(got, b"wor");
        let st = stat(p).unwrap();
        assert_eq!((st.size, st.mode, st.kind()), (11, 0o640, FileKind::File));
        // Cut short: nothing new, the old file as it was.
        let mut w = Writer::create(p, 0, "").unwrap();
        w.write(b"partial").unwrap();
        drop(w);
        assert_eq!(std::fs::read(&path).unwrap(), b"hello world");
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            1,
            "a temporary file stayed"
        );
        assert!(read("relative", 0, 0, |_| true).is_err());
        assert!(read(dir.to_str().unwrap(), 0, 0, |_| true).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
