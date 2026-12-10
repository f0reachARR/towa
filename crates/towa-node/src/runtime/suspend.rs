//! What the runtimes share for suspend (stage 1f): where a suspended machine's image is kept,
//! the marker that says it is the machine's truth, the room it needs, and the parts of a
//! runtime's fingerprint that come from the host.
//!
//! A machine's image lives in `<dir>/<sha256 of its id>/`, outside any jail or sandbox
//! directory: those go when nothing runs. The image is the machine's truth exactly while the
//! marker (`suspended.json`) is there, written last by a suspend (by a rename) and removed by a
//! restore before the machine runs again: the image only holds against the disk as it was.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use towa_node_proto::v1::ErrorKind;

use super::disk::internal;
use super::{Failure, Result};

pub const MARKER: &str = "suspended.json";

/// The marker's contents.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Marker {
    /// The runtime's fingerprint when the image was made.
    pub fingerprint: String,
    /// Firecracker: the image's memory is the base plus `diff`, not yet merged.
    #[serde(default)]
    pub diff_pending: bool,
}

/// The images of one runtime class.
#[derive(Clone, Debug)]
pub struct Images {
    dir: PathBuf,
}

impl Images {
    pub fn new(dir: PathBuf) -> Result<Self> {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(&dir).map_err(|e| internal(format!("{}: {e}", dir.display())))?;
        // Guest memory: the tenants' data.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| internal(format!("{}: {e}", dir.display())))?;
        Ok(Images { dir })
    }

    /// The machine's image directory (whether or not it exists). Named by a hash: a machine id
    /// may be any printable text without `/`, `..` included.
    pub fn of(&self, id: &str) -> PathBuf {
        self.dir
            .join(&hex::encode(Sha256::digest(id.as_bytes()))[..32])
    }

    pub fn marker(&self, id: &str) -> Result<Option<Marker>> {
        let path = self.of(id).join(MARKER);
        match std::fs::read(&path) {
            Ok(b) => serde_json::from_slice(&b)
                .map(Some)
                .map_err(|e| internal(format!("{}: {e}", path.display()))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(internal(format!("{}: {e}", path.display()))),
        }
    }

    /// Writes the marker whole (a rename), and makes it durable.
    pub fn commit(&self, id: &str, m: &Marker) -> Result<()> {
        let dir = self.of(id);
        let tmp = dir.join(".suspended.json.new");
        let io = |e: std::io::Error| internal(format!("writing {}: {e}", tmp.display()));
        std::fs::write(&tmp, serde_json::to_vec(m).expect("JSON")).map_err(io)?;
        std::fs::File::open(&tmp)
            .and_then(|f| f.sync_all())
            .map_err(io)?;
        std::fs::rename(&tmp, dir.join(MARKER)).map_err(io)?;
        sync_dir(&dir)
    }

    /// Removes the marker: the image is no longer the machine's truth.
    pub fn uncommit(&self, id: &str) -> Result<()> {
        let dir = self.of(id);
        match std::fs::remove_file(dir.join(MARKER)) {
            Ok(()) => sync_dir(&dir),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(internal(format!("{}: {e}", dir.display()))),
        }
    }

    /// Removes the machine's image directory, the marker first: a removal cut short leaves no
    /// marker over a half image. Idempotent.
    pub fn remove(&self, id: &str) -> Result<()> {
        let dir = self.of(id);
        if dir.exists() {
            self.uncommit(id)?;
        }
        match std::fs::remove_dir_all(&dir) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(internal(format!("removing {}: {e}", dir.display()))),
        }
    }

    /// Makes the machine's image directory.
    pub fn make(&self, id: &str) -> Result<PathBuf> {
        let dir = self.of(id);
        std::fs::create_dir_all(&dir).map_err(|e| internal(format!("{}: {e}", dir.display())))?;
        Ok(dir)
    }

    /// Fails unless the images' filesystem has `bytes` free and some more: a suspend that ran
    /// out of room halfway would only have to undo itself.
    pub fn check_room(&self, bytes: u64) -> Result<()> {
        let free = free_bytes(&self.dir)?;
        let want = bytes + 256 * 1024 * 1024;
        if free < want {
            return Err(Failure::retry(
                ErrorKind::NoCapacity,
                format!(
                    "not enough room for the image: {} MiB free, {} MiB needed",
                    free >> 20,
                    want >> 20
                ),
            ));
        }
        Ok(())
    }
}

fn sync_dir(dir: &Path) -> Result<()> {
    std::fs::File::open(dir)
        .and_then(|f| f.sync_all())
        .map_err(|e| internal(format!("syncing {}: {e}", dir.display())))
}

fn free_bytes(path: &Path) -> Result<u64> {
    let c = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).expect("no NUL in paths");
    // SAFETY: statvfs fills the struct; the path is NUL-terminated.
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut s) } != 0 {
        return Err(internal(format!(
            "statvfs {}: {}",
            path.display(),
            std::io::Error::last_os_error()
        )));
    }
    Ok(s.f_bavail as u64 * s.f_frsize as u64)
}

/// What of the host a restore depends on: its kernel and its CPU's features. Hashed into the
/// runtime classes' fingerprints (sandstorm learned that both break restores).
pub fn host_identity() -> String {
    let kernel = std::fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default();
    let cpuinfo = std::fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
    // x86 says `flags`, ARM64 `Features`; the first CPU stands for all.
    let features = cpuinfo
        .lines()
        .find(|l| l.starts_with("flags") || l.starts_with("Features"))
        .and_then(|l| l.split_once(':'))
        .map(|(_, v)| v.trim().to_owned())
        .unwrap_or_default();
    format!("kernel={} cpu={features}", kernel.trim())
}

/// A file's SHA-256, hex.
pub fn file_hash(path: &Path) -> Result<String> {
    let bytes =
        std::fs::read(path).map_err(|e| internal(format!("reading {}: {e}", path.display())))?;
    Ok(hex::encode(Sha256::digest(bytes)))
}

/// `<kind>:<16 hex digits>` of the parts.
pub fn fingerprint(kind: &str, parts: &[&str]) -> String {
    let mut h = Sha256::new();
    for p in parts {
        h.update(p.as_bytes());
        h.update([0]);
    }
    format!("{kind}:{}", &hex::encode(h.finalize())[..16])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_id_never_names_a_path_outside() {
        let dir = tempfile::tempdir().unwrap();
        let images = Images::new(dir.path().join("i")).unwrap();
        for id in ["..", ".", "a/../b", "m1"] {
            let p = images.of(id);
            assert_eq!(p.parent().unwrap(), dir.path().join("i"), "{id}");
        }
    }

    #[test]
    fn the_marker_is_there_once_committed() {
        let dir = tempfile::tempdir().unwrap();
        let images = Images::new(dir.path().join("i")).unwrap();
        assert_eq!(images.marker("m1").unwrap(), None);
        images.make("m1").unwrap();
        let m = Marker {
            fingerprint: "f".into(),
            diff_pending: true,
        };
        images.commit("m1", &m).unwrap();
        assert_eq!(images.marker("m1").unwrap(), Some(m));
        images.uncommit("m1").unwrap();
        assert_eq!(images.marker("m1").unwrap(), None);
        images.remove("m1").unwrap();
        images.remove("m1").unwrap();
        assert!(!images.of("m1").exists());
    }

    #[test]
    fn fingerprints_change_with_any_part() {
        assert_ne!(fingerprint("k", &["a", "b"]), fingerprint("k", &["ab", ""]));
        assert_eq!(fingerprint("k", &["a"]), fingerprint("k", &["a"]));
    }
}
