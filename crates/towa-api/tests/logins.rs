//! Stage 2g: logins outside the machine (docs/features/logins.feature). towa-api runs a fake
//! GitHub's device flow, keeps the access token as a Credential's value, refreshes it before it
//! expires; towa-broker (`broker::resolve`) gives it to the machines bound to the Credential.
#![allow(clippy::too_many_lines, clippy::cognitive_complexity)] // a test reads as one scenario

mod common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use common::stack::*;
use reqwest::Method;
use serde_json::{Value, json};
use sqlx::Row;
use towa_api::broker::{Refusal, Resolved, resolve};
use towa_api::logins::Failure;

const CLIENT_ID: &str = "Iv1.towa-test";
const DEVICE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";

#[derive(Clone, Copy, PartialEq, Debug)]
enum Status {
    Pending,
    Approved,
    Denied,
    Expired,
    Used,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum RefreshMode {
    /// A new access token and a new refresh token; the old refresh token stops working.
    Rotate,
    /// `bad_refresh_token`, with 200, as GitHub answers.
    Refuse,
    /// `invalid_grant`, with 400, as RFC 6749 answers.
    Refuse400,
    /// 500: no answer to act on.
    Fail,
}

struct Device {
    user_code: String,
    status: Status,
    slowed: bool,
    polls: Vec<Instant>,
}

struct Gh {
    devices: HashMap<String, Device>,
    n: u64,
    /// Refresh tokens that work now.
    refresh: Vec<String>,
    /// Access tokens' life; none: no expiry and no refresh token (an OAuth App's).
    expires_in: Option<i64>,
    device_expires_in: i64,
    /// The polling interval given with each code.
    interval: i64,
    /// Device code polls are answered only after the client gave up (a token endpoint that
    /// hangs for logins).
    hang_polls: bool,
    /// Hanging polls now, and the most at once.
    hanging: usize,
    max_hanging: usize,
    mode: RefreshMode,
    /// The first poll of each code is answered `slow_down`.
    slow_down_first: bool,
    refreshes: u64,
    /// Requests that broke the protocol (no client ID, no JSON asked for).
    bad: Vec<String>,
}

#[derive(Clone)]
struct FakeGitHub {
    s: Arc<Mutex<Gh>>,
    url: String,
}

fn form_ok(gh: &mut Gh, headers: &HeaderMap, form: &HashMap<String, String>) {
    if headers.get("accept").and_then(|v| v.to_str().ok()) != Some("application/json") {
        gh.bad.push("no Accept: application/json".into());
    }
    if form.get("client_id").map(String::as_str) != Some(CLIENT_ID) {
        gh.bad
            .push(format!("client_id {:?}", form.get("client_id")));
    }
    if form.contains_key("client_secret") {
        gh.bad.push("a client secret".into());
    }
}

fn issue(gh: &mut Gh) -> Value {
    gh.n += 1;
    let n = gh.n;
    match gh.expires_in {
        Some(e) => {
            gh.refresh.push(format!("ghr_test_{n}"));
            json!({"access_token": format!("gho_test_{n}"), "expires_in": e,
                   "refresh_token": format!("ghr_test_{n}"), "refresh_token_expires_in": 15897600,
                   "token_type": "bearer", "scope": ""})
        }
        None => {
            json!({"access_token": format!("gho_test_{n}"), "token_type": "bearer", "scope": ""})
        }
    }
}

async fn device_code(
    State(f): State<FakeGitHub>,
    headers: HeaderMap,
    axum::Form(form): axum::Form<HashMap<String, String>>,
) -> axum::Json<Value> {
    let mut gh = f.s.lock().unwrap();
    form_ok(&mut gh, &headers, &form);
    gh.n += 1;
    let (dc, uc) = (format!("dc_secret_{}", gh.n), format!("UC-{:04}", gh.n));
    gh.devices.insert(
        dc.clone(),
        Device {
            user_code: uc.clone(),
            status: Status::Pending,
            slowed: false,
            polls: vec![],
        },
    );
    axum::Json(json!({"device_code": dc, "user_code": uc,
        "verification_uri": format!("{}/login/device", f.url), "expires_in": gh.device_expires_in, "interval": gh.interval}))
}

async fn token(
    State(f): State<FakeGitHub>,
    headers: HeaderMap,
    axum::Form(form): axum::Form<HashMap<String, String>>,
) -> (StatusCode, axum::Json<Value>) {
    let device = form.get("grant_type").map(String::as_str) == Some(DEVICE_GRANT);
    if device && f.get(|g| g.hang_polls) {
        /// Counts a hanging poll until it ends or towa-api gives up on it (the handler dropped).
        struct Hanging(FakeGitHub);
        impl Drop for Hanging {
            fn drop(&mut self) {
                self.0.set(|g| g.hanging -= 1);
            }
        }
        f.set(|g| {
            g.hanging += 1;
            g.max_hanging = g.max_hanging.max(g.hanging);
        });
        let _h = Hanging(f.clone());
        // Longer than towa-api's request time (test_logins): it gives up first.
        tokio::time::sleep(Duration::from_secs(4)).await;
    }
    let mut gh = f.s.lock().unwrap();
    form_ok(&mut gh, &headers, &form);
    let ok = |v: Value| (StatusCode::OK, axum::Json(v));
    let error = |e: &str| {
        (
            StatusCode::OK,
            axum::Json(json!({"error": e, "error_description": "x"})),
        )
    };
    match form.get("grant_type").map(String::as_str) {
        Some(DEVICE_GRANT) => {
            let dc = form.get("device_code").cloned().unwrap_or_default();
            let slow_down_first = gh.slow_down_first;
            let Some(d) = gh.devices.get_mut(&dc) else {
                return error("incorrect_device_code");
            };
            d.polls.push(Instant::now());
            if slow_down_first && !d.slowed {
                d.slowed = true;
                return error("slow_down");
            }
            match d.status {
                Status::Pending => error("authorization_pending"),
                Status::Denied => error("access_denied"),
                Status::Expired => error("expired_token"),
                Status::Used => error("incorrect_device_code"),
                Status::Approved => {
                    d.status = Status::Used;
                    ok(issue(&mut gh))
                }
            }
        }
        Some("refresh_token") => {
            gh.refreshes += 1;
            match gh.mode {
                RefreshMode::Fail => (StatusCode::INTERNAL_SERVER_ERROR, axum::Json(json!({}))),
                RefreshMode::Refuse => error("bad_refresh_token"),
                RefreshMode::Refuse400 => (
                    StatusCode::BAD_REQUEST,
                    axum::Json(json!({"error": "invalid_grant"})),
                ),
                RefreshMode::Rotate => {
                    let rt = form.get("refresh_token").cloned().unwrap_or_default();
                    match gh.refresh.iter().position(|r| *r == rt) {
                        Some(i) => {
                            gh.refresh.remove(i);
                            ok(issue(&mut gh))
                        }
                        None => error("bad_refresh_token"),
                    }
                }
            }
        }
        _ => error("unsupported_grant_type"),
    }
}

impl FakeGitHub {
    async fn start(expires_in: Option<i64>) -> FakeGitHub {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let f = FakeGitHub {
            s: Arc::new(Mutex::new(Gh {
                devices: HashMap::new(),
                n: 0,
                refresh: vec![],
                expires_in,
                device_expires_in: 900,
                interval: 1,
                hang_polls: false,
                hanging: 0,
                max_hanging: 0,
                mode: RefreshMode::Rotate,
                slow_down_first: false,
                refreshes: 0,
                bad: vec![],
            })),
            url: format!("http://{}", l.local_addr().unwrap()),
        };
        let app = axum::Router::new()
            .route("/login/device/code", axum::routing::post(device_code))
            .route("/login/oauth/access_token", axum::routing::post(token))
            .with_state(f.clone());
        tokio::spawn(async move { axum::serve(l, app).await });
        f
    }

