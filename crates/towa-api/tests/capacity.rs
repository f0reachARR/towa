//! The node's room as towa-api counts it (docs/design/capacity.md): stopped and suspended
//! machines hold no vCPUs or memory, one started again waits on the node, and a node whose
//! storage is almost full takes no new machine. On SQLite and PostgreSQL.
#![allow(clippy::too_many_lines, clippy::cognitive_complexity)] // a test reads as one scenario

mod common;

use common::stack::*;
use reqwest::Method;
use serde_json::{Value, json};
use sqlx::Row;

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
async fn a_waiting_machine_and_one_still_running_hold_their_room() {
    for (name, db, _d) in common::dbs().await {
        let mut node = TestNode::start().await;
        node.down().await;
        node.vcpus = 2;
        node.up().await;
        let mut api = TestApi::start(db).await;
        let s = api.setup(&node).await;
        let machines = format!("/v1/projects/{}/machines", s.project);
        let sized = |vcpus: u32, desired: &str| {
            json!({"template": s.template, "desired_state": desired, "idle_suspend_secs": 60,
                   "resources": {"vcpus": vcpus, "memory_bytes": 256 * MIB, "disk_bytes": 1024 * MIB}})
        };
        let create = |key: &'static str, body: Value| {
            let (api, machines) = (&api, &machines);
            async move {
                let (st, v) = api
                    .call(&api.token, Method::POST, machines, Some(key), Some(body))
                    .await;
                (st, v["id"].as_str().unwrap_or_default().to_owned())
            }
        };
        // Larger than the node: it could never run, even if made stopped.
        assert_eq!(create("huge", sized(3, "stopped")).await.0, 409, "{name}");

        let (st, id) = create("big", sized(2, "running")).await;
        assert_eq!(st, 201, "{name}");
        let big = format!("/v1/machines/{id}");
        api.wait("running", &big, |v| observed(v, "running", 1))
            .await;
        api.patch(&big, json!({"desired_state": "suspended"})).await;
        api.wait("suspended", &big, |v| observed(v, "suspended", 2))
            .await;
        let (st, small_id) = create("small", sized(1, "running")).await;
        assert_eq!(st, 201, "{name}");
        let small = format!("/v1/machines/{small_id}");
        api.wait("running", &small, |v| observed(v, "running", 1))
            .await;
        api.patch(&big, json!({"desired_state": "running"})).await;
        api.wait("waiting for room", &big, |v| {
            v["observed"]["error"]["kind"] == "NO_CAPACITY"
        })
        .await;
        // One vCPU is free, but the waiting machine is before any new one.
        assert_eq!(create("late", sized(1, "running")).await.0, 409, "{name}");

        // It waited longer than its idle time: that starts when it runs.
        sqlx::query("UPDATE machines SET active_ms = 1 WHERE id = $1")
            .bind(&id)
            .execute(&api.db.pool)
            .await
            .unwrap();
        api.patch(&small, json!({"desired_state": "stopped"})).await;
        api.wait("restored", &big, |v| observed(v, "running", 3))
            .await;
        towa_api::control::suspend_idle(&api.db).await.unwrap();
        assert_eq!(api.get(&big).await["desired_state"], "running", "{name}");

        // One that is to stop holds its room while it still runs.
        node.down().await;
        api.patch(&big, json!({"desired_state": "stopped"})).await;
        assert_eq!(create("early", sized(1, "running")).await.0, 409, "{name}");
        node.up().await;
        api.wait("stopped", &big, |v| observed(v, "stopped", 4))
            .await;
        assert_eq!(create("then", sized(1, "running")).await.0, 201, "{name}");
        api.down().await;
    }
}

#[tokio::test]
async fn a_node_low_on_storage_is_told_and_takes_no_new_machine() {
    for (name, db, _d) in common::dbs().await {
        let mut node = TestNode::start().await;
        let mut api = TestApi::start(db).await;
        let s = api.setup(&node).await;
        let (_, m) = make(&api, &s, "idle", "running").await;
        let idle = format!("/v1/machines/{}", m["id"].as_str().unwrap());
        api.patch(&idle, json!({"idle_suspend_secs": 60})).await;
        api.wait("running", &idle, |v| observed(v, "running", 1))
            .await;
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

        // A node that went back to a version that does not tell: what is kept is not trusted.
        let hello: String = sqlx::query("SELECT hello FROM nodes")
            .fetch_one(&api.db.pool)
            .await
            .unwrap()
            .get(0);
        let set_hello = |h: String| {
            let db = api.db.clone();
            async move {
                sqlx::query("UPDATE nodes SET hello = $1")
                    .bind(h)
                    .execute(&db.pool)
                    .await
                    .unwrap();
            }
        };
        let mut older: Value = serde_json::from_str(&hello).unwrap();
        older["capabilities"]
            .as_array_mut()
            .unwrap()
            .retain(|c| c != towa_node_proto::capability::NODE_STORAGE);
        set_hello(older.to_string()).await;
        assert_eq!(make(&api, &s, "older", "stopped").await.0, 201, "{name}");
        set_hello(hello).await;

        // Fuller still: kept, not told again.
        node.images.set_free_percent(3);
        api.wait("fuller", &path, |v| v["storage"]["data_used_percent"] == 97)
            .await;
        // An idle machine runs on: its suspend would be refused.
        sqlx::query("UPDATE machines SET active_ms = 1 WHERE idle_suspend_ms IS NOT NULL")
            .execute(&api.db.pool)
            .await
            .unwrap();
        towa_api::control::suspend_idle(&api.db).await.unwrap();
        assert_eq!(api.get(&idle).await["desired_state"], "running", "{name}");
        // A node that started again and cannot tell yet: still low, and nothing is told.
        node.down().await;
        node.images.forget_storage();
        node.up().await;
        api.patch(&idle, json!({"restore_policy": "cold_boot"}))
            .await;
        api.wait("the node back", &idle, |v| observed(v, "running", 2))
            .await;
        assert_eq!(api.get(&path).await["storage"]["accepting"], false);
        node.images.set_free_percent(40);
        api.wait("room again", &path, |v| v["storage"]["accepting"] == true)
            .await;
        assert_eq!(make(&api, &s, "c", "stopped").await.0, 201, "{name}");
        // (The node's restart may have counted as its start.)
        sqlx::query("UPDATE machines SET active_ms = 1 WHERE idle_suspend_ms IS NOT NULL")
            .execute(&api.db.pool)
            .await
            .unwrap();
        api.wait("suspended for being idle", &idle, |v| {
            v["desired_state"] == "suspended"
        })
        .await;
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
