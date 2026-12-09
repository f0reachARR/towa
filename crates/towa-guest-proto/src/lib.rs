//! The towa guest protocol: towa-node and towa-guest-agent.
//!
//! The schema lives in `proto/towa/guest/v1`; see `docs/design/protocols.md`.
//! Errors carry a [`v1::ErrorDetail`] encoded in the gRPC status details.

pub mod v1 {
    tonic::include_proto!("towa.guest.v1");

    use prost::Message;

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
        let status: tonic::Status = ErrorDetail::new(ErrorKind::ExecNotFound, "gone").into();
        assert_eq!(status.code(), tonic::Code::NotFound);
        assert_eq!(
            ErrorDetail::from_status(&status).unwrap().kind(),
            ErrorKind::ExecNotFound
        );
    }
}