    fn set(&self, f: impl FnOnce(&mut Gh)) {
        f(&mut self.s.lock().unwrap());
    }

    fn get<T>(&self, f: impl FnOnce(&Gh) -> T) -> T {
        f(&self.s.lock().unwrap())
    }

    fn decide(&self, user_code: &str, status: Status) {
        let mut gh = self.s.lock().unwrap();
        let d = gh
            .devices
            .values_mut()
            .find(|d| d.user_code == user_code)
            .expect("a code given out");
        d.status = status;
    }

    fn polls(&self, user_code: &str) -> Vec<Instant> {
        self.get(|gh| {
            gh.devices
                .values()
                .find(|d| d.user_code == user_code)
                .unwrap()
                .polls
                .clone()
        })
    }
}

struct Person {
    id: String,
    token: String,
}

/// towa with a node, the rulesets, an OAuth App "github" on the fake's slot "github.token", and
/// alice and bob (members) and carol (admin) of the project.
struct World {
    api: TestApi,
    _node: TestNode,
    s: Setup,
    gh: FakeGitHub,
    alice: Person,
    bob: Person,
    carol: Person,
}

async fn put(api: &TestApi, token: &str, path: &str, body: Value) -> (u16, Value) {
    api.call(token, Method::PUT, path, None, Some(body)).await
}

async fn person(api: &TestApi, project: &str, name: &str, role: &str) -> Person {
    let (st, v) = api
        .call(
            &api.token,
            Method::POST,
            "/v1/principals",
            None,
            Some(json!({"name": name})),
        )
        .await;
    assert!((200..300).contains(&st), "{v}");
    let p = Person {
        id: v["principal"]["id"].as_str().unwrap().to_owned(),
        token: v["token"]["token"].as_str().unwrap().to_owned(),
    };
    let (st, v) = put(
        api,
        &api.token,
        &format!("/v1/projects/{project}/members/{}", p.id),
        json!({"role": role}),
    )
    .await;
    assert_eq!(st, 200, "{v}");
    p
}

impl World {
    async fn start(db: towa_api::db::Db, expires_in: Option<i64>) -> World {
        let node = TestNode::with_egress().await;
        let api = TestApi::start(db).await;
        let s = api.setup(&node).await;
        let gh = FakeGitHub::start(expires_in).await;
        for (path, body) in [
            (
                format!("/v1/egress/secret-sources/{BROKER_SOURCE}"),
                json!({"type": "grpc", "endpoint": "unix:/run/towa-broker.sock"}),
            ),
            (
                "/v1/egress/rulesets/github".into(),
                json!({
                    "slots": {"token": {"placeholder": "gho_ph_{id}", "hints": {"env": ["GH_TOKEN"]}}},
                    "allow": [{"hosts": ["api.github.com"]}],
                    "inject": [{"slot": "token", "hosts": ["api.github.com"], "header": "authorization"}],
                }),
            ),
            (
                "/v1/egress/rulesets/oauth".into(),
                json!({
                    "slots": {"session": {"fields": {"access_token": "at_{id}", "id_token": "it_{id}"}}},
                    "inject": [{"slot": "session", "field": "access_token", "hosts": ["api.example.com"],
                                "header": "authorization"}],
                }),
            ),
            (
                "/v1/egress/rulesets/towa".into(),
                json!({
                    "slots": {"token": {"placeholder": "towa_m_{id}"}},
                    "allow": [{"hosts": ["towa.test"]}],
                    "inject": [{"slot": "token", "hosts": ["towa.test"], "header": "authorization"}],
                }),
            ),
            (
                "/v1/egress/profiles/agent".into(),
                json!({"rulesets": ["towa"]}),
            ),
        ] {
            let (st, v) = put(&api, &api.token, &path, body).await;
            assert_eq!(st, 200, "{path}: {v}");
        }
        api.post(
            &format!("/v1/projects/{}/templates", s.project),
            "template-net",
            json!({"name": "net", "image": "base", "runtime_class": CLASS, "network": "egress",
                   "resources": {"vcpus": 1, "memory_bytes": 256 * MIB, "disk_bytes": 1024 * MIB}}),
        )
        .await;
        // The members choose these themselves (S47).
        api.patch(
            &format!("/v1/projects/{}", s.project),
            json!({"allowed_profiles": ["agent"], "allowed_rulesets": ["github"]}),
        )
        .await;
        let (st, v) = put(
            &api,
            &api.token,
            "/v1/oauth-apps/github",
            json!({"client_id": CLIENT_ID, "slot": "github.token",
                   "device_authorization_url": format!("{}/login/device/code", gh.url),
                   "token_url": format!("{}/login/oauth/access_token", gh.url)}),
        )
        .await;
        assert_eq!(st, 200, "{v}");
        let alice = person(&api, &s.project, "alice", "member").await;
        let bob = person(&api, &s.project, "bob", "member").await;
        let carol = person(&api, &s.project, "carol", "admin").await;
        World {
            api,
            _node: node,
            s,
            gh,
            alice,
            bob,
            carol,
        }
    }

    async fn start_login(&self, who: &Person, key: &str, body: Value) -> (u16, Value) {
        self.api
            .call(
                &who.token,
                Method::POST,
                "/v1/logins",
                Some(key),
                Some(body),
            )
            .await
    }

    /// A login, started: its answer, checked.
    async fn login(&self, who: &Person, key: &str, body: Value) -> Value {
        let (st, v) = self.start_login(who, key, body).await;
        assert_eq!(st, 201, "{v}");
        v
    }

    async fn read(&self, who: &Person, id: &str) -> (u16, Value) {
        self.api
            .call(
                &who.token,
                Method::GET,
                &format!("/v1/logins/{id}"),
                None,
                None,
            )
            .await
    }

