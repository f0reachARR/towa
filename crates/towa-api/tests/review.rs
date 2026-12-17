//! What the stage 1c review found, each held by a test on SQLite and
//! PostgreSQL.
#![allow(clippy::too_many_lines, clippy::cognitive_complexity)] // a test reads as one scenario

mod common;

use std::time::Duration;

use common::stack::*;
use reqwest::Method;
use serde_json::json;

#[tokio::test]
async fn sizes_near_the_limit_of_an_integer_are_refused() {
    for (name, db, _d) in common::dbs().await {
        let node = TestNode::start().await;
        let mut api = TestApi::start(db).await;
        let s = api.setup(&node).await;
        let machines = format!("/v1/projects/{}/machines", s.project);
        api.post(
            &machines,
            "first",
            json!({"template": "small", "desired_state": "stopped"}),
        )
        .await;
        let (st, v) = api
            .call(&api.token, Method::POST, &machines, Some("huge"),
                Some(json!({"template": "small", "resources": {"vcpus": 1, "memory_bytes": 9223372036853727232_i64, "disk_bytes": 1024 * MIB}})))
            .await;
        assert_eq!(
            (st, v["error"]["field"].as_str()),
            (400, Some("resources.memory_bytes")),
            "{name}"
        );
        // Machines are still made.
        api.post(
            &machines,
            "second",
            json!({"template": "small", "desired_state": "stopped"}),
        )
        .await;
        api.down().await;
    }
}

#[tokio::test]
async fn a_node_is_not_filled_past_its_capacity_by_requests_at_once() {
    for (name, db, _d) in common::dbs().await {
        let mut node = TestNode::start().await;
        node.down().await;
        node.machines = 4;
        node.up().await;
        let mut api = TestApi::start(db).await;
        let s = api.setup(&node).await;
        // Eight templates on eight images: no image row in common.
        let templates = format!("/v1/projects/{}/templates", s.project);
        for i in 0..8 {
            let img = api
                .post(&format!("/v1/projects/{}/images", s.project), &format!("i{i}"), json!({"name": format!("i{i}"), "reference": format!("registry.example/c:{i}")}))
                .await;
            let id = img["image"]["id"].as_str().unwrap().to_owned();
            api.wait("ready", &format!("/v1/images/{id}"), |v| {
                v["state"] == "ready"
            })
            .await;
            api.post(
                &templates,
                &format!("t{i}"),
                json!({"name": format!("t{i}"), "image": id, "runtime_class": CLASS,
                "resources": {"vcpus": 1, "memory_bytes": 128 * MIB, "disk_bytes": 128 * MIB}}),
            )
            .await;
        }
        let machines = format!("/v1/projects/{}/machines", s.project);
        let calls = (0..8).map(|i| {
            let (api, machines) = (&api, &machines);
            async move {
                api.call(
                    &api.token,
                    Method::POST,
                    machines,
                    Some(&format!("m{i}")),
                    Some(json!({"template": format!("t{i}"), "desired_state": "stopped"})),
                )
                .await
                .0
            }
        });
        let codes = futures_util::future::join_all(calls).await;
        let made = codes.iter().filter(|c| **c == 201).count();
        assert_eq!(made, 4, "{name}: {codes:?}");
        api.down().await;
    }
}

