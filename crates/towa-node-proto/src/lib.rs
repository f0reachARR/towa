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
        /// No vCPUs or memory are free to run the machine: it waits for its turn.
        RoomPending,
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
                Reason::RoomPending => "RoomPending",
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
    /// The node: MachineSpec.hostname is the machine's hostname. A node without it drops the
    /// field (and keeps the declaration without it): towa-api sends it only to nodes with this.
    pub const MACHINE_HOSTNAME: &str = "machine.hostname";
    /// The node: MachineStatus.running_execs counts the machine's running execs (PTY sessions
    /// included), which hold it off idle suspend (an implicit Lease, ADR 3). A node without it
    /// leaves the field 0: towa-api ignores the field then and suspends as before.
    pub const MACHINE_EXECS: &str = "machine.execs";
    /// The node: NodeStatus.storage tells how full its storage is and whether it takes new work.
    /// From a node without it towa-api ignores what it may have kept, and places machines as
    /// before.
    pub const NODE_STORAGE: &str = "node.storage";
}

/// The longest hostname (one DNS label).
pub const HOSTNAME_MAX: usize = 63;

/// Whether `h` is a hostname a machine may have: one DNS label of `a-z`, `0-9` and `-`, not
/// starting or ending with `-`, at most [`HOSTNAME_MAX`] characters.
pub fn hostname_ok(h: &str) -> bool {
    !h.is_empty()
        && h.len() <= HOSTNAME_MAX
        && !h.starts_with('-')
        && !h.ends_with('-')
        && h.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// A hostname made from `s` (a machine's name or id): lower case, anything but `a-z`, `0-9`
/// and `-` made `-`, cut to [`HOSTNAME_MAX`], without `-` at either end; `machine` if nothing
/// is left. Always [`hostname_ok`].
pub fn hostname_from(s: &str) -> String {
    let mapped: String = s
        .chars()
        .map(|c| {
            let c = c.to_ascii_lowercase();
            if c.is_ascii_lowercase() || c.is_ascii_digit() {
                c
            } else {
                '-'
            }
        })
        .take(HOSTNAME_MAX)
        .collect();
    let h = mapped.trim_matches('-');
    if h.is_empty() {
        "machine".into()
    } else {
        h.to_owned()
    }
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

/// The most data one message of a data plane stream carries towards the machine: exec stdin
/// (`ExecRequest.stdin`), file content (`WriteFileRequest.data`) and port data. More is refused
/// as INVALID_ARGUMENT.
pub const DATA_CHUNK_MAX: usize = PORT_DATA_MAX;

#[cfg(test)]
mod hostname_tests {
    use super::{hostname_from, hostname_ok};

    #[test]
    fn hostnames() {
        for ok in ["a", "dev", "m-1", "0abc", &"a".repeat(63)] {
            assert!(hostname_ok(ok), "{ok}");
        }
        for bad in ["", "-a", "a-", "A", "a_b", "a.b", "ほ", &"a".repeat(64)] {
            assert!(!hostname_ok(bad), "{bad:?}");
        }
        for (from, want) in [
            ("first", "first"),
            ("m_0abc", "m-0abc"),
            ("Dev.Box", "dev-box"),
            ("-x-", "x"),
            ("___", "machine"),
            ("", "machine"),
        ] {
            assert_eq!(hostname_from(from), want);
            assert!(hostname_ok(&hostname_from(from)));
        }
        let long = format!("{}-b", "a".repeat(62));
        assert_eq!(hostname_from(&long), "a".repeat(62));
    }
}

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
