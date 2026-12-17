//! Stage 2f: who may operate a machine (docs/design/sharing.md, docs/features/sharing.feature).
//! A machine's tree has one list (`shared_with`): empty, it is personal (its egress principal
//! alone operates it, and it may hold their own Credentials); anything in it, it is shared
//! (whoever is listed operates it, and it holds the project's Credentials only).
#![allow(clippy::too_many_lines, clippy::cognitive_complexity)] // a test reads as one scenario

mod common;

use common::stack::*;
use reqwest::Method;
use serde_json::{Value, json};
use towa_api::broker::{Refusal, Resolved, VALUE_FIELD, resolve};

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
            "k-{}",
            KEYS.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        )
    });
    api.call(token, method, path, key.as_deref(), body).await
}

struct Person {
    id: String,
    token: String,
}

/// The background of the feature: project members alice, bob (members) and carol (admin);
/// alice's own GitHub Credential and the project's; a template with egress whose profile
/// carries a machine's token and the GitHub slot.
struct Team {
    node: TestNode,
    api: TestApi,
    project: String,
    alice: Person,
    bob: Person,
    carol: Person,
    gh_alice: String,
    gh_team: String,
}

impl Team {
    async fn start(db: towa_api::db::Db) -> Team {
        let node = TestNode::with_egress().await;
        let api = TestApi::start(db).await;
        let s = api.setup(&node).await;
        for (path, body) in [
            (
                format!("/v1/egress/secret-sources/{BROKER_SOURCE}"),
                json!({"type": "grpc", "endpoint": "unix:/run/towa-broker.sock"}),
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
                "/v1/egress/rulesets/gh".into(),
                json!({
                    "slots": {"token": {"placeholder": "gh_{id}"}},
                    "allow": [{"hosts": ["github.test"]}],
                    "inject": [{"slot": "token", "hosts": ["github.test"], "header": "authorization"}],
                }),
            ),
            (
                "/v1/egress/profiles/agent".into(),
                json!({"rulesets": ["towa", "gh"]}),
            ),
        ] {
            let (st, v) = call(&api, &api.token, Method::PUT, &path, Some(body)).await;
            assert_eq!(st, 200, "{path}: {v}");
        }
        let (st, _) = call(
            &api,
            &api.token,
            Method::PATCH,
            &format!("/v1/projects/{}", s.project),
            Some(json!({"default_profile": "agent"})),
        )
        .await;
        assert_eq!(st, 200);
        api.post(
            &format!("/v1/projects/{}/templates", s.project),
            "template-net",
            json!({"name": "net", "image": "base", "runtime_class": CLASS, "network": "egress",
                   "resources": {"vcpus": 1, "memory_bytes": 256 * MIB, "disk_bytes": 1024 * MIB}}),
        )
        .await;
        let alice = person(&api, &s.project, "alice", "member").await;
        let bob = person(&api, &s.project, "bob", "member").await;
        let carol = person(&api, &s.project, "carol", "admin").await;
        let (st, c) = call(
            &api,
            &alice.token,
            Method::POST,
            "/v1/credentials",
            Some(json!({"slot": "gh.token", "value": "alice-gh", "description": "gh-alice"})),
        )
        .await;
        assert_eq!(st, 201, "{c}");
        let gh_alice = c["id"].as_str().unwrap().to_owned();
        let c = api
            .post(
                "/v1/credentials",
                "gh-team",
                json!({"slot": "gh.token", "value": "team-gh", "project": s.project, "description": "gh-team"}),
            )
            .await;
        let gh_team = c["id"].as_str().unwrap().to_owned();
        Team {
            node,
            api,
            project: s.project,
            alice,
            bob,
            carol,
            gh_alice,
            gh_team,
        }
    }

    /// A machine made with `token`: its answer, which must be a success.
    async fn machine(&self, token: &str, body: Value) -> Value {
        let (st, v) = self.create(token, body).await;
        assert_eq!(st, 201, "{v}");
        v
    }

