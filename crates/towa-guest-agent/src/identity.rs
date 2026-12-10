//! The machine's own identity on its disk (ADR 4): what a commit carries from one machine to the
//! machines made from its image, made anew the first time a disk runs as another machine.
//!
//! The disk records the machine it last ran as (`RECORD`). Hello names the machine towa-node
//! runs; when the two differ, this is the machine's first boot: its machine-id, SSH host keys,
//! the random seed and the egress CA a previous machine trusted are replaced or removed, and
//! only then is the record written. A disk cut off midway does it again at the next boot.

use std::io::Write;
use std::path::{Path, PathBuf};

/// Where the disk records the machine it last ran as.
pub const RECORD: &str = "var/lib/towa/machine-id";

/// The machine-id files a distribution may have (the D-Bus one is often a link to the first).
const MACHINE_IDS: &[&str] = &["etc/machine-id", "var/lib/dbus/machine-id"];
const SSH_DIR: &str = "etc/ssh";
const SSH_KEY_PREFIX: &str = "ssh_host_";
/// systemd's saved entropy: machines from one image would start from the same seed.
const RANDOM_SEEDS: &[&str] = &["var/lib/systemd/random-seed"];
/// Where images keep `ssh-keygen`.
const SSH_KEYGEN: &[&str] = &[
    "usr/bin/ssh-keygen",
    "bin/ssh-keygen",
    "usr/local/bin/ssh-keygen",
];

fn io(what: &Path, e: impl std::fmt::Display) -> String {
    format!("{}: {e}", what.display())
}

/// The machine the disk under `root` last ran as; empty if none.
pub fn previous(root: &Path) -> String {
    std::fs::read_to_string(root.join(RECORD))
        .map(|s| s.trim().to_owned())
        .unwrap_or_default()
}

/// What `renew` did, for the log.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Renewed {
    pub machine_id: bool,
    pub ssh_keys: usize,
    pub ssh_regenerated: bool,
}

/// Makes `machine`'s identity on the disk under `root`, if the disk last ran as another machine
/// (or none). Returns what it did, or None if the disk already is this machine's.
pub fn ensure(root: &Path, machine: &str) -> Result<Option<Renewed>, String> {
    if machine.is_empty() || previous(root) == machine {
        return Ok(None);
    }
    let renewed = renew(root)?;
    write_atomically(&root.join(RECORD), format!("{machine}\n").as_bytes())?;
    Ok(Some(renewed))
}