#[tokio::test]
async fn tokens_do_not_tell_projects_out_of_their_reach_or_outlive_their_limits() {
    for (name, db, _d) in common::dbs().await {
        let mut api = TestApi::start(db).await;
        let p = api.post("/v1/projects", "p", json!({"name": "p"})).await;
        let pid = p["id"].as_str().unwrap().to_owned();
        api.post("/v1/projects", "secret", json!({"name": "secret"}))
            .await;
        let call = |tok: String, m: Method, path: String, body: Option<serde_json::Value>| {
            let api = &api;
            async move { api.call(&tok, m, &path, None, body).await }
        };

        // A token narrowed to p: another project is as one that is not there.
        let (_, t) = call(
            api.token.clone(),
            Method::POST,
            "/v1/tokens".into(),
            Some(json!({"scopes": ["machines:read"], "projects": [pid]})),
        )
        .await;
        let narrowed = t["token"].as_str().unwrap().to_owned();
        let (a, b) = (
            call(
                narrowed.clone(),
                Method::GET,
                "/v1/projects/secret/machines".into(),
                None,
            )
            .await,
            call(
                narrowed.clone(),
                Method::GET,
                "/v1/projects/nope/machines".into(),
                None,
            )
            .await,
        );
        assert_eq!((a.0, b.0), (404, 404), "{name}");
        assert_eq!(a.1, b.1, "{name}");

        // A narrowed or expiring operator token makes no operator.
        for limits in [json!({"projects": [pid]}), json!({"expires_in_secs": 60})] {
            let mut body = json!({"scopes": ["operator", "tokens:write"]});
            body.as_object_mut()
                .unwrap()
                .extend(limits.as_object().unwrap().clone());
            let (_, t) = call(
                api.token.clone(),
                Method::POST,
                "/v1/tokens".into(),
                Some(body),
            )
            .await;
            let tok = t["token"].as_str().unwrap().to_owned();
            let (st, _) = call(
                tok.clone(),
                Method::POST,
                "/v1/principals".into(),
                Some(json!({"name": "mallory", "operator": true})),
            )
            .await;
            assert_eq!(st, 403, "{name}: {limits}");
        }

        // Expiry is read strictly.
        for bad in [
            json!("60"),
            json!(60.0),
            json!(0),
            json!(u64::MAX),
            json!(i64::MAX),
        ] {
            let (st, v) = call(
                api.token.clone(),
                Method::POST,
                "/v1/tokens".into(),
                Some(json!({"scopes": ["machines:read"], "expires_in_secs": bad})),
            )
            .await;
            assert_eq!(
                (st, v["error"]["field"].as_str()),
                (400, Some("expires_in_secs")),
                "{name}: {bad}"
            );
        }

        // Names never look like IDs.
        let (st, _) = call(
            api.token.clone(),
            Method::POST,
            "/v1/principals".into(),
            Some(json!({"name": "prn_aaaaaaaaaaaaaaaaaaaa"})),
        )
        .await;
        assert_eq!(st, 400, "{name}");

        // The same membership set twice at once: both done.
        let al = api
            .post("/v1/principals", "unused", json!({"name": "alice"}))
            .await;
        let alice = al["principal"]["id"].as_str().unwrap().to_owned();
        for _ in 0..10 {
            let path = format!("/v1/projects/{pid}/members/{alice}");
            let (a, b) = tokio::join!(
                call(
                    api.token.clone(),
                    Method::PUT,
                    path.clone(),
                    Some(json!({"role": "viewer"}))
                ),
                call(
                    api.token.clone(),
                    Method::PUT,
                    path.clone(),
                    Some(json!({"role": "viewer"}))
                ),
            );
            assert_eq!((a.0, b.0), (200, 200), "{name}: {a:?} {b:?}");
        }
        // Removed by name: the event names the ID.
        let (st, _) = call(
            api.token.clone(),
            Method::DELETE,
            format!("/v1/projects/{pid}/members/alice"),
            None,
        )
        .await;
        assert_eq!(st, 204);
        let ev = api.get("/v1/events?limit=1000").await;
        let removed = ev["events"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["kind"] == "project.member_removed")
            .unwrap()
            .clone();
        assert_eq!(removed["subject"], alice.as_str(), "{name}");
        api.down().await;
    }
}

/// A stream sees a project's events from the moment its principal joins.
#[tokio::test]
async fn a_stream_follows_its_principals_membership() {
    for (name, db, _d) in common::dbs().await {
        let mut api = TestApi::start(db).await;
        let p = api.post("/v1/projects", "q", json!({"name": "q"})).await;
        let q = p["id"].as_str().unwrap().to_owned();
        let al = api
            .post("/v1/principals", "unused", json!({"name": "alice"}))
            .await;
        let alice = al["principal"]["id"].as_str().unwrap().to_owned();
        let tok = al["token"]["token"].as_str().unwrap().to_owned();
        let mut resp = api
            .http
            .get(format!("{}/v1/events/stream", api.url))
            .bearer_auth(&tok)
            .send()
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        // Joined, then another event of q at once (well within 10 s).
        api.call(
            &api.token,
            Method::PUT,
            &format!("/v1/projects/{q}/members/{alice}"),
            None,
            Some(json!({"role": "viewer"})),
        )
        .await;
        let (st, _) = api
            .call(
                &api.token,
                Method::PUT,
                &format!("/v1/projects/{q}/members/{alice}"),
                None,
                Some(json!({"role": "member"})),
            )
            .await;
        assert_eq!(st, 200);
        let mut buf = String::new();
        let mut kinds = vec![];
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while kinds.len() < 2 && tokio::time::Instant::now() < deadline {
            if let Ok(Ok(Some(c))) =
                tokio::time::timeout(Duration::from_millis(500), resp.chunk()).await
            {
                buf.push_str(&String::from_utf8_lossy(&c));
            }
            while let Some(i) = buf.find("\n\n") {
                let block: String = buf.drain(..i + 2).collect();
                if let Some(k) = block.lines().find_map(|l| l.strip_prefix("event:")) {
                    kinds.push(k.trim().to_owned());
                }
            }
        }
        assert_eq!(
            kinds,
            ["project.member_set", "project.member_set"],
            "{name}"
        );
        drop(resp);
        api.down().await;
    }
}

