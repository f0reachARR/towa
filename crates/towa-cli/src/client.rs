//! The API's client: calls, their failures, the events' stream, and a machine's access.

use std::io::{BufRead, BufReader};

use serde_json::{Value, json};
use towa_node_proto::data_token::Op;

use crate::{data, fail};

#[derive(Clone)]
pub struct Client {
    pub http: reqwest::blocking::Client,
    pub url: String,
    pub token: String,
    pub key: Option<String>,
}

impl Client {
    pub fn key(&self) -> String {
        self.key.clone().unwrap_or_else(|| {
            let mut b = [0u8; 16];
            getrandom::fill(&mut b).expect("randomness");
            b.iter().map(|x| format!("{x:02x}")).collect()
        })
    }

    pub fn call(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
        keyed: bool,
    ) -> Value {
        let mut r = self
            .http
            .request(method, format!("{}{path}", self.url))
            .bearer_auth(&self.token);
        if keyed {
            r = r.header("Idempotency-Key", self.key());
        }
        if let Some(b) = body {
            r = r.json(&b);
        }
        let resp = r.send().unwrap_or_else(|e| fail(e));
        let status = resp.status();
        let text = resp.text().unwrap_or_default();
        let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if !status.is_success() {
            eprintln!("towa: {status}");
            println!("{}", serde_json::to_string_pretty(&v).unwrap());
            std::process::exit(1);
        }
        v
    }

    pub fn get(&self, path: &str) -> Value {
        self.call(reqwest::Method::GET, path, None, false)
    }
    pub fn post(&self, path: &str, body: Value) -> Value {
        self.call(reqwest::Method::POST, path, Some(body), true)
    }
    pub fn post_unkeyed(&self, path: &str, body: Value) -> Value {
        self.call(reqwest::Method::POST, path, Some(body), false)
    }
    pub fn put(&self, path: &str, body: Option<Value>) -> Value {
        self.call(reqwest::Method::PUT, path, body, false)
    }
    pub fn patch(&self, path: &str, body: Value) -> Value {
        self.call(reqwest::Method::PATCH, path, Some(body), false)
    }
    pub fn delete(&self, path: &str, keyed: bool) -> Value {
        self.call(reqwest::Method::DELETE, path, None, keyed)
    }

    /// Prints events as they come, from the SSE stream.
    pub fn follow(&self, after: Option<i64>, project: Option<String>) {
        let mut q = vec![];
        if let Some(a) = after {
            q.push(format!("after={a}"));
        }
        if let Some(p) = project {
            q.push(format!("project={p}"));
        }
        let http = reqwest::blocking::Client::builder()
            .timeout(None)
            .build()
            .unwrap();
        let resp = http
            .get(format!("{}/v1/events/stream?{}", self.url, q.join("&")))
            .bearer_auth(&self.token)
            .send()
            .unwrap_or_else(|e| fail(e));
        if !resp.status().is_success() {
            fail(format!("{}", resp.status()));
        }
        for line in BufReader::new(resp).lines() {
            let Ok(line) = line else { break };
            if let Some(data) = line.strip_prefix("data:") {
                println!("{}", data.trim());
            }
        }
    }
}

impl Client {
    /// A token for `ops` on the machine, or why not (for a caller that goes on).
    pub fn try_access(&self, machine: &str, ops: &[Op]) -> Result<data::Access, String> {
        let ops: Vec<&str> = ops.iter().map(|o| o.as_str()).collect();
        let resp = self
            .http
            .post(format!("{}/v1/machines/{machine}/connect", self.url))
            .bearer_auth(&self.token)
            .json(&json!({"ops": ops}))
            .send()
            .map_err(|e| format!("a data plane token: {e}"))?;
        let status = resp.status();
        let v: Value = resp.json().unwrap_or(Value::Null);
        if !status.is_success() {
            return Err(format!("a data plane token: {status}: {}", v["error"]));
        }
        Ok(access_from(machine, &v))
    }

    pub fn access(&self, machine: &str, ops: &[Op]) -> data::Access {
        let ops: Vec<&str> = ops.iter().map(|o| o.as_str()).collect();
        let v = self.post_unkeyed(
            &format!("/v1/machines/{machine}/connect"),
            json!({"ops": ops}),
        );
        access_from(machine, &v)
    }
}

fn access_from(machine: &str, v: &Value) -> data::Access {
    data::Access {
        machine: machine.to_owned(),
        endpoint: v["endpoint"].as_str().unwrap_or_default().to_owned(),
        token: v["token"].as_str().unwrap_or_default().to_owned(),
    }
}