    /// Waits on the database (not through the API: no caller waits) until the login ends.
    async fn ended(&self, id: &str) -> String {
        for _ in 0..300 {
            let state: String = sqlx::query_scalar("SELECT state FROM logins WHERE id = $1")
                .bind(id)
                .fetch_one(&self.api.db.pool)
                .await
                .unwrap();
            if state != "pending" {
                return state;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the login {id} did not end");
    }

    /// alice's personal machine, bound to `credential`; and its own token (it may make one
    /// child).
    async fn machine(&self, who: &Person, key: &str, credential: &str) -> (String, String) {
        let (st, v) = self
            .api
            .call(
                &who.token,
                Method::POST,
                &format!("/v1/projects/{}/machines", self.s.project),
                Some(key),
                Some(json!({"template": "net",
                    "egress": {"profile": "agent", "rulesets": ["github"], "credentials": {"github.token": credential}},
                    "spawn": {"classes": [CLASS], "max_children": 1}})),
            )
            .await;
        assert_eq!(st, 201, "{v}");
        let id = v["id"].as_str().unwrap().to_owned();
        let token_cred = v["egress"]["credentials"][MACHINE_TOKEN_SLOT]
            .as_str()
            .unwrap()
            .to_owned();
        let token = match resolve(&self.api.db, &test_broker(), &token_cred, &id)
            .await
            .unwrap()
        {
            Resolved::Value { fields, .. } => {
                String::from_utf8(fields[towa_api::broker::VALUE_FIELD].clone()).unwrap()
            }
            Resolved::Refused(r) => panic!("the machine's token: {r:?}"),
        };
        (id, token)
    }

    async fn events(&self, kind: &str) -> Vec<(Option<String>, Value)> {
        sqlx::query("SELECT project, data FROM events WHERE kind = $1 ORDER BY seq")
            .bind(kind)
            .fetch_all(&self.api.db.pool)
            .await
            .unwrap()
            .iter()
            .map(|r| {
                (
                    r.get::<Option<String>, _>(0),
                    serde_json::from_str(&r.get::<String, _>(1)).unwrap(),
                )
            })
            .collect()
    }
}

/// What towa-broker gives `machine` for `credential`: the token and its expiry.
async fn value_for(
    api: &TestApi,
    credential: &str,
    machine: &str,
) -> Result<(String, Option<i64>), Refusal> {
    match resolve(&api.db, &test_broker(), credential, machine)
        .await
        .unwrap()
    {
        Resolved::Value { fields, expires_ms } => Ok((
            String::from_utf8(fields[towa_api::broker::VALUE_FIELD].clone()).unwrap(),
            expires_ms,
        )),
        Resolved::Refused(r) => Err(r),
    }
}

/// Polls until `f` holds of what towa-broker gives.
async fn until_value(
    api: &TestApi,
    credential: &str,
    machine: &str,
    what: &str,
    f: impl Fn(&Result<(String, Option<i64>), Refusal>) -> bool,
) -> Result<(String, Option<i64>), Refusal> {
    let mut v = value_for(api, credential, machine).await;
    for _ in 0..400 {
        if f(&v) {
            return v;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        v = value_for(api, credential, machine).await;
    }
    panic!("{what}: {v:?}");
}

/// No token, refresh token, device code or user code anywhere but sealed: not in events, not in
/// idempotency records' hashes; the device code and tokens nowhere in plain text at all.
async fn nothing_in_plain_text(api: &TestApi, name: &str) {
    for (table, cols) in [
        ("events", "data"),
        ("idempotency", "request_hash || response"),
        ("credential_values", "sealed"),
        ("credential_logins", "COALESCE(refresh_token, '')"),
        ("logins", "COALESCE(device_code, '') || COALESCE(error, '')"),
    ] {
        for secret in ["gho_test_", "ghr_test_", "dc_secret_"] {
            let n: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT COUNT(*) FROM {table} WHERE {cols} LIKE '%{secret}%'"
            )))
            .fetch_one(&api.db.pool)
            .await
            .unwrap();
            assert_eq!(n, 0, "{name}: {secret} in {table}");
        }
    }
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM events WHERE data LIKE '%UC-%'")
        .fetch_one(&api.db.pool)
        .await
        .unwrap();
    assert_eq!(n, 0, "{name}: a user code in the events");
}

#[tokio::test]
async fn oauth_apps_are_an_operators() {
    for (name, db, _d) in common::dbs().await {
        let w = World::start(db, Some(60)).await;
        let api = &w.api;
        // Anyone who may log in reads them.
        let (st, v) = api
            .call(&w.alice.token, Method::GET, "/v1/oauth-apps", None, None)
            .await;
        assert_eq!(st, 200, "{name}: {v}");
        assert_eq!(v["oauth_apps"][0]["name"], "github", "{name}: {v}");
        assert_eq!(v["oauth_apps"][0]["client_id"], CLIENT_ID, "{name}");
        // Not a token that may not log in (no credentials:write).
        let (st, t) = api
            .call(
                &w.alice.token,
                Method::POST,
                "/v1/tokens",
                None,
                Some(json!({"scopes": ["machines:read"]})),
            )
            .await;
        assert_eq!(st, 201, "{name}: {t}");
        let read_only = t["token"].as_str().unwrap();
        for path in ["/v1/oauth-apps", "/v1/oauth-apps/github"] {
            let (st, v) = api.call(read_only, Method::GET, path, None, None).await;
            assert_eq!(st, 403, "{name}: {path}: {v}");
        }
        let (st, _) = put(
            api,
            &w.alice.token,
            "/v1/oauth-apps/mine",
            json!({"client_id": "x", "slot": "github.token"}),
        )
        .await;
        assert_eq!(st, 403, "{name}: only an operator writes them");
        // GitHub's endpoints by default.
        let (st, v) = put(
            api,
            &api.token,
            "/v1/oauth-apps/gh-default",
            json!({"client_id": "Iv1.x", "slot": "github.token"}),
        )
        .await;
        assert_eq!(st, 200, "{name}: {v}");
        assert_eq!(
            v["device_authorization_url"], "https://github.com/login/device/code",
            "{name}"
        );
        assert_eq!(
            v["token_url"], "https://github.com/login/oauth/access_token",
            "{name}"
        );
        for (body, why) in [
            (
                json!({"client_id": "x", "slot": "github.nope"}),
                "no such slot",
            ),
            (
                json!({"client_id": "x", "slot": "github"}),
                "not <ruleset>.<slot>",
            ),
            (json!({"slot": "github.token"}), "no client ID"),
            (
                json!({"client_id": "x", "slot": "github.token", "field": "access_token"}),
                "a field for a slot without fields",
            ),
            (
                json!({"client_id": "x", "slot": "oauth.session"}),
                "no field for a slot with fields",
            ),
            (
                json!({"client_id": "x", "slot": "oauth.session", "field": "nope"}),
                "a field the slot has not",
            ),
            (
                json!({"client_id": "x", "slot": "github.token", "token_url": "ftp://x/"}),
                "not https",
            ),
            (
                json!({"client_id": "x", "slot": "github.token", "token_url": "https://u:p@x/"}),
                "a password in the URL",
            ),
        ] {
            let (st, v) = put(api, &api.token, "/v1/oauth-apps/bad", body).await;
            assert_eq!(st, 400, "{name}: {why}: {v}");
        }
        let (st, v) = put(
            api,
            &api.token,
            "/v1/oauth-apps/session",
            json!({"client_id": "x", "slot": "oauth.session", "field": "access_token"}),
        )
        .await;
        assert_eq!(
            (st, &v["field"]),
            (200, &json!("access_token")),
            "{name}: {v}"
        );
        let (st, _) = api
            .call(
                &api.token,
                Method::DELETE,
                "/v1/oauth-apps/gh-default",
                None,
                None,
            )
            .await;
        assert_eq!(st, 204, "{name}");
        let (st, _) = api
            .call(
                &w.alice.token,
                Method::GET,
                "/v1/oauth-apps/gh-default",
                None,
                None,
            )
            .await;
        assert_eq!(st, 404, "{name}");
        assert_eq!(w.events("oauth_app.changed").await.len(), 3, "{name}");
        assert_eq!(w.events("oauth_app.deleted").await.len(), 1, "{name}");

        // In use: its slot stays and it is not deleted.
        let l = w.login(&w.alice, "in-use", json!({"app": "github"})).await;
        let (st, v) = put(
            api,
            &api.token,
            "/v1/oauth-apps/github",
            json!({"client_id": CLIENT_ID, "slot": "oauth.session", "field": "access_token"}),
        )
        .await;
        assert_eq!(st, 409, "{name}: {v}");
        let (st, v) = api
            .call(
                &api.token,
                Method::DELETE,
                "/v1/oauth-apps/github",
                None,
                None,
            )
            .await;
        assert_eq!(st, 409, "{name}: {v}");
        assert_eq!(v["error"]["used_by"], l["id"], "{name}: {v}");
        // Another client ID, same slot: fine.
        let (st, v) = put(
            api,
            &api.token,
            "/v1/oauth-apps/github",
            json!({"client_id": CLIENT_ID, "slot": "github.token",
                   "device_authorization_url": format!("{}/login/device/code", w.gh.url),
                   "token_url": format!("{}/login/oauth/access_token", w.gh.url)}),
        )
        .await;
        assert_eq!(st, 200, "{name}: {v}");
    }
}

#[tokio::test]
async fn a_login_completes_and_machines_use_the_token_without_holding_it() {
    for (name, db, _d) in common::dbs().await {
        // An access token of 10 seconds: refreshed 3 seconds before it expires.
        let w = World::start(db, Some(10)).await;
        let api = &w.api;
        w.gh.set(|g| g.slow_down_first = true);
        // A second towa-api's loop on the same database: the leases keep it from refreshing
        // the same token twice (which, with GitHub's rotating refresh tokens, expires the login).
        let second =
            towa_api::logins::spawn(api.db.clone(), test_logins(), Some(Arc::new(test_broker())));

        // シナリオ: コードを入れるとログインが終わる
        let l = w
            .login(
                &w.alice,
                "l1",
                json!({"app": "github", "description": "gh"}),
            )
            .await;
        let id = l["id"].as_str().unwrap().to_owned();
        assert_eq!(l["state"], "pending", "{name}: {l}");
        let user_code = l["user_code"].as_str().unwrap().to_owned();
        assert!(user_code.starts_with("UC-"), "{name}: {l}");
        assert_eq!(
            l["verification_uri"],
            format!("{}/login/device", w.gh.url),
            "{name}"
        );
        assert!(
            l["expires_ms"].as_i64().unwrap() > towa_api::db::now_ms(),
            "{name}"
        );
        assert!(
            !l.to_string().contains("dc_secret") && l.get("device_code").is_none(),
            "{name}: the device code came back: {l}"
        );
        // The same key again: the first answer; no second device code asked for.
        let asked = w.gh.get(|g| g.n);
        let again = w
            .login(
                &w.alice,
                "l1",
                json!({"app": "github", "description": "gh"}),
            )
            .await;
        assert_eq!(again["id"], l["id"], "{name}");
        assert_eq!(w.gh.get(|g| g.n), asked, "{name}: asked GitHub again");
        assert_eq!(
            w.events("credential.login_started").await,
            vec![(
                None,
                json!({"app": "github", "credential": null, "expires_ms": l["expires_ms"]})
            )],
            "{name}: a personal login's event has no project"
        );

        // シナリオ: 呼び出し元が待っていなくても、ログインは終わる (no one reads the login
        // until it ends).
        tokio::time::sleep(Duration::from_millis(2500)).await;
        w.gh.decide(&user_code, Status::Approved);
        assert_eq!(w.ended(&id).await, "completed", "{name}");
        // At most once a second (the interval), and a second more after the slow_down.
        let polls = w.gh.polls(&user_code);
        assert!(polls.len() >= 2, "{name}: {polls:?}");
        assert!(
            polls[1] - polls[0] >= Duration::from_millis(1900),
            "{name}: slow_down did not lengthen the interval: {:?}",
            polls[1] - polls[0]
        );
        for p in polls.windows(2) {
            assert!(
                p[1] - p[0] >= Duration::from_millis(950),
                "{name}: {polls:?}"
            );
        }
        let (st, done) = w.read(&w.alice, &id).await;
        assert_eq!(st, 200, "{name}: {done}");
        assert_eq!(done["state"], "completed", "{name}");
        assert!(done["user_code"].is_null(), "{name}: {done}");
        let cred = done["credential"].as_str().unwrap().to_owned();
        let (st, c) = api
            .call(
                &w.alice.token,
                Method::GET,
                &format!("/v1/credentials/{cred}"),
                None,
                None,
            )
            .await;
        assert_eq!(st, 200, "{name}: {c}");
        assert_eq!(c["owner"], w.alice.id.as_str(), "{name}: alice's");
        assert!(c["project"].is_null(), "{name}: personal");
        assert_eq!(c["slot"], "github.token", "{name}");
        assert_eq!(c["source"], BROKER_SOURCE, "{name}");
        assert_eq!(c["description"], "gh", "{name}");
        assert_eq!(c["login"]["app"], "github", "{name}: {c}");
        assert_eq!(c["login"]["state"], "active", "{name}: {c}");
        let completed = w.events("credential.login_completed").await;
        assert_eq!(completed.len(), 1, "{name}");
        assert_eq!(completed[0].0, None, "{name}");
        assert_eq!(completed[0].1["credential"], cred.as_str(), "{name}");
        assert_eq!(w.events("credential.created").await.len(), 1, "{name}");
        // The device code is gone with the login, and the code entered and where.
        let r = sqlx::query(
            "SELECT device_code, user_code, verification_uri FROM logins WHERE id = $1",
        )
        .bind(&id)
        .fetch_one(&api.db.pool)
        .await
        .unwrap();
        assert!(r.get::<Option<String>, _>(0).is_none(), "{name}");
        assert_eq!(r.get::<String, _>(1), "", "{name}");
        assert_eq!(r.get::<String, _>(2), "", "{name}");

        // シナリオ: マシンの中では、本物のトークンを持たずに使える
        let (a1, _) = w.machine(&w.alice, "m1", &cred).await;
        api.wait("running", &format!("/v1/machines/{a1}"), |m| {
            observed(m, "running", 1)
        })
        .await;
        // The first token, or one refreshed already if the machine was slow to start.
        let (first, expires) = value_for(api, &cred, &a1).await.unwrap();
        assert!(first.starts_with("gho_test_"), "{name}: {first}");
        let left = expires.unwrap() - towa_api::db::now_ms();
        assert!(left > 0 && left <= 10_000, "{name}: expires in {left} ms");
        // The guest is given placeholders only: the node's configuration has none of the tokens.
        let kanata = w._node.kanata.clone().unwrap();
        let config = kanata.config().unwrap().to_string();
        assert!(
            !config.contains("gho_test") && !config.contains("ghr_test"),
            "{name}: {config}"
        );
        assert_eq!(
            kanata.config().unwrap()["secrets"][&cred],
            json!({"source": BROKER_SOURCE, "ref": cred}),
            "{name}"
        );

        // シナリオ: 期限の前に更新され、使い続けられる
        let (token, expires2) = until_value(api, &cred, &a1, "refreshed", |v| {
            v.as_ref().is_ok_and(|(t, _)| *t != first)
        })
        .await
        .unwrap();
        assert!(expires2.unwrap() > expires.unwrap(), "{name}");
        assert!(token.starts_with("gho_test_"), "{name}");
        // The refresh token was replaced, sealed for its row.
        let sealed: String =
            sqlx::query_scalar("SELECT refresh_token FROM credential_logins WHERE credential = $1")
                .bind(&cred)
                .fetch_one(&api.db.pool)
                .await
                .unwrap();
        let rt = test_broker()
            .vault
            .open(&towa_api::logins::refresh_token_aad(&cred), &sealed)
            .unwrap();
        let n: u64 = token.trim_start_matches("gho_test_").parse().unwrap();
        assert_eq!(
            String::from_utf8(rt).unwrap(),
            format!("ghr_test_{n}"),
            "{name}"
        );
        assert!(
            test_broker().vault.open(&cred, &sealed).is_err(),
            "{name}: a refresh token opens as a value"
        );

        // No answer for a while: tried again, the login stays, and refreshes once answered.
        w.gh.set(|g| g.mode = RefreshMode::Fail);
        let failing = w.gh.get(|g| g.refreshes);
        for _ in 0..200 {
            if w.gh.get(|g| g.refreshes) >= failing + 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let r = sqlx::query(
            "SELECT state, attempts, last_error FROM credential_logins WHERE credential = $1",
        )
        .bind(&cred)
        .fetch_one(&api.db.pool)
        .await
        .unwrap();
        assert_eq!(r.get::<String, _>(0), "active", "{name}");
        assert!(r.get::<i64, _>(1) >= 1, "{name}");
        assert_eq!(
            r.get::<Option<String>, _>(2).as_deref(),
            Some("answered 500"),
            "{name}"
        );
        w.gh.set(|g| g.mode = RefreshMode::Rotate);
        until_value(api, &cred, &a1, "refreshed after the failures", |v| {
            v.as_ref().is_ok_and(|(t, _)| *t != token)
        })
        .await
        .unwrap();
        // Refreshed several times by two loops: never twice for one refresh token.
        assert!(
            w.events("credential.login_expired").await.is_empty(),
            "{name}"
        );
        assert!(
            w.gh.get(|g| g.bad.clone()).is_empty(),
            "{name}: {:?}",
            w.gh.get(|g| g.bad.clone())
        );
        nothing_in_plain_text(api, name).await;

        // Revoked: its login goes with it.
        let (st, _) = api
            .call(
                &w.alice.token,
                Method::DELETE,
                &format!("/v1/credentials/{cred}"),
                None,
                None,
            )
            .await;
        assert_eq!(st, 204, "{name}");
        let n: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM credential_logins WHERE credential = $1")
                .bind(&cred)
                .fetch_one(&api.db.pool)
                .await
                .unwrap();
        assert_eq!(n, 0, "{name}");
        // A login again of a revoked Credential is refused.
        let (st, v) = w
            .start_login(&w.alice, "l2", json!({"app": "github", "credential": cred}))
            .await;
        assert_eq!(st, 409, "{name}: {v}");
        second.abort();
    }
}

#[tokio::test]
async fn a_refused_refresh_expires_the_login_and_a_login_again_brings_it_back() {
    for (name, db, _d) in common::dbs().await {
        let w = World::start(db, Some(4)).await;
        let api = &w.api;
        let l = w.login(&w.alice, "l1", json!({"app": "github"})).await;
        let id = l["id"].as_str().unwrap();
        w.gh.decide(l["user_code"].as_str().unwrap(), Status::Approved);
        assert_eq!(w.ended(id).await, "completed", "{name}");
        let cred = w.read(&w.alice, id).await.1["credential"]
            .as_str()
            .unwrap()
            .to_owned();
        let (a1, _) = w.machine(&w.alice, "m1", &cred).await;
        assert!(
            value_for(api, &cred, &a1)
                .await
                .unwrap()
                .0
                .starts_with("gho_test_"),
            "{name}"
        );

        // シナリオ: 更新できなくなったら知らせ、ログインし直せば戻る
        w.gh.set(|g| g.mode = RefreshMode::Refuse);
        for _ in 0..200 {
            if !w.events("credential.login_expired").await.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        // Refused at half the token's life: the token is still given until it expires.
        let before = value_for(api, &cred, &a1).await;
        assert!(
            before.is_ok(),
            "{name}: no value before the access token expired: {before:?}"
        );
        let before = before.unwrap().0;
        let expired = w.events("credential.login_expired").await;
        assert_eq!(expired.len(), 1, "{name}");
        assert_eq!(expired[0].0, None, "{name}: personal");
        assert_eq!(expired[0].1["error"], "bad_refresh_token", "{name}");
        // Until the access token expires, it is still given; after, no value.
        until_value(api, &cred, &a1, "login-expired", |v| {
            *v == Err(Refusal::LoginExpired)
        })
        .await
        .unwrap_err();
        let (_, c) = api
            .call(
                &w.alice.token,
                Method::GET,
                &format!("/v1/credentials/{cred}"),
                None,
                None,
            )
            .await;
        assert_eq!(c["login"]["state"], "expired", "{name}: {c}");

        // Who may log in again: who may revoke it, with the same app.
        let (st, v) = w
            .start_login(&w.bob, "b1", json!({"app": "github", "credential": cred}))
            .await;
        assert_eq!(st, 404, "{name}: bob: {v}");
        let (st, v) = w
            .start_login(
                &w.alice,
                "l-both",
                json!({"app": "github", "credential": cred, "project": w.s.project}),
            )
            .await;
        assert_eq!(st, 400, "{name}: {v}");
        let (st, v) = put(
            api,
            &api.token,
            "/v1/oauth-apps/other",
            json!({"client_id": CLIENT_ID, "slot": "github.token",
                   "device_authorization_url": format!("{}/login/device/code", w.gh.url),
                   "token_url": format!("{}/login/oauth/access_token", w.gh.url)}),
        )
        .await;
        assert_eq!(st, 200, "{name}: {v}");
        let (st, v) = w
            .start_login(
                &w.alice,
                "l-other",
                json!({"app": "other", "credential": cred}),
            )
            .await;
        assert_eq!(st, 400, "{name}: another app: {v}");
        let held = api
            .post(
                "/v1/credentials",
                "held",
                json!({"slot": "github.token", "value": "typed-in"}),
            )
            .await;
        let (st, v) = w
            .start_login(
                &api_person(api),
                "l-held",
                json!({"app": "github", "credential": held["id"]}),
            )
            .await;
        assert_eq!(st, 400, "{name}: a Credential no login made: {v}");

        w.gh.set(|g| g.mode = RefreshMode::Rotate);
        let again = w
            .login(&w.alice, "l2", json!({"app": "github", "credential": cred}))
            .await;
        assert_eq!(again["credential"], cred.as_str(), "{name}");
        let again_id = again["id"].as_str().unwrap();
        w.gh.decide(again["user_code"].as_str().unwrap(), Status::Approved);
        assert_eq!(w.ended(again_id).await, "completed", "{name}");
        // The value replaced; "a-1"'s binding as it was.
        let (token, expires) = value_for(api, &cred, &a1).await.unwrap();
        assert!(
            token.starts_with("gho_test_") && token != before,
            "{name}: {token}"
        );
        assert!(expires.is_some(), "{name}");
        let completed = w.events("credential.login_completed").await;
        assert_eq!(completed.len(), 2, "{name}");
        assert_eq!(completed[1].1["replaced"], true, "{name}");
        assert_eq!(
            w.events("credential.created").await.len(),
            2,
            "{name}: the held one and the first login's"
        );
        let (_, c) = api
            .call(
                &w.alice.token,
                Method::GET,
                &format!("/v1/credentials/{cred}"),
                None,
                None,
            )
            .await;
        assert_eq!(c["login"]["state"], "active", "{name}: {c}");
        // And it refreshes again.
        let renewed = token.clone();
        until_value(api, &cred, &a1, "refreshed after the login again", |v| {
            v.as_ref().is_ok_and(|(t, _)| *t != renewed)
        })
        .await
        .unwrap();
        // An RFC 6749 refusal, with 400, expires it too.
        w.gh.set(|g| g.mode = RefreshMode::Refuse400);
        for _ in 0..200 {
            if w.events("credential.login_expired").await.len() == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let expired = w.events("credential.login_expired").await;
        assert_eq!(expired.len(), 2, "{name}");
        assert_eq!(expired[1].1["error"], "invalid_grant", "{name}");
        nothing_in_plain_text(api, name).await;
    }
}

/// The operator, as a person of the World.
fn api_person(api: &TestApi) -> Person {
    Person {
        id: String::new(),
        token: api.token.clone(),
    }
}

#[tokio::test]
async fn shared_logins_refusals_and_who_reads_them() {
    for (name, db, _d) in common::dbs().await {
        // An OAuth App's tokens: no expiry, no refresh token.
        let w = World::start(db, None).await;
        let api = &w.api;

        // シナリオ: 共有アカウントのログインは、Project の admin が行う
        let (st, v) = w
            .start_login(&w.bob, "b1", json!({"app": "github", "project": "p"}))
            .await;
        assert_eq!(st, 403, "{name}: bob, a member: {v}");
        let l = w
            .login(
                &w.carol,
                "c1",
                json!({"app": "github", "project": w.s.project}),
            )
            .await;
        assert_eq!(l["project"], w.s.project.as_str(), "{name}");
        let id = l["id"].as_str().unwrap();
        w.gh.decide(l["user_code"].as_str().unwrap(), Status::Approved);
        assert_eq!(w.ended(id).await, "completed", "{name}");
        let (_, done) = w.read(&w.carol, id).await;
        let cred = done["credential"].as_str().unwrap().to_owned();
        let (_, c) = api
            .call(
                &w.bob.token,
                Method::GET,
                &format!("/v1/credentials/{cred}"),
                None,
                None,
            )
            .await;
        assert_eq!(
            c["project"],
            w.s.project.as_str(),
            "{name}: shared with the project: {c}"
        );
        assert_eq!(c["owner"], w.carol.id.as_str(), "{name}");
        // Its events are the project's.
        for kind in ["credential.login_started", "credential.login_completed"] {
            let e = w.events(kind).await;
            assert_eq!(
                e[0].0.as_deref(),
                Some(w.s.project.as_str()),
                "{name}: {kind}"
            );
        }
        // No expiry: never refreshed, and given without one.
        let r = sqlx::query(
            "SELECT access_expires_ms, refresh_ms, refresh_token FROM credential_logins WHERE credential = $1",
        )
        .bind(&cred)
        .fetch_one(&api.db.pool)
        .await
        .unwrap();
        assert_eq!(r.get::<Option<i64>, _>(0), None, "{name}");
        assert_eq!(r.get::<Option<i64>, _>(1), None, "{name}");
        assert_eq!(r.get::<Option<String>, _>(2), None, "{name}");
        let (st, v) = api
            .call(
                &w.carol.token,
                Method::POST,
                &format!("/v1/projects/{}/machines", w.s.project),
                Some("shared-m"),
                Some(json!({"template": "net", "shared_with": ["project"],
                    "egress": {"profile": "agent", "rulesets": ["github"], "credentials": {"github.token": cred}}})),
            )
            .await;
        assert_eq!(st, 201, "{name}: {v}");
        let m = v["id"].as_str().unwrap();
        assert_eq!(
            value_for(api, &cred, m).await,
            Ok(("gho_test_2".into(), None)),
            "{name}"
        );
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(w.gh.get(|g| g.refreshes), 0, "{name}");

        // シナリオ: 拒否と期限切れ
        let before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM credentials")
            .fetch_one(&api.db.pool)
            .await
            .unwrap();
        let denied = w.login(&w.alice, "a1", json!({"app": "github"})).await;
        w.gh.decide(denied["user_code"].as_str().unwrap(), Status::Denied);
        assert_eq!(
            w.ended(denied["id"].as_str().unwrap()).await,
            "denied",
            "{name}"
        );
        let expired = w.login(&w.alice, "a2", json!({"app": "github"})).await;
        w.gh.decide(expired["user_code"].as_str().unwrap(), Status::Expired);
        assert_eq!(
            w.ended(expired["id"].as_str().unwrap()).await,
            "expired",
            "{name}"
        );
        // A code that lapses with no answer from GitHub to say so: expired by its time. Its
        // interval is longer than its life: the first poll at its expiry, not after.
        w.gh.set(|g| {
            g.device_expires_in = 1;
            g.interval = 5;
        });
        let lapsed = w.login(&w.alice, "a3", json!({"app": "github"})).await;
        let r = sqlx::query("SELECT next_ms, expires_ms FROM logins WHERE id = $1")
            .bind(lapsed["id"].as_str().unwrap())
            .fetch_one(&api.db.pool)
            .await
            .unwrap();
        assert_eq!(r.get::<i64, _>(0), r.get::<i64, _>(1), "{name}");
        assert_eq!(
            w.ended(lapsed["id"].as_str().unwrap()).await,
            "expired",
            "{name}"
        );
        let after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM credentials")
            .fetch_one(&api.db.pool)
            .await
            .unwrap();
        assert_eq!(after, before, "{name}: no Credential made");
        let failed = w.events("credential.login_failed").await;
        let reasons: Vec<&Value> = failed.iter().map(|(_, d)| &d["reason"]).collect();
        assert_eq!(reasons, ["denied", "expired", "expired"], "{name}");
        assert!(failed.iter().all(|(p, _)| p.is_none()), "{name}");

        // シナリオ: マシンのトークンはログインを始められない
        let held = api
            .post(
                "/v1/credentials",
                "for-alice",
                json!({"slot": "github.token", "value": "v", "owner": w.alice.id}),
            )
            .await;
        let (_, machine_token) = w
            .machine(&w.alice, "m1", held["id"].as_str().unwrap())
            .await;
        let (st, v) = api
            .call(
                &machine_token,
                Method::POST,
                "/v1/logins",
                Some("from-inside"),
                Some(json!({"app": "github"})),
            )
            .await;
        assert_eq!(st, 403, "{name}: {v}");
        let (st, _) = api
            .call(&machine_token, Method::GET, "/v1/oauth-apps", None, None)
            .await;
        assert_eq!(st, 403, "{name}");

        // シナリオ: ほかの人のログインは読めない
        let started = w.login(&w.alice, "a4", json!({"app": "github"})).await;
        let sid = started["id"].as_str().unwrap();
        let (st, _) = w.read(&w.bob, sid).await;
        assert_eq!(st, 404, "{name}: bob");
        let (st, _) = w.read(&w.carol, sid).await;
        assert_eq!(
            st, 404,
            "{name}: carol, the project's admin (a personal login)"
        );
        let (st, v) = w.read(&api_person(api), sid).await;
        assert_eq!(
            (st, &v["state"]),
            (200, &json!("pending")),
            "{name}: an operator: {v}"
        );
        let (st, _) = w.read(&w.alice, "lgn_nope").await;
        assert_eq!(st, 404, "{name}");

        // What a login needs.
        for (body, want) in [
            (json!({"app": "nope"}), 400),
            (json!({}), 400),
            (json!({"app": "github", "project": "nope"}), 404),
            (json!({"app": "github", "credential": "crd_nope"}), 404),
        ] {
            let (st, v) = w.start_login(&w.alice, "bad", body.clone()).await;
            assert_eq!(st, want, "{name}: {body}: {v}");
        }
        let (st, _) = api
            .call(
                &w.alice.token,
                Method::POST,
                "/v1/logins",
                None,
                Some(json!({"app": "github"})),
            )
            .await;
        assert_eq!(st, 400, "{name}: an Idempotency-Key is required");
        // The device authorization endpoint down: 502, and no login.
        let (st, v) = put(
            api,
            &api.token,
            "/v1/oauth-apps/down",
            json!({"client_id": CLIENT_ID, "slot": "github.token",
                   "device_authorization_url": "http://127.0.0.1:9/login/device/code"}),
        )
        .await;
        assert_eq!(st, 200, "{name}: {v}");
        let (st, v) = w
            .start_login(&w.alice, "down", json!({"app": "down"}))
            .await;
        assert_eq!(
            (st, &v["error"]["kind"]),
            (502, &json!("UPSTREAM_FAILED")),
            "{name}: {v}"
        );
        nothing_in_plain_text(api, name).await;
    }
}

impl World {
    async fn role(&self, who: &Person, role: &str) {
        let (st, v) = put(
            &self.api,
            &self.api.token,
            &format!("/v1/projects/{}/members/{}", self.s.project, who.id),
            json!({"role": role}),
        )
        .await;
        assert_eq!(st, 200, "{v}");
    }

    /// A login approved at once and ended: its state and row.
    async fn approved(&self, l: &Value) -> (String, Value) {
        let id = l["id"].as_str().unwrap();
        self.gh
            .decide(l["user_code"].as_str().unwrap(), Status::Approved);
        let state = self.ended(id).await;
        let r = sqlx::query("SELECT credential, error, user_code FROM logins WHERE id = $1")
            .bind(id)
            .fetch_one(&self.api.db.pool)
            .await
            .unwrap();
        let row = json!({"credential": r.get::<Option<String>, _>(0),
                         "error": r.get::<Option<String>, _>(1), "user_code": r.get::<String, _>(2)});
        (state, row)
    }
}

#[tokio::test]
async fn standing_is_read_again_when_a_login_completes() {
    for (name, db, _d) in common::dbs().await {
        let w = World::start(db, None).await;
        let api = &w.api;
        let p = json!({"app": "github", "project": w.s.project});

        // The project's admin no more when the code is entered: no Credential.
        let l = w.login(&w.carol, "c1", p.clone()).await;
        w.role(&w.carol, "member").await;
        let (state, row) = w.approved(&l).await;
        assert_eq!(state, "failed", "{name}: {row}");
        assert!(row["credential"].is_null(), "{name}: {row}");
        assert_eq!(row["error"], Failure::NotAdmin.as_str(), "{name}: {row}");
        assert_eq!(
            row["user_code"], "",
            "{name}: the code goes with a failed login too"
        );
        let failed = w.events("credential.login_failed").await;
        assert_eq!(failed.len(), 1, "{name}");
        assert_eq!(failed[0].1["reason"], "failed", "{name}");
        w.role(&w.carol, "admin").await;

        // An operator has every role: their shared login completes without a membership.
        let l = w.login(&api_person(api), "o1", p.clone()).await;
        let (state, row) = w.approved(&l).await;
        assert_eq!(state, "completed", "{name}: {row}");

        // A shared Credential's login again takes the project's admin, at the start...
        let l = w.login(&w.carol, "c2", p.clone()).await;
        let (state, row) = w.approved(&l).await;
        assert_eq!(state, "completed", "{name}: {row}");
        let shared = row["credential"].as_str().unwrap().to_owned();
        w.role(&w.carol, "member").await;
        let again = json!({"app": "github", "credential": shared});
        let (st, v) = w.start_login(&w.carol, "c3", again.clone()).await;
        assert_eq!(st, 403, "{name}: its owner, a member now: {v}");
        // ...and at the end.
        w.role(&w.carol, "admin").await;
        let l = w.login(&w.carol, "c4", again.clone()).await;
        w.role(&w.carol, "member").await;
        let (state, row) = w.approved(&l).await;
        assert_eq!(state, "failed", "{name}: {row}");
        assert_eq!(row["error"], Failure::NotAdmin.as_str(), "{name}: {row}");
        w.role(&w.carol, "admin").await;
        let l = w.login(&w.carol, "c5", again.clone()).await;
        let (state, _) = w.approved(&l).await;
        assert_eq!(state, "completed", "{name}");

        // A personal Credential's login again: its owner or an operator.
        let l = w.login(&w.alice, "a1", json!({"app": "github"})).await;
        let (_, row) = w.approved(&l).await;
        let personal = row["credential"].as_str().unwrap().to_owned();
        let mine = json!({"app": "github", "credential": personal});
        let l = w.login(&api_person(api), "o2", mine.clone()).await;
        let (state, row) = w.approved(&l).await;
        assert_eq!(state, "completed", "{name}: an operator: {row}");

        // The starter disabled when the code is entered: no Credential.
        let before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM credentials")
            .fetch_one(&api.db.pool)
            .await
            .unwrap();
        let l = w.login(&w.alice, "a2", json!({"app": "github"})).await;
        let again = w.login(&w.alice, "a3", mine.clone()).await;
        sqlx::query("UPDATE principals SET disabled = 1 WHERE id = $1")
            .bind(&w.alice.id)
            .execute(&api.db.pool)
            .await
            .unwrap();
        for l in [l, again] {
            let (state, row) = w.approved(&l).await;
            assert_eq!(state, "failed", "{name}: {row}");
            assert_eq!(
                row["error"],
                Failure::StarterDisabled.as_str(),
                "{name}: {row}"
            );
        }
        let after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM credentials")
            .fetch_one(&api.db.pool)
            .await
            .unwrap();
        assert_eq!(after, before, "{name}: no Credential made");
        nothing_in_plain_text(api, name).await;
    }
}

#[tokio::test]
async fn pending_logins_are_capped_and_do_not_hold_back_refreshes() {
    for (name, db, _d) in common::dbs().await {
        // Tokens of 4 seconds: refreshed every 2.
        let w = World::start(db, Some(4)).await;
        let api = &w.api;
        let l = w.login(&w.alice, "first", json!({"app": "github"})).await;
        let (state, row) = w.approved(&l).await;
        assert_eq!(state, "completed", "{name}: {row}");
        let cred = row["credential"].as_str().unwrap().to_owned();

        // Fifteen logins whose polls hang, more than all the slots: each ties one up for a
        // request's time.
        w.gh.set(|g| g.hang_polls = true);
        let mut first = Value::Null;
        for who in [&w.alice, &w.bob, &w.carol] {
            for i in 0..5 {
                let l = w
                    .login(who, &format!("hang-{i}"), json!({"app": "github"}))
                    .await;
                if first.is_null() {
                    first = l;
                }
            }
        }
        // A sixth pending for one person: 409; the same key again still answers as before.
        let (st, v) = w
            .start_login(&w.alice, "hang-5", json!({"app": "github"}))
            .await;
        assert_eq!(
            (st, &v["error"]["kind"]),
            (409, &json!("FAILED_PRECONDITION")),
            "{name}: {v}"
        );
        assert_eq!(v["error"]["pending"], 5, "{name}: {v}");
        let (st, v) = w
            .start_login(&w.alice, "hang-0", json!({"app": "github"}))
            .await;
        assert_eq!((st, &v["id"]), (201, &first["id"]), "{name}: {v}");

        // The refreshes go on meanwhile.
        let refreshes = w.gh.get(|g| g.refreshes);
        let start = Instant::now();
        while w.gh.get(|g| g.refreshes) < refreshes + 3 {
            assert!(
                start.elapsed() < Duration::from_secs(15),
                "{name}: refreshes held back: {} in {:?}",
                w.gh.get(|g| g.refreshes) - refreshes,
                start.elapsed()
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(
            w.events("credential.login_expired").await.is_empty(),
            "{name}"
        );
        let state: String =
            sqlx::query_scalar("SELECT state FROM credential_logins WHERE credential = $1")
                .bind(&cred)
                .fetch_one(&api.db.pool)
                .await
                .unwrap();
        assert_eq!(state, "active", "{name}");
        // Logins never ran more than half the slots at once.
        let most = w.gh.get(|g| g.max_hanging);
        assert!((2..=4).contains(&most), "{name}: {most} polls at once");
        w.gh.set(|g| g.hang_polls = false);
    }
}

impl World {
    /// Waits until `n` events of `kind` are written: them.
    async fn until_events(&self, kind: &str, n: usize) -> Vec<(Option<String>, Value)> {
        let start = Instant::now();
        loop {
            let e = self.events(kind).await;
            if e.len() >= n {
                return e;
            }
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "{kind}: {} of {n}",
                e.len()
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// The Credential's login row: state, last error, access token's expiry, next refresh,
    /// `failing_ms`.
    async fn token_row(
        &self,
        cred: &str,
    ) -> (String, Option<String>, i64, Option<i64>, Option<i64>) {
        let r = sqlx::query(
            "SELECT state, last_error, access_expires_ms, refresh_ms, failing_ms FROM credential_logins \
             WHERE credential = $1",
        )
        .bind(cred)
        .fetch_one(&self.api.db.pool)
        .await
        .unwrap();
        (r.get(0), r.get(1), r.get(2), r.get(3), r.get(4))
    }
}

#[tokio::test]
async fn refreshes_failing_past_the_expiry_end_no_login_and_it_recovers() {
    const FAILING: &str = "credential.login_refresh_failing";
    const RECOVERED: &str = "credential.login_recovered";
    const EXPIRED: &str = "credential.login_expired";
    for (name, db, _d) in common::dbs().await {
        let w = World::start(db, Some(4)).await;
        let api = &w.api;
        // A second towa-api's loop on the same database: each event still once.
        let second =
            towa_api::logins::spawn(api.db.clone(), test_logins(), Some(Arc::new(test_broker())));
        let l = w.login(&w.alice, "l1", json!({"app": "github"})).await;
        let (state, row) = w.approved(&l).await;
        assert_eq!(state, "completed", "{name}: {row}");
        let cred = row["credential"].as_str().unwrap().to_owned();
        let (a1, _) = w.machine(&w.alice, "m1", &cred).await;
        let (first, _) = value_for(api, &cred, &a1).await.unwrap();

        // シナリオ: 更新の相手が答えないあいだも、ログインは終わらない
        w.gh.set(|g| g.mode = RefreshMode::Fail);
        let failing = w.until_events(FAILING, 1).await;
        assert_eq!(failing[0].0, None, "{name}: personal");
        assert_eq!(failing[0].1["error"], "answered 500", "{name}");
        assert_eq!(failing[0].1["app"], "github", "{name}");
        let (state, error, expires, next, failing_ms) = w.token_row(&cred).await;
        assert_eq!(state, "active", "{name}");
        assert_eq!(error.as_deref(), Some("answered 500"), "{name}");
        assert_eq!(failing[0].1["access_expires_ms"], expires, "{name}");
        assert!(
            towa_api::db::now_ms() >= expires,
            "{name}: not before the expiry"
        );
        assert!(next.is_some() && failing_ms.is_some(), "{name}");
        // Past the expiry: no value, still tried, and the event not again.
        assert_eq!(
            value_for(api, &cred, &a1).await,
            Err(Refusal::LoginExpired),
            "{name}"
        );
        let tries = w.gh.get(|g| g.refreshes);
        tokio::time::sleep(Duration::from_millis(2500)).await;
        assert!(
            w.gh.get(|g| g.refreshes) > tries,
            "{name}: not tried again past the expiry"
        );
        assert_eq!(w.events(FAILING).await.len(), 1, "{name}: once");
        assert!(w.events(EXPIRED).await.is_empty(), "{name}");
        assert!(w.events(RECOVERED).await.is_empty(), "{name}");
        let (_, c) = api
            .call(
                &w.alice.token,
                Method::GET,
                &format!("/v1/credentials/{cred}"),
                None,
                None,
            )
            .await;
        assert_eq!(c["login"]["state"], "active", "{name}: {c}");

        // The endpoint answers again: refreshed, the value given again, recovered once.
        w.gh.set(|g| g.mode = RefreshMode::Rotate);
        let (token, _) = until_value(api, &cred, &a1, "given again", |v| v.is_ok())
            .await
            .unwrap();
        assert_ne!(token, first, "{name}");
        let recovered = w.until_events(RECOVERED, 1).await;
        assert_eq!(recovered[0].0, None, "{name}");
        assert_eq!(recovered[0].1["app"], "github", "{name}");
        let (state, error, _, _, failing_ms) = w.token_row(&cred).await;
        assert_eq!(
            (state.as_str(), error, failing_ms),
            ("active", None, None),
            "{name}"
        );
        // Refreshed again (every 2 seconds) without another event.
        let tries = w.gh.get(|g| g.refreshes);
        let start = Instant::now();
        while w.gh.get(|g| g.refreshes) < tries + 2 {
            assert!(
                start.elapsed() < Duration::from_secs(15),
                "{name}: not refreshed"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(w.events(RECOVERED).await.len(), 1, "{name}: once");
        assert_eq!(w.events(FAILING).await.len(), 1, "{name}");

        // Failing past the expiry again: said again, once more.
        w.gh.set(|g| g.mode = RefreshMode::Fail);
        w.until_events(FAILING, 2).await;
        // A definite refusal meanwhile still ends it: expired once, and asked no more.
        w.gh.set(|g| g.mode = RefreshMode::Refuse);
        let expired = w.until_events(EXPIRED, 1).await;
        assert_eq!(expired[0].1["error"], "bad_refresh_token", "{name}");
        let (state, _, _, next, _) = w.token_row(&cred).await;
        assert_eq!((state.as_str(), next), ("expired", None), "{name}");
        let tries = w.gh.get(|g| g.refreshes);
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(
            w.gh.get(|g| g.refreshes),
            tries,
            "{name}: asked after it expired"
        );
        assert_eq!(w.events(EXPIRED).await.len(), 1, "{name}: once");
        assert_eq!(w.events(FAILING).await.len(), 2, "{name}");
        assert_eq!(w.events(RECOVERED).await.len(), 1, "{name}");
        assert_eq!(
            value_for(api, &cred, &a1).await,
            Err(Refusal::LoginExpired),
            "{name}"
        );
        second.abort();
    }
}

/// Logins started at once by one person are counted one after the other: never more pending
/// than the cap, on PostgreSQL too (review S20).
#[tokio::test]
async fn pending_logins_started_at_once_stay_under_the_cap() {
    for (name, db, _d) in common::dbs().await {
        let w = World::start(db, None).await;
        w.gh.set(|g| g.hang_polls = true);
        let keys: Vec<String> = (0..12).map(|i| format!("race-{i}")).collect();
        let calls = keys
            .iter()
            .map(|k| w.start_login(&w.alice, k, json!({"app": "github"})));
        let codes: Vec<u16> = futures_util::future::join_all(calls)
            .await
            .into_iter()
            .map(|(st, _)| st)
            .collect();
        let made = codes.iter().filter(|st| **st == 201).count();
        assert_eq!(made, 5, "{name}: {codes:?}");
        let pending: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM logins WHERE authority = $1 AND state = 'pending'",
        )
        .bind(&w.alice.id)
        .fetch_one(&w.api.db.pool)
        .await
        .unwrap();
        assert_eq!(pending, 5, "{name}");
        w.gh.set(|g| g.hang_polls = false);
    }
}