#[tokio::test]
async fn a_failed_image_deletion_can_be_asked_for_again() {
    for (name, db, _d) in common::dbs().await {
        let node = TestNode::start().await;
        let mut api = TestApi::start(db).await;
        let s = api.setup(&node).await;
        let i = api
            .post(
                &format!("/v1/projects/{}/images", s.project),
                "img",
                json!({"name": "spare", "reference": "registry.example/spare:1"}),
            )
            .await;
        let img = i["image"]["id"].as_str().unwrap().to_owned();
        let path = format!("/v1/images/{img}");
        api.wait("ready", &path, |v| v["state"] == "ready").await;
        node.images.fail_next_delete();
        let (st, d) = api
            .call(&api.token, Method::DELETE, &path, Some("d1"), None)
            .await;
        assert_eq!(st, 202, "{name}");
        let op = d["operation"]["id"]
            .as_str()
            .or(d["id"].as_str())
            .unwrap()
            .to_owned();
        api.wait("failed", &path, |v| v["state"] == "failed").await;
        api.wait(
            "the operation failed",
            &format!("/v1/operations/{op}"),
            |v| v["state"] == "failed",
        )
        .await;
        assert!(node.images.has(&img), "{name}");
        let (st, _) = api
            .call(&api.token, Method::DELETE, &path, Some("d2"), None)
            .await;
        assert_eq!(st, 202, "{name}");
        api.wait("deleted", &path, |v| v["state"] == "deleted")
            .await;
        assert!(!node.images.has(&img), "{name}");
        api.down().await;
    }
}

/// A deletion that failed on the node while no towa-api saw it, and whose operation is past the
/// node's retention (no longer in its state): the node answers the same ID with the failed
/// operation, and the image goes back to failed instead of staying deleting.
#[tokio::test]
async fn a_deletion_that_failed_unseen_ends_in_failed() {
    use towa_node_proto::v1::node_client::NodeClient;
    use towa_node_proto::v1::{
        DeleteImage, OperationSpec, OperationState, StartOperationRequest, operation_spec,
    };
    for (name, db, _d) in common::dbs().await {
        let mut node = TestNode::start().await;
        node.operation_retention = Duration::ZERO;
        node.down().await;
        node.up().await;
        let mut api = TestApi::start(db).await;
        let s = api.setup(&node).await;
        let i = api
            .post(
                &format!("/v1/projects/{}/images", s.project),
                "img",
                json!({"name": "spare", "reference": "registry.example/spare:1"}),
            )
            .await;
        let img = i["image"]["id"].as_str().unwrap().to_owned();
        let path = format!("/v1/images/{img}");
        api.wait("ready", &path, |v| v["state"] == "ready").await;
        // Asked for while the node is away; towa-api goes away before it is back.
        node.down().await;
        let (st, _) = api
            .call(&api.token, Method::DELETE, &path, Some("d1"), None)
            .await;
        assert_eq!(st, 202, "{name}");
        api.down().await;
        let op: String = sqlx::query_scalar("SELECT delete_op FROM images WHERE id = $1")
            .bind(&img)
            .fetch_one(&api.db.pool)
            .await
            .unwrap();
        node.up().await;
        node.images.fail_next_delete();
        // What the loop would have started before dying.
        let mut c = NodeClient::connect(node.endpoint()).await.unwrap();
        let start = StartOperationRequest {
            id: op.clone(),
            spec: Some(OperationSpec {
                kind: Some(operation_spec::Kind::DeleteImage(DeleteImage {
                    image_id: img.clone(),
                })),
            }),
        };
        let mut failed = false;
        for _ in 0..100 {
            let o = c.start_operation(start.clone()).await.unwrap().into_inner();
            if o.state() == OperationState::Failed {
                failed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(failed, "{name}");
        // Past the node's retention.
        tokio::time::sleep(Duration::from_millis(1100)).await;
        api.up().await;
        api.wait("failed", &path, |v| v["state"] == "failed").await;
        assert!(node.images.has(&img), "{name}");
        api.down().await;
    }
}