    async fn create(&self, token: &str, body: Value) -> (u16, Value) {
        call(
            &self.api,
            token,
            Method::POST,
            &format!("/v1/projects/{}/machines", self.project),
            Some(body),
        )
        .await
    }

    /// What `connect` (exec, sessions, files) answers `token` for the machine.
    async fn exec(&self, token: &str, id: &str) -> u16 {
        let (st, v) = call(
            &self.api,
            token,
            Method::POST,
            &format!("/v1/machines/{id}/connect"),
            Some(json!({})),
        )
        .await;
        assert!([200, 403, 404].contains(&st), "{st} {v}");
        st
    }

    /// What `connect` for ports answers a machines:port token narrowed from `token`.
    async fn port(&self, token: &str, id: &str) -> u16 {
        let (st, v) = call(
            &self.api,
            token,
            Method::POST,
            "/v1/tokens",
            Some(json!({"scopes": ["machines:port", "machines:read"]})),
        )
        .await;
        assert_eq!(st, 201, "{v}");
        let (st, v) = call(
            &self.api,
            v["token"].as_str().unwrap(),
            Method::POST,
            &format!("/v1/machines/{id}/connect"),
            Some(json!({"ops": ["port"]})),
        )
        .await;
        assert!([200, 403, 404].contains(&st), "{st} {v}");
        st
    }

    async fn share(&self, token: &str, id: &str, list: Value) -> (u16, Value) {
        call(
            &self.api,
            token,
            Method::PUT,
            &format!("/v1/machines/{id}/shared-with"),
            Some(json!({"shared_with": list})),
        )
        .await
    }

    async fn set_egress(&self, token: &str, id: &str, body: Value) -> (u16, Value) {
        call(
            &self.api,
            token,
            Method::PUT,
            &format!("/v1/machines/{id}/egress"),
            Some(body),
        )
        .await
    }

    /// The machine's own token, as towa-broker gives it to kanata.
    async fn machine_token(&self, m: &Value) -> String {
        let id = m["id"].as_str().unwrap();
        let cred = m["egress"]["credentials"][MACHINE_TOKEN_SLOT]
            .as_str()
            .unwrap();
        match resolve(&self.api.db, &test_broker(), cred, id)
            .await
            .unwrap()
        {
            Resolved::Value { fields: f, .. } => String::from_utf8(f[VALUE_FIELD].clone()).unwrap(),
            Resolved::Refused(r) => panic!("{r:?}"),
        }
    }
}

async fn person(api: &TestApi, project: &str, name: &str, role: &str) -> Person {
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
    let (st, _) = call(
        api,
        &api.token,
        Method::PUT,
        &format!("/v1/projects/{project}/members/{id}"),
        Some(json!({"role": role})),
    )
    .await;
    assert_eq!(st, 200);
    Person {
        id,
        token: p["token"]["token"].as_str().unwrap().to_owned(),
    }
}

fn id(v: &Value) -> String {
    v["id"].as_str().unwrap().to_owned()
}

const SPAWN: &str = r#"{"classes": ["fake"], "max_children": 4, "depth": 2}"#;

