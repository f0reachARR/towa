//! towa-guest-agent: runs inside each machine and answers towa-node over the
//! guest protocol (`proto/towa/guest/v1`).
//!
//! The exec state (ids, output buffers) lives here, not in towa-node, so an
//! exec survives both a dropped connection and a towa-node restart.

/// A line on the console that never fails: the console may be full (towa
/// keeps it on a small tmpfs), and `eprintln!` would panic.
#[macro_export]
macro_rules! say {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), $($arg)*);
    }};
}

pub mod egress;
pub mod exec;
pub mod files;
pub mod hostname;
pub mod identity;
pub mod init;
pub mod port;
pub mod service;
