//! The API's errors: an HTTP status and a machine-readable kind
//! (docs/design/api.md, "HTTP の形").

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

crate::str_enum! {
    /// The machine-readable kind of an error (`error.kind` in a response).
    pub enum Kind {
        Unauthenticated = "UNAUTHENTICATED",
        PermissionDenied = "PERMISSION_DENIED",
        NotFound = "NOT_FOUND",
        InvalidSpec = "INVALID_SPEC",
        AlreadyExists = "ALREADY_EXISTS",
        FailedPrecondition = "FAILED_PRECONDITION",
        Unsupported = "UNSUPPORTED",
        NoCapacity = "NO_CAPACITY",
        ImageNotFound = "IMAGE_NOT_FOUND",
        GenerationMismatch = "GENERATION_MISMATCH",
        IdempotencyMismatch = "IDEMPOTENCY_MISMATCH",
        /// kanata's validation refused the egress configuration a change would make.
        EgressInvalid = "EGRESS_INVALID",
        /// A change lets secrets reach more destinations and was not confirmed.
        ReachGrowth = "REACH_GROWTH",
        /// A service towa-api called for the request (an OAuth App's endpoint) failed.
        UpstreamFailed = "UPSTREAM_FAILED",
        Internal = "INTERNAL",
    }
}

#[derive(Debug, Clone)]
pub struct ApiError {
    pub status: StatusCode,
    pub kind: Kind,
    pub message: String,
    pub details: Map<String, Value>,
}

impl ApiError {
    pub fn new(status: StatusCode, kind: Kind, message: impl Into<String>) -> Self {
        ApiError {
            status,
            kind,
            message: message.into(),
            details: Map::new(),
        }
    }
    pub fn with(mut self, key: &str, value: impl Into<Value>) -> Self {
        self.details.insert(key.into(), value.into());
        self
    }
    pub fn unauthenticated(m: impl Into<String>) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, Kind::Unauthenticated, m)
    }
    pub fn denied(m: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, Kind::PermissionDenied, m)
    }
    pub fn not_found(what: &str) -> Self {
        Self::new(
            StatusCode::NOT_FOUND,
            Kind::NotFound,
            format!("{what} not found"),
        )
    }
    /// A NOT_FOUND (of a project, say) as one of `what`; any other error as it is.
    pub fn or_not_found(self, what: &str) -> Self {
        if self.kind == Kind::NotFound {
            Self::not_found(what)
        } else {
            self
        }
    }
    pub fn invalid(field: &str, m: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, Kind::InvalidSpec, m).with("field", field)
    }
    pub fn conflict(kind: Kind, m: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, kind, m)
    }
    pub fn precondition(m: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, Kind::FailedPrecondition, m)
    }
    pub fn internal(m: impl std::fmt::Display) -> Self {
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            Kind::Internal,
            m.to_string(),
        )
    }

    pub fn body(&self) -> Value {
        let mut e = Map::new();
        e.insert("kind".into(), self.kind.into());
        e.insert("message".into(), self.message.clone().into());
        for (k, v) in &self.details {
            e.insert(k.clone(), v.clone());
        }
        json!({ "error": e })
    }
}

impl From<sqlx::Error> for ApiError {
    fn from(e: sqlx::Error) -> Self {
        // The detail goes to the log only: it names tables and constraints.
        tracing::error!(error = %e, "database");
        ApiError::internal("internal error (see the towa-api log)")
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, Json(self.body())).into_response()
    }
}

pub type ApiResult<T> = Result<T, ApiError>;
