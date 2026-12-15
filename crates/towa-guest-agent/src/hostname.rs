//! The machine's hostname, as Hello names it: the kernel's, `/etc/hostname`, and a line in
//! `/etc/hosts` that resolves it. Written at every boot, not only the first: a disk committed
//! from another machine carries that machine's files.

use std::path::Path;

/// Ends the line of `/etc/hosts` this agent writes (and takes away again at the next boot).
/// The rest of the file is left as it is.
pub const HOSTS_MARK: &str = "# towa: this machine's hostname";

/// The address the hostname resolves to, as Debian and Ubuntu do: not 127.0.0.1, which
/// `localhost` names.
const HOSTNAME_ADDRESS: &str = "127.0.1.1";

/// Sets `name` as the hostname of the machine whose root is `root`: the kernel's (only with
/// `kernel`: an agent run by hand must not rename its host), `/etc/hostname` and `/etc/hosts`.
/// Returns what failed; the machine boots all the same.
pub fn apply(root: &Path, name: &str, kernel: bool) -> Vec<String> {
    let mut failed = Vec::new();
    if kernel {
        // SAFETY: a pointer and length of a live buffer.
        let rc = unsafe { libc::sethostname(name.as_ptr().cast(), name.len()) };
        if rc != 0 {
            failed.push(format!("sethostname: {}", std::io::Error::last_os_error()));
        }
    }
    let etc = root.join("etc");
    let hostname = etc.join("hostname");
    let want = format!("{name}\n");
    if std::fs::read_to_string(&hostname).ok().as_deref() != Some(want.as_str())
        && let Err(e) = replace(&hostname, want.as_bytes())
    {
        failed.push(format!("{}: {e}", hostname.display()));
    }
    let hosts = etc.join("hosts");
    let existing = match std::fs::read_to_string(&hosts) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => {
            failed.push(format!("{}: {e}", hosts.display()));
            return failed;
        }
    };
    let next = hosts_with(&existing, name);
    if next != existing
        && let Err(e) = replace(&hosts, next.as_bytes())
    {
        failed.push(format!("{}: {e}", hosts.display()));
    }
    failed
}

/// Writes `content` to `path` whole: a temporary file beside it, then a rename, so that a
/// machine cut off midway keeps the old file. A link (`/etc/hosts` to elsewhere) is written
/// through in place instead, so that it stays a link.
fn replace(path: &Path, content: &[u8]) -> std::io::Result<()> {
    if path
        .symlink_metadata()
        .is_ok_and(|m| m.file_type().is_symlink())
    {
        return std::fs::write(path, content);
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".towa-tmp");
    let tmp = std::path::PathBuf::from(tmp);
    let written = (|| {
        let mut f = std::fs::File::create(&tmp)?;
        std::io::Write::write_all(&mut f, content)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

/// `existing` (a hosts file) with the line this agent wrote before, and any other line for
/// [`HOSTNAME_ADDRESS`] (an image's, naming the host it was made on), replaced by one for
/// `name`; `localhost` added if nothing names it (images from `docker export` have an empty
/// file). The rest is left as it is.
pub fn hosts_with(existing: &str, name: &str) -> String {
    let kept: Vec<&str> = existing
        .lines()
        .filter(|l| {
            !l.trim_end().ends_with(HOSTS_MARK)
                && l.split('#').next().unwrap_or("").split_whitespace().next()
                    != Some(HOSTNAME_ADDRESS)
        })
        .collect();
    let names_localhost = kept.iter().any(|l| {
        let mut f = l.split('#').next().unwrap_or("").split_whitespace();
        f.next() == Some("127.0.0.1") && f.any(|n| n == "localhost")
    });
    let mut out = String::new();
    if !names_localhost {
        out.push_str("127.0.0.1\tlocalhost\n::1\tlocalhost ip6-localhost ip6-loopback\n");
    }
    for l in kept {
        out.push_str(l);
        out.push('\n');
    }
    out.push_str(&format!("{HOSTNAME_ADDRESS}\t{name}\t{HOSTS_MARK}\n"));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_get_one_line_for_the_hostname() {
        let empty = hosts_with("", "dev");
        assert_eq!(
            empty,
            format!(
                "127.0.0.1\tlocalhost\n::1\tlocalhost ip6-localhost ip6-loopback\n127.0.1.1\tdev\t{HOSTS_MARK}\n"
            )
        );
        // Again, or as another machine: still one line, the old one gone; the rest kept.
        let ubuntu = "127.0.0.1 localhost\n# a note\n10.0.0.9 db\n";
        let once = hosts_with(ubuntu, "a");
        let again = hosts_with(&once, "b");
        assert_eq!(
            again,
            format!("127.0.0.1 localhost\n# a note\n10.0.0.9 db\n127.0.1.1\tb\t{HOSTS_MARK}\n")
        );
        assert_eq!(hosts_with(&again, "b"), again);
        // An image's line for 127.0.1.1 names another host: it goes.
        assert_eq!(
            hosts_with("127.0.0.1 localhost\n127.0.1.1 debian\n", "b"),
            format!("127.0.0.1 localhost\n127.0.1.1\tb\t{HOSTS_MARK}\n")
        );
        // A localhost only in a comment does not count.
        assert!(hosts_with("# 127.0.0.1 localhost\n", "a").starts_with("127.0.0.1\tlocalhost\n"));
    }

    #[test]
    fn files_are_written_without_the_kernel() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("etc")).unwrap();
        std::fs::write(dir.path().join("etc/hostname"), "old\n").unwrap();
        assert!(apply(dir.path(), "new", false).is_empty());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("etc/hostname")).unwrap(),
            "new\n"
        );
        let hosts = std::fs::read_to_string(dir.path().join("etc/hosts")).unwrap();
        assert!(hosts.contains("127.0.1.1\tnew\t"), "{hosts}");
        // No /etc: reported, not a panic.
        let bare = tempfile::tempdir().unwrap();
        assert!(!apply(bare.path(), "x", false).is_empty());
    }
}