fn renew(root: &Path) -> Result<Renewed, String> {
    let mut done = Renewed::default();
    // A new machine-id where the image has one. An empty file means "make one at boot" to
    // systemd and stays as it is; none at all is left alone.
    let id = new_machine_id()?;
    for f in MACHINE_IDS {
        let path = root.join(f);
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.file_type().is_file() || meta.len() == 0 {
            continue;
        }
        write_atomically(&path, format!("{id}\n").as_bytes())?;
        done.machine_id = true;
    }
    // SSH host keys go; made again where the image can (sshd will not start without them).
    let ssh = root.join(SSH_DIR);
    if let Ok(entries) = std::fs::read_dir(&ssh) {
        for e in entries.flatten() {
            if e.file_name().to_string_lossy().starts_with(SSH_KEY_PREFIX) {
                std::fs::remove_file(e.path()).map_err(|err| io(&e.path(), err))?;
                done.ssh_keys += 1;
            }
        }
    }
    if done.ssh_keys > 0
        && root == Path::new("/")
        && let Some(keygen) = SSH_KEYGEN
            .iter()
            .map(|p| root.join(p))
            .find(|p| p.is_file())
    {
        let out = std::process::Command::new(&keygen)
            .arg("-A")
            .output()
            .map_err(|e| io(&keygen, e))?;
        if !out.status.success() {
            return Err(format!(
                "ssh-keygen -A: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        done.ssh_regenerated = true;
    }
    for f in RANDOM_SEEDS {
        let path = root.join(f);
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(io(&path, e)),
        }
    }
    // The CA of the egress proxy a previous machine went out through: this machine trusts only
    // the one it is configured with (Configure puts it back if it goes out the same way).
    crate::egress::remove_ca(root)?;
    Ok(done)
}

/// 32 lowercase hex digits from the kernel's random numbers, as systemd writes them.
fn new_machine_id() -> Result<String, String> {
    let mut b = [0u8; 16];
    let n = unsafe { libc::getrandom(b.as_mut_ptr().cast(), b.len(), 0) };
    if n != b.len() as isize {
        return Err(format!("getrandom: {}", std::io::Error::last_os_error()));
    }
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

/// Writes `path` through a file beside it, synced, then renamed over it.
fn write_atomically(path: &Path, content: &[u8]) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| io(dir, e))?;
    }
    let tmp: PathBuf = path.with_extension("towa-tmp");
    let mut f = std::fs::File::create(&tmp).map_err(|e| io(&tmp, e))?;
    f.write_all(content).map_err(|e| io(&tmp, e))?;
    f.sync_all().map_err(|e| io(&tmp, e))?;
    std::fs::rename(&tmp, path).map_err(|e| io(path, e))?;
    if let Some(dir) = path.parent()
        && let Ok(d) = std::fs::File::open(dir)
    {
        let _ = d.sync_all();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        std::fs::create_dir_all(r.join("etc/ssh")).unwrap();
        std::fs::create_dir_all(r.join("var/lib/dbus")).unwrap();
        std::fs::create_dir_all(r.join("var/lib/systemd")).unwrap();
        std::fs::write(
            r.join("etc/machine-id"),
            "0123456789abcdef0123456789abcdef\n",
        )
        .unwrap();
        std::fs::write(
            r.join("var/lib/dbus/machine-id"),
            "0123456789abcdef0123456789abcdef\n",
        )
        .unwrap();
        std::fs::write(r.join("etc/ssh/ssh_host_ed25519_key"), "key").unwrap();
        std::fs::write(r.join("etc/ssh/ssh_host_ed25519_key.pub"), "pub").unwrap();
        std::fs::write(r.join("etc/ssh/sshd_config"), "conf").unwrap();
        std::fs::write(r.join("var/lib/systemd/random-seed"), "seed").unwrap();
        d
    }

    #[test]
    fn a_disk_running_as_another_machine_gets_its_own_identity_once() {
        let d = tree();
        let r = d.path();
        let done = ensure(r, "mch_a").unwrap().expect("renewed");
        assert!(done.machine_id);
        assert_eq!(done.ssh_keys, 2);
        let id = std::fs::read_to_string(r.join("etc/machine-id")).unwrap();
        assert_ne!(id.trim(), "0123456789abcdef0123456789abcdef");
        assert_eq!(id.trim().len(), 32);
        assert_eq!(
            std::fs::read_to_string(r.join("var/lib/dbus/machine-id")).unwrap(),
            id
        );
        assert!(!r.join("etc/ssh/ssh_host_ed25519_key").exists());
        assert!(r.join("etc/ssh/sshd_config").exists());
        assert!(!r.join("var/lib/systemd/random-seed").exists());
        assert_eq!(previous(r), "mch_a");

        // The same machine again: nothing changes.
        assert_eq!(ensure(r, "mch_a").unwrap(), None);
        assert_eq!(
            std::fs::read_to_string(r.join("etc/machine-id")).unwrap(),
            id
        );
        // No machine named (a Hello that does not say): nothing either.
        assert_eq!(ensure(r, "").unwrap(), None);

        // Another machine from the same disk: another id.
        ensure(r, "mch_b").unwrap().expect("renewed");
        assert_ne!(
            std::fs::read_to_string(r.join("etc/machine-id")).unwrap(),
            id
        );
        assert_eq!(previous(r), "mch_b");
    }

    #[test]
    fn an_empty_or_missing_machine_id_is_left_for_the_image_to_make() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        std::fs::create_dir_all(r.join("etc")).unwrap();
        std::fs::write(r.join("etc/machine-id"), "").unwrap();
        let done = ensure(r, "mch_a").unwrap().unwrap();
        assert!(!done.machine_id);
        assert_eq!(
            std::fs::read_to_string(r.join("etc/machine-id")).unwrap(),
            ""
        );
        assert!(!r.join("var/lib/dbus/machine-id").exists());
    }

    #[test]
    fn the_egress_ca_of_a_previous_machine_goes() {
        let d = tree();
        let r = d.path();
        std::fs::create_dir_all(r.join("etc/ssl/certs")).unwrap();
        std::fs::write(r.join("etc/ssl/certs/ca-certificates.crt"), "public\n").unwrap();
        let pem = "-----BEGIN CERTIFICATE-----\nAAA\n-----END CERTIFICATE-----\n";
        crate::egress::install_ca(r, pem.as_bytes()).unwrap();
        ensure(r, "mch_a").unwrap().unwrap();
        assert_eq!(
            std::fs::read_to_string(r.join("etc/ssl/certs/ca-certificates.crt")).unwrap(),
            "public\n"
        );
        assert!(
            !r.join("usr/local/share/ca-certificates/towa-egress.crt")
                .exists()
        );
    }
}
