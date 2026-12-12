//! The towa node protocol: towa-api (or a test client) and towa-node.
//!
//! The schema lives in `proto/towa/node/v1`; see `docs/design/protocols.md`.
//! Errors follow the gRPC richer error model: the status details hold a
//! `google.rpc.Status` with one `google.rpc.ErrorInfo`, whose `domain` is
//! [`v1::ERROR_DOMAIN`] and whose `reason` is the [`v1::ErrorKind`] name
//! without its prefix (for example `STALE_GENERATION`).

pub mod data_token;
pub mod reference;

/// The conditions towa-node reports of a machine (`MachineStatus.conditions`): their types and
/// reasons. A reader should take names it does not know as they are.
pub mod condition {
    /// A condition's type.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Type {
        /// Whether the node is still bringing the machine to its declaration.
        Reconciling,
    }

    impl Type {
        pub fn as_str(self) -> &'static str {
            match self {
                Type::Reconciling => "Reconciling",
            }
        }
    }

    /// Why a condition is as it is.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Reason {
        Reconciled,
        Failed,
        Retrying,
        /// A machine with egress waits for an egress configuration that names it.
        EgressPending,
        /// The machine's image is not ready on the node yet.
        ImagePending,
        /// An image is being committed from the machine's disk: it neither starts nor goes.
        Committing,
    }

    impl Reason {
        pub fn as_str(self) -> &'static str {
            match self {
                Reason::Reconciled => "Reconciled",
                Reason::Failed => "Failed",
                Reason::Retrying => "Retrying",
                Reason::EgressPending => "EgressPending",
                Reason::ImagePending => "ImagePending",
                Reason::Committing => "Committing",
            }
        }
    }
}

/// Capabilities a node and its runtime classes report in `Hello` (an open set: a peer may
/// report names this version does not know).
pub mod capability {
    /// The node: OCI images can be imported.
    pub const IMAGE_IMPORT_OCI: &str = "image.import.oci";
    /// The node: exec with a terminal on the data plane.
    pub const DATA_EXEC_TTY: &str = "data.exec.tty";
    /// The node: files on the data plane.
    pub const DATA_FILES: &str = "data.files";
    /// The node: ListExecs on the data plane.
    pub const DATA_EXEC_LIST: &str = "data.exec.list";
    /// The node: ConnectPort (port forwarding) on the data plane.
    pub const DATA_PORT: &str = "data.port";
    /// The node: kanata is configured (stage 1e).
    pub const EGRESS: &str = "egress";
    /// A runtime class: machines with managed egress.
    pub const CLASS_EGRESS_MANAGED: &str = "egress.managed";
    /// A runtime class: machines can be suspended.
    pub const CLASS_SUSPEND: &str = "suspend";
    /// A runtime class whose guests write their disks' blocks themselves (Firecracker): images
    /// committed from its machines are `guest_written`, and only classes with this capability
    /// use such images. A class without it has the host's kernel mount disks (gVisor).
    pub const CLASS_GUEST_BLOCKS: &str = "disk.guest_blocks";
    /// The node: images can be committed from stopped machines (stage 1g).
    pub const IMAGE_COMMIT: &str = "image.commit";
    /// The node: ImportImage.user and CommitImage.user name the image's default user. A node
    /// without it ignores the field, and its images run as the config's or the parent's user.
    pub const IMAGE_USER: &str = "image.user";
}

/// The longest user an image may be given (ImportImage.user, CommitImage.user).
pub const USER_SPEC_MAX: usize = 65;

/// Whether `spec` is a user as images name one: `name`, `uid`, `name:group` or `uid:gid`, each
/// part of ASCII letters, digits, `_`, `.` and `-`, not starting with `-`. Whether a name is in
/// the image's passwd is for the guest to tell, at exec.
pub fn user_spec_ok(spec: &str) -> bool {
    let part = |p: &str| {
        !p.is_empty()
            && !p.starts_with('-')
            && p.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
    };
    if spec.len() > USER_SPEC_MAX {
        return false;
    }
    match spec.split_once(':') {
        Some((who, group)) => part(who) && part(group),
        None => part(spec),
    }
}

