use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

use super::*;

fn me() -> u32 {
    // SAFETY: no preconditions.
    unsafe { libc::geteuid() }
}

fn s(p: &Path) -> &str {
    p.to_str().unwrap()
}

fn read_all(path: &str, trust: &Trust) -> Result<Vec<u8>, ErrorDetail> {
    let mut got = vec![];
    read_from(open_read_as(path, 0, trust)?, path, 0, |c| {
        got.extend(c);
        true
    })?;
    Ok(got)
}

/// A finish that fails (here the rename: the target became a directory)
/// leaves no temporary file behind.
#[test]
fn a_failed_finish_leaves_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("t");
    let mut w = Writer::create(s(&target), 0o644, "").unwrap();
    w.write(b"data").unwrap();
    std::fs::create_dir(&target).unwrap();
    std::fs::write(target.join("keep"), b"").unwrap();
    assert!(w.finish().is_err());
    let left: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(left, vec![std::ffi::OsString::from("t")]);
}

#[test]
fn written_whole_read_in_parts_and_never_half() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("f");
    let p = s(&path);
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
        std::fs::read_dir(dir.path()).unwrap().count(),
        1,
        "a temporary file stayed"
    );
    assert!(read("relative", 0, 0, |_| true).is_err());
    assert!(read(s(dir.path()), 0, 0, |_| true).is_err());
}

/// A link a user made on the way (`~/dir -> /etc`) is not followed for root's work (the test
/// runs unprivileged: its own uid plays the user, root stays root); for a write as that user
/// it is, as long as it leads into the user's own directory.
#[test]
fn a_users_symlink_on_the_way_is_followed_only_for_that_user() {
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("real");
    std::fs::create_dir(&real).unwrap();
    std::fs::write(real.join("secret"), b"s").unwrap();
    symlink(&real, dir.path().join("link")).unwrap();
    let through = dir.path().join("link/f");
    let root = Trust::only(&[0], None);

    let e = Writer::create_as(s(&through), 0, None, &root)
        .err()
        .expect("followed a user's link as root");
    assert!(e.message.contains("symlink owned by uid"), "{}", e.message);
    assert!(read_all(s(&dir.path().join("link/secret")), &root).is_err());
    assert!(stat_as(s(&dir.path().join("link/secret")), &root).is_err());
    // The link itself, at the end, is still there to see.
    let st = stat_as(s(&dir.path().join("link")), &root).unwrap();
    assert_eq!(st.kind(), FileKind::Symlink);

    let user = Trust::only(&[0], Some(me()));
    let mut w = Writer::create_as(s(&through), 0, None, &user).unwrap();
    w.write(b"x").unwrap();
    w.finish().unwrap();
    assert_eq!(std::fs::read(real.join("f")).unwrap(), b"x");
}

/// A link with a second name (root's, hard-linked into /tmp when fs.protected_hardlinks is 0)
/// is not followed, whoever owns it.
#[test]
fn a_hard_linked_symlink_is_not_followed() {
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("real");
    std::fs::create_dir(&real).unwrap();
    std::fs::write(real.join("f"), b"s").unwrap();
    symlink(&real, dir.path().join("link")).unwrap();
    let mine = Trust::only(&[me()], None);
    assert_eq!(
        read_all(s(&dir.path().join("link/f")), &mine).unwrap(),
        b"s"
    );
    // linkat without AT_SYMLINK_FOLLOW names the symlink itself.
    std::fs::hard_link(dir.path().join("link"), dir.path().join("again")).unwrap();
    let e = read_all(s(&dir.path().join("again/f")), &mine)
        .expect_err("followed a hard-linked symlink");
    assert!(e.message.contains("more than one name"), "{}", e.message);
}

/// The user's own link to a directory not theirs (`~/scripts -> /etc/profile.d`): a file of
/// the user's is not put there.
#[test]
fn a_users_link_does_not_put_their_file_in_others_directories() {
    let dir = tempfile::tempdir().unwrap();
    // The root directory is root's.
    let parent = Path::new("/");
    symlink(parent, dir.path().join("out")).unwrap();
    let name = format!("towa-should-not-exist-{}", std::process::id());
    let user = Trust::only(&[0], Some(me()));
    let e = Writer::create_as(s(&dir.path().join("out").join(&name)), 0, None, &user)
        .err()
        .expect("put a file through the user's link into root's directory");
    assert!(e.message.contains("is not put there"), "{}", e.message);
    assert!(!parent.join(&name).exists());
}

/// The image's links are root's in root's directories: followed (`/proc/self` stands in).
#[test]
fn roots_links_are_followed() {
    let got = read_all("/proc/self/status", &Trust::only(&[0], None)).unwrap();
    assert!(got.starts_with(b"Name:"));
}

#[test]
fn who_may_own_a_link_followed() {
    let t = Trust::only(&[0], Some(1000));
    assert!(t.follows(0, 0));
    assert!(t.follows(1000, 1000));
    assert!(t.follows(1000, 0), "the user's link in /tmp");
    assert!(
        !t.follows(0, 1000),
        "root's link hard-linked into a user's directory"
    );
    assert!(!t.follows(1001, 1001));
    assert!(!t.follows(1000, 1001));
    assert!(!Trust::only(&[0], None).follows(1000, 1000));
}

/// A write over a link replaces the link; its target stays as it was.
#[test]
fn a_link_at_the_end_is_replaced_not_followed() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("target");
    std::fs::write(&target, b"keep").unwrap();
    let link = dir.path().join("l");
    symlink(&target, &link).unwrap();
    let mut w = Writer::create_as(s(&link), 0, None, &Trust::only(&[0], None)).unwrap();
    w.write(b"new").unwrap();
    w.finish().unwrap();
    assert_eq!(std::fs::read(&target).unwrap(), b"keep");
    assert!(std::fs::symlink_metadata(&link).unwrap().is_file());
    assert_eq!(std::fs::read(&link).unwrap(), b"new");
}

#[test]
fn links_in_a_loop_end() {
    let dir = tempfile::tempdir().unwrap();
    symlink("b", dir.path().join("a")).unwrap();
    symlink("a", dir.path().join("b")).unwrap();
    let e = read_all(s(&dir.path().join("a")), &Trust::only(&[0, me()], None)).unwrap_err();
    assert!(e.message.contains("symbolic links"), "{}", e.message);
}

/// A FIFO is refused at once, not read (which would wait for a writer forever).
#[test]
fn a_fifo_is_not_read() {
    let dir = tempfile::tempdir().unwrap();
    let fifo = dir.path().join("fifo");
    let c = CString::new(s(&fifo)).unwrap();
    // SAFETY: a NUL-terminated path.
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    let e = read_all(s(&fifo), &Trust::only(&[0], None)).unwrap_err();
    assert!(e.message.contains("not a regular file"), "{}", e.message);
}

/// No mode: an existing file keeps its permissions, a new one is 0644.
#[test]
fn no_mode_keeps_an_existing_files_permissions() {
    let dir = tempfile::tempdir().unwrap();
    let old = dir.path().join("old");
    std::fs::write(&old, b"1").unwrap();
    std::fs::set_permissions(&old, std::fs::Permissions::from_mode(0o600)).unwrap();
    for (path, want) in [(old, 0o600), (dir.path().join("new"), 0o644)] {
        let mut w = Writer::create(s(&path), 0, "").unwrap();
        w.write(b"2").unwrap();
        w.finish().unwrap();
        let m = std::fs::metadata(&path).unwrap();
        assert_eq!(m.mode() & 0o7777, want, "{}", path.display());
    }
}
