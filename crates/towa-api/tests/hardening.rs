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

/// towa-broker's source, a ruleset carrying a machine's token, the profile `agent` and the
/// template `net` (egress): what machines that make machines need.
async fn spawn_setup(api: &TestApi, project: &str) {
    for (path, body) in [
        (
            format!("/v1/egress/secret-sources/{BROKER_SOURCE}"),
            json!({"type": "grpc", "endpoint": "unix:/run/towa-broker.sock"}),
        ),
        (
            "/v1/egress/rulesets/towa".to_owned(),
            json!({
                "slots": {"token": {"placeholder": "towa_m_{id}", "hints": {"env": ["TOWA_TOKEN"]}}},
                "allow": [{"hosts": ["towa.test"]}],
                "inject": [{"slot": "token", "hosts": ["towa.test"], "header": "authorization"}],
            }),
        ),
        (
            "/v1/egress/profiles/agent".to_owned(),
            json!({"rulesets": ["towa"]}),
        ),
    ] {
        let (st, v) = call(api, &api.token, Method::PUT, &path, Some(body)).await;
        assert_eq!(st, 200, "{path}: {v}");
    }
    api.post(
        &format!("/v1/projects/{project}/templates"),
        "t-net",
        json!({"name": "net", "image": "base", "runtime_class": CLASS, "network": "egress",
               "resources": {"vcpus": 1, "memory_bytes": 256 * MIB, "disk_bytes": 1024 * MIB}}),
    )
    .await;
}

/// The token a machine with a spawn policy carries, once it runs.
async fn machine_token(api: &TestApi, m: &Value) -> String {
    let mid = id(m);
    api.wait("running", &format!("/v1/machines/{mid}"), |v| {
        observed(v, "running", 1)
    })
    .await;
    let crd = m["egress"]["credentials"][MACHINE_TOKEN_SLOT]
        .as_str()
        .unwrap();
    match towa_api::broker::resolve(&api.db, &test_broker(), crd, &mid)
        .await
        .unwrap()
    {
        towa_api::broker::Resolved::Value { fields, .. } => {
            String::from_utf8(fields[towa_api::broker::VALUE_FIELD].clone()).unwrap()
        }
        towa_api::broker::Resolved::Refused(r) => panic!("{r:?}"),
    }
}

