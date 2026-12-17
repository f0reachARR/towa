//! Stage 2c: a machine makes machines with its own token (ADR 6). The token reaches only the
//! machines it made; they never get more than it has; they go with it.
#![allow(clippy::too_many_lines, clippy::cognitive_complexity)] // a test reads as one scenario

mod common;

use common::stack::*;
use reqwest::Method;
use serde_json::{Value, json};
use towa_api::broker::{Resolved, VALUE_FIELD, resolve};

async fn put(api: &TestApi, path: &str, body: Value) {
    let (st, v) = api
        .call(&api.token, Method::PUT, path, None, Some(body))
        .await;
    assert_eq!(st, 200, "{path}: {v}");
}

#[tokio::test]
async fn a_machine_makes_machines_within_its_own_reach() {
    for (name, db, _d) in common::dbs().await {
        let node = TestNode::with_egress().await;
        let api = TestApi::start(db).await;
        let s = api.setup(&node).await;
        put(
            &api,
            &format!("/v1/egress/secret-sources/{BROKER_SOURCE}"),
            json!({"type": "grpc", "endpoint": "unix:/run/towa-broker.sock"}),
        )
        .await;
        put(&api, "/v1/egress/rulesets/towa", json!({
            "slots": {"token": {"placeholder": "towa_m_{id}", "hints": {"env": ["TOWA_TOKEN"]}}},
            "allow": [{"hosts": ["towa.test"]}],
            "inject": [{"slot": "token", "hosts": ["towa.test"], "header": "authorization"}],
        })).await;
        put(
            &api,
            "/v1/egress/rulesets/web",
            json!({
                "slots": {"key": {"placeholder": "k_{id}"}},
                "allow": [{"hosts": ["web.test"]}],
                "inject": [{"slot": "key", "hosts": ["web.test"], "header": "x-key"}],
            }),
        )
        .await;
        put(
            &api,
            "/v1/egress/rulesets/extra",
            json!({"allow": [{"hosts": ["extra.test"]}]}),
        )
        .await;
        put(
            &api,
            "/v1/egress/profiles/agent",
            json!({"rulesets": ["towa"]}),
        )
        .await;
        put(
            &api,
            "/v1/egress/profiles/other",
            json!({"rulesets": ["towa"]}),
        )
        .await;
        let template = |key: &'static str, tname: &'static str, network: &'static str| {
            let (api, p) = (&api, s.project.clone());
            async move {
                api.post(&format!("/v1/projects/{p}/templates"), key,
                    json!({"name": tname, "image": "base", "runtime_class": CLASS, "network": network,
                           "resources": {"vcpus": 1, "memory_bytes": 256 * MIB, "disk_bytes": 1024 * MIB}})).await;
            }
        };
        template("t-net", "net", "egress").await;
        template("t-harness", "harness", "egress").await;
        template("t-plain", "plain", "none").await;
        let web_key = api
            .post(
                "/v1/credentials",
                "web-key",
                json!({"slot": "web.key", "value": "k-secret"}),
            )
            .await["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let other_key = api
            .post(
                "/v1/credentials",
                "web-key-2",
                json!({"slot": "web.key", "value": "k-other"}),
            )
            .await["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let machines = format!("/v1/projects/{}/machines", s.project);

        // A policy needs egress for the token.
        let (st, v) = api
            .call(
                &api.token,
                Method::POST,
                &machines,
                Some("p0"),
                Some(
                    json!({"template": "plain", "spawn": {"classes": [CLASS], "max_children": 1}}),
                ),
            )
            .await;
        assert_eq!(st, 400, "{name}: {v}");
        // The parent: the token's slot comes with it.
        let parent = api.post(&machines, "p1", json!({"name": "light", "template": "net",
            "egress": {"profile": "agent", "rulesets": ["web"], "credentials": {"web.key": web_key}},
            "spawn": {"classes": [CLASS], "templates": ["harness", "plain"], "max_children": 2, "max_vcpus": 1}})).await;
        let pid = parent["id"].as_str().unwrap().to_owned();
        let token_cred = parent["egress"]["credentials"][MACHINE_TOKEN_SLOT]
            .as_str()
            .unwrap()
            .to_owned();
        api.wait("running", &format!("/v1/machines/{pid}"), |m| {
            observed(m, "running", 1)
        })
        .await;
        let token = match resolve(&api.db, &test_broker(), &token_cred, &pid)
            .await
            .unwrap()
        {
            Resolved::Value { fields: f, .. } => String::from_utf8(f[VALUE_FIELD].clone()).unwrap(),
            Resolved::Refused(r) => panic!("{name}: {r:?}"),
        };
        assert!(token.starts_with("towa_"), "{name}");
        // The token is held by the machine's own principal, for the parent's egress principal.
        let (_, who) = api
            .call(&token, Method::GET, "/v1/whoami", None, None)
            .await;
        assert_eq!(
            who["authority"], parent["egress_principal"],
            "{name}: {who}"
        );
        let holder = who["holder"].as_str().unwrap().to_owned();
        assert_ne!(holder, who["authority"].as_str().unwrap(), "{name}");
        let p = api.get(&format!("/v1/principals/{holder}")).await;
        assert_eq!(p["kind"], "machine", "{name}: {p}");
        // A machine's principal holds no other token and is no member; none is made by hand.
        let (st, _) = api
            .call(
                &api.token,
                Method::PUT,
                &format!("/v1/projects/{}/members/{holder}", s.project),
                None,
                Some(json!({"role": "member"})),
            )
            .await;
        assert_eq!(st, 404, "{name}");
        let (st, _) = api
            .call(
                &api.token,
                Method::POST,
                "/v1/tokens",
                None,
                Some(json!({"scopes": ["machines:read"], "holder": holder})),
            )
            .await;
        assert_eq!(st, 400, "{name}");
        let (st, _) = api
            .call(
                &api.token,
                Method::POST,
                "/v1/principals",
                None,
                Some(json!({"name": "fake-machine", "kind": "machine"})),
            )
            .await;
        assert_eq!(st, 400, "{name}");
        let call = |method: Method, path: String, body: Option<Value>| {
            let (api, token) = (&api, token.clone());
            async move {
                let key = format!("k-{}", rand_key());
                api.call(&token, method, &path, Some(&key), body).await
            }
        };
        // The token is the parent's: another machine is not given it.
        let sibling = api
            .post(
                &machines,
                "sib",
                json!({"name": "sibling", "template": "net",
            "egress": {"profile": "agent"}}),
            )
            .await["id"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(
            matches!(
                resolve(&api.db, &test_broker(), &token_cred, &sibling)
                    .await
                    .unwrap(),
                Resolved::Refused(_)
            ),
            "{name}"
        );
        let (st, v) = api
            .call(
                &api.token,
                Method::PUT,
                &format!("/v1/machines/{sibling}/egress"),
                None,
                Some(json!({"profile": "agent", "credentials": {MACHINE_TOKEN_SLOT: token_cred}})),
            )
            .await;
        assert_eq!(st, 400, "{name}: bound another machine's token: {v}");

        // Beyond the policy or the parent's egress: refused.
        for (body, why) in [
            (json!({"template": "net"}), "a template outside the policy"),
            (
                json!({"template": "harness", "egress": {"profile": "other"}}),
                "another profile",
            ),
            (
                json!({"template": "harness", "egress": {"credentials": {"web.key": other_key}}}),
                "a Credential it has not",
            ),
            (
                json!({"template": "harness", "egress": {"credentials": {MACHINE_TOKEN_SLOT: token_cred}}}),
                "its own token",
            ),
            (
                json!({"template": "harness", "spawn": {"classes": [CLASS], "max_children": 1}}),
                "a policy at depth 1",
            ),
            (
                json!({"template": "harness", "egress": {"rulesets": ["extra"]}}),
                "a ruleset it has not",
            ),
            (
                json!({"template": "harness", "resources": {"vcpus": 2, "memory_bytes": 256 * MIB, "disk_bytes": 1024 * MIB}}),
                "more than max_vcpus",
            ),
        ] {
            let (st, v) = call(Method::POST, machines.clone(), Some(body.clone())).await;
            assert_eq!(st, 403, "{name}: {why}: {v}");
        }
        // Within: its profile filled in, a Credential it has.
        let (st, child) = call(
            Method::POST,
            machines.clone(),
            Some(json!({"name": "heavy", "template": "harness",
            "egress": {"rulesets": ["web"], "credentials": {"web.key": web_key}}})),
        )
        .await;
        assert_eq!(st, 201, "{name}: {child}");
        let cid = child["id"].as_str().unwrap().to_owned();
        assert_eq!(child["parent"], pid.as_str(), "{name}");
        assert_eq!(child["egress"]["profile"], "agent", "{name}");
        assert_eq!(
            child["egress_principal"], parent["egress_principal"],
            "{name}"
        );
        assert!(
            child["egress"]["credentials"]
                .get(MACHINE_TOKEN_SLOT)
                .is_none(),
            "{name}: the child got a token"
        );
        let (st, plain) = call(
            Method::POST,
            machines.clone(),
            Some(json!({"template": "plain"})),
        )
        .await;
        assert_eq!(st, 201, "{name}: {plain}");
        let (st, v) = call(
            Method::POST,
            machines.clone(),
            Some(json!({"template": "plain"})),
        )
        .await;
        assert_eq!(st, 403, "{name}: a third child past max_children 2: {v}");
        api.wait("running", &format!("/v1/machines/{cid}"), |m| {
            observed(m, "running", 1)
        })
        .await;

        // The child's creation names the machine as its holder.
        let events = api.get("/v1/events").await;
        let created = events["events"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["kind"] == "machine.created" && e["subject"] == cid.as_str())
            .cloned()
            .unwrap_or_default();
        assert_eq!(created["holder"], holder.as_str(), "{name}: {created}");
        assert_eq!(
            created["authority"], parent["egress_principal"],
            "{name}: {created}"
        );

        // What the token reaches: its children, itself to read; nothing else.
        let (st, _) = call(Method::GET, format!("/v1/machines/{cid}"), None).await;
        assert_eq!(st, 200, "{name}");
        let (st, _) = call(Method::GET, format!("/v1/machines/{pid}"), None).await;
        assert_eq!(st, 200, "{name}");
        let (st, _) = call(
            Method::PATCH,
            format!("/v1/machines/{pid}"),
            Some(json!({"desired_state": "stopped"})),
        )
        .await;
        assert_eq!(st, 404, "{name}: it changed itself");
        let (st, _) = call(Method::GET, format!("/v1/machines/{sibling}"), None).await;
        assert_eq!(st, 404, "{name}: it saw another machine");
        let (st, _) = call(
            Method::POST,
            format!("/v1/machines/{sibling}/connect"),
            Some(json!({})),
        )
        .await;
        assert_eq!(st, 404, "{name}: it entered another machine");
        let (st, v) = call(
            Method::POST,
            format!("/v1/machines/{cid}/connect"),
            Some(json!({"ops": ["exec"]})),
        )
        .await;
        assert_eq!(st, 200, "{name}: {v}");
        let (_, list) = call(Method::GET, machines.clone(), None).await;
        let ids: Vec<&str> = list["machines"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids.len(), 2, "{name}: {ids:?}");
        assert!(
            ids.contains(&cid.as_str()) && !ids.contains(&sibling.as_str()),
            "{name}"
        );
        // Events: its own and its children's only.
        let (st, ev) = call(Method::GET, "/v1/events".to_owned(), None).await;
        assert_eq!(st, 200, "{name}: {ev}");
        let subjects: Vec<&str> = ev["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["subject"].as_str().unwrap())
            .collect();
        assert!(
            subjects.contains(&cid.as_str()) && subjects.contains(&pid.as_str()),
            "{name}: {ev}"
        );
        assert!(
            !subjects.contains(&sibling.as_str()),
            "{name}: a sibling's events: {subjects:?}"
        );
        let (st, v) = call(Method::GET, format!("/v1/events?machine={cid}"), None).await;
        assert!(
            st == 200
                && v["events"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|e| e["subject"] == cid.as_str()),
            "{name}: {v}"
        );
        let (st, _) = call(Method::GET, format!("/v1/events?machine={sibling}"), None).await;
        assert_eq!(st, 404, "{name}: a sibling's events by its ID");
        for s in &subjects {
            let (st, _) = call(Method::GET, format!("/v1/machines/{s}"), None).await;
            assert_eq!(
                st, 200,
                "{name}: the events of {s}, which it does not reach"
            );
        }
        for (m, path, body) in [
            (
                Method::POST,
                "/v1/tokens".to_owned(),
                Some(json!({"scopes": ["machines:read"]})),
            ),
            (
                Method::POST,
                "/v1/credentials".to_owned(),
                Some(json!({"slot": "web.key", "value": "x"})),
            ),
            (
                Method::PUT,
                format!("/v1/machines/{cid}/egress"),
                Some(json!({"profile": "agent"})),
            ),
            (
                Method::POST,
                format!("/v1/machines/{cid}/commit"),
                Some(json!({})),
            ),
            (
                Method::POST,
                format!("/v1/machines/{cid}/egress/grants"),
                Some(json!({"allow": [{"hosts": ["x.test"]}]})),
            ),
            (
                Method::POST,
                format!("/v1/machines/{pid}/egress/grants"),
                Some(json!({"allow": [{"hosts": ["x.test"]}]})),
            ),
            (
                Method::POST,
                format!("/v1/projects/{}/webhooks", s.project),
                Some(json!({"url": "https://hooks.example.com/"})),
            ),
        ] {
            let (st, v) = call(m.clone(), path.clone(), body).await;
            assert_eq!(st, 403, "{name}: {m} {path}: {v}");
        }

        // Its keys are its own: the same key and body from its principal make another machine.
        let body = json!({"template": "plain", "name": "same-key"});
        let (st, theirs) = api
            .call(
                &token,
                Method::POST,
                &machines,
                Some("shared-key"),
                Some(body.clone()),
            )
            .await;
        assert_eq!(st, 403, "{name}: max_children: {theirs}");
        let (st, mine) = api
            .call(
                &api.token,
                Method::POST,
                &machines,
                Some("shared-key"),
                Some(body),
            )
            .await;
        assert_eq!(
            st, 201,
            "{name}: the principal got the machine's answer: {mine}"
        );
        assert!(mine["parent"].is_null(), "{name}");
        let (st, _) = api
            .call(
                &api.token,
                Method::DELETE,
                &format!("/v1/machines/{}", mine["id"].as_str().unwrap()),
                None,
                None,
            )
            .await;
        assert_eq!(st, 202, "{name}");

        // Its child may go by its hand; the rest go with it.
        let (st, _) = call(
            Method::DELETE,
            format!("/v1/machines/{}", plain["id"].as_str().unwrap()),
            None,
        )
        .await;
        assert_eq!(st, 202, "{name}");
        let (st, _) = api
            .call(
                &api.token,
                Method::DELETE,
                &format!("/v1/machines/{pid}"),
                None,
                None,
            )
            .await;
        assert_eq!(st, 202, "{name}");
        let child_now = api.get(&format!("/v1/machines/{cid}")).await;
        assert_eq!(
            child_now["desired_state"], "deleted",
            "{name}: the child stayed"
        );
        let (st, _) = call(Method::GET, machines.clone(), None).await;
        assert_eq!(st, 401, "{name}: the token outlived its machine");
        let sib = api.get(&format!("/v1/machines/{sibling}")).await;
        assert_eq!(
            sib["desired_state"], "running",
            "{name}: a machine it did not make went"
        );

        // Two levels: a parent whose children may make machines within its own policy; the
        // whole line goes when the top is deleted through PATCH.
        let token_of = |m: Value| {
            let api = &api;
            async move {
                let id = m["id"].as_str().unwrap().to_owned();
                let c = m["egress"]["credentials"][MACHINE_TOKEN_SLOT]
                    .as_str()
                    .unwrap()
                    .to_owned();
                match resolve(&api.db, &test_broker(), &c, &id).await.unwrap() {
                    Resolved::Value { fields: f, .. } => {
                        (id, String::from_utf8(f[VALUE_FIELD].clone()).unwrap())
                    }
                    Resolved::Refused(r) => panic!("{r:?}"),
                }
            }
        };
        let top = api
            .post(
                &machines,
                "top",
                json!({"name": "top", "template": "net", "egress": {"profile": "agent"},
            "spawn": {"classes": [CLASS], "max_children": 2, "depth": 2}}),
            )
            .await;
        let (top_id, top_token) = token_of(top).await;
        for (key, body, why) in [
            (
                "mid-wide",
                json!({"template": "net", "spawn": {"classes": [CLASS], "max_children": 3}}),
                "wider",
            ),
            (
                "mid-deep",
                json!({"template": "net", "spawn": {"classes": [CLASS], "max_children": 1, "depth": 2}}),
                "as deep",
            ),
        ] {
            let (st, v) = api
                .call(&top_token, Method::POST, &machines, Some(key), Some(body))
                .await;
            assert_eq!(
                st, 403,
                "{name}: a child's policy {why} than its parent's: {v}"
            );
        }
        let (st, mid) = api.call(&top_token, Method::POST, &machines, Some("mid"),
            Some(json!({"name": "mid", "template": "net", "spawn": {"classes": [CLASS], "max_children": 1}}))).await;
        assert_eq!(st, 201, "{name}: {mid}");
        let (mid_id, mid_token) = token_of(mid).await;
        let (st, leaf) = api
            .call(
                &mid_token,
                Method::POST,
                &machines,
                Some("leaf"),
                Some(json!({"name": "leaf", "template": "plain"})),
            )
            .await;
        assert_eq!(st, 201, "{name}: {leaf}");
        let leaf_id = leaf["id"].as_str().unwrap().to_owned();
        let (st, _) = api
            .call(
                &top_token,
                Method::GET,
                &format!("/v1/machines/{leaf_id}"),
                None,
                None,
            )
            .await;
        assert_eq!(st, 200, "{name}: a grandchild is the top's too");
        let (st, ev) = api
            .call(&top_token, Method::GET, "/v1/events", None, None)
            .await;
        assert_eq!(st, 200, "{name}");
        let subjects: Vec<&str> = ev["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["subject"].as_str().unwrap())
            .collect();
        assert!(
            subjects.contains(&leaf_id.as_str()),
            "{name}: the top reads its grandchild's events: {subjects:?}"
        );
        assert!(
            subjects
                .iter()
                .all(|s| [top_id.as_str(), mid_id.as_str(), leaf_id.as_str()].contains(s)),
            "{name}: {subjects:?}"
        );
        // Revoking the top's Credential stops the tokens of the machines below it too.
        let top_m = api.get(&format!("/v1/machines/{top_id}")).await;
        let crd = top_m["egress"]["credentials"][MACHINE_TOKEN_SLOT]
            .as_str()
            .unwrap()
            .to_owned();
        let (st, _) = api
            .call(
                &api.token,
                Method::DELETE,
                &format!("/v1/credentials/{crd}"),
                None,
                None,
            )
            .await;
        assert!(st == 200 || st == 204, "{name}: {st}");
        for t in [&top_token, &mid_token] {
            let (st, _) = api.call(t, Method::GET, &machines, None, None).await;
            assert_eq!(st, 401, "{name}: a token outlived the Credential above it");
        }
        let (st, _) = api
            .call(
                &api.token,
                Method::PATCH,
                &format!("/v1/machines/{top_id}"),
                None,
                Some(json!({"desired_state": "deleted"})),
            )
            .await;
        assert_eq!(st, 200, "{name}");
        for id in [&mid_id, &leaf_id] {
            assert_eq!(
                api.get(&format!("/v1/machines/{id}")).await["desired_state"],
                "deleted",
                "{name}: {id} stayed"
            );
        }
        for t in [&mid_token, &top_token] {
            let (st, _) = api
                .call(
                    t,
                    Method::POST,
                    &machines,
                    Some("after"),
                    Some(json!({"template": "plain"})),
                )
                .await;
            assert_eq!(st, 401, "{name}: a token outlived its machine");
        }

        // A machine's token lives as long as the machine, not as the token that made it.
        let (_, narrowed) = api.call(&api.token, Method::POST, "/v1/tokens", None,
            Some(json!({"scopes": ["machines:read", "machines:write", "machines:exec", "tokens:write", "egress:grant", "operator"], "expires_in_secs": 3600}))).await;
        let narrowed_token = narrowed["token"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| narrowed["token"]["token"].as_str().unwrap().to_owned());
        let narrowed_id = narrowed["id"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| narrowed["token"]["id"].as_str().unwrap().to_owned());
        let (st, m) = api.call(&narrowed_token, Method::POST, &machines, Some("by-narrowed"),
            Some(json!({"name": "by-narrowed", "template": "net", "egress": {"profile": "agent"}, "spawn": {"classes": [CLASS], "max_children": 1}}))).await;
        assert_eq!(st, 201, "{name}: {m}");
        let (_, m_token) = token_of(m).await;
        let (st, _) = api.call(&m_token, Method::GET, &machines, None, None).await;
        assert_eq!(st, 200, "{name}");
        let (st, _) = api
            .call(
                &api.token,
                Method::DELETE,
                &format!("/v1/tokens/{narrowed_id}"),
                None,
                None,
            )
            .await;
        assert!(st == 200 || st == 204, "{name}: {st}");
        let (st, _) = api.call(&m_token, Method::GET, &machines, None, None).await;
        assert_eq!(
            st, 200,
            "{name}: the machine's token ended with the token that made it"
        );
        let (st, w) = api
            .call(&m_token, Method::GET, "/v1/whoami", None, None)
            .await;
        assert!(st == 200 && w["expires_ms"].is_null(), "{name}: {w}");
    }
}

fn rand_key() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    N.fetch_add(1, Ordering::SeqCst).to_string()
}

/// Revoking a machine's token Credential while the machine is deleted: both take the machine's
/// row before the Credential's, so neither deadlocks (PostgreSQL would abort one with a 500).
#[tokio::test]
async fn revoking_a_machine_token_while_deleting_its_machine() {
    for (name, db, _d) in common::dbs().await {
        let node = TestNode::with_egress().await;
        let api = TestApi::start(db).await;
        let s = api.setup(&node).await;
        put(
            &api,
            &format!("/v1/egress/secret-sources/{BROKER_SOURCE}"),
            json!({"type": "grpc", "endpoint": "unix:/run/towa-broker.sock"}),
        )
        .await;
        put(&api, "/v1/egress/rulesets/towa", json!({
            "slots": {"token": {"placeholder": "towa_m_{id}", "hints": {"env": ["TOWA_TOKEN"]}}},
            "allow": [{"hosts": ["towa.test"]}],
            "inject": [{"slot": "token", "hosts": ["towa.test"], "header": "authorization"}],
        })).await;
        put(
            &api,
            "/v1/egress/profiles/agent",
            json!({"rulesets": ["towa"]}),
        )
        .await;
        api.post(
            &format!("/v1/projects/{}/templates", s.project),
            "t-net",
            json!({"name": "net", "image": "base", "runtime_class": CLASS, "network": "egress",
                   "resources": {"vcpus": 1, "memory_bytes": 256 * MIB, "disk_bytes": 1024 * MIB}}),
        )
        .await;
        let machines = format!("/v1/projects/{}/machines", s.project);
        for round in 0..8 {
            let m = api
                .post(
                    &machines,
                    &format!("dl-{round}"),
                    json!({"template": "net", "egress": {"profile": "agent"},
                           "spawn": {"classes": [CLASS], "max_children": 1}}),
                )
                .await;
            let id = m["id"].as_str().unwrap().to_owned();
            let crd = m["egress"]["credentials"][MACHINE_TOKEN_SLOT]
                .as_str()
                .unwrap()
                .to_owned();
            let revoke = format!("/v1/credentials/{crd}");
            let delete = format!("/v1/machines/{id}");
            let (r, d) = tokio::join!(
                api.call(&api.token, Method::DELETE, &revoke, None, None),
                api.call(&api.token, Method::DELETE, &delete, None, None),
            );
            assert!(r.0 < 500, "{name} round {round}: the revoke: {r:?}");
            assert!(d.0 < 500, "{name} round {round}: the delete: {d:?}");
        }
    }
}
