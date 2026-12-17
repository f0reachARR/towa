//! The API's client: calls, their failures, the events' stream, and a machine's access.

use serde_json::Value;
use towa_client::api::{Api, ApiError, new_key};
use towa_client::reqwest::{self, Method};
use towa_node_proto::data_token::Op;

use crate::{data, fail};

/// How long a call may take (what the blocking client the CLI used before allowed).
const CALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// An answer as the CLI prints it: towa-api answers JSON objects and arrays, so a bare string
/// is a body that was not JSON (a proxy's page, say), printed as null as it always was.
fn json_only(v: Value) -> Value {
    match v {
        Value::String(_) => Value::Null,
        v => v,
    }
}

#[derive(Clone)]
pub struct Client {
    api: Api,
    token: String,
    key: Option<String>,
}

impl Client {
    pub fn new(url: &str, token: String, key: Option<String>) -> Client {
        let http = reqwest::Client::builder()
            .timeout(CALL_TIMEOUT)
            .build()
            .unwrap_or_else(|e| fail(e));
        Client {
            api: Api::new(url, http),
            token,
            key,
        }
    }

    fn key(&self) -> String {
        self.key.clone().unwrap_or_else(|| new_key(""))
    }

    /// The answer; a refusal is printed (its status on stderr, its body on stdout) and ends
    /// the process.
    pub async fn call(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
        keyed: bool,
    ) -> Value {
        let key = keyed.then(|| self.key());
        match self
            .api
            .call(&self.token, method, path, body, key.as_deref())
            .await
        {
            Ok(v) => json_only(v),
            Err(ApiError::Unreachable(e)) => fail(e),
            Err(ApiError::Refused { status, body }) => {
                eprintln!("towa: {status}");
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json_only(body)).unwrap()
                );
                std::process::exit(1);
            }
        }
    }

    pub async fn get(&self, path: &str) -> Value {
        self.call(Method::GET, path, None, false).await
    }
    pub async fn post(&self, path: &str, body: Value) -> Value {
        self.call(Method::POST, path, Some(body), true).await
    }
    pub async fn post_unkeyed(&self, path: &str, body: Value) -> Value {
        self.call(Method::POST, path, Some(body), false).await
    }
    pub async fn put(&self, path: &str, body: Option<Value>) -> Value {
        self.call(Method::PUT, path, body, false).await
    }
    pub async fn patch(&self, path: &str, body: Value) -> Value {
        self.call(Method::PATCH, path, Some(body), false).await
    }
    pub async fn delete(&self, path: &str, keyed: bool) -> Value {
        self.call(Method::DELETE, path, None, keyed).await
    }

    /// Prints events as they come, from the SSE stream.
    pub async fn follow(&self, after: Option<i64>, project: Option<String>) {
        let mut q = vec![];
        if let Some(a) = after {
            q.push(format!("after={a}"));
        }
        if let Some(p) = project {
            q.push(format!("project={p}"));
        }
        // No timeout: the stream lasts.
        let http = reqwest::Client::new();
        let mut resp = http
            .get(self.api.url(&format!("/v1/events/stream?{}", q.join("&"))))
            .bearer_auth(&self.token)
            .send()
            .await
            .unwrap_or_else(|e| fail(e));
        if !resp.status().is_success() {
            fail(format!("{}", resp.status()));
        }
        let mut pending = Vec::new();
        // The SSE event's name: an event of the log's kind, or a notice of the stream.
        let mut name = String::new();
        while let Ok(Some(chunk)) = resp.chunk().await {
            pending.extend_from_slice(&chunk);
            while let Some(at) = pending.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = pending.drain(..=at).collect();
                let line = String::from_utf8_lossy(&line);
                let line = line.trim_end_matches(['\n', '\r']);
                if line.is_empty() {
                    name.clear();
                } else if let Some(n) = line.strip_prefix("event:") {
                    name = n.trim().to_owned();
                } else if let Some(data) = line.strip_prefix("data:") {
                    if name == towa_client::EVENTS_GAP {
                        // Not an event: told apart from the events on stdout.
                        eprintln!(
                            "towa: events were deleted unread (retention): {}",
                            data.trim()
                        );
                    } else {
                        println!("{}", data.trim());
                    }
                }
            }
        }
    }

    /// A token for `ops` on the machine, or why not (for a caller that goes on).
    pub async fn try_access(&self, machine: &str, ops: &[Op]) -> Result<data::Access, String> {
        self.api
            .connect(&self.token, machine, ops)
            .await
            .map_err(|e| format!("a data plane token: {e}"))
    }

    pub async fn access(&self, machine: &str, ops: &[Op]) -> data::Access {
        let ops: Vec<&str> = ops.iter().map(|o| o.as_str()).collect();
        let v = self
            .post_unkeyed(
                &format!("/v1/machines/{machine}/connect"),
                serde_json::json!({ "ops": ops }),
            )
            .await;
        towa_client::api::access_from(machine, &v)
    }
}