async fn egress_version(api: &TestApi) -> i64 {
    use sqlx::Row;
    sqlx::query("SELECT n FROM counters WHERE id = 'egress'")
        .fetch_one(&api.db.pool)
        .await
        .unwrap()
        .get(0)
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

/// S24 (decided): an operator's token narrowed to projects is no operator: it makes no project,
/// node or ruleset and revokes no one else's token, but acts as a member of its projects,
/// whether or not the operator is in their members.
#[tokio::test]
async fn a_narrowed_operator_token_is_a_member_of_its_projects() {
    for (name, db, _d) in common::dbs().await {
        let api = TestApi::start(db).await;
        let p = id(&api.post("/v1/projects", "p", json!({"name": "p"})).await);
        let q = id(&api.post("/v1/projects", "q", json!({"name": "q"})).await);
        let bob = person(&api, Some(&p), "bob", "member").await;
        let bobs = call(&api, &bob.token, Method::GET, "/v1/whoami", None)
            .await
            .1;
        let all: Vec<&str> = towa_api::auth::Scope::ALL
            .iter()
            .map(|s| s.as_str())
            .collect();
        let narrow = token(&api, &api.token, json!({"scopes": all, "projects": [p]})).await;
        let (_, who) = call(&api, &narrow, Method::GET, "/v1/whoami", None).await;
        assert_eq!(who["operator"], false, "{name}: {who}");
        for (method, path, body) in [
            (
                Method::POST,
                "/v1/projects".to_owned(),
                json!({"name": "r"}),
            ),
            (
                Method::POST,
                "/v1/nodes".to_owned(),
                json!({"name": "n", "endpoint": "http://127.0.0.1:1"}),
            ),
            (
                Method::PUT,
                "/v1/egress/rulesets/x".to_owned(),
                json!({"allow": [{"hosts": ["x.test"]}]}),
            ),
            (
                Method::POST,
                "/v1/principals".to_owned(),
                json!({"name": "eve"}),
            ),
        ] {
            let (st, v) = call(&api, &narrow, method, &path, Some(body)).await;
            assert_eq!(st, 403, "{name}: {path}: {v}");
        }
        let (st, v) = call(
            &api,
            &narrow,
            Method::DELETE,
            &format!("/v1/tokens/{}", bobs["token"].as_str().unwrap()),
            None,
        )
        .await;
        assert_eq!(st, 404, "{name}: {v}");
        // A member of p: it reads p and gets as far as the template when it makes a machine;
        // not an admin of p, and q is not there for it.
        let (st, v) = call(
            &api,
            &narrow,
            Method::GET,
            &format!("/v1/projects/{p}"),
            None,
        )
        .await;
        assert_eq!(st, 200, "{name}: {v}");
        let (st, v) = call(
            &api,
            &narrow,
            Method::POST,
            &format!("/v1/projects/{p}/machines"),
            Some(json!({"template": "none"})),
        )
        .await;
        assert_eq!(
            (st, v["error"]["field"].as_str()),
            (400, Some("template")),
            "{name}: {v}"
        );
        let (st, v) = call(
            &api,
            &narrow,
            Method::PUT,
            &format!("/v1/projects/{p}/members/{}", bob.id),
            Some(json!({"role": "admin"})),
        )
        .await;
        assert_eq!(st, 404, "{name}: {v}");
        let (st, v) = call(
            &api,
            &narrow,
            Method::GET,
            &format!("/v1/projects/{q}"),
            None,
        )
        .await;
        assert_eq!(st, 404, "{name}: {v}");
        let (_, v) = call(&api, &narrow, Method::GET, "/v1/projects", None).await;
        assert_eq!(
            v["projects"].as_array().map(Vec::len),
            Some(1),
            "{name}: {v}"
        );
        // Its own token it still revokes.
        let (_, me) = call(&api, &narrow, Method::GET, "/v1/whoami", None).await;
        let (st, v) = call(
            &api,
            &narrow,
            Method::DELETE,
            &format!("/v1/tokens/{}", me["token"].as_str().unwrap()),
            None,
        )
        .await;
        assert_eq!(st, 204, "{name}: {v}");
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

/// S25, S34, S35: deleting a machine stops the tokens of its whole line at once, even of a
/// child an image is being committed from; revoking its token's Credential gives a new egress version;
/// and a deleted machine changes no more.
#[tokio::test]
async fn a_deleted_machine_takes_its_line_and_changes_no_more() {
    for (name, db, _d) in common::dbs().await {
        let node = TestNode::with_egress().await;
        let api = TestApi::start(db).await;
        let s = api.setup(&node).await;
        spawn_setup(&api, &s.project).await;
        let machines = format!("/v1/projects/{}/machines", s.project);
        let parent = api
            .post(
                &machines,
                "parent",
                json!({"template": "net", "egress": {"profile": "agent"},
                       "spawn": {"classes": [CLASS], "max_children": 2, "depth": 2}}),
            )
            .await;
        let ptoken = machine_token(&api, &parent).await;
        let (st, child) = call(
            &api,
            &ptoken,
            Method::POST,
            &machines,
            Some(json!({"template": "net", "spawn": {"classes": [CLASS], "max_children": 1}})),
        )
        .await;
        assert_eq!(st, 201, "{name}: {child}");
        let ctoken = machine_token(&api, &child).await;
        let (st, _) = api
            .call(&ctoken, Method::GET, "/v1/whoami", None, None)
            .await;
        assert_eq!(st, 200, "{name}");
        // An image is being committed from the child: it is deleted with its parent anyway
        // (the node finishes the commit first).
        sqlx::query("UPDATE machines SET committing = 1 WHERE id = $1")
            .bind(id(&child))
            .execute(&api.db.pool)
            .await
            .unwrap();
        let before = egress_version(&api).await;
        let (st, v) = call(
            &api,
            &api.token,
            Method::DELETE,
            &format!("/v1/machines/{}", id(&parent)),
            None,
        )
        .await;
        assert_eq!(st, 202, "{name}: {v}");
        assert!(egress_version(&api).await > before, "{name}");
        let c = api.get(&format!("/v1/machines/{}", id(&child))).await;
        assert_eq!(c["desired_state"], "deleted", "{name}: {c}");
        for t in [&ptoken, &ctoken] {
            let (st, _) = api.call(t, Method::GET, "/v1/whoami", None, None).await;
            assert_eq!(st, 401, "{name}");
        }

        // A deleted machine: a PATCH changes nothing; a DELETE again answers as before.
        let generation = v["generation"].clone();
        let path = format!("/v1/machines/{}", id(&parent));
        let (st, e) = call(
            &api,
            &api.token,
            Method::PATCH,
            &path,
            Some(json!({"restore_policy": "cold_boot"})),
        )
        .await;
        assert_eq!(
            (st, e["error"]["kind"].as_str()),
            (409, Some("FAILED_PRECONDITION")),
            "{name}: {e}"
        );
        let (st, again) = call(&api, &api.token, Method::DELETE, &path, None).await;
        assert_eq!(st, 202, "{name}: {again}");
        let now = api.get(&path).await;
        assert_eq!(
            (&now["generation"], &now["restore_policy"]),
            (&generation, &json!("require")),
            "{name}"
        );
    }
}

/// Waits until the machine is forgotten (its node let go of it).
async fn forgotten(api: &TestApi, id: &str) {
    api.wait("forgotten", &format!("/v1/machines/{id}"), |m| {
        m["forgotten"] == true
    })
    .await;
}

/// Deleting a tree bumps the egress version for what the deletions change only: once for its
/// root's token's Credential, not again for each child with egress, each deleted in its own
/// transaction (every bump pushes every egress node); a machine with egress leaves what is
/// assembled when it is forgotten, which bumps the version once for each.
#[tokio::test]
async fn a_tree_deleted_bumps_the_egress_version_once() {
    for (name, db, _d) in common::dbs().await {
        let node = TestNode::with_egress().await;
        let api = TestApi::start(db).await;
        let s = api.setup(&node).await;
        spawn_setup(&api, &s.project).await;
        let machines = format!("/v1/projects/{}/machines", s.project);
        let root = api
            .post(
                &machines,
                "root",
                json!({"template": "net", "egress": {"profile": "agent"},
                       "spawn": {"classes": [CLASS], "max_children": 3}}),
            )
            .await;
        let rtoken = machine_token(&api, &root).await;
        let mut children = vec![];
        for _ in 0..3 {
            let (st, child) = call(
                &api,
                &rtoken,
                Method::POST,
                &machines,
                Some(json!({"template": "net"})),
            )
            .await;
            assert_eq!(st, 201, "{name}: {child}");
            api.wait("running", &format!("/v1/machines/{}", id(&child)), |v| {
                observed(v, "running", 1)
            })
            .await;
            children.push(id(&child));
        }
        let before = egress_version(&api).await;
        let (st, v) = call(
            &api,
            &api.token,
            Method::DELETE,
            &format!("/v1/machines/{}", id(&root)),
            None,
        )
        .await;
        assert_eq!(st, 202, "{name}: {v}");
        for c in &children {
            let m = api.get(&format!("/v1/machines/{c}")).await;
            assert_eq!(m["desired_state"], "deleted", "{name}: {m}");
        }
        forgotten(&api, &id(&root)).await;
        for c in &children {
            forgotten(&api, c).await;
        }
        assert_eq!(
            egress_version(&api).await,
            before + 1 + 4,
            "{name}: the root's Credential, then the four machines forgotten"
        );

        // A machine with egress but no Credentials, alone: only its forgetting bumps.
        let lone = api
            .post(
                &machines,
                "lone",
                json!({"template": "net", "egress": {"profile": "agent"}}),
            )
            .await;
        api.wait("running", &format!("/v1/machines/{}", id(&lone)), |v| {
            observed(v, "running", 1)
        })
        .await;
        let before = egress_version(&api).await;
        let (st, v) = call(
            &api,
            &api.token,
            Method::DELETE,
            &format!("/v1/machines/{}", id(&lone)),
            None,
        )
        .await;
        assert_eq!(st, 202, "{name}: {v}");
        forgotten(&api, &id(&lone)).await;
        assert_eq!(egress_version(&api).await, before + 1, "{name}");

        // A machine without egress or Credentials: no bump at all.
        let small = api
            .post(&machines, "small", json!({"template": "small"}))
            .await;
        let before = egress_version(&api).await;
        let (st, v) = call(
            &api,
            &api.token,
            Method::DELETE,
            &format!("/v1/machines/{}", id(&small)),
            None,
        )
        .await;
        assert_eq!(st, 202, "{name}: {v}");
        forgotten(&api, &id(&small)).await;
        assert_eq!(egress_version(&api).await, before, "{name}");
    }
}

/// S30: a change of a machine's list that commits while a change of the machine waits for its
/// row is the one the change is judged by. PostgreSQL only: SQLite runs one transaction at once.
#[tokio::test]
async fn a_list_changed_meanwhile_is_the_one_that_counts() {
    let db = common::fresh_pg().await;
    let node = TestNode::start().await;
    let api = TestApi::start(db).await;
    let s = api.setup(&node).await;
    let bob = person(&api, Some(&s.project), "bob", "member").await;
    let machines = format!("/v1/projects/{}/machines", s.project);
    let m = api
        .post(
            &machines,
            "shared",
            json!({"template": "small", "shared_with": ["project"]}),
        )
        .await;
    let path = format!("/v1/machines/{}", id(&m));
    // Bob leaves the list in a transaction not yet committed, which holds the row.
    let mut tx = api.db.begin().await.unwrap();
    sqlx::query("UPDATE machines SET shared_with = $1 WHERE id = $2")
        .bind(r#"["prn_someoneelse0000000"]"#)
        .bind(id(&m))
        .execute(&mut *tx)
        .await
        .unwrap();
    let change = {
        let (http, url, token, path) = (
            api.http.clone(),
            api.url.clone(),
            bob.token.clone(),
            path.clone(),
        );
        tokio::spawn(async move {
            http.patch(format!("{url}{path}"))
                .bearer_auth(token)
                .json(&json!({"desired_state": "stopped"}))
                .send()
                .await
                .unwrap()
                .status()
                .as_u16()
        })
    };
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    tx.commit().await.unwrap();
    assert_eq!(change.await.unwrap(), 403);
    let now = api.get(&path).await;
    assert_eq!(
        (&now["generation"], &now["desired_state"]),
        (&json!(1), &json!("running"))
    );
}

/// S22, S27, S21: one's own Credentials and logins, through a token, are what the token may
/// reach: credentials:write, and the project they are shared with; a description and the
/// number of Credentials are bounded.
#[tokio::test]
async fn own_credentials_and_logins_follow_the_token() {
    for (name, db, _d) in common::dbs().await {
        let api = TestApi::start(db).await;
        let p = id(&api.post("/v1/projects", "p", json!({"name": "p"})).await);
        let q = id(&api.post("/v1/projects", "q", json!({"name": "q"})).await);
        for (path, body) in [
            (
                format!("/v1/egress/secret-sources/{BROKER_SOURCE}"),
                json!({"type": "grpc", "endpoint": "unix:/run/towa-broker.sock"}),
            ),
            (
                "/v1/egress/rulesets/web".to_owned(),
                json!({"slots": {"key": {"placeholder": "k_{id}"}}, "allow": [{"hosts": ["web.test"]}]}),
            ),
        ] {
            let (st, v) = call(&api, &api.token, Method::PUT, &path, Some(body)).await;
            assert_eq!(st, 200, "{path}: {v}");
        }
        let alice = person(&api, Some(&p), "alice", "admin").await;
        let (st, _) = call(
            &api,
            &api.token,
            Method::PUT,
            &format!("/v1/projects/{q}/members/{}", alice.id),
            Some(json!({"role": "member"})),
        )
        .await;
        assert_eq!(st, 200);
        let new = |body: Value| {
            let (api, t) = (&api, alice.token.clone());
            async move { call(api, &t, Method::POST, "/v1/credentials", Some(body)).await }
        };
        let (st, mine) = new(json!({"slot": "web.key", "value": "v1"})).await;
        assert_eq!(st, 201, "{name}: {mine}");
        let (st, ours) = new(json!({"slot": "web.key", "value": "v2", "project": "p"})).await;
        assert_eq!(st, 201, "{name}: {ours}");
        let (st, v) =
            new(json!({"slot": "web.key", "value": "v3", "description": "x".repeat(501)})).await;
        assert_eq!(
            (st, v["error"]["field"].as_str()),
            (400, Some("description")),
            "{name}: {v}"
        );
        let listed = |t: String| {
            let api = &api;
            async move {
                let (st, v) = call(api, &t, Method::GET, "/v1/credentials", None).await;
                assert_eq!(st, 200, "{v}");
                let mut ids: Vec<String> = v["credentials"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(id)
                    .collect();
                ids.sort();
                ids
            }
        };
        let mut both = vec![id(&mine), id(&ours)];
        both.sort();
        assert_eq!(listed(alice.token.clone()).await, both, "{name}");

        // Reading machines only: the project's Credential, not her own personal one.
        let read = token(&api, &alice.token, json!({"scopes": ["machines:read"]})).await;
        assert_eq!(listed(read.clone()).await, vec![id(&ours)], "{name}");
        let (st, _) = call(
            &api,
            &read,
            Method::GET,
            &format!("/v1/credentials/{}", id(&mine)),
            None,
        )
        .await;
        assert_eq!(st, 404, "{name}");
        // credentials:write narrowed to q: her personal one, not the one shared with p.
        let in_q = token(
            &api,
            &alice.token,
            json!({"scopes": ["credentials:write"], "projects": [q]}),
        )
        .await;
        assert_eq!(listed(in_q.clone()).await, vec![id(&mine)], "{name}");
        let in_none = token(
            &api,
            &alice.token,
            json!({"scopes": ["credentials:write"], "projects": []}),
        )
        .await;
        assert_eq!(listed(in_none).await, vec![id(&mine)], "{name}");
        // credentials:read (decided): her own listed and read, but not revoked.
        let only_read = token(&api, &alice.token, json!({"scopes": ["credentials:read"]})).await;
        assert_eq!(listed(only_read.clone()).await, both, "{name}");
        let path = format!("/v1/credentials/{}", id(&mine));
        let (st, v) = call(&api, &only_read, Method::GET, &path, None).await;
        assert_eq!(st, 200, "{name}: {v}");
        let (st, v) = call(&api, &only_read, Method::DELETE, &path, None).await;
        assert_eq!(st, 403, "{name}: {v}");
        // A token with credentials:write makes one with credentials:read (it implies it).
        let writer = token(
            &api,
            &alice.token,
            json!({"scopes": ["credentials:write", "tokens:write"]}),
        )
        .await;
        token(&api, &writer, json!({"scopes": ["credentials:read"]})).await;
        // A token narrowed to q tells p apart from a project that is not there in nothing.
        let tok_q = token(
            &api,
            &alice.token,
            json!({"scopes": ["tokens:write"], "projects": [q]}),
        )
        .await;
        let mut said = vec![];
        for asked in ["p", "nope"] {
            let (st, v) = call(
                &api,
                &tok_q,
                Method::POST,
                "/v1/tokens",
                Some(json!({"scopes": ["tokens:write"], "projects": [asked]})),
            )
            .await;
            assert_eq!(st, 400, "{name}: {v}");
            said.push(v["error"]["message"].clone());
        }
        assert_eq!(
            said,
            [json!("no project p"), json!("no project nope")],
            "{name}"
        );
        for (method, st) in [(Method::GET, 404), (Method::DELETE, 404)] {
            let (got, v) = call(
                &api,
                &in_q,
                method.clone(),
                &format!("/v1/credentials/{}", id(&ours)),
                None,
            )
            .await;
            assert_eq!(got, st, "{name}: {method} {v}");
        }

        // A login of hers, shared with p: not to a token without credentials:write, nor to one
        // narrowed away from p.
        let lgn = "lgn_aaaaaaaaaaaaaaaaaaaa";
        sqlx::query(
            "INSERT INTO logins (id, app, authority, holder, token, project, credential, description, state, \
             device_code, user_code, verification_uri, interval_ms, expires_ms, next_ms, error, lease_until_ms, \
             lease_owner, created_ms, finished_ms) VALUES ($1, 'github', $2, $2, 'tok', $3, NULL, '', 'failed', \
             NULL, 'ABCD', 'https://x.test/', 5000, 0, 0, NULL, 0, NULL, 0, 0)",
        )
        .bind(lgn)
        .bind(&alice.id)
        .bind(&p)
        .execute(&api.db.pool)
        .await
        .unwrap();
        let path = format!("/v1/logins/{lgn}");
        let (st, _) = call(&api, &alice.token, Method::GET, &path, None).await;
        assert_eq!(st, 200, "{name}");
        let (st, _) = call(&api, &read, Method::GET, &path, None).await;
        assert_eq!(st, 403, "{name}");
        let (st, _) = call(&api, &in_q, Method::GET, &path, None).await;
        assert_eq!(st, 404, "{name}");

        // At most so many in effect for one owner.
        for i in 0..towa_api::api::MAX_CREDENTIALS_PER_OWNER - 2 {
            sqlx::query(
                "INSERT INTO credentials (id, owner, project, description, source, ref, slot, revoked, created_ms) \
                 VALUES ($1, $2, NULL, '', 'x', 'x', 'web.key', 0, 0)",
            )
            .bind(format!("crd_filler{i:011}"))
            .bind(&alice.id)
            .execute(&api.db.pool)
            .await
            .unwrap();
        }
        let (st, v) = new(json!({"slot": "web.key", "value": "v4"})).await;
        assert_eq!(
            (st, v["error"]["kind"].as_str()),
            (409, Some("FAILED_PRECONDITION")),
            "{name}: {v}"
        );
        let (st, _) = call(
            &api,
            &alice.token,
            Method::DELETE,
            &format!("/v1/credentials/{}", id(&mine)),
            None,
        )
        .await;
        assert_eq!(st, 204, "{name}");
        let (st, v) = new(json!({"slot": "web.key", "value": "v5"})).await;
        assert_eq!(st, 201, "{name}: {v}");
    }
}

/// S19: a project has at most so many webhooks.
#[tokio::test]
async fn webhooks_are_capped_per_project() {
    for (name, db, _d) in common::dbs().await {
        let api = TestApi::start(db).await;
        let p = id(&api.post("/v1/projects", "p", json!({"name": "p"})).await);
        for i in 0..towa_api::api::MAX_WEBHOOKS_PER_PROJECT - 1 {
            sqlx::query(
                "INSERT INTO webhooks (id, project, url, kinds, description, secret, enabled, cursor, attempts, next_ms, lease_until_ms, created_ms) \
                 VALUES ($1, $2, 'http://127.0.0.1:9/', '[]', '', '', 0, 0, 0, 0, 0, 0)",
            )
            .bind(format!("whk_filler{i:011}"))
            .bind(&p)
            .execute(&api.db.pool)
            .await
            .unwrap();
        }
        let hooks = format!("/v1/projects/{p}/webhooks");
        let body = json!({"url": "http://127.0.0.1:9/hook"});
        // Room for one, asked for by eight at once: one is made.
        let calls =
            (0..8).map(|_| call(&api, &api.token, Method::POST, &hooks, Some(body.clone())));
        let codes: Vec<u16> = futures_util::future::join_all(calls)
            .await
            .into_iter()
            .map(|(st, _)| st)
            .collect();
        assert_eq!(
            codes.iter().filter(|c| **c == 201).count(),
            1,
            "{name}: {codes:?}"
        );
        let (st, v) = call(&api, &api.token, Method::POST, &hooks, Some(body)).await;
        assert_eq!(
            (st, v["error"]["kind"].as_str()),
            (409, Some("FAILED_PRECONDITION")),
            "{name}: {v}"
        );
    }
}

/// S26: an ID asked for with a token that lacks the scope is refused before it is looked up,
/// whether it exists or not.
#[tokio::test]
async fn a_token_without_the_scope_learns_no_ids() {
    for (name, db, _d) in common::dbs().await {
        let node = TestNode::start().await;
        let api = TestApi::start(db).await;
        let s = api.setup(&node).await;
        let m = api
            .post(
                &format!("/v1/projects/{}/machines", s.project),
                "m",
                json!({"template": "small", "desired_state": "stopped"}),
            )
            .await;
        let outsider = person(&api, None, "outsider", "").await;
        let narrow = token(&api, &outsider.token, json!({"scopes": ["tokens:write"]})).await;
        for (method, path) in [
            (Method::GET, format!("/v1/machines/{}", id(&m))),
            (
                Method::GET,
                "/v1/machines/mch_aaaaaaaaaaaaaaaaaaaa".to_owned(),
            ),
            (Method::GET, format!("/v1/images/{}", s.image)),
            (
                Method::GET,
                "/v1/images/img_aaaaaaaaaaaaaaaaaaaa".to_owned(),
            ),
        ] {
            let (st, v) = call(&api, &narrow, method, &path, None).await;
            assert_eq!(st, 403, "{name}: {path}: {v}");
        }
    }
}

/// S29: an idempotency key is the token's: another token of the same authority (a delegation,
/// a narrowed one) neither gets its answer nor is refused for it.
#[tokio::test]
async fn idempotency_keys_are_each_tokens_own() {
    for (name, db, _d) in common::dbs().await {
        let api = TestApi::start(db).await;
        let other = token(
            &api,
            &api.token,
            json!({"scopes": ["operator", "machines:read"]}),
        )
        .await;
        let first = api
            .post("/v1/projects", "same-key", json!({"name": "first"}))
            .await;
        let (st, v) = api
            .call(
                &other,
                Method::POST,
                "/v1/projects",
                Some("same-key"),
                Some(json!({"name": "second"})),
            )
            .await;
        assert_eq!(st, 201, "{name}: {v}");
        assert_ne!(v["id"], first["id"], "{name}");
        // The same request again with the same token: its own first answer.
        let (st, again) = api
            .call(
                &other,
                Method::POST,
                "/v1/projects",
                Some("same-key"),
                Some(json!({"name": "second"})),
            )
            .await;
        assert_eq!((st, &again["id"]), (201, &v["id"]), "{name}");
    }
}

/// S47 (decided): a member chooses only the profiles and rulesets the project allows (its
/// default profile, its allowed lists), what the machine has already, or anything with
/// egress:grant; a project admin sets the lists. The operator's bound on grants refuses a
/// grant without an expiry, or a later one.
#[tokio::test]
async fn members_choose_egress_from_the_projects_lists() {
    for (name, db, _d) in common::dbs().await {
        let node = TestNode::with_egress().await;
        let mut api = TestApi::start(db).await;
        let s = api.setup(&node).await;
        let p = s.project.clone();
        for (path, body) in [
            (
                "/v1/egress/rulesets/web",
                json!({"allow": [{"hosts": ["web.test"]}]}),
            ),
            (
                "/v1/egress/rulesets/extra",
                json!({"allow": [{"hosts": ["extra.test"]}]}),
            ),
            ("/v1/egress/profiles/basic", json!({"rulesets": ["web"]})),
            (
                "/v1/egress/profiles/wide",
                json!({"rulesets": ["web", "extra"]}),
            ),
        ] {
            let (st, v) = call(&api, &api.token, Method::PUT, path, Some(body)).await;
            assert_eq!(st, 200, "{name}: {path}: {v}");
        }
        api.patch(
            &format!("/v1/projects/{p}"),
            json!({"default_profile": "basic"}),
        )
        .await;
        api.post(
            &format!("/v1/projects/{p}/templates"),
            "t-net",
            json!({"name": "net", "image": "base", "runtime_class": CLASS, "network": "egress",
                   "resources": {"vcpus": 1, "memory_bytes": 256 * MIB, "disk_bytes": 1024 * MIB}}),
        )
        .await;
        let bob = person(&api, Some(&p), "bob", "member").await;
        let carol = person(&api, Some(&p), "carol", "admin").await;
        let machines = format!("/v1/projects/{p}/machines");
        let make = |t: String, egress: Value| {
            let (api, machines) = (&api, machines.clone());
            async move {
                let mut body = json!({"template": "net", "desired_state": "stopped",
                                      "shared_with": ["project"]});
                if !egress.is_null() {
                    body["egress"] = egress;
                }
                call(api, &t, Method::POST, &machines, Some(body)).await
            }
        };
        // The default profile; another profile or an added ruleset needs egress:grant.
        let (st, m) = make(bob.token.clone(), Value::Null).await;
        assert_eq!(
            (st, &m["egress"]["profile"]),
            (201, &json!("basic")),
            "{name}: {m}"
        );
        for egress in [json!({"profile": "wide"}), json!({"rulesets": ["extra"]})] {
            let (st, v) = make(bob.token.clone(), egress.clone()).await;
            assert_eq!(st, 403, "{name}: {egress}: {v}");
        }
        let egress = format!("/v1/machines/{}/egress", id(&m));
        let wide = json!({"profile": "wide"});
        let (st, v) = call(&api, &bob.token, Method::PUT, &egress, Some(wide.clone())).await;
        assert_eq!(st, 403, "{name}: {v}");
        // An admin (egress:grant) chooses it; the member may then keep it.
        let (st, v) = call(&api, &carol.token, Method::PUT, &egress, Some(wide.clone())).await;
        assert_eq!(st, 200, "{name}: {v}");
        let (st, v) = call(&api, &bob.token, Method::PUT, &egress, Some(wide)).await;
        assert_eq!(st, 200, "{name}: {v}");
        // The lists: a project admin's, each name one there is; what is left out stays.
        let project = format!("/v1/projects/{p}");
        let lists = json!({"allowed_profiles": ["wide"], "allowed_rulesets": ["extra"]});
        let (st, v) = call(
            &api,
            &bob.token,
            Method::PATCH,
            &project,
            Some(lists.clone()),
        )
        .await;
        assert_eq!(st, 404, "{name}: {v}");
        let (st, v) = call(&api, &carol.token, Method::PATCH, &project, Some(lists)).await;
        assert_eq!(st, 200, "{name}: {v}");
        assert_eq!(
            (
                &v["default_profile"],
                &v["allowed_profiles"],
                &v["allowed_rulesets"]
            ),
            (&json!("basic"), &json!(["wide"]), &json!(["extra"])),
            "{name}: {v}"
        );
        let (st, v) = call(
            &api,
            &carol.token,
            Method::PATCH,
            &project,
            Some(json!({"allowed_profiles": ["nope"]})),
        )
        .await;
        assert_eq!(
            (st, v["error"]["field"].as_str()),
            (400, Some("allowed_profiles")),
            "{name}: {v}"
        );
        let (st, v) = make(
            bob.token.clone(),
            json!({"profile": "wide", "rulesets": ["extra"]}),
        )
        .await;
        assert_eq!(st, 201, "{name}: {v}");
        // A ruleset a list names is not deleted.
        let (st, v) = call(
            &api,
            &api.token,
            Method::DELETE,
            "/v1/egress/rulesets/extra",
            None,
        )
        .await;
        assert_eq!(st, 409, "{name}: {v}");
        // Nor a profile or ruleset nothing else uses, but a list names.
        for (path, body) in [
            (
                "/v1/egress/rulesets/spare",
                json!({"allow": [{"hosts": ["spare.test"]}]}),
            ),
            ("/v1/egress/profiles/spare", json!({"rulesets": ["web"]})),
        ] {
            let (st, v) = call(&api, &api.token, Method::PUT, path, Some(body)).await;
            assert_eq!(st, 200, "{name}: {path}: {v}");
        }
        let spare =
            json!({"allowed_profiles": ["wide", "spare"], "allowed_rulesets": ["extra", "spare"]});
        let (st, v) = call(&api, &carol.token, Method::PATCH, &project, Some(spare)).await;
        assert_eq!(st, 200, "{name}: {v}");
        for path in ["/v1/egress/rulesets/spare", "/v1/egress/profiles/spare"] {
            let (st, v) = call(&api, &api.token, Method::DELETE, path, None).await;
            assert_eq!(
                (st, v["error"]["project"].as_str()),
                (409, Some(p.as_str())),
                "{name}: {path}: {v}"
            );
        }
        // A token of an admin without egress:grant changes no list (it could then choose
        // anything), nor the default profile, which members choose too: only sends it as it is.
        let no_grant = token(
            &api,
            &carol.token,
            json!({"scopes": ["projects:admin", "machines:read"]}),
        )
        .await;
        let (st, v) = call(
            &api,
            &no_grant,
            Method::PATCH,
            &project,
            Some(json!({"allowed_rulesets": null})),
        )
        .await;
        assert_eq!(st, 403, "{name}: {v}");
        let (st, v) = call(
            &api,
            &no_grant,
            Method::PATCH,
            &project,
            Some(json!({"default_profile": "basic"})),
        )
        .await;
        assert_eq!(st, 200, "{name}: {v}");
        for other in [json!("wide"), Value::Null] {
            let (st, v) = call(
                &api,
                &no_grant,
                Method::PATCH,
                &project,
                Some(json!({"default_profile": other})),
            )
            .await;
            assert_eq!(st, 403, "{name}: {other}: {v}");
        }
        // Nothing in the body changes nothing; null and [] empty a list.
        let (st, v) = call(&api, &carol.token, Method::PATCH, &project, Some(json!({}))).await;
        assert_eq!(
            (st, &v["default_profile"]),
            (200, &json!("basic")),
            "{name}: {v}"
        );
        let (st, v) = call(
            &api,
            &carol.token,
            Method::PATCH,
            &project,
            Some(json!({"allowed_profiles": null, "allowed_rulesets": []})),
        )
        .await;
        assert_eq!(
            (
                st,
                &v["allowed_profiles"],
                &v["allowed_rulesets"],
                &v["default_profile"]
            ),
            (200, &json!([]), &json!([]), &json!("basic")),
            "{name}: {v}"
        );
        // A ruleset the machine has stays; one added beside it needs egress:grant again.
        let (st, v) = call(
            &api,
            &carol.token,
            Method::PUT,
            &egress,
            Some(json!({"profile": "basic", "rulesets": ["extra"]})),
        )
        .await;
        assert_eq!(st, 200, "{name}: {v}");
        let (st, v) = call(
            &api,
            &bob.token,
            Method::PUT,
            &egress,
            Some(json!({"profile": "basic", "rulesets": ["extra"]})),
        )
        .await;
        assert_eq!(st, 200, "{name}: {v}");
        let (st, v) = call(
            &api,
            &bob.token,
            Method::PUT,
            &egress,
            Some(json!({"profile": "basic", "rulesets": ["extra", "spare"]})),
        )
        .await;
        assert_eq!(st, 403, "{name}: {v}");

        // The operator's bound on grants.
        let grants = format!("/v1/machines/{}/egress/grants", id(&m));
        let allow = json!([{"hosts": ["x.test"]}]);
        let (st, v) = call(
            &api,
            &carol.token,
            Method::POST,
            &grants,
            Some(json!({"allow": allow})),
        )
        .await;
        assert_eq!(
            st, 201,
            "{name}: without a bound, a grant for the machine's life: {v}"
        );
        api.down().await;
        api.max_grant_secs = Some(3600);
        api.up().await;
        let now = towa_api::db::now_ms();
        for expires in [Value::Null, json!(now + 7_200_000)] {
            let (st, v) = call(
                &api,
                &carol.token,
                Method::POST,
                &grants,
                Some(json!({"allow": allow, "expires_ms": expires})),
            )
            .await;
            assert_eq!(
                (st, v["error"]["field"].as_str()),
                (400, Some("expires_ms")),
                "{name}: {v}"
            );
        }
        let (st, v) = call(
            &api,
            &carol.token,
            Method::POST,
            &grants,
            Some(json!({"allow": allow, "expires_ms": now + 1_800_000})),
        )
        .await;
        assert_eq!(st, 201, "{name}: {v}");
    }
}
