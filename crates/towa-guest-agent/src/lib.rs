//! towa-guest-agent: runs inside each machine and answers towa-node over the
//! guest protocol (`proto/towa/guest/v1`).
//!
//! The exec state (ids, output buffers) lives here, not in towa-node, so an
//! exec survives both a dropped connection and a towa-node restart.

pub mod exec;
pub mod init;
pub mod service;
