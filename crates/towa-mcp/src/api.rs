//! towa-api, called with the MCP client's own token: towa-mcp has no authority of its own.

use reqwest::Method;
use serde_json::Value;
use towa_client::api::{ApiError, new_key};
use towa_client::data::Access;
use towa_node_proto::data_token::Op;

/// What a tool reports when towa-api refuses: the model reads it and can act on it.
#[derive(Debug)]
pub struct Refused {
    pub status: u16,
    /// towa-api's error body (`{"error": {"kind", "message", ...}}`), or the text it sent.
    pub body: Value,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "towa-api answered {}: {}", self.status, self.body)
    }
}

impl From<ApiError> for Refused {
    fn from(e: ApiError) -> Refused {
        match e {
            ApiError::Unreachable(e) => Refused {
                status: 502,
                body: Value::String(format!("towa-api cannot be reached: {e}")),
            },
            ApiError::Refused { status, body } => Refused {
                status: status.as_u16(),
                body,
            },
        }
    }
}

#[derive(Clone)]
pub struct Api {
    inner: towa_client::api::Api,
}

impl Api {
    pub fn new(base: &str) -> Api {
        let http = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(10))
            .timeout(std::time::Duration::from_secs(60))
            .build()
            .expect("an HTTP client");
        Api {
            inner: towa_client::api::Api::new(base, http),
        }
    }

    /// `keyed`: the request takes an Idempotency-Key (creations and operations), a new one for
    /// each tool call: a call the model makes again is a new request.
    pub async fn call(
        &self,
        token: &str,
        method: Method,
        path: &str,
        body: Option<Value>,
        keyed: bool,
    ) -> Result<Value, Refused> {
        let key = keyed.then(|| new_key("mcp-"));
        Ok(self
            .inner
            .call(token, method, path, body, key.as_deref())
            .await?)
    }

    pub async fn get(&self, token: &str, path: &str) -> Result<Value, Refused> {
        self.call(token, Method::GET, path, None, false).await
    }

    /// A data plane token for one machine, for the caller's token (never kept: mcp.md).
    pub async fn access(&self, token: &str, machine: &str, op: Op) -> Result<Access, Refused> {
        Ok(self.inner.connect(token, machine, &[op]).await?)
    }
}