/// The most data one ConnectPort message carries (PortRequest.data, PortResponse.data): more
/// is refused as INVALID_ARGUMENT.
pub const PORT_DATA_MAX: usize = 64 * 1024;

#[cfg(test)]
mod user_tests {
    use super::user_spec_ok;

    #[test]
    fn user_specs() {
        for ok in [
            "ubuntu",
            "1000",
            "agent:staff",
            "1000:1000",
            "root",
            "0",
            "a.b_c-d",
        ] {
            assert!(user_spec_ok(ok), "{ok}");
        }
        for bad in [
            "",
            ":",
            "a:",
            ":a",
            "a:b:c",
            "-a",
            "a b",
            "a\n",
            "ユーザー",
            "a/b",
            &"a".repeat(66),
        ] {
            assert!(!user_spec_ok(bad), "{bad:?}");
        }
    }
}

pub mod v1 {
    #![allow(clippy::too_many_lines, clippy::cognitive_complexity)] // generated by prost
    tonic::include_proto!("towa.node.v1");

    use tonic_types::{ErrorDetails, StatusExt};

    /// The `google.rpc.ErrorInfo` domain of towa node protocol errors.
    pub const ERROR_DOMAIN: &str = "node.towa";
    const PREFIX: &str = "ERROR_KIND_";

    impl ErrorKind {
        /// The gRPC code that goes with this kind.
        pub fn code(self) -> tonic::Code {
            use tonic::Code;
            match self {
                ErrorKind::AlreadyExists => Code::AlreadyExists,
                ErrorKind::StaleGeneration
                | ErrorKind::Unsupported
                | ErrorKind::MachineNotRunning
                | ErrorKind::SpawnFailed
                | ErrorKind::NotDeleted
                | ErrorKind::RestoreIncompatible
                | ErrorKind::MachineNotStopped => Code::FailedPrecondition,
                ErrorKind::InvalidSpec | ErrorKind::InvalidArgument => Code::InvalidArgument,
                ErrorKind::Unauthenticated => Code::Unauthenticated,
                ErrorKind::NoCapacity => Code::ResourceExhausted,
                ErrorKind::ImageNotFound | ErrorKind::MachineNotFound | ErrorKind::ExecNotFound => {
                    Code::NotFound
                }
                ErrorKind::NodeUnhealthy
                | ErrorKind::GuestUnreachable
                | ErrorKind::SourceUnavailable
                | ErrorKind::ConnectionRefused => Code::Unavailable,
                ErrorKind::ConnectionReset => Code::Aborted,
                ErrorKind::RevisionExpired => Code::OutOfRange,
                ErrorKind::Internal | ErrorKind::Unspecified => Code::Internal,
            }
        }
    }

    impl ExecState {
        /// How clients (the CLI, towa-mcp) spell it.
        pub fn name(self) -> &'static str {
            match self {
                ExecState::Running => "running",
                ExecState::Exited => "exited",
                ExecState::Unspecified => "unknown",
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

        pub fn with(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
            self.metadata.insert(key.into(), value.into());
            self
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
        let status: tonic::Status = ErrorDetail::new(ErrorKind::StaleGeneration, "older than 3")
            .with("accepted", "3")
            .into();
        assert_eq!(status.code(), tonic::Code::FailedPrecondition);
        let back = ErrorDetail::from_status(&status).unwrap();
        assert_eq!(back.kind(), ErrorKind::StaleGeneration);
        assert_eq!(back.metadata["accepted"], "3");
    }

    #[test]
    fn plain_status_has_no_detail() {
        assert!(ErrorDetail::from_status(&tonic::Status::internal("x")).is_none());
    }
}
