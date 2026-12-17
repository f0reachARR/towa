//! A machine's cgroup (v2): what runs of the machine is what its cgroup holds.
//!
//! Firecracker's jailer and gVisor's runsc each put the machine in
//! `/sys/fs/cgroup/<prefix>/<name>`. The cgroup, not a process found by its command line
//! (which any process can forge), says whether the machine runs; `cgroup.kill` kills all of
//! it; `cgroup.events` says when it is empty, with a file-modified event the moment it
//! changes; it is looked at again each second as well (a removed cgroup need not say so).

use std::future::Future;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::time::Duration;

use tokio::io::unix::AsyncFd;

use super::Result;
use super::disk::internal;

/// Where the cgroup v2 hierarchy is mounted.
pub(crate) const ROOT: &str = "/sys/fs/cgroup";

/// What resolves once a machine's processes are all gone.
pub type Ended = Pin<Box<dyn Future<Output = ()> + Send>>;

#[derive(Clone, Debug)]
pub(crate) struct Cgroup {
    path: PathBuf,
}

impl Cgroup {
    /// The cgroup `name` under the node's parent cgroup `prefix`.
    pub(crate) fn of(prefix: &str, name: &str) -> Self {
        Cgroup {
            path: Path::new(ROOT).join(prefix).join(name),
        }
    }

