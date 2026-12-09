//! A machine's console log, on a small tmpfs of its own.
//!
//! The guest decides what goes into its console (gVisor: PID 1's stdout and
//! stderr; Firecracker: the serial port), so the file must not grow on the
//! host's disk. While the machine lives, the console is `log_dir/<name>/console`
//! on a tmpfs of [`SIZE`]; once full, further output is dropped. When the
//! machine is torn down, the last [`TAIL`] bytes are kept on disk as
//! `log_dir/<name>.console` (for a failed start, say) and the tmpfs goes.

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use super::Result;
use super::disk::{internal, is_mounted, unmount};

/// The tmpfs: room for the console, nothing else.
pub const SIZE: &str = "4m";
/// What is kept on the host's disk after the machine is gone.
pub const TAIL: u64 = 64 * 1024;

fn dir(log_dir: &Path, name: &str) -> PathBuf {
    log_dir.join(name)
}

/// The live console, as given to the process that writes it.
pub fn path(log_dir: &Path, name: &str) -> PathBuf {
    dir(log_dir, name).join("console")
}

/// Mounts the console's tmpfs (once) and opens the console afresh, for the
/// machine's process: stdout and stderr.
pub fn open(log_dir: &Path, name: &str) -> Result<(File, File)> {
    let d = dir(log_dir, name);
    std::fs::create_dir_all(&d).map_err(|e| internal(format!("console: {e}")))?;
    std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700))
        .map_err(|e| internal(format!("console: {e}")))?;
    if !is_mounted(&d) {
        let src = c"towa-console";
        let fstype = c"tmpfs";
        let target = std::ffi::CString::new(d.as_os_str().as_encoded_bytes())
            .map_err(|_| internal("console: a path with a NUL"))?;
        let data =
            std::ffi::CString::new(format!("size={SIZE},nr_inodes=4,mode=700")).expect("no NUL");
        // SAFETY: NUL-terminated strings that outlive the call.
        let rc = unsafe {
            libc::mount(
                src.as_ptr(),
                target.as_ptr(),
                fstype.as_ptr(),
                libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC,
                data.as_ptr().cast(),
            )
        };
        if rc != 0 {
            return Err(internal(format!(
                "mounting the console of {name}: {}",
                std::io::Error::last_os_error()
            )));
        }
    }
    let f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(0o600)
        .open(path(log_dir, name))
        .map_err(|e| internal(format!("console: {e}")))?;
    let g = f
        .try_clone()
        .map_err(|e| internal(format!("console: {e}")))?;
    Ok((f, g))
}

/// Keeps the console's tail on disk and removes the tmpfs. Idempotent. The
/// writer must be gone (an unmount is never lazy).
pub async fn close(log_dir: &Path, name: &str) -> Result<()> {
    let d = dir(log_dir, name);
    if is_mounted(&d) {
        if let Ok(tail) = read_tail(&path(log_dir, name)) {
            let kept = log_dir.join(format!("{name}.console"));
            let written = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .custom_flags(libc::O_NOFOLLOW)
                .mode(0o600)
                .open(&kept)
                .and_then(|mut f| f.write_all(&tail));
            if let Err(e) = written {
                tracing::warn!(console = %kept.display(), error = %e, "keeping the console's tail");
            }
        }
        unmount(&d).await?;
    }
    match std::fs::remove_dir(&d) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(internal(format!("removing {}: {e}", d.display())))
        }
        _ => Ok(()),
    }
}

fn read_tail(p: &Path) -> std::io::Result<Vec<u8>> {
    let mut f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(p)?;
    let len = f.metadata()?.len();
    f.seek(SeekFrom::Start(len.saturating_sub(TAIL)))?;
    let mut out = vec![];
    f.take(TAIL).read_to_end(&mut out)?;
    Ok(out)
}
