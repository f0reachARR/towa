//! The towa node protocol: towa-api (or a test client) and towa-node.
//!
//! The schema lives in `proto/towa/node/v1`; see `docs/design/protocols.md`.
//! Errors carry a [`v1::ErrorDetail`] encoded in the gRPC status details.

pub mod v1 {
    tonic::include_proto!("towa.node.v1");

    use prost::Message;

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
                | ErrorKind::NotDeleted => Code::FailedPrecondition,
                ErrorKind::InvalidSpec => Code::InvalidArgument,
                ErrorKind::NoCapacity => Code::ResourceExhausted,
                ErrorKind::ImageNotFound | ErrorKind::MachineNotFound | ErrorKind::ExecNotFound => {
                    Code::NotFound
                }
                ErrorKind::NodeUnhealthy
                | ErrorKind::GuestUnreachable
                | ErrorKind::SourceUnavailable => Code::Unavailable,
                ErrorKind::RevisionExpired => Code::OutOfRange,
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

        pub fn with(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
            self.metadata.insert(key.into(), value.into());
            self
        }

        /// The detail carried by a status, if it has one.
        pub fn from_status(status: &tonic::Status) -> Option<Self> {
            ErrorDetail::decode(status.details())
                .ok()
                .filter(|d| d.kind != 0)
        }
    }

    impl From<ErrorDetail> for tonic::Status {
        fn from(detail: ErrorDetail) -> Self {
            let code = detail.kind().code();
            let message = detail.message.clone();
            tonic::Status::with_details(code, message, detail.encode_to_vec().into())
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
