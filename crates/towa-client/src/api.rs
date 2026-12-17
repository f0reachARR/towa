//! towa-api over HTTP, with the caller's token.

use reqwest::Method;
use serde_json::{Value, json};
use towa_node_proto::data_token::Op;

use crate::data::Access;

/// Why a call has no answer to use.
#[derive(Debug)]
pub enum ApiError {
    /// towa-api was not reached, or its answer not read.
    Unreachable(reqwest::Error),
    /// towa-api answered with a status other than 2xx.
    Refused {
        status: reqwest::StatusCode,
        /// towa-api's error body (`{"error": {"kind", "message", ...}}`), or the text it sent.
        body: Value,
    },
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ApiError::Unreachable(e) => write!(f, "{e}"),
            ApiError::Refused { status, body } => write!(f, "{status}: {}", body["error"]),
        }
    }
}

/// A new Idempotency-Key: 16 random bytes in hex, after `prefix`.
pub fn new_key(prefix: &str) -> String {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).expect("the system's random numbers");
    let mut key = String::with_capacity(prefix.len() + 32);
    key.push_str(prefix);
    for x in b {
        key.push_str(&format!("{x:02x}"));
    }
    key
}

/// An answer's body: JSON, the text if it is not JSON, null if empty.
pub fn body(text: String) -> Value {
    if text.is_empty() {
        Value::Null
    } else {
        serde_json::from_str(&text).unwrap_or(Value::String(text))
    }
}

#[derive(Clone)]
pub struct Api {
    base: String,
    http: reqwest::Client,
}

impl Api {
    /// towa-api at `base` (`http://127.0.0.1:8080`, a trailing `/` ignored), through `http`.
    pub fn new(base: &str, http: reqwest::Client) -> Api {
        Api {
            base: base.trim_end_matches('/').to_owned(),
            http,
        }
    }

    pub fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    /// A request for `path`, authorized with `token`.
    pub fn request(&self, token: &str, method: Method, path: &str) -> reqwest::RequestBuilder {
        self.http.request(method, self.url(path)).bearer_auth(token)
    }

    /// `key`: the Idempotency-Key for a request that takes one (creations and operations).
    pub async fn call(
        &self,
        token: &str,
        method: Method,
        path: &str,
        body: Option<Value>,
        key: Option<&str>,
    ) -> Result<Value, ApiError> {
        let mut r = self.request(token, method, path);
        if let Some(k) = key {
            r = r.header("Idempotency-Key", k);
        }
        if let Some(b) = body {
            r = r.json(&b);
        }
        let resp = r.send().await.map_err(ApiError::Unreachable)?;
        let status = resp.status();
        let text = resp.text().await.map_err(ApiError::Unreachable)?;
        let body = self::body(text);
        if status.is_success() {
            Ok(body)
        } else {
            Err(ApiError::Refused { status, body })
        }
    }

    pub async fn get(&self, token: &str, path: &str) -> Result<Value, ApiError> {
        self.call(token, Method::GET, path, None, None).await
    }

    /// A data plane token for `ops` on `machine`, and where its node is.
    pub async fn connect(
        &self,
        token: &str,
        machine: &str,
        ops: &[Op],
    ) -> Result<Access, ApiError> {
        let ops: Vec<&str> = ops.iter().map(|o| o.as_str()).collect();
        let v = self
            .call(
                token,
                Method::POST,
                &format!("/v1/machines/{machine}/connect"),
                Some(json!({ "ops": ops })),
                None,
            )
            .await?;
        Ok(access_from(machine, &v))
    }
}

/// `/connect`'s answer as an Access.
pub fn access_from(machine: &str, v: &Value) -> Access {
    Access {
        machine: machine.to_owned(),
        endpoint: v["endpoint"].as_str().unwrap_or_default().to_owned(),
        token: v["token"].as_str().unwrap_or_default().to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_and_bodies() {
        let k = new_key("mcp-");
        assert!(k.starts_with("mcp-") && k.len() == 36, "{k}");
        assert_ne!(new_key(""), new_key(""));
        assert_eq!(body(String::new()), Value::Null);
        assert_eq!(body(r#"{"a":1}"#.into()), json!({"a": 1}));
        assert_eq!(body("Bad Gateway".into()), json!("Bad Gateway"));
    }
}
