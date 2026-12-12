//! PID 1 duties: as `/init` from the initramfs of a Firecracker VM, or as the
//! first process of a gVisor sandbox.
//!
//! In a VM the root moves from the initramfs onto the Image (`/dev/vda`)
//! without running anything from the Image, so an Image needs neither an init
//! nor a shell. In a sandbox runsc has set the root up already. Either way
//! PID 1 then only reaps orphans; the agent itself runs in a child. Reaping
//! with `waitpid(-1)` in the agent's own process would take the exit statuses
//! of the execs it waits for.

use std::ffi::CString;
use std::io;
use std::path::Path;
use std::time::Duration;

fn cstr(s: &str) -> CString {
    CString::new(s).expect("no NUL in paths")
}

fn check(rc: libc::c_int, what: &str) -> io::Result<()> {
    if rc == 0 {
        Ok(())
    } else {
        let e = io::Error::last_os_error();
        Err(io::Error::new(e.kind(), format!("{what}: {e}")))
    }
}

fn mount(src: &str, dst: &str, fstype: &str, flags: libc::c_ulong, data: &str) -> io::Result<()> {
    let _ = std::fs::create_dir_all(dst);
    let (s, d, t, o) = (cstr(src), cstr(dst), cstr(fstype), cstr(data));
    let t = if fstype.is_empty() {
        std::ptr::null()
    } else {
        t.as_ptr()
    };
    let o = if data.is_empty() {
        std::ptr::null()
    } else {
        o.as_ptr().cast()
    };
    // SAFETY: every pointer is either null or a live NUL-terminated string.
    check(
        unsafe { libc::mount(s.as_ptr(), d.as_ptr(), t, flags, o) },
        &format!("mount {src} on {dst}"),
    )
}

/// Which machine this PID 1 runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Machine {
    /// A Firecracker VM: power-off resets it.
    Vm,
    /// A gVisor sandbox: it ends when PID 1 exits (`reboot()` does not exist
    /// there).
    Sandbox,
}

/// The agent's exit status that tells PID 1 to end the sandbox, instead of
/// starting the agent again.
const POWER_OFF_STATUS: i32 = 0x7e;

/// What a sandbox's PID 1 sets up: runsc has made the root and the mounts.
pub fn boot_sandbox() {
    // SAFETY: setting the environment before any other thread exists.
    unsafe {
        std::env::set_var("HOME", "/root");
    }
}

/// Moves the root onto `/dev/vda` and mounts what processes expect.
pub fn boot() -> io::Result<()> {
    mount("devtmpfs", "/dev", "devtmpfs", 0, "")?;
    mount("proc", "/proc", "proc", 0, "")?;
    mount("sysfs", "/sys", "sysfs", 0, "")?;
    for _ in 0..500 {
        if Path::new("/dev/vda").exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    mount("/dev/vda", "/newroot", "ext4", 0, "")?;
    // The disk may be bigger than its filesystem (made from a smaller image): grown here, by
    // the guest's kernel, so that the host never reads a filesystem a guest wrote.
    match grow_root("/dev/vda", "/newroot") {
        Ok(Some((from, to))) => {
            crate::say!("towa-guest-agent: grew the root filesystem from {from} to {to} blocks")
        }
        Ok(None) => {}
        Err(e) => crate::say!("towa-guest-agent: growing the root filesystem: {e}"),
    }
    for d in ["dev", "proc", "sys"] {
        mount(
            &format!("/{d}"),
            &format!("/newroot/{d}"),
            "",
            libc::MS_MOVE,
            "",
        )?;
    }
    // The initramfs (rootfs) cannot be pivot_root'ed: move the new root over
    // it and chroot. This binary stays mapped from the initramfs.
    std::env::set_current_dir("/newroot")?;
    mount(".", "/", "", libc::MS_MOVE, "")?;
    // SAFETY: a NUL-terminated path.
    check(unsafe { libc::chroot(cstr(".").as_ptr()) }, "chroot")?;
    std::env::set_current_dir("/")?;

    let nosuid = libc::MS_NOSUID | libc::MS_NODEV;
    mount("tmpfs", "/run", "tmpfs", nosuid, "mode=755")?;
    mount(
        "devpts",
        "/dev/pts",
        "devpts",
        libc::MS_NOSUID | libc::MS_NOEXEC,
        "gid=5,mode=620,ptmxmode=666",
    )?;
    mount("tmpfs", "/dev/shm", "tmpfs", nosuid, "mode=1777")?;
    // Docker in the machine wants cgroup2; not fatal without it.
    if let Err(e) = mount(
        "cgroup2",
        "/sys/fs/cgroup",
        "cgroup2",
        nosuid | libc::MS_NOEXEC,
        "",
    ) {
        say!("towa-guest-agent: {e}");
    }
    // The loopback, with or without a network: servers in the machine listen on it, and
    // forwarded ports reach them there.
    if let Err(e) = crate::egress::loopback_up() {
        say!("towa-guest-agent: the loopback: {e}");
    }
    // SAFETY: setting the environment before any other thread exists.
    unsafe {
        std::env::set_var("HOME", "/root");
    }
    Ok(())
}

/// The filesystem's size in blocks and its block size, from the ext4 superblock of `dev`.
fn ext4_blocks(dev: &str) -> io::Result<(u64, u64)> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(dev)?;
    let mut sb = [0u8; 1024];
    f.seek(SeekFrom::Start(1024))?;
    f.read_exact(&mut sb)?;
    let u32_at = |o: usize| u32::from_le_bytes(sb[o..o + 4].try_into().unwrap()) as u64;
    if u16::from_le_bytes([sb[0x38], sb[0x39]]) != 0xEF53 {
        return Err(io::Error::other("not an ext4 filesystem"));
    }
    let block = 1024u64 << u32_at(0x18);
    let mut blocks = u32_at(0x04);
    // INCOMPAT_64BIT: the high half counts.
    if u32_at(0x60) & 0x80 != 0 {
        blocks |= u32_at(0x150) << 32;
    }
    Ok((blocks, block))
}

