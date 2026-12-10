//! The towa guest protocol: towa-node and towa-guest-agent.
//!
//! The schema lives in `proto/towa/guest/v1`; see `docs/design/protocols.md`.
//! Errors follow the gRPC richer error model: the status details hold a
//! `google.rpc.Status` with one `google.rpc.ErrorInfo`, whose `domain` is
//! [`v1::ERROR_DOMAIN`] and whose `reason` is the [`v1::ErrorKind`] name
//! without its prefix (for example `STALE_GENERATION`).

/// Capabilities towa-guest-agent reports in `Hello` (an open set: an agent may report names
/// this version does not know, and an older one lacks newer names).
pub mod capability {
    pub const EXEC: &str = "exec";
    pub const EXEC_TTY: &str = "exec.tty";
    pub const FILES: &str = "files";
    pub const CONFIGURE: &str = "configure";
    /// Configures the guest's network, DNS, kanata's CA and placeholders (stage 1e).
    pub const EGRESS: &str = "egress";
    /// NotifyRestored sets the clock, and in a gVisor sandbox the agent lets go of its host
    /// socket around a checkpoint (`--save-restore`) (stage 1f).
    pub const RESTORE: &str = "restore";
    /// Hello with a machine id the disk has not run as makes the machine's own identity anew
    /// (machine-id, SSH host keys, ...) before anything else runs (stage 1g, ADR 4).
    pub const IDENTITY: &str = "identity";
}

/// What runsc tells `towa-guest-agent --save-restore` in a gVisor sandbox, and what that tells
/// the sandbox's agent over its control socket (one line each way).
pub mod save_restore {
    /// The variable runsc sets for the hook (`runsc checkpoint --save-restore-exec-argv`).
    pub const MODE_ENV: &str = "GVISOR_SAVE_RESTORE_AUTO_EXEC_MODE";
    /// The agent's answer once done.
    pub const OK: &str = "ok";

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Mode {
        /// Before a checkpoint: let go of the host socket.
        Save,
        /// After a restore (or a failed checkpoint): serve again.
        Restore,
    }

    impl Mode {
        pub fn as_str(self) -> &'static str {
            match self {
                Mode::Save => "save",
                Mode::Restore => "restore",
            }
        }
        pub fn parse(s: &str) -> Option<Mode> {
            [Mode::Save, Mode::Restore]
                .into_iter()
                .find(|m| m.as_str() == s)
        }
    }
}

pub mod v1 {
    tonic::include_proto!("towa.guest.v1");

    use tonic_types::{ErrorDetails, StatusExt};

    /// The `google.rpc.ErrorInfo` domain of towa guest protocol errors.
    pub const ERROR_DOMAIN: &str = "guest.towa";
    const PREFIX: &str = "ERROR_KIND_";

    impl ErrorKind {
        /// The gRPC code that goes with this kind.
        pub fn code(self) -> tonic::Code {
            use tonic::Code;
            match self {
                ErrorKind::InvalidArgument => Code::InvalidArgument,
                ErrorKind::ExecNotFound => Code::NotFound,
                ErrorKind::SpawnFailed => Code::FailedPrecondition,
                ErrorKind::Internal | ErrorKind::Unspecified => Code::Internal,
            }
        }
    }

    impl ErrorDetail {
        pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
            ErrorDetail {
                kind: kind as i32,
                message: message.into(),
                metadata: Default::default(),
            }
        }

        /// The towa error a status carries, if it has one.
        pub fn from_status(status: &tonic::Status) -> Option<Self> {
            let info = status.get_details_error_info()?;
            if info.domain != ERROR_DOMAIN {
                return None;
            }
            let kind = ErrorKind::from_str_name(&format!("{PREFIX}{}", info.reason))?;
            Some(ErrorDetail {
                kind: kind as i32,
                message: status.message().to_owned(),
                metadata: info.metadata,
            })
        }
    }

    impl From<ErrorDetail> for tonic::Status {
        fn from(detail: ErrorDetail) -> Self {
            let code = detail.kind().code();
            let message = detail.message.clone();
            let reason = detail.kind().as_str_name().trim_start_matches(PREFIX);
            let details = ErrorDetails::with_error_info(reason, ERROR_DOMAIN, detail.metadata);
            tonic::Status::with_error_details(code, message, details)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::v1::{ErrorDetail, ErrorKind};

    #[test]
    fn error_detail_round_trips_through_status() {
        let status: tonic::Status = ErrorDetail::new(ErrorKind::ExecNotFound, "gone").into();
        assert_eq!(status.code(), tonic::Code::NotFound);
        assert_eq!(
            ErrorDetail::from_status(&status).unwrap().kind(),
            ErrorKind::ExecNotFound
        );
    }
}
