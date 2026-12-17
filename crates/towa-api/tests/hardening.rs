//! What the review of 2026-12-17 found in the HTTP API's authorization (docs/review), each held
//! by a test on SQLite and PostgreSQL.
#![allow(clippy::too_many_lines, clippy::cognitive_complexity)] // a test reads as one scenario

mod common;

use common::stack::*;
use reqwest::Method;
use serde_json::{Value, json};

static KEYS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A call with `token`; POST gets a fresh idempotency key.
async fn call(
    api: &TestApi,
    token: &str,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> (u16, Value) {
    let key = (method == Method::POST).then(|| {
        format!(
            "h-{}",
            KEYS.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        )
    });
    api.call(token, method, path, key.as_deref(), body).await
}

/// A token made from `from` with `body` (scopes, projects, expiry, holder).
async fn token(api: &TestApi, from: &str, body: Value) -> String {
    let (st, t) = call(api, from, Method::POST, "/v1/tokens", Some(body)).await;
    assert_eq!(st, 201, "{t}");
    t["token"].as_str().unwrap().to_owned()
}

struct Person {
    id: String,
    token: String,
}

/// A principal, a member of `project` with `role` if given.
async fn person(api: &TestApi, project: Option<&str>, name: &str, role: &str) -> Person {
    let (st, p) = call(
        api,
        &api.token,
        Method::POST,
        "/v1/principals",
        Some(json!({"name": name})),
    )
    .await;
    assert_eq!(st, 201, "{p}");
    let id = p["principal"]["id"].as_str().unwrap().to_owned();
    if let Some(project) = project {
        let (st, _) = call(
            api,
            &api.token,
            Method::PUT,
            &format!("/v1/projects/{project}/members/{id}"),
            Some(json!({"role": role})),
        )
        .await;
        assert_eq!(st, 200);
    }
    Person {
        id,
        token: p["token"]["token"].as_str().unwrap().to_owned(),
    }
}

fn id(v: &Value) -> String {
    v["id"].as_str().unwrap().to_owned()
}

/// S24, S31: a principal's first token outlives what made it, so only a token neither narrowed
/// nor expiring makes one; and no principal is named as the keyword of a machine's list.
#[tokio::test]
async fn principals_come_from_whole_operator_tokens_only() {
    for (name, db, _d) in common::dbs().await {
        let api = TestApi::start(db).await;
        let p = api.post("/v1/projects", "p", json!({"name": "p"})).await;
        let pid = id(&p);
        for limits in [json!({"projects": [pid]}), json!({"expires_in_secs": 60})] {
            let mut body = json!({"scopes": ["operator", "tokens:write"]});
            body.as_object_mut()
                .unwrap()
                .extend(limits.as_object().unwrap().clone());
            let tok = token(&api, &api.token, body).await;
            let (st, v) = call(
                &api,
                &tok,
                Method::POST,
                "/v1/principals",
                Some(json!({"name": "mallory"})),
            )
            .await;
            assert_eq!(st, 403, "{name}: {limits}: {v}");
        }
        for reserved in ["project", "Project"] {
            let (st, v) = call(
                &api,
                &api.token,
                Method::POST,
                "/v1/principals",
                Some(json!({"name": reserved})),
            )
            .await;
            assert_eq!(
                (st, v["error"]["field"].as_str()),
                (400, Some("name")),
                "{name}: {v}"
            );
        }
        let (st, _) = call(
            &api,
            &api.token,
            Method::POST,
            "/v1/principals",
            Some(json!({"name": "projects"})),
        )
        .await;
        assert_eq!(st, 201, "{name}");
    }
}

/// S26: a machine's list tells a member nothing of the principals outside the project: a name
/// no one has and an outsider's are refused alike.
#[tokio::test]
async fn a_machines_list_tells_no_outsider_apart() {
    for (name, db, _d) in common::dbs().await {
        let node = TestNode::start().await;
        let api = TestApi::start(db).await;
        let s = api.setup(&node).await;
        let bob = person(&api, Some(&s.project), "bob", "member").await;
        person(&api, None, "outsider", "").await;
        let machines = format!("/v1/projects/{}/machines", s.project);
        let mut seen = vec![];
        for entry in ["outsider", "ghost"] {
            let (st, v) = call(
                &api,
                &bob.token,
                Method::POST,
                &machines,
                Some(json!({"template": "small", "desired_state": "stopped", "shared_with": [entry]})),
            )
            .await;
            assert_eq!(st, 400, "{name}: {v}");
            seen.push(v["error"]["message"].as_str().unwrap().replace(entry, "X"));
        }
        assert_eq!(seen[0], seen[1], "{name}");
        assert!(!bob.id.is_empty());
    }
}