/// Grows the ext4 filesystem mounted at `mnt` from `dev` to the device's size, online
/// (`EXT4_IOC_RESIZE_FS`). Returns (from, to) in blocks if it grew.
fn grow_root(dev: &str, mnt: &str) -> io::Result<Option<(u64, u64)>> {
    use std::os::fd::AsRawFd;
    const BLKGETSIZE64: libc::c_ulong = 0x8008_1272;
    const EXT4_IOC_RESIZE_FS: libc::c_ulong = 0x4008_6610;
    let (blocks, block) = ext4_blocks(dev)?;
    let d = std::fs::File::open(dev)?;
    let mut bytes: u64 = 0;
    // SAFETY: BLKGETSIZE64 writes a u64.
    check(
        unsafe { libc::ioctl(d.as_raw_fd(), BLKGETSIZE64 as _, &mut bytes) },
        "BLKGETSIZE64",
    )?;
    let want = bytes / block;
    if want <= blocks {
        return Ok(None);
    }
    let root = std::fs::File::open(mnt)?;
    // SAFETY: EXT4_IOC_RESIZE_FS reads a u64.
    check(
        unsafe { libc::ioctl(root.as_raw_fd(), EXT4_IOC_RESIZE_FS as _, &want) },
        "EXT4_IOC_RESIZE_FS",
    )?;
    Ok(Some((blocks, want)))
}

