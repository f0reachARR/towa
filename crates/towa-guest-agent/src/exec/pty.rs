//! A PTY's master side, for an exec in a terminal of its own.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::Mutex;

use tokio::io::unix::AsyncFd;
use towa_guest_proto::v1::{ErrorDetail, ErrorKind};

use super::{TtySize, error};

/// A PTY's master side, nonblocking, for tokio.
pub(super) struct Pty {
    master: AsyncFd<OwnedFd>,
    pub(super) size: Mutex<TtySize>,
}

impl Pty {
    pub(super) fn open(size: TtySize) -> Result<(Pty, OwnedFd), ErrorDetail> {
        let failed = |what: &str| {
            error(
                ErrorKind::SpawnFailed,
                format!("{what}: {}", std::io::Error::last_os_error()),
            )
        };
        // Both ends close-on-exec from the start (openpty's are not, and a
        // spawn on another thread in between would inherit them).
        // SAFETY: posix_openpt returns a new descriptor or -1.
        let m = unsafe {
            libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC | libc::O_NONBLOCK)
        };
        if m < 0 {
            return Err(failed("posix_openpt"));
        }
        // SAFETY: m is a new descriptor we own.
        let master = unsafe { OwnedFd::from_raw_fd(m) };
        let mut name = [0 as libc::c_char; 128];
        // SAFETY: grantpt and unlockpt take the master; ptsname_r fills a
        // buffer of the length given.
        unsafe {
            if libc::grantpt(m) != 0 || libc::unlockpt(m) != 0 {
                return Err(failed("unlockpt"));
            }
            if libc::ptsname_r(m, name.as_mut_ptr(), name.len()) != 0 {
                return Err(failed("ptsname"));
            }
        }
        // SAFETY: name is NUL-terminated by ptsname_r.
        let s = unsafe {
            libc::open(
                name.as_ptr(),
                libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
            )
        };
        if s < 0 {
            return Err(failed("the PTY's terminal"));
        }
        // SAFETY: s is a new descriptor we own.
        let slave = unsafe { OwnedFd::from_raw_fd(s) };
        let ws = libc::winsize {
            ws_row: size.rows,
            ws_col: size.cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: TIOCSWINSZ reads a winsize.
        unsafe { libc::ioctl(m, libc::TIOCSWINSZ, &ws) };
        // SAFETY: the descriptor is owned by the AsyncFd from here on and
        // never duplicated or closed elsewhere while registered.
        let master = unsafe { AsyncFd::register(master) }
            .map_err(|e| error(ErrorKind::SpawnFailed, format!("the PTY: {e}")))?;
        Ok((
            Pty {
                master,
                size: Mutex::new(size),
            },
            slave,
        ))
    }

    /// Sets the terminal's size; the foreground process gets SIGWINCH.
    pub(super) fn resize(&self, size: TtySize) {
        let mut current = self.size.lock().unwrap();
        self.set_size(size, &mut current);
    }

    /// Under the size's lock, so a redraw and a client's resize do not
    /// interleave.
    pub(super) fn set_size(&self, size: TtySize, current: &mut TtySize) {
        let ws = libc::winsize {
            ws_row: size.rows,
            ws_col: size.cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: TIOCSWINSZ reads a winsize.
        unsafe { libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ, &ws) };
        *current = size;
    }

    pub(super) async fn read(&self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            let mut ready = self.master.readable().await?;
            match ready.try_io(|fd| {
                // SAFETY: reading into a buffer we own.
                let n = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
                if n < 0 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(n as usize)
                }
            }) {
                Ok(r) => return r,
                Err(_would_block) => continue,
            }
        }
    }

    pub(super) async fn write_all(&self, mut data: &[u8]) -> std::io::Result<()> {
        while !data.is_empty() {
            let mut ready = self.master.writable().await?;
            match ready.try_io(|fd| {
                // SAFETY: writing from a slice we hold.
                let n = unsafe { libc::write(fd.as_raw_fd(), data.as_ptr().cast(), data.len()) };
                if n < 0 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(n as usize)
                }
            }) {
                Ok(Ok(n)) => data = &data[n..],
                Ok(Err(e)) => return Err(e),
                Err(_would_block) => continue,
            }
        }
        Ok(())
    }

    /// The terminal's end-of-file character (Ctrl-D unless changed).
    pub(super) fn veof(&self) -> u8 {
        // SAFETY: tcgetattr fills a termios we own.
        unsafe {
            let mut t: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(self.master.as_raw_fd(), &mut t) == 0 {
                t.c_cc[libc::VEOF]
            } else {
                4
            }
        }
    }
}