    #[cfg(test)]
    pub(crate) fn at(path: PathBuf) -> Self {
        Cgroup { path }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// The processes in the cgroup itself. A cgroup that is not there has none; any other
    /// failure to read it is an error, never "none" (which would tear down a live machine).
    pub(crate) fn procs(&self) -> Result<Vec<i32>> {
        match std::fs::read_to_string(self.path.join("cgroup.procs")) {
            Ok(s) => Ok(s.lines().filter_map(|l| l.trim().parse().ok()).collect()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
            Err(e) => Err(internal(format!(
                "reading {}: {e}",
                self.path.join("cgroup.procs").display()
            ))),
        }
    }

    /// Whether any process is in the cgroup or below it (`cgroup.events`). Errors as
    /// [`Cgroup::procs`].
    pub(crate) fn populated(&self) -> Result<bool> {
        let events = self.path.join("cgroup.events");
        match std::fs::read_to_string(&events) {
            Ok(s) => Ok(s
                .lines()
                .any(|l| l.split_whitespace().eq(["populated", "1"]))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(internal(format!("reading {}: {e}", events.display()))),
        }
    }

    /// Kills every process in the cgroup (it works on a stopped one too). Nothing to do for
    /// a cgroup that is not there.
    pub(crate) fn kill(&self) -> Result<()> {
        match std::fs::write(self.path.join("cgroup.kill"), "1") {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && !self.path.exists() => Ok(()),
            Err(e) => Err(internal(format!("killing {}: {e}", self.path.display()))),
        }
    }

    /// Removes the (empty) cgroup; idempotent.
    pub(crate) fn remove(&self) -> Result<()> {
        match std::fs::remove_dir(&self.path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(internal(format!("removing {}: {e}", self.path.display()))),
        }
    }

    /// Waits up to `within` for the cgroup to empty; whether it did.
    pub(crate) async fn wait_empty(&self, within: Duration) -> bool {
        tokio::time::timeout(within, self.clone().emptied())
            .await
            .is_ok()
    }

    /// Resolves once nothing is left in the cgroup (or it is gone). A cgroup that cannot be
    /// read counts as populated: this never resolves early.
    pub(crate) async fn emptied(self) {
        let events = self.path.join("cgroup.events");
        // The watch goes first: a change between the read and the watch is not missed.
        let watch = match Watch::new(&events) {
            Ok(w) => Some(w),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(e) => {
                no_watch(&self.path, &e);
                None
            }
        };
        // This cgroup's events file, kept: a cgroup of the same name made after this one is
        // removed (the slot taken by another machine) is not this one, and its processes do
        // not keep this waiting.
        let file = match std::fs::File::open(&events) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(e) => {
                tracing::debug!(cgroup = %self.path.display(), error = %e, "opening a cgroup's events");
                return self.polled().await;
            }
        };
        while !matches!(still_populated(&file, &events), Ok(false)) {
            next_change(watch.as_ref()).await;
        }
    }

    /// [`Cgroup::emptied`] by polling the events file's path.
    async fn polled(&self) {
        while !matches!(self.populated(), Ok(false)) {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// [`Cgroup::emptied`], boxed for a caller to keep.
    pub(crate) fn ended(&self) -> Ended {
        Box::pin(self.clone().emptied())
    }
}

/// Says once, at warn, that inotify ran out (`fs.inotify.max_user_instances` or
/// `max_user_watches`): from then on, cgroups without a watch are read every 100 ms.
fn no_watch(path: &Path, e: &std::io::Error) {
    use std::sync::atomic::{AtomicBool, Ordering};
    static WARNED: AtomicBool = AtomicBool::new(false);
    let exhausted = matches!(e.raw_os_error(), Some(libc::EMFILE | libc::ENOSPC));
    if exhausted && !WARNED.swap(true, Ordering::Relaxed) {
        tracing::warn!(cgroup = %path.display(), error = %e, "inotify ran out (raise fs.inotify.max_user_instances or max_user_watches); machines' cgroups are read every 100 ms instead (said once)");
    } else {
        tracing::debug!(cgroup = %path.display(), error = %e, "watching a cgroup; polling it instead");
    }
}

/// Waits for the watch's next event, or a second at most: a removed cgroup's file may never
/// say so (kernfs need not send IN_IGNORED). Without a watch (or with a broken one), 100 ms.
async fn next_change(watch: Option<&Watch>) {
    let wait = async {
        match watch {
            Some(w) => w.changed().await,
            None => Err(std::io::Error::other("no watch")),
        }
    };
    if let Ok(Err(_)) = tokio::time::timeout(Duration::from_secs(1), wait).await {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Whether the cgroup whose events file `file` is (opened at `path`) still holds processes:
/// not if the file is gone or `path` now names another (a cgroup made again), or if reading
/// it fails as a removed cgroup's does (ENODEV). Other errors are errors.
fn still_populated(file: &std::fs::File, path: &Path) -> std::io::Result<bool> {
    use std::os::unix::fs::{FileExt, MetadataExt};
    let mine = file.metadata()?;
    match std::fs::metadata(path) {
        Ok(now) if (now.dev(), now.ino()) == (mine.dev(), mine.ino()) => {}
        Ok(_) => return Ok(false),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    }
    let mut buf = [0u8; 256];
    let n = match file.read_at(&mut buf, 0) {
        Ok(n) => n,
        Err(e) if matches!(e.raw_os_error(), Some(libc::ENODEV | libc::ENOENT)) => {
            return Ok(false);
        }
        Err(e) => return Err(e),
    };
    Ok(String::from_utf8_lossy(&buf[..n])
        .lines()
        .any(|l| l.split_whitespace().eq(["populated", "1"])))
}

/// An inotify watch for one file's modifications (and its removal).
struct Watch {
    fd: AsyncFd<OwnedFd>,
}

impl Watch {
    fn new(path: &Path) -> std::io::Result<Self> {
        // SAFETY: no pointers; the fd is owned from here.
        let raw = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if raw < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: a fresh fd nothing else owns.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let c = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())
            .map_err(|_| std::io::Error::other("a path with a NUL"))?;
        // SAFETY: a NUL-terminated path that outlives the call.
        let wd = unsafe { libc::inotify_add_watch(fd.as_raw_fd(), c.as_ptr(), libc::IN_MODIFY) };
        if wd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: the OwnedFd is valid and stays open, and the same, while the AsyncFd owns it.
        let fd = unsafe { AsyncFd::register_with_interest(fd, tokio::io::Interest::READABLE) }
            .map_err(std::io::Error::from)?;
        Ok(Watch { fd })
    }

    /// Waits for the next event and drains what is queued.
    async fn changed(&self) -> std::io::Result<()> {
        let mut guard = self.fd.readable().await?;
        let mut buf = [0u8; 1024];
        loop {
            // SAFETY: reads into a buffer of the length given.
            let n = unsafe {
                libc::read(
                    self.fd.get_ref().as_raw_fd(),
                    buf.as_mut_ptr().cast(),
                    buf.len(),
                )
            };
            if n > 0 {
                continue;
            }
            let e = std::io::Error::last_os_error();
            if n < 0 && e.kind() == std::io::ErrorKind::WouldBlock {
                guard.clear_ready();
                return Ok(());
            }
            return Err(if n == 0 {
                std::io::Error::other("inotify closed")
            } else {
                e
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake(populated: bool) -> (tempfile::TempDir, Cgroup) {
        let dir = tempfile::tempdir().unwrap();
        let cg = Cgroup::at(dir.path().join("m1"));
        std::fs::create_dir(cg.path()).unwrap();
        set(&cg, populated);
        (dir, cg)
    }

    fn set(cg: &Cgroup, populated: bool) {
        std::fs::write(
            cg.path().join("cgroup.events"),
            format!("populated {}\nfrozen 0\n", u8::from(populated)),
        )
        .unwrap();
    }

    #[test]
    fn populated_is_read_from_the_events() {
        let (_d, cg) = fake(true);
        assert!(cg.populated().unwrap());
        set(&cg, false);
        assert!(!cg.populated().unwrap());
        let gone = Cgroup::at(cg.path().join("nothing"));
        assert!(!gone.populated().unwrap());
        assert_eq!(gone.procs().unwrap(), Vec::<i32>::new());
        gone.kill().unwrap();
    }

    #[tokio::test]
    async fn emptied_resolves_when_the_cgroup_empties() {
        let (_d, cg) = fake(true);
        let ended = cg.ended();
        let waiting = tokio::spawn(ended);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!waiting.is_finished());
        set(&cg, false);
        tokio::time::timeout(Duration::from_secs(2), waiting)
            .await
            .expect("resolved on the change")
            .unwrap();
    }

    #[tokio::test]
    async fn emptied_resolves_when_the_cgroup_goes() {
        let (_d, cg) = fake(true);
        let waiting = tokio::spawn(cg.ended());
        tokio::time::sleep(Duration::from_millis(50)).await;
        std::fs::remove_dir_all(cg.path()).unwrap();
        tokio::time::timeout(Duration::from_secs(2), waiting)
            .await
            .expect("resolved on the removal")
            .unwrap();
        assert!(cg.wait_empty(Duration::from_millis(10)).await);
    }

    #[tokio::test]
    async fn a_cgroup_made_again_under_the_name_is_not_waited_for() {
        let (_d, cg) = fake(true);
        let waiting = tokio::spawn(cg.ended());
        tokio::time::sleep(Duration::from_millis(50)).await;
        std::fs::remove_dir_all(cg.path()).unwrap();
        std::fs::create_dir(cg.path()).unwrap();
        set(&cg, true);
        tokio::time::timeout(Duration::from_secs(3), waiting)
            .await
            .expect("resolved: the cgroup waited for is gone")
            .unwrap();
    }

    #[tokio::test]
    async fn a_populated_cgroup_is_waited_for() {
        let (_d, cg) = fake(true);
        assert!(!cg.wait_empty(Duration::from_millis(100)).await);
    }
}