/// Forks the agent and reaps every process that ends up with PID 1, for
/// ever. The agent is started again if it dies; its execs are then gone.
/// Returns only in the child, which runs the agent.
pub fn supervise() {
    let mut backoff = Duration::from_millis(100);
    loop {
        let started = std::time::Instant::now();
        // SAFETY: still single-threaded: no runtime has been started.
        let pid = unsafe { libc::fork() };
        if pid == 0 {
            return;
        }
        if pid < 0 {
            say!("towa-guest-agent: fork: {}", io::Error::last_os_error());
            std::thread::sleep(Duration::from_secs(1));
            continue;
        }
        loop {
            let mut status = 0;
            // SAFETY: a valid pointer to an int.
            let r = unsafe { libc::waitpid(-1, &mut status, 0) };
            if r == pid {
                if libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == POWER_OFF_STATUS {
                    // Power-off in a sandbox: PID 1's exit ends it.
                    std::process::exit(0);
                }
                say!("towa-guest-agent: the agent exited ({status}); starting it again");
                // Quick deaths in a row wait longer: an agent that cannot
                // start does not spin.
                if started.elapsed() < Duration::from_secs(10) {
                    backoff = (backoff * 2).min(Duration::from_secs(10));
                } else {
                    backoff = Duration::from_millis(100);
                }
                std::thread::sleep(backoff);
                break;
            }
            if r < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD) {
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

/// Stops every other process, writes the filesystems out and ends the
/// machine: a VM resets (Firecracker exits on the reset, with `reboot=k`); in
/// a sandbox the agent exits with [`POWER_OFF_STATUS`] and PID 1 follows.
pub async fn power_off(machine: Machine) {
    // SAFETY: kill and sync take no pointers. -1: every process but PID 1
    // and this one.
    unsafe {
        libc::kill(-1, libc::SIGTERM);
    }
    for _ in 0..20 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        if only_us_left() {
            break;
        }
    }
    // SAFETY: as above.
    unsafe {
        libc::kill(-1, libc::SIGKILL);
    }
    // A killed process holds its files until it is gone.
    for _ in 0..50 {
        if only_us_left() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    // SAFETY: no pointers.
    unsafe {
        libc::sync();
    }
    if machine == Machine::Sandbox {
        // The mounts are the Sentry's and go with it; the files are on the
        // host's filesystem, written out by the sync above.
        std::process::exit(POWER_OFF_STATUS);
    }
    unmount_all_but_essentials();
    let mut remounted = mount("", "/", "", libc::MS_REMOUNT | libc::MS_RDONLY, "");
    if remounted.is_err() {
        tokio::time::sleep(Duration::from_millis(500)).await;
        remounted = mount("", "/", "", libc::MS_REMOUNT | libc::MS_RDONLY, "");
    }
    if let Err(e) = remounted {
        say!("towa-guest-agent: the root stays writable at power-off: {e}");
    }
    // SAFETY: no pointers.
    unsafe {
        libc::sync();
        libc::reboot(libc::RB_AUTOBOOT);
    }
}

/// Unmounts what processes mounted (Docker's overlays and the like),
/// deepest first, so the root can go read-only.
fn unmount_all_but_essentials() {
    let Ok(mounts) = std::fs::read_to_string("/proc/self/mounts") else {
        return;
    };
    let keep = ["/", "/proc", "/sys", "/dev"];
    let targets: Vec<String> = mounts
        .lines()
        .filter_map(|l| l.split(' ').nth(1))
        // Octal escapes (\040 for a space) as the kernel writes them.
        .map(|t| t.replace("\\040", " "))
        .filter(|t| !keep.contains(&t.as_str()))
        .collect();
    for t in targets.iter().rev() {
        let path = cstr(t);
        // SAFETY: a NUL-terminated path.
        unsafe {
            libc::umount2(path.as_ptr(), 0);
        }
    }
}

/// True when PID 1 and this process are all that run.
fn only_us_left() -> bool {
    let me = std::process::id().to_string();
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return true;
    };
    !dir.flatten().any(|e| {
        let name = e.file_name();
        let name = name.to_string_lossy();
        name.chars().all(|c| c.is_ascii_digit())
            && name != "1"
            && name != me
            // Kernel threads have no command line.
            && std::fs::read(e.path().join("cmdline")).is_ok_and(|c| !c.is_empty())
    })
}

/// How far the clock may be off and be left alone.
const CLOCK_SLACK_NANOS: i128 = 50_000_000;

/// Sets the wall clock to `unix_nanos`, unless it is already within 50 ms. A clock the agent may
/// not set (gVisor keeps the host's) is an error only if it is more than 2 s off.
pub fn set_clock(unix_nanos: i64) -> Result<(), String> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as i128)
        .unwrap_or(0);
    let off = unix_nanos as i128 - now;
    if off.abs() <= CLOCK_SLACK_NANOS {
        return Ok(());
    }
    let ts = libc::timespec {
        tv_sec: (unix_nanos / 1_000_000_000) as libc::time_t,
        tv_nsec: (unix_nanos % 1_000_000_000) as libc::c_long,
    };
    // SAFETY: a valid timespec on the stack; clock_settime keeps no pointer.
    if unsafe { libc::clock_settime(libc::CLOCK_REALTIME, &ts) } == 0 {
        return Ok(());
    }
    let e = io::Error::last_os_error();
    if off.abs() <= 2_000_000_000 {
        return Ok(());
    }
    Err(format!(
        "setting the clock ({} ms off): {e}",
        off / 1_000_000
    ))
}
