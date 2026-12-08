//! Spike for stage 1a (PoC item 10). Not the real towa-guest-agent.
//!
//! As PID 1 from an initramfs: mount /dev/vda (the Image) and move the root onto it
//! without exec'ing anything from it, so this binary keeps running from the
//! initramfs. Then answer one request per vsock connection on port 52:
//!   `info`             pid, exe, root mount, uptime, boot id
//!   `exec ARG...`      run ARG... and return the exit code and output
//!   `sh LINE`          run `sh -c LINE` (needs a shell in the Image)

use std::ffi::CString;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::{FromRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::process::Command;

const PORT: u32 = 52;

fn cstr(s: &str) -> CString {
    CString::new(s).unwrap()
}

fn check(rc: libc::c_int, what: &str) -> Result<(), String> {
    if rc == 0 {
        Ok(())
    } else {
        Err(format!("{what}: {}", std::io::Error::last_os_error()))
    }
}

fn mount(src: &str, dst: &str, fstype: &str, flags: libc::c_ulong) -> Result<(), String> {
    let _ = std::fs::create_dir_all(dst);
    let (s, d, t) = (cstr(src), cstr(dst), cstr(fstype));
    let t_ptr = if fstype.is_empty() { std::ptr::null() } else { t.as_ptr() };
    check(
        unsafe { libc::mount(s.as_ptr(), d.as_ptr(), t_ptr, flags, std::ptr::null()) },
        &format!("mount {src} on {dst}"),
    )
}

/// Move the root from the initramfs onto /dev/vda, keeping this process (PID 1)
/// and its executable, which stays mapped from the initramfs.
fn boot() -> Result<(), String> {
    mount("devtmpfs", "/dev", "devtmpfs", 0)?;
    mount("proc", "/proc", "proc", 0)?;
    mount("sysfs", "/sys", "sysfs", 0)?;
    for _ in 0..200 {
        if std::path::Path::new("/dev/vda").exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    mount("/dev/vda", "/newroot", "ext4", 0)?;
    mount("tmpfs", "/newroot/run", "tmpfs", libc::MS_NOSUID | libc::MS_NODEV)?;
    for d in ["dev", "proc", "sys"] {
        mount(&format!("/{d}"), &format!("/newroot/{d}"), "", libc::MS_MOVE)?;
    }
    // rootfs (the initramfs) cannot be pivot_root'ed: move the new root over it and chroot.
    check(unsafe { libc::chdir(cstr("/newroot").as_ptr()) }, "chdir /newroot")?;
    mount(".", "/", "", libc::MS_MOVE)?;
    check(unsafe { libc::chroot(cstr(".").as_ptr()) }, "chroot")?;
    check(unsafe { libc::chdir(cstr("/").as_ptr()) }, "chdir /")?;
    Ok(())
}

fn listen_vsock(port: u32) -> RawFd {
    unsafe {
        let fd = libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
        assert!(fd >= 0, "socket: {}", std::io::Error::last_os_error());
        let mut addr: libc::sockaddr_vm = std::mem::zeroed();
        addr.svm_family = libc::AF_VSOCK as libc::sa_family_t;
        addr.svm_cid = libc::VMADDR_CID_ANY;
        addr.svm_port = port;
        let rc = libc::bind(
            fd,
            &addr as *const _ as *const libc::sockaddr,
            std::mem::size_of::<libc::sockaddr_vm>() as libc::socklen_t,
        );
        assert!(rc == 0, "bind: {}", std::io::Error::last_os_error());
        assert!(libc::listen(fd, 16) == 0, "listen: {}", std::io::Error::last_os_error());
        fd
    }
}

fn info() -> String {
    let read = |p: &str| std::fs::read_to_string(p).unwrap_or_default();
    let root = read("/proc/self/mountinfo")
        .lines()
        .find(|l| l.split(' ').nth(4) == Some("/"))
        .unwrap_or("")
        .to_string();
    format!(
        "pid={}\nexe={}\nroot={}\nuptime={}boot_id={}",
        std::process::id(),
        std::fs::read_link("/proc/self/exe").map(|p| p.display().to_string()).unwrap_or_default(),
        root,
        read("/proc/uptime"),
        read("/proc/sys/kernel/random/boot_id"),
    )
}

fn handle(fd: RawFd) {
    // A vsock stream behaves like any stream socket; reuse UnixStream for its Read/Write.
    let stream = unsafe { UnixStream::from_raw_fd(fd) };
    let mut line = String::new();
    if BufReader::new(&stream).read_line(&mut line).is_err() {
        return;
    }
    let mut out = &stream;
    let mut words = line.split_whitespace();
    let reply = match words.next() {
        Some("info") => info(),
        Some(verb @ ("exec" | "sh")) => {
            let rest = line.trim_end()[verb.len()..].trim_start().to_string();
            let args: Vec<&str> = if verb == "sh" { vec!["sh", "-c", rest.as_str()] } else { words.collect() };
            match args.split_first() {
                Some((cmd, rest)) => match Command::new(cmd)
                    .args(rest)
                    .env_clear()
                    .env("PATH", "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin")
                    .output()
                {
                    Ok(o) => format!(
                        "exit={}\n{}{}",
                        o.status.code().unwrap_or(-1),
                        String::from_utf8_lossy(&o.stdout),
                        String::from_utf8_lossy(&o.stderr)
                    ),
                    Err(e) => format!("exit=-1\nspawn failed: {e}\n"),
                },
                None => "exit=-1\nno command\n".into(),
            }
        }
        _ => "unknown request\n".into(),
    };
    let _ = out.write_all(reply.as_bytes());
}

fn main() {
    if std::process::id() == 1 {
        if let Err(e) = boot() {
            eprintln!("towa-spike-agent: boot failed: {e}");
            loop {
                std::thread::sleep(std::time::Duration::from_secs(3600));
            }
        }
        eprintln!("towa-spike-agent: root moved onto /dev/vda, listening on vsock port {PORT}");
    }
    let lfd = listen_vsock(PORT);
    loop {
        let fd = unsafe { libc::accept4(lfd, std::ptr::null_mut(), std::ptr::null_mut(), libc::SOCK_CLOEXEC) };
        if fd >= 0 {
            std::thread::spawn(move || handle(fd));
        }
    }
}
