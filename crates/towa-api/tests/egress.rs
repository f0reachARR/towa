//! Stage 1e through the API, with a towa-node whose kanata is in memory: egress resources
//! checked with kanata's library, a machine whose kanata client has its Credential, denials
//! read into events, a revoked Credential gone from the client, and grants.
#![allow(clippy::too_many_lines, clippy::cognitive_complexity)] // a test reads as one scenario

mod common;

use common::stack::*;
use std::time::Duration;

use reqwest::Method;
use serde_json::{Value, json};
use sqlx::Row;
use towa_node::egress::fake::FakeKanata;

fn web_ruleset(inject_hosts: &[&str]) -> Value {
    json!({
        "slots": {"token": {"placeholder": "tok_{id}", "hints": {"env": ["TOKEN"]}}},
        "allow": [{"hosts": ["example.com"]}],
        "inject": [{"slot": "token", "hosts": inject_hosts, "header": "authorization"}],
    })
}

async fn put(api: &TestApi, path: &str, body: Value) -> (u16, Value) {
    api.call(&api.token, Method::PUT, path, None, Some(body))
        .await
}

/// Waits until kanata's configuration satisfies `f`.
async fn kanata_until(kanata: &FakeKanata, what: &str, f: impl Fn(&FakeKanata) -> bool) {
    for _ in 0..400 {
        if f(kanata) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("kanata never had {what}: {:?}", kanata.config());
}

/// Every event readable by the operator, of `kind`.
async fn events(api: &TestApi, kind: &str) -> Vec<Value> {
    let v = api.get("/v1/events?after=0&limit=1000").await;
    v["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == kind)
        .cloned()
        .collect()
}

async fn events_until(api: &TestApi, kind: &str, n: usize) -> Vec<Value> {
    for _ in 0..400 {
        let e = events(api, kind).await;
        if e.len() >= n {
            return e;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!(
        "fewer than {n} {kind} events: {:?}",
        events(api, kind).await
    );
}

#[tokio::test]
async fn egress_from_the_api_to_kanata_and_back() {
    for (name, db, _d) in common::dbs().await {
        let mut node = TestNode::with_egress().await;
        let kanata = node.kanata.clone().unwrap();
        let api = TestApi::start(db).await;
        let s = api.setup(&node).await;

        // The operator's resources, each checked whole with kanata's library.
        let (st, v) = put(
            &api,
            "/v1/egress/secret-sources/env",
            json!({"type": "env"}),
        )
        .await;
        assert_eq!(st, 200, "{name}: {v}");
        let (st, v) = put(
            &api,
            "/v1/egress/rulesets/web",
            web_ruleset(&["api.example.com"]),
        )
        .await;
        assert_eq!(st, 200, "{name}: {v}");
        let (st, v) = put(
            &api,
            "/v1/egress/profiles/web",
            json!({"rulesets": ["web"]}),
        )
        .await;
        assert_eq!(st, 200, "{name}: {v}");
        let (st, v) = put(
            &api,
            "/v1/egress/profiles/broken",
            json!({"rulesets": ["missing"]}),
        )
        .await;
        assert_eq!(
            (st, v["error"]["kind"].as_str()),
            (400, Some("EGRESS_INVALID")),
            "{name}: {v}"
        );
        let (st, v) = put(
            &api,
            "/v1/egress/profiles/assigns",
            json!({"rulesets": ["web"], "secrets": {"web.token": "x"}}),
        )
        .await;
        assert_eq!(st, 400, "{name}: a profile assigned a secret: {v}");
        let (st, _) = api
            .call(
                &api.token,
                Method::PATCH,
                &format!("/v1/projects/{}", s.project),
                None,
                Some(json!({"default_profile": "web"})),
            )
            .await;
        assert_eq!(st, 200, "{name}");

        // A template with egress; the operator's own Credential for web.token.
        let t = api
            .post(
                &format!("/v1/projects/{}/templates", s.project),
                "template-net",
                json!({"name": "net", "image": "base", "runtime_class": CLASS, "network": "egress",
                       "resources": {"vcpus": 1, "memory_bytes": 256 * MIB, "disk_bytes": 1024 * MIB}}),
            )
            .await;
        assert_eq!(t["network"], "egress", "{name}");
        let me = api.get("/v1/whoami").await;
        let cred = api
            .post(
                "/v1/credentials",
                "cred-1",
                json!({"owner": me["authority"], "source": "env", "ref": "KANATA_SECRET_TOKEN",
                       "slot": "web.token", "description": "token"}),
            )
            .await;
        let cred_id = cred["id"].as_str().unwrap().to_owned();

        // A Credential for another slot is refused; then the machine with its own.
        let (st, v) = api
            .call(
                &api.token,
                Method::POST,
                &format!("/v1/projects/{}/machines", s.project),
                Some("m-bad"),
                Some(json!({"template": "net", "egress": {"credentials": {"web.other": cred_id}}})),
            )
            .await;
        assert_eq!(st, 400, "{name}: {v}");
        let m = api
            .post(
                &format!("/v1/projects/{}/machines", s.project),
                "m-1",
                json!({"name": "m1", "template": "net", "egress": {"credentials": {"web.token": cred_id}}}),
            )
            .await;
        let id = m["id"].as_str().unwrap().to_owned();
        assert_eq!(
            m["egress"]["profile"], "web",
            "{name}: the project's default"
        );
        let path = format!("/v1/machines/{id}");
        api.wait("running", &path, |m| observed(m, "running", 1))
            .await;
        let client = kanata.clients()[&id].clone();
        assert_eq!(client["profile"], "web", "{name}");
        assert_eq!(client["secrets"]["web.token"], cred_id, "{name}");
        let config = kanata.config().unwrap();
        assert_eq!(
            config["secrets"][&cred_id]["ref"], "KANATA_SECRET_TOKEN",
            "{name}"
        );
        api.wait(
            "the node applied it",
            &format!("/v1/nodes/{}", s.node),
            |n| n["egress"]["applied_version"] == n["egress"]["latest_version"],
        )
        .await;

        // The token written to one more host: refused unless confirmed.
        let wider = web_ruleset(&["api.example.com", "more.example.com"]);
        let (st, v) = put(&api, "/v1/egress/rulesets/web", wider.clone()).await;
        assert_eq!(
            (st, v["error"]["kind"].as_str()),
            (409, Some("REACH_GROWTH")),
            "{name}: {v}"
        );
        let (st, v) = put(
            &api,
            "/v1/egress/rulesets/web?confirm_reach_growth=true",
            wider,
        )
        .await;
        assert_eq!(st, 200, "{name}: {v}");
        kanata_until(&kanata, "the wider ruleset", |k| {
            k.config().is_some_and(|c| {
                c["rulesets"]["web"]["inject"][0]["hosts"][1] == "more.example.com"
            })
        })
        .await;
        // A ruleset in use cannot go.
        let (st, _) = api
            .call(
                &api.token,
                Method::DELETE,
                "/v1/egress/rulesets/web",
                None,
                None,
            )
            .await;
        assert!(st >= 400, "{name}");

        // Denials become events: the machine's, the records lost between, and a node's.
        kanata.deny(
            &id,
            json!({"event": "request", "decision": "blocked", "reason": "not-allowed",
                                "host": "blocked.test", "port": 443, "method": "GET", "path": "/"}),
        );
        let denied = events_until(&api, "machine.egress_denied", 1).await;
        assert_eq!(denied[0]["subject"], id.as_str(), "{name}");
        assert_eq!(denied[0]["project"], s.project.as_str(), "{name}");
        assert_eq!(denied[0]["data"]["host"], "blocked.test", "{name}");
        assert_eq!(denied[0]["data"]["reason"], "not-allowed", "{name}");
        assert_eq!(
            denied[0]["data"]["grantable"], true,
            "{name}: no allow rule matched"
        );
        kanata.lose_denials(2);
        kanata.deny("", json!({"event": "dropped", "count": 3}));
        kanata.deny("", json!({"event": "connection", "decision": "blocked", "reason": "client-unknown", "port": 443}));
        let lost = events_until(&api, "egress.denials_lost", 1).await;
        assert_eq!(
            lost[0]["data"]["count"], 5,
            "{name}: 2 skipped and 3 dropped"
        );
        let at_node = events_until(&api, "node.egress_denied", 1).await;
        assert_eq!(at_node[0]["subject"], s.node.as_str(), "{name}");
        assert_eq!(
            at_node[0]["data"]["grantable"], false,
            "{name}: no grant makes a client known"
        );
        // kanata's store made again: read from its start, nothing counted twice.
        kanata.replace_store("store-2");
        kanata.deny(
            &id,
            json!({"event": "request", "decision": "blocked", "reason": "not-allowed",
                                "host": "again.test", "port": 443, "method": "GET", "path": "/"}),
        );
        let denied = events_until(&api, "machine.egress_denied", 2).await;
        assert_eq!(denied[1]["data"]["host"], "again.test", "{name}");
        assert_eq!(events(&api, "egress.denials_lost").await.len(), 1, "{name}");

        // A grant: in the client's rulesets, with its expiry.
        let expires = towa_api::db::now_ms() + 3_600_000;
        let g = api
            .post(&format!("{path}/egress/grants"), "grant-1",
                  json!({"allow": [{"hosts": ["extra.test"], "ports": [443]}], "expires_ms": expires}))
            .await;
        let gid = g["id"].as_str().unwrap().to_owned();
        assert_eq!(g["applied"], false, "{name}: {g}");
        kanata_until(&kanata, "the grant", |k| {
            k.clients()
                .get(&id)
                .is_some_and(|c| c["rulesets"].to_string().contains(&gid))
        })
        .await;
        // Once the node applied it, the grant says so and an event tells the machine to retry.
        let applied = events_until(&api, "machine.egress_grant_applied", 1).await;
        assert_eq!(applied[0]["data"]["grant"], gid.as_str(), "{name}");
        assert_eq!(applied[0]["subject"], id.as_str(), "{name}");
        let eg = api.get(&format!("{path}/egress")).await;
        assert_eq!(eg["grants"][0]["applied"], true, "{name}: {eg}");
        // A short one: expired, said once.
        let short = api
            .post(&format!("{path}/egress/grants"), "grant-short",
                  json!({"allow": [{"hosts": ["short.test"]}], "expires_ms": towa_api::db::now_ms() + 1500}))
            .await;
        let expired = events_until(&api, "machine.egress_grant_expired", 1).await;
        assert_eq!(expired[0]["data"]["grant"], short["id"], "{name}");
        // The machine's own events, the latest first cut to the limit.
        let mine = api.get(&format!("/v1/events?machine={id}&limit=2")).await;
        let mine = mine["events"].as_array().unwrap();
        assert_eq!(mine.len(), 2, "{name}");
        assert!(
            mine.iter().all(|e| e["subject"] == id.as_str()),
            "{name}: {mine:?}"
        );
        assert_eq!(
            mine[1]["kind"], "machine.egress_grant_expired",
            "{name}: the latest last: {mine:?}"
        );
        // Never said to be applied once it expired.
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        let after = mine[1]["seq"].as_i64().unwrap();
        let later = api
            .get(&format!("/v1/events?machine={id}&after={after}"))
            .await;
        for e in later["events"].as_array().unwrap() {
            assert!(
                e["data"]["grant"] != short["id"],
                "{name}: after it expired: {e}"
            );
        }
        let (st, v) = api
            .call(
                &api.token,
                Method::POST,
                &format!("{path}/egress/grants"),
                Some("grant-bad"),
                Some(json!({"allow": [{"hosts": ["x.test"], "deny": true}]})),
            )
            .await;
        assert_eq!(st, 400, "{name}: a grant with more than allow rules: {v}");

        // Revoked: when, kept for retention.
        let (st, _) = api
            .call(
                &api.token,
                Method::DELETE,
                &format!("/v1/grants/{gid}"),
                None,
                None,
            )
            .await;
        assert_eq!(st, 204, "{name}");
        let revoked_ms = sqlx::query("SELECT revoked_ms FROM grants WHERE id = $1")
            .bind(&gid)
            .fetch_one(&api.db.pool)
            .await
            .unwrap()
            .get::<Option<i64>, _>(0);
        assert!(revoked_ms.is_some(), "{name}");

        // Another member may not bind the egress principal's personal Credentials: the
        // machine, which binds one, is personal (stage 2f), and theirs is not to operate.
        let bob = api
            .call(
                &api.token,
                Method::POST,
                "/v1/principals",
                None,
                Some(json!({"name": "bob"})),
            )
            .await
            .1;
        let bob_token = bob["token"]["token"].as_str().unwrap().to_owned();
        let (st, _) = api
            .call(
                &api.token,
                Method::PUT,
                &format!(
                    "/v1/projects/{}/members/{}",
                    s.project,
                    bob["principal"]["id"].as_str().unwrap()
                ),
                None,
                Some(json!({"role": "member"})),
            )
            .await;
        assert_eq!(st, 200, "{name}");
        let other = api
            .post("/v1/credentials", "cred-2",
                  json!({"owner": me["authority"], "source": "env", "ref": "KANATA_SECRET_OTHER", "slot": "web.token"}))
            .await;
        let (st, v) = api
            .call(
                &bob_token,
                Method::PUT,
                &format!("{path}/egress"),
                None,
                Some(json!({"profile": "web", "credentials": {"web.token": other["id"]}})),
            )
            .await;
        assert_eq!(st, 403, "{name}: bob bound the admin's Credential: {v}");
        let (st, v) = api
            .call(
                &bob_token,
                Method::PUT,
                &format!("{path}/egress"),
                None,
                Some(json!({"profile": "web", "credentials": {"web.token": cred_id}})),
            )
            .await;
        assert_eq!(st, 403, "{name}: bob changed a personal machine: {v}");

        // A guest retrying: one event a minute per destination, port and reason, the rest
        // counted; a destination refused for the first time among them is still an event.
        node.down().await;
        for i in 0..25 {
            kanata.deny(&id, json!({"event": "request", "decision": "blocked", "reason": "not-allowed",
                                    "host": "flood.test", "port": 443, "method": "GET", "path": "/"}));
            if i % 10 == 5 {
                kanata.deny(&id, json!({"event": "request", "decision": "blocked", "reason": "not-allowed",
                                        "host": format!("new{i}.test"), "port": 443, "method": "GET", "path": "/"}));
            }
        }
        node.up().await;
        let suppressed = events_until(&api, "egress.denials_suppressed", 1).await;
        assert_eq!(suppressed[0]["data"]["count"], 24, "{name}: {suppressed:?}");
        assert_eq!(suppressed[0]["subject"], id.as_str(), "{name}");
        let hosts: Vec<Value> = events(&api, "machine.egress_denied")
            .await
            .iter()
            .map(|e| e["data"]["host"].clone())
            .collect();
        assert_eq!(hosts.len(), 2 + 1 + 2, "{name}: {hosts:?}");
        for h in ["flood.test", "new5.test", "new15.test"] {
            assert!(hosts.iter().any(|x| x == h), "{name}: {h} lost: {hosts:?}");
        }

        // Revoked: the Credential leaves the client at the next version.
        let (st, _) = api
            .call(
                &api.token,
                Method::DELETE,
                &format!("/v1/credentials/{cred_id}"),
                None,
                None,
            )
            .await;
        assert_eq!(st, 204, "{name}");
        kanata_until(&kanata, "the client without the Credential", |k| {
            k.clients()
                .get(&id)
                .is_some_and(|c| c.get("secrets").is_none())
                && k.config()
                    .is_some_and(|c| c["secrets"].get(&cred_id).is_none())
        })
        .await;
        let e = api.get(&format!("{path}/egress")).await;
        assert_eq!(e["egress"].get("credentials"), None, "{name}: {e}");
        assert_eq!(events(&api, "credential.revoked").await.len(), 1, "{name}");
        let changed = events(&api, "machine.egress_changed").await;
        assert!(
            changed.iter().any(|c| c["subject"] == id.as_str()),
            "{name}"
        );
        // And cannot be bound again.
        let (st, _) = put(
            &api,
            &format!("{path}/egress"),
            json!({"profile": "web", "credentials": {"web.token": cred_id}}),
        )
        .await;
        assert_eq!(st, 400, "{name}");

        // Deleted and forgotten: out of kanata.
        let (st, _) = api
            .call(&api.token, Method::DELETE, &path, None, None)
            .await;
        assert_eq!(st, 202, "{name}");
        api.wait("forgotten", &path, |m| m["forgotten"] == true)
            .await;
        kanata_until(&kanata, "no client", |k| !k.clients().contains_key(&id)).await;
    }
}

/// A node that refuses its egress configuration (over its message limit, its store failing)
/// still gets its machines and their deletions, which may free what it lacks; and the
/// configuration once it takes it again.
#[tokio::test]
async fn a_node_refusing_its_egress_configuration_still_gets_its_machines() {
    for (name, db, _d) in common::dbs().await {
        let node = TestNode::with_egress().await;
        node.refuse_egress
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let api = TestApi::start(db).await;
        let s = api.setup(&node).await;
        let (st, v) = put(
            &api,
            "/v1/egress/secret-sources/env",
            json!({"type": "env"}),
        )
        .await;
        assert_eq!(st, 200, "{name}: {v}");

        // The version refused is held back for EGRESS_RETRY (steps come every 200 ms), then
        // sent again.
        let refused = || {
            node.refused_egress
                .load(std::sync::atomic::Ordering::SeqCst)
        };
        let at_put = refused();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while refused() == at_put {
            assert!(tokio::time::Instant::now() < deadline, "{name}: never sent");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let first = refused();
        tokio::time::sleep(EGRESS_RETRY / 4).await;
        assert_eq!(refused(), first, "{name}: held back meanwhile");
        let deadline = tokio::time::Instant::now() + EGRESS_RETRY * 3;
        while refused() == first {
            assert!(
                tokio::time::Instant::now() < deadline,
                "{name}: never sent again"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let machines = format!("/v1/projects/{}/machines", s.project);
        let m = api
            .post(&machines, "m", json!({"name": "m", "template": "small"}))
            .await;
        let id = m["id"].as_str().unwrap().to_owned();
        let path = format!("/v1/machines/{id}");
        api.wait("running", &path, |m| observed(m, "running", 1))
            .await;
        let (st, v) = api
            .call(&api.token, Method::DELETE, &path, None, None)
            .await;
        assert_eq!(st, 202, "{name}: {v}");
        api.wait("deleted on the node", &path, |m| {
            m["observed"]["phase"] == "deleted" || m["forgotten"] == true
        })
        .await;
        let n = api.get(&format!("/v1/nodes/{}", s.node)).await;
        assert_ne!(
            n["egress"]["applied_version"], n["egress"]["latest_version"],
            "{name}: {n}"
        );

        // Taken again: the next version reaches it at once.
        node.refuse_egress
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let (st, v) = put(
            &api,
            "/v1/egress/secret-sources/env2",
            json!({"type": "env"}),
        )
        .await;
        assert_eq!(st, 200, "{name}: {v}");
        api.wait(
            "the node applied it",
            &format!("/v1/nodes/{}", s.node),
            |n| n["egress"]["applied_version"] == n["egress"]["latest_version"],
        )
        .await;
    }
}

/// A push that takes longer than the retry to be refused (a node that times out) is held back
/// from when it failed, not sent again at once.
#[tokio::test]
async fn a_slow_refusal_is_held_back_from_when_it_failed() {
    for (name, db, _d) in common::dbs().await {
        let node = TestNode::with_egress().await;
        let slow = EGRESS_RETRY + Duration::from_millis(500);
        node.refuse_delay_ms
            .store(slow.as_millis() as u64, std::sync::atomic::Ordering::SeqCst);
        node.refuse_egress
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let api = TestApi::start(db).await;
        api.setup(&node).await;
        let (st, v) = put(
            &api,
            "/v1/egress/secret-sources/env",
            json!({"type": "env"}),
        )
        .await;
        assert_eq!(st, 200, "{name}: {v}");
        // Pushes of earlier versions may be under way: the count settles on one push of the
        // latest (asked, then refused `slow` later).
        let refused = || {
            node.refused_egress
                .load(std::sync::atomic::Ordering::SeqCst)
        };
        let mut seen = refused();
        let mut last_change = tokio::time::Instant::now();
        let deadline = last_change + Duration::from_secs(20);
        // Quiet for longer than a push takes: the latest version was asked and is held.
        while last_change.elapsed() < slow + Duration::from_millis(800) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "{name}: never quiet"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
            if refused() != seen {
                seen = refused();
                last_change = tokio::time::Instant::now();
            }
        }
        assert!(seen > 0, "{name}: never pushed");
        // Sent again in the end (the gate is over).
        let deadline = tokio::time::Instant::now() + EGRESS_RETRY * 3;
        while refused() == seen {
            assert!(
                tokio::time::Instant::now() < deadline,
                "{name}: never sent again"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}
