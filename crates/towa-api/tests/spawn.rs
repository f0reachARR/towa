//! Stage 2c: a machine makes machines with its own token (ADR 6). The token reaches only the
//! machines it made; they never get more than it has; they go with it.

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
            "spawn": {"classes": [CLASS], "templates": ["harness", "plain"], "max_children": 2}})).await;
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
            Resolved::Value(f) => String::from_utf8(f[VALUE_FIELD].clone()).unwrap(),
            Resolved::Refused(r) => panic!("{name}: {r:?}"),
        };
        assert!(token.starts_with("towa_"), "{name}");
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
                json!({"template": "harness", "resources": {"vcpus": 1, "memory_bytes": 256 * MIB, "disk_bytes": 1024 * MIB}, "egress": {"rulesets": ["nope"]}}),
                "a ruleset it has not",
            ),
        ] {
            let (st, v) = call(Method::POST, machines.clone(), Some(body.clone())).await;
            assert!(st == 403 || st == 400, "{name}: {why}: {st} {v}");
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
        for (m, path, body) in [
            (Method::GET, "/v1/events".to_owned(), None),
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
        ] {
            let (st, v) = call(m.clone(), path.clone(), body).await;
            assert_eq!(st, 403, "{name}: {m} {path}: {v}");
        }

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
    }
}

fn rand_key() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    N.fetch_add(1, Ordering::SeqCst).to_string()
}