#[tokio::test]
async fn personal_machines_are_their_principals_and_shared_ones_their_lists() {
    for (name, db, _d) in common::dbs().await {
        let t = Team::start(db).await;
        let (alice, bob, carol) = (&t.alice.token, &t.bob.token, &t.carol.token);

        // A personal machine: alice's alone; bob, who reads it, is told no.
        let a1 = t
            .machine(alice, json!({"name": "a-1", "template": "net"}))
            .await;
        assert_eq!(a1["shared_with"], json!([]), "{name}: {a1}");
        let a1 = id(&a1);
        assert_eq!(t.exec(bob, &a1).await, 403, "{name}: bob in a-1");
        assert_eq!(t.exec(alice, &a1).await, 200, "{name}: alice in a-1");
        // Ports (machines:port alone) go by the same list.
        assert_eq!(
            t.port(bob, &a1).await,
            403,
            "{name}: bob's port token in a-1"
        );
        assert_eq!(
            t.port(alice, &a1).await,
            200,
            "{name}: alice's port token in a-1"
        );
        let (st, _) = call(
            &t.api,
            bob,
            Method::GET,
            &format!("/v1/machines/{a1}"),
            None,
        )
        .await;
        assert_eq!(st, 200, "{name}: bob reads a-1");
        let (st, _) = call(
            &t.api,
            bob,
            Method::GET,
            &format!("/v1/events?machine={a1}"),
            None,
        )
        .await;
        assert_eq!(st, 200, "{name}: bob reads a-1's events");
        for (method, path, body) in [
            (
                Method::PATCH,
                format!("/v1/machines/{a1}"),
                json!({"desired_state": "stopped"}),
            ),
            (
                Method::PUT,
                format!("/v1/machines/{a1}/egress"),
                json!({"profile": "agent"}),
            ),
            (
                Method::POST,
                format!("/v1/machines/{a1}/leases"),
                json!({"ttl_secs": 60}),
            ),
            (Method::POST, format!("/v1/machines/{a1}/commit"), json!({})),
            (Method::DELETE, format!("/v1/machines/{a1}"), json!({})),
        ] {
            let (st, v) = call(&t.api, bob, method.clone(), &path, Some(body)).await;
            assert_eq!(st, 403, "{name}: bob: {method} {path}: {v}");
        }
        // Who cannot read it is not told it is there.
        let (st, nosy) = call(
            &t.api,
            bob,
            Method::POST,
            "/v1/tokens",
            Some(json!({"scopes": ["machines:exec"]})),
        )
        .await;
        assert_eq!(st, 201, "{name}: {nosy}");
        assert_eq!(
            t.exec(nosy["token"].as_str().unwrap(), &a1).await,
            404,
            "{name}: without machines:read"
        );
        // A grant only widens destinations: an admin's whoever operates the machine.
        let (st, v) = call(
            &t.api,
            carol,
            Method::POST,
            &format!("/v1/machines/{a1}/egress/grants"),
            Some(json!({"allow": [{"hosts": ["x.test"]}]})),
        )
        .await;
        assert_eq!(st, 201, "{name}: carol's grant: {v}");

        // alice's delegation (a service holding her authority) is alice.
        let svc = call(
            &t.api,
            &t.api.token,
            Method::POST,
            "/v1/principals",
            Some(json!({"name": "slack-bot", "kind": "service"})),
        )
        .await
        .1["principal"]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        // Only an operator names another holder (S28): alice's delegation is one made before,
        // written here straight into her narrowed token.
        let (st, d) = call(
            &t.api,
            alice,
            Method::POST,
            "/v1/tokens",
            Some(json!({"scopes": ["machines:read", "machines:exec"], "holder": svc})),
        )
        .await;
        assert_eq!(st, 403, "{name}: {d}");
        let (st, d) = call(
            &t.api,
            alice,
            Method::POST,
            "/v1/tokens",
            Some(json!({"scopes": ["machines:read", "machines:exec"]})),
        )
        .await;
        assert_eq!(st, 201, "{name}: {d}");
        sqlx::query("UPDATE tokens SET holder = $1 WHERE id = $2")
            .bind(&svc)
            .bind(d["id"].as_str().unwrap())
            .execute(&t.api.db.pool)
            .await
            .unwrap();
        let delegated = d["token"].as_str().unwrap().to_owned();
        assert_eq!(t.exec(&delegated, &a1).await, 200, "{name}: the bot in a-1");

        // A shared machine: everyone with the role; the project's Credentials only.
        let t1 = t
            .machine(
                alice,
                json!({"name": "t-1", "template": "net", "shared_with": ["project"]}),
            )
            .await;
        assert_eq!(t1["shared_with"], json!(["project"]), "{name}");
        let t1 = id(&t1);
        assert_eq!(t.exec(bob, &t1).await, 200, "{name}: bob in t-1");
        let (st, v) = t
            .set_egress(alice, &t1, json!({"credentials": {"gh.token": t.gh_alice}}))
            .await;
        assert_eq!(st, 400, "{name}: gh-alice on t-1: {v}");
        assert!(
            v["error"]["message"].as_str().unwrap().contains("shared"),
            "{name}: {v}"
        );
        let (st, v) = t
            .set_egress(bob, &t1, json!({"credentials": {"gh.token": t.gh_team}}))
            .await;
        assert_eq!(st, 200, "{name}: bob binds gh-team on t-1: {v}");
        // Nor made with one.
        let (st, v) = t
            .create(
                alice,
                json!({"template": "net", "shared_with": ["project"],
                       "egress": {"credentials": {"gh.token": t.gh_alice}}}),
            )
            .await;
        assert_eq!(st, 400, "{name}: made shared with gh-alice: {v}");

        // How a list is written.
        for (asked, want) in [
            (json!(["alice"]), json!([])),
            (json!(["bob", t.bob.id]), json!([t.bob.id])),
            (json!(["project", "bob"]), json!(["project"])),
        ] {
            let m = t
                .machine(alice, json!({"template": "net", "shared_with": asked}))
                .await;
            assert_eq!(m["shared_with"], want, "{name}: {asked}");
        }

        // Only the egress principal changes the list.
        let s1 = t
            .machine(
                alice,
                json!({"name": "s-1", "template": "net", "shared_with": ["bob"]}),
            )
            .await;
        assert_eq!(s1["shared_with"], json!([t.bob.id]), "{name}: by ID");
        let s1 = id(&s1);
        assert_eq!(t.exec(bob, &s1).await, 200, "{name}: bob in s-1");
        assert_eq!(t.exec(carol, &s1).await, 403, "{name}: carol in s-1");
        let (st, v) = t.share(bob, &s1, json!(["project"])).await;
        assert_eq!(st, 403, "{name}: bob changed s-1's list: {v}");
        let (st, v) = t.share(carol, &s1, json!(["project"])).await;
        assert_eq!(st, 403, "{name}: carol changed s-1's list: {v}");
        // Who may be listed: members, not disabled, no machine's principal.
        let dave = person(&t.api, &t.project, "dave", "member").await;
        sqlx::query("UPDATE principals SET disabled = 1 WHERE id = $1")
            .bind(&dave.id)
            .execute(&t.api.db.pool)
            .await
            .unwrap();
        let outsider = call(
            &t.api,
            &t.api.token,
            Method::POST,
            "/v1/principals",
            Some(json!({"name": "erin"})),
        )
        .await
        .1;
        assert!(outsider["principal"]["id"].is_string(), "{name}");
        let spawner = t
            .machine(
                alice,
                json!({"template": "net", "spawn": serde_json::from_str::<Value>(SPAWN).unwrap()}),
            )
            .await;
        let (_, who) = call(
            &t.api,
            &t.machine_token(&spawner).await,
            Method::GET,
            "/v1/whoami",
            None,
        )
        .await;
        for bad in [
            json!(["erin"]),
            json!(["dave"]),
            json!([who["holder"]]),
            json!(["nobody"]),
            json!("project"),
            json!([1]),
        ] {
            let (st, v) = t.share(alice, &s1, bad.clone()).await;
            assert_eq!(st, 400, "{name}: {bad}: {v}");
            let (st, v) = t
                .create(alice, json!({"template": "net", "shared_with": bad}))
                .await;
            assert_eq!(st, 400, "{name}: made with {bad}: {v}");
        }
        // A shared tree stays shared; who is in it may change.
        let (st, v) = t.share(alice, &s1, json!([])).await;
        assert_eq!(st, 409, "{name}: s-1 made personal: {v}");
        let (st, v) = t.share(alice, &s1, json!(["carol"])).await;
        assert_eq!(st, 200, "{name}: {v}");
        assert_eq!(v["shared_with"], json!([t.carol.id]), "{name}");
        assert_eq!(t.exec(carol, &s1).await, 200, "{name}: carol now");
        assert_eq!(t.exec(bob, &s1).await, 403, "{name}: bob no more");
        let (_, ev) = call(
            &t.api,
            alice,
            Method::GET,
            &format!("/v1/events?machine={s1}"),
            None,
        )
        .await;
        let changes: Vec<&Value> = ev["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["kind"] == "machine.shared_with_changed")
            .collect();
        assert_eq!(changes.len(), 1, "{name}: {ev}");
        assert_eq!(
            changes[0]["data"]["shared_with"],
            json!([t.carol.id]),
            "{name}"
        );
        // An operator operates any machine, and changes any list.
        assert_eq!(t.exec(&t.api.token, &a1).await, 200, "{name}: the operator");
        let (st, v) = t.share(&t.api.token, &s1, json!(["bob"])).await;
        assert_eq!(st, 200, "{name}: the operator's change: {v}");
        // Who leaves the project, or is disabled, stays in the list: still shared.
        let (st, _) = call(
            &t.api,
            &t.api.token,
            Method::DELETE,
            &format!("/v1/projects/{}/members/{}", t.project, t.bob.id),
            None,
        )
        .await;
        assert!((200..300).contains(&st), "{name}: {st}");
        let (_, v) = call(
            &t.api,
            alice,
            Method::GET,
            &format!("/v1/machines/{s1}"),
            None,
        )
        .await;
        assert_eq!(v["shared_with"], json!([t.bob.id]), "{name}: {v}");
        assert_eq!(
            t.exec(bob, &s1).await,
            404,
            "{name}: bob out of the project"
        );
        let (st, v) = t
            .set_egress(alice, &s1, json!({"credentials": {"gh.token": t.gh_alice}}))
            .await;
        assert_eq!(st, 400, "{name}: s-1 still shared: {v}");

        // A project admin deletes a personal machine they cannot enter, by DELETE only.
        assert_eq!(t.exec(carol, &a1).await, 403, "{name}: carol in a-1");
        let (st, v) = call(
            &t.api,
            carol,
            Method::PATCH,
            &format!("/v1/machines/{a1}"),
            Some(json!({"desired_state": "deleted"})),
        )
        .await;
        assert_eq!(st, 403, "{name}: carol's PATCH to deleted: {v}");
        let (st, v) = call(
            &t.api,
            carol,
            Method::DELETE,
            &format!("/v1/machines/{a1}"),
            None,
        )
        .await;
        assert_eq!(st, 202, "{name}: carol deletes a-1: {v}");
        drop(t.node);
    }
}

#[tokio::test]
async fn a_tree_follows_its_root_and_personal_credentials_keep_it_personal() {
    for (name, db, _d) in common::dbs().await {
        let t = Team::start(db).await;
        let (alice, bob) = (&t.alice.token, &t.bob.token);
        let spawn: Value = serde_json::from_str(SPAWN).unwrap();

        // A personal machine with alice's Credential: no one is added until it is out.
        let a1 = t
            .machine(
                alice,
                json!({"name": "a-1", "template": "net",
                "egress": {"credentials": {"gh.token": t.gh_alice}}}),
            )
            .await;
        let a1 = id(&a1);
        let (st, v) = t.share(alice, &a1, json!(["bob"])).await;
        assert_eq!(st, 409, "{name}: {v}");
        assert_eq!(
            v["error"]["bound"],
            json!([{"machine": a1, "slot": "gh.token", "credential": t.gh_alice}]),
            "{name}: {v}"
        );
        assert_eq!(t.exec(bob, &a1).await, 403, "{name}");
        let (st, v) = t.set_egress(alice, &a1, json!({})).await;
        assert_eq!(st, 200, "{name}: {v}");
        let (st, v) = t.share(alice, &a1, json!(["bob"])).await;
        assert_eq!(st, 200, "{name}: {v}");
        assert_eq!(t.exec(bob, &a1).await, 200, "{name}: bob in a-1");

        // A child's Credential keeps the root personal too; a child has no list of its own.
        let p = t
            .machine(
                alice,
                json!({"name": "p-1", "template": "net", "spawn": spawn}),
            )
            .await;
        let p_token = t.machine_token(&p).await;
        let p = id(&p);
        let (st, v) = t
            .create(&p_token, json!({"template": "net", "shared_with": ["bob"]}))
            .await;
        assert_eq!(st, 400, "{name}: a child with a list: {v}");
        let c = t
            .machine(&p_token, json!({"name": "p-1-c", "template": "net"}))
            .await;
        let c = id(&c);
        let (st, v) = t
            .set_egress(alice, &c, json!({"credentials": {"gh.token": t.gh_alice}}))
            .await;
        assert_eq!(st, 200, "{name}: gh-alice on the child: {v}");
        let (st, v) = t.share(alice, &p, json!(["bob"])).await;
        assert_eq!(st, 409, "{name}: {v}");
        assert_eq!(
            v["error"]["bound"],
            json!([{"machine": c, "slot": "gh.token", "credential": t.gh_alice}]),
            "{name}: {v}"
        );
        // A machine's token changes no list, not even its own tree's.
        let (st, v) = t.share(&p_token, &c, json!(["bob"])).await;
        assert_eq!(st, 403, "{name}: the root's token shared its child: {v}");
        let (st, v) = t.share(&p_token, &p, json!(["bob"])).await;
        assert_eq!(st, 403, "{name}: the root's token shared it: {v}");

        // A shared root's children follow its list.
        let s1 = t
            .machine(
                alice,
                json!({"name": "s-1", "template": "net", "shared_with": ["bob"],
                                   "spawn": spawn}),
            )
            .await;
        let s_token = t.machine_token(&s1).await;
        let s1 = id(&s1);
        let sc = t
            .machine(&s_token, json!({"name": "s-1-c", "template": "net"}))
            .await;
        assert_eq!(sc["shared_with"], json!([t.bob.id]), "{name}: {sc}");
        let sc = id(&sc);
        assert_eq!(t.exec(bob, &sc).await, 200, "{name}: bob in s-1-c");
        let (st, v) = t.share(alice, &sc, json!(["project"])).await;
        assert_eq!(st, 400, "{name}: the child's list: {v}");
        let (st, v) = t
            .set_egress(alice, &sc, json!({"credentials": {"gh.token": t.gh_alice}}))
            .await;
        assert_eq!(st, 400, "{name}: gh-alice on the shared child: {v}");
        // A change of the root's list is the whole tree's.
        let (st, v) = t.share(alice, &s1, json!(["carol"])).await;
        assert_eq!(st, 200, "{name}: {v}");
        let (_, v) = call(
            &t.api,
            alice,
            Method::GET,
            &format!("/v1/machines/{sc}"),
            None,
        )
        .await;
        assert_eq!(v["shared_with"], json!([t.carol.id]), "{name}: {v}");
        // The child's events say so too; the same list again changes nothing, nor tells.
        let changes = |ev: &Value| {
            ev["events"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|e| e["kind"] == "machine.shared_with_changed")
                .count()
        };
        let child_events = format!("/v1/events?machine={sc}");
        let (_, ev) = call(&t.api, alice, Method::GET, &child_events, None).await;
        assert_eq!(changes(&ev), 1, "{name}: the child's event: {ev}");
        let (st, v) = t.share(alice, &s1, json!(["carol"])).await;
        assert_eq!(st, 200, "{name}: the same list: {v}");
        let (_, ev) = call(&t.api, alice, Method::GET, &child_events, None).await;
        assert_eq!(changes(&ev), 1, "{name}: no event for no change: {ev}");
        assert_eq!(t.exec(bob, &sc).await, 403, "{name}: bob out of s-1-c");
        assert_eq!(
            t.exec(&t.carol.token, &sc).await,
            200,
            "{name}: carol in s-1-c"
        );
        // The machine's own token is no personal Credential: the shared tree keeps it.
        let (st, v) = t.share(alice, &s1, json!(["project"])).await;
        assert_eq!(st, 200, "{name}: {v}");
        let (st, _) = call(
            &t.api,
            &s_token,
            Method::GET,
            &format!("/v1/machines/{sc}"),
            None,
        )
        .await;
        assert_eq!(st, 200, "{name}");
        drop(t.node);
    }
}

#[tokio::test]
async fn a_personal_credential_never_reaches_a_shared_machine() {
    for (name, db, _d) in common::dbs().await {
        let t = Team::start(db).await;
        let alice = &t.alice.token;
        let m = t
            .machine(
                alice,
                json!({"name": "a-1", "template": "net",
                "egress": {"credentials": {"gh.token": t.gh_alice}}}),
            )
            .await;
        let m = id(&m);
        let value = || async {
            match resolve(&t.api.db, &test_broker(), &t.gh_alice, &m)
                .await
                .unwrap()
            {
                Resolved::Value { fields: f, .. } => {
                    Ok(String::from_utf8(f[VALUE_FIELD].clone()).unwrap())
                }
                Resolved::Refused(r) => Err(r),
            }
        };
        assert_eq!(value().await, Ok("alice-gh".into()), "{name}");
        let eg = t.api.get(&format!("/v1/machines/{m}/egress")).await;
        assert_eq!(
            eg["effective"]["secrets"]["gh.token"], t.gh_alice,
            "{name}: {eg}"
        );
        // Shared behind the API's back (the rules hold it otherwise): neither assembled nor
        // given by towa-broker.
        sqlx::query("UPDATE machines SET shared_with = $1 WHERE id = $2")
            .bind(r#"["project"]"#)
            .bind(&m)
            .execute(&t.api.db.pool)
            .await
            .unwrap();
        assert_eq!(value().await, Err(Refusal::SharedMachine), "{name}");
        let eg = t.api.get(&format!("/v1/machines/{m}/egress")).await;
        assert_eq!(eg["effective"]["secrets"], json!({}), "{name}: {eg}");
        drop(t.node);
    }
}

/// A binding on a child and a share of its root, at once: one of them sees the other.
#[tokio::test]
async fn binding_and_sharing_at_once_never_both_pass() {
    for (name, db, _d) in common::dbs().await {
        let t = Team::start(db).await;
        let alice = &t.alice.token;
        let spawn: Value = serde_json::from_str(SPAWN).unwrap();
        // A tree once shared stays shared: a fresh one each round.
        for round in 0..6 {
            let root = t
                .machine(alice, json!({"template": "net", "spawn": spawn}))
                .await;
            let token = t.machine_token(&root).await;
            let root = id(&root);
            let child = id(&t.machine(&token, json!({"template": "net"})).await);
            let (bound, shared) = tokio::join!(
                t.set_egress(
                    alice,
                    &child,
                    json!({"credentials": {"gh.token": t.gh_alice}})
                ),
                t.share(alice, &root, json!(["bob"])),
            );
            assert!(
                (bound.0 == 200) != (shared.0 == 200),
                "{name}: round {round}: {bound:?} {shared:?}"
            );
            let (_, c) = call(
                &t.api,
                alice,
                Method::GET,
                &format!("/v1/machines/{child}"),
                None,
            )
            .await;
            let personal_bound = c["egress"]["credentials"]["gh.token"] == t.gh_alice.as_str();
            assert!(
                personal_bound != (c["shared_with"] != json!([])),
                "{name}: round {round}: {c}"
            );
            let (st, _) = call(
                &t.api,
                alice,
                Method::DELETE,
                &format!("/v1/machines/{root}"),
                None,
            )
            .await;
            assert_eq!(st, 202, "{name}");
        }
        drop(t.node);
    }
}

/// Machines from before 2f: a tree with a personal Credential stays personal, the others are
/// shared with the project.
#[tokio::test]
async fn the_migration_keeps_personal_trees_personal() {
    let dir = tempfile::tempdir().unwrap();
    let urls = [
        format!("sqlite://{}/towa.db?mode=rwc", dir.path().display()),
        pg_url().await,
    ];
    for url in urls {
        // The schema of stage 2e: nine migrations.
        let db = towa_api::db::Db::connect_at(&url, 9).await.unwrap();
        let exec = |q: &'static str| {
            let pool = db.pool.clone();
            async move { sqlx::query(q).execute(&pool).await.unwrap() }
        };
        exec("INSERT INTO credentials (id, owner, project, description, source, ref, slot, revoked, created_ms) \
              VALUES ('crd_mine', 'prn_a', NULL, '', 's', 'r', 'gh.token', 0, 0), \
                     ('crd_team', 'prn_a', 'prj', '', 's', 'r', 'gh.token', 0, 0)")
        .await;
        exec("INSERT INTO credentials (id, owner, project, description, source, ref, slot, revoked, created_ms, machine) \
              VALUES ('crd_tok', 'prn_a', NULL, '', 's', 'r', 'towa.token', 0, 0, 'old-3')")
        .await;
        for (id, parent, egress) in [
            // old-1's child binds alice's own Credential: the tree stays personal.
            ("old-1", None, None),
            (
                "old-1-c",
                Some("old-1"),
                Some(r#"{"profile":"p","credentials":{"gh.token":"crd_mine"}}"#),
            ),
            // The project's Credential, and a machine's own token: shared.
            (
                "old-2",
                None,
                Some(r#"{"profile":"p","credentials":{"gh.token":"crd_team"}}"#),
            ),
            (
                "old-3",
                None,
                Some(r#"{"profile":"p","credentials":{"towa.token":"crd_tok"}}"#),
            ),
            ("old-3-c", Some("old-3"), None),
            // A root with alice's own Credential.
            (
                "old-4",
                None,
                Some(r#"{"profile":"p","credentials":{"gh.token":"crd_mine"}}"#),
            ),
        ] {
            sqlx::query(
                "INSERT INTO machines (id, project, name, template, image, runtime_class, vcpus, memory_bytes, disk_bytes, \
                 node, desired, generation, egress_principal, phase, observed_generation, rejected_generation, forgotten, \
                 created_ms, updated_ms, egress, parent) \
                 VALUES ($1, 'prj', $1, 't', 'i', 'c', 1, 1, 1, 'n', 'running', 1, 'prn_a', 'running', 1, 0, 0, 0, 0, $2, $3)",
            )
            .bind(id)
            .bind(egress)
            .bind(parent)
            .execute(&db.pool)
            .await
            .unwrap();
        }
        db.pool.close().await;
        let db = towa_api::db::Db::connect(&url).await.unwrap();
        for (id, want) in [
            ("old-1", "[]"),
            ("old-1-c", "[]"),
            ("old-2", r#"["project"]"#),
            ("old-3", r#"["project"]"#),
            ("old-3-c", r#"["project"]"#),
            ("old-4", "[]"),
        ] {
            let got: String = sqlx::query_scalar("SELECT shared_with FROM machines WHERE id = $1")
                .bind(id)
                .fetch_one(&db.pool)
                .await
                .unwrap();
            assert_eq!(got, want, "{url}: {id}");
        }
    }
}

/// A fresh PostgreSQL database's URL, made as `common::fresh_pg` makes one.
async fn pg_url() -> String {
    sqlx::any::install_default_drivers();
    let server = common::pg_server();
    let admin = sqlx::AnyPool::connect(&format!("{server}/towa"))
        .await
        .unwrap();
    let name = format!(
        "t_migrate_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
            % 1_000_000
    );
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
        .execute(&admin)
        .await
        .unwrap();
    format!("{server}/{name}")
}
