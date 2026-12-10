//! towa-api, called with the MCP client's own token: towa-mcp has no authority of its own.

use reqwest::Method;
use serde_json::Value;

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

#[derive(Clone)]
pub struct Api {
    base: String,
    http: reqwest::Client,
}

/// A new Idempotency-Key for one tool call: a call the model makes again is a new request.
fn new_key() -> String {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).expect("the system's random numbers");
    format!("mcp-{}", hex::encode(b))
}

impl Api {
    pub fn new(base: &str) -> Api {
        Api {
            base: base.trim_end_matches('/').to_owned(),
            http: reqwest::Client::builder()
                .connect_timeout(std::time::Duration::from_secs(10))
                .timeout(std::time::Duration::from_secs(60))
                .build()
                .expect("an HTTP client"),
        }
    }

    /// `keyed`: the request takes an Idempotency-Key (creations and operations).
    pub async fn call(
        &self,
        token: &str,
        method: Method,
        path: &str,
        body: Option<Value>,
        keyed: bool,
    ) -> Result<Value, Refused> {
        let mut r = self
            .http
            .request(method, format!("{}{path}", self.base))
            .bearer_auth(token);
        if keyed {
            r = r.header("Idempotency-Key", new_key());
        }
        if let Some(b) = body {
            r = r.json(&b);
        }
        let resp = r.send().await.map_err(|e| Refused {
            status: 502,
            body: Value::String(format!("towa-api cannot be reached: {e}")),
        })?;
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        let body = if text.is_empty() {
            Value::Null
        } else {
            serde_json::from_str(&text).unwrap_or(Value::String(text))
        };
        if (200..300).contains(&status) {
            Ok(body)
        } else {
            Err(Refused { status, body })
        }
    }

    pub async fn get(&self, token: &str, path: &str) -> Result<Value, Refused> {
        self.call(token, Method::GET, path, None, false).await
    }
}
