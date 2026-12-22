//! The node's room as towa-api counts it (docs/design/capacity.md): stopped and suspended
//! machines hold no vCPUs or memory, one started again waits on the node, and a node whose
//! storage is almost full takes no new machine. On SQLite and PostgreSQL.
#![allow(clippy::too_many_lines, clippy::cognitive_complexity)] // a test reads as one scenario

mod common;

use common::stack::*;
use reqwest::Method;
use serde_json::{Value, json};

async fn make(api: &TestApi, s: &Setup, key: &str, desired: &str) -> (u16, Value) {
    let (st, v) = api
        .call(
            &api.token,
            Method::POST,
            &format!("/v1/projects/{}/machines", s.project),
            Some(key),
            Some(json!({"template": s.template, "desired_state": desired})),
        )
        .await;
    (st, v)
}

async fn kinds(api: &TestApi, subject: &str) -> Vec<String> {
    let v = api.get("/v1/events?after=0&limit=1000").await;
    v["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["subject"] == subject)
        .map(|e| e["kind"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn only_running_machines_hold_vcpus_and_memory() {
    for (name, db, _d) in common::dbs().await {
        let mut node = TestNode::start().await;
        node.down().await;
        node.vcpus = 2;
        node.up().await;
        let mut api = TestApi::start(db).await;
        let s = api.setup(&node).await;
        let mut ids = vec![];
        for k in ["a", "b"] {
            let (st, m) = make(&api, &s, k, "running").await;
            assert_eq!(st, 201, "{name}: {m}");
            let id = m["id"].as_str().unwrap().to_owned();
            api.wait("running", &format!("/v1/machines/{id}"), |v| {
                observed(v, "running", 1)
            })
            .await;
            ids.push(id);
        }
        let (st, v) = make(&api, &s, "c", "running").await;
        assert_eq!(
            (st, &v["error"]["kind"]),
            (409, &json!("NO_CAPACITY")),
            "{name}: {v}"
        );
        // One that does not run takes none.
        let (st, v) = make(&api, &s, "idle", "stopped").await;
        assert_eq!(st, 201, "{name}: {v}");

        // Suspended, and its room is another's.
        let a = format!("/v1/machines/{}", ids[0]);
        api.patch(&a, json!({"desired_state": "suspended"})).await;
        api.wait("suspended", &a, |v| observed(v, "suspended", 2))
            .await;
        let (st, m) = make(&api, &s, "c-2", "running").await;
        assert_eq!(st, 201, "{name}: {m}");
        let c = format!("/v1/machines/{}", m["id"].as_str().unwrap());
        api.wait("running", &c, |v| observed(v, "running", 1)).await;

        // Asked back: taken, and it waits, which its state and one event tell.
        api.patch(&a, json!({"desired_state": "running"})).await;
        let v = api
            .wait("waiting for room", &a, |v| {
                v["observed"]["error"]["kind"] == "NO_CAPACITY"
            })
            .await;
        assert_eq!(v["observed"]["phase"], "suspended", "{name}: {v}");
        let told = kinds(&api, &ids[0]).await;
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert_eq!(kinds(&api, &ids[0]).await, told, "{name}: told once");
        // It counts: no new machine goes before it.
        let b = format!("/v1/machines/{}", ids[1]);
        api.patch(&b, json!({"desired_state": "stopped"})).await;
        api.wait("restored", &a, |v| observed(v, "running", 3))
            .await;
        let (st, v) = make(&api, &s, "d", "running").await;
        assert_eq!(st, 409, "{name}: {v}");
        api.down().await;
    }
}

#[tokio::test]
async fn a_node_low_on_storage_is_told_and_takes_no_new_machine() {
    for (name, db, _d) in common::dbs().await {
        let node = TestNode::start().await;
        let mut api = TestApi::start(db).await;
        let s = api.setup(&node).await;
        let path = format!("/v1/nodes/{}", s.node);
        // A node that says nothing of its storage, as an older one: taken as having room.
        assert_eq!(api.get(&path).await["storage"], Value::Null, "{name}");
        assert_eq!(make(&api, &s, "a", "stopped").await.0, 201, "{name}");

        node.images.set_free_percent(5);
        let v = api
            .wait("low", &path, |v| v["storage"]["accepting"] == false)
            .await;
        assert_eq!(v["storage"]["data_used_percent"], 95, "{name}: {v}");
        let (st, v) = make(&api, &s, "b", "running").await;
        assert_eq!(
            (st, &v["error"]["kind"]),
            (409, &json!("NO_CAPACITY")),
            "{name}: {v}"
        );

        // Fuller still: kept, not told again.
        node.images.set_free_percent(3);
        api.wait("fuller", &path, |v| v["storage"]["data_used_percent"] == 97)
            .await;
        node.images.set_free_percent(40);
        api.wait("room again", &path, |v| v["storage"]["accepting"] == true)
            .await;
        assert_eq!(make(&api, &s, "c", "stopped").await.0, 201, "{name}");
        let told: Vec<String> = kinds(&api, &s.node)
            .await
            .into_iter()
            .filter(|k| k.contains("storage"))
            .collect();
        assert_eq!(
            told,
            ["node.storage_low", "node.storage_recovered"],
            "{name}"
        );
        api.down().await;
    }
}
