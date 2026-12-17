//! Suspend through towa-api (stage 1f) on the fake stack: the desired state, the restore
//! policy, what a restore and a cold boot tell, the refusal to connect to a suspended machine,
//! and the idle suspend that a lease holds off. On SQLite and PostgreSQL.
#![allow(clippy::too_many_lines, clippy::cognitive_complexity)] // a test reads as one scenario

mod common;

use common::stack::*;
use reqwest::Method;
use serde_json::{Value, json};
use sqlx::Row;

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
async fn a_machine_is_suspended_and_restored_through_the_api() {
    for (name, db, _d) in common::dbs().await {
        let node = TestNode::start().await;
        let api = TestApi::start(db).await;
        let s = api.setup(&node).await;
        let m = api
            .post(
                &format!("/v1/projects/{}/machines", s.project),
                "m-1",
                json!({"template": s.template}),
            )
            .await;
        let id = m["id"].as_str().unwrap().to_owned();
        assert_eq!(m["restore_policy"], "require", "{name}");
        assert_eq!(m["idle_suspend_secs"], Value::Null, "{name}");
        let path = format!("/v1/machines/{id}");
        api.wait("running", &path, |v| observed(v, "running", 1))
            .await;

        let m = api
            .patch(&path, json!({"desired_state": "suspended"}))
            .await;
        assert_eq!(m["generation"], 2, "{name}");
        api.wait("suspended", &path, |v| observed(v, "suspended", 2))
            .await;
        // Resumed by asking for it, not by connecting.
        let (st, v) = api
            .call(
                &api.token,
                Method::POST,
                &format!("{path}/connect"),
                None,
                None,
            )
            .await;
        assert_eq!(st, 409, "{name}: {v}");

        api.patch(&path, json!({"desired_state": "running"})).await;
        let m = api
            .wait("restored", &path, |v| {
                observed(v, "running", 3) && !v["last_restore"].is_null()
            })
            .await;
        assert_eq!(m["last_restore"]["cold_boot"], false, "{name}: {m}");
        let restored = events_until(&api, "machine.restored", 1).await;
        assert_eq!(restored[0]["data"]["generation"], 3, "{name}");

        // Another runtime on the node: the default policy fails, the other boots afresh.
        api.patch(&path, json!({"desired_state": "suspended"}))
            .await;
        api.wait("suspended", &path, |v| observed(v, "suspended", 4))
            .await;
        node.runtime.set_fingerprint("fake-upgraded");
        api.patch(&path, json!({"desired_state": "running"})).await;
        let m = api
            .wait("refused", &path, |v| !v["observed"]["error"].is_null())
            .await;
        assert_eq!(
            m["observed"]["error"]["kind"], "RESTORE_INCOMPATIBLE",
            "{name}: {m}"
        );
        let m = api
            .patch(&path, json!({"restore_policy": "cold_boot"}))
            .await;
        assert_eq!(m["generation"], 6, "{name}: the policy is the node's too");
        api.wait("cold booted", &path, |v| observed(v, "running", 6))
            .await;
        let cold = events_until(&api, "machine.cold_booted", 1).await;
        assert!(
            cold[0]["data"]["reason"]
                .as_str()
                .unwrap()
                .contains("fake-upgraded"),
            "{name}: {cold:?}"
        );

        let (st, v) = api
            .call(
                &api.token,
                Method::PATCH,
                &path,
                None,
                Some(json!({"restore_policy": "sometimes"})),
            )
            .await;
        assert_eq!(st, 400, "{name}: {v}");
    }
}

#[tokio::test]
async fn an_idle_machine_is_suspended_unless_a_lease_holds_it() {
    for (name, db, _d) in common::dbs().await {
        let node = TestNode::start().await;
        let api = TestApi::start(db).await;
        let s = api.setup(&node).await;
        let m = api
            .post(
                &format!("/v1/projects/{}/machines", s.project),
                "m-1",
                json!({"template": s.template, "idle_suspend_secs": 60}),
            )
            .await;
        let id = m["id"].as_str().unwrap().to_owned();
        assert_eq!(m["idle_suspend_secs"], 60, "{name}");
        let path = format!("/v1/machines/{id}");
        api.wait("running", &path, |v| observed(v, "running", 1))
            .await;
        let set_active = |ago_ms: i64| {
            let db = api.db.clone();
            let id = id.clone();
            async move {
                sqlx::query("UPDATE machines SET active_ms = $1 WHERE id = $2")
                    .bind(towa_api::db::now_ms() - ago_ms)
                    .bind(&id)
                    .execute(&db.pool)
                    .await
                    .unwrap();
            }
        };

        // Not idle long enough.
        set_active(30_000).await;
        assert_eq!(
            towa_api::control::suspend_idle(&api.db).await.unwrap(),
            0,
            "{name}"
        );

        // Long enough, but a lease runs.
        set_active(120_000).await;
        let lease = api
            .post(&format!("{path}/leases"), "l-1", json!({"ttl_secs": 600}))
            .await;
        assert_eq!(
            towa_api::control::suspend_idle(&api.db).await.unwrap(),
            0,
            "{name}"
        );

        // Released: idle from now on, not suspended at once.
        let (st, _) = api
            .call(
                &api.token,
                Method::DELETE,
                &format!("/v1/leases/{}", lease["id"].as_str().unwrap()),
                None,
                None,
            )
            .await;
        assert_eq!(st, 204, "{name}");
        assert_eq!(
            towa_api::control::suspend_idle(&api.db).await.unwrap(),
            0,
            "{name}"
        );

        // Idle for long enough, but the node went back to a version whose class does not
        // suspend: it runs on (suspending it would stop it).
        let hello: String = sqlx::query("SELECT hello FROM nodes")
            .fetch_one(&api.db.pool)
            .await
            .unwrap()
            .get(0);
        let mut older: Value = serde_json::from_str(&hello).unwrap();
        for c in older["runtime_classes"].as_array_mut().unwrap() {
            c["capabilities"]
                .as_array_mut()
                .unwrap()
                .retain(|x| x != towa_node_proto::capability::CLASS_SUSPEND);
        }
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
        set_hello(older.to_string()).await;
        set_active(120_000).await;
        assert_eq!(
            towa_api::control::suspend_idle(&api.db).await.unwrap(),
            0,
            "{name}"
        );
        set_hello(hello).await;

        // Idle for long enough with no lease: suspended, and told.
        set_active(120_000).await;
        // The loop may have got there first; either way it happened once.
        let _ = towa_api::control::suspend_idle(&api.db).await.unwrap();
        api.wait("suspended", &path, |v| observed(v, "suspended", 2))
            .await;
        let auto = events_until(&api, "machine.auto_suspended", 1).await;
        assert_eq!(auto.len(), 1, "{name}: {auto:?}");
        assert_eq!(auto[0]["data"]["generation"], 2, "{name}");

        // Turned off with null.
        let m = api.patch(&path, json!({"idle_suspend_secs": null})).await;
        assert_eq!(m["idle_suspend_secs"], Value::Null, "{name}");
        let (st, v) = api
            .call(
                &api.token,
                Method::PATCH,
                &path,
                None,
                Some(json!({"idle_suspend_secs": 5})),
            )
            .await;
        assert_eq!(st, 400, "{name}: under a minute: {v}");
    }
}
