//! towa-api with a towa-node: the desired state reaches the node and the
//! node's report comes back, across restarts of either side, on SQLite and
//! PostgreSQL alike.
#![allow(clippy::too_many_lines, clippy::cognitive_complexity)] // a test reads as one scenario

mod common;

use common::stack::*;
use reqwest::Method;
use serde_json::{Value, json};
use sqlx::Row;

#[tokio::test]
async fn a_machine_converges_across_restarts_of_either_side() {
    for (name, db, _d) in common::dbs().await {
        let mut node = TestNode::start().await;
        let mut api = TestApi::start(db).await;
        let s = api.setup(&node).await;
        let machines = format!("/v1/projects/{}/machines", s.project);

        // Created once per idempotency key.
        let body = json!({"name": "m1", "template": "small"});
        let m = api.post(&machines, "create-m1", body.clone()).await;
        let id = m["id"].as_str().unwrap().to_owned();
        let again = api.post(&machines, "create-m1", body).await;
        assert_eq!(
            again["id"],
            id.as_str(),
            "{name}: a repeat made another machine"
        );
        let (st, v) = api
            .call(
                &api.token,
                Method::POST,
                &machines,
                Some("create-m1"),
                Some(json!({"name": "m2", "template": "small"})),
            )
            .await;
        assert_eq!(
            (st, v["error"]["kind"].as_str()),
            (409, Some("IDEMPOTENCY_MISMATCH")),
            "{name}"
        );
        let (st, _) = api
            .call(
                &api.token,
                Method::POST,
                &machines,
                None,
                Some(json!({"template": "small"})),
            )
            .await;
        assert_eq!(st, 400, "{name}: no Idempotency-Key");

        let path = format!("/v1/machines/{id}");
        api.wait("running", &path, |m| observed(m, "running", 1))
            .await;
        assert_eq!(node.runtime.starts(), 1);

        // Stopped, then towa-api restarts: nothing changes on the node.
        api.patch(&path, json!({"desired_state": "stopped"})).await;
        api.wait("stopped", &path, |m| observed(m, "stopped", 2))
            .await;
        api.patch(&path, json!({"desired_state": "running"})).await;
        api.wait("running", &path, |m| observed(m, "running", 3))
            .await;
        api.down().await;
        api.up().await;
        tokio::time::sleep(std::time::Duration::from_millis(600)).await;
        api.wait("still running", &path, |m| observed(m, "running", 3))
            .await;
        assert_eq!(
            node.runtime.starts(),
            2,
            "{name}: a towa-api restart restarted the machine"
        );

        // towa-node restarts: adopted, not started again.
        node.down().await;
        node.up().await;
        tokio::time::sleep(std::time::Duration::from_millis(600)).await;
        api.wait("adopted", &path, |m| observed(m, "running", 3))
            .await;
        assert_eq!(
            node.runtime.starts(),
            2,
            "{name}: a towa-node restart restarted the machine"
        );

        // A change while the node is away is accepted, and done when it is back.
        node.down().await;
        api.patch(&path, json!({"desired_state": "stopped"})).await;
        node.up().await;
        api.wait("stopped after the node came back", &path, |m| {
            observed(m, "stopped", 4)
        })
        .await;

        // Only desired_state changes; a conditional change checks the generation.
        let (st, v) = api
            .call(
                &api.token,
                Method::PATCH,
                &path,
                None,
                Some(json!({"name": "x"})),
            )
            .await;
        assert_eq!(
            (st, v["error"]["field"].as_str()),
            (400, Some("name")),
            "{name}"
        );
        let r = api
            .http
            .patch(format!("{}{path}", api.url))
            .bearer_auth(&api.token)
            .header("If-Match", "3")
            .json(&json!({"desired_state": "running"}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 412, "{name}");

        // An image in use cannot go.
        let (st, _) = api
            .call(
                &api.token,
                Method::DELETE,
                &format!("/v1/images/{}", s.image),
                Some("del-img"),
                None,
            )
            .await;
        assert_eq!(st, 409, "{name}");

        // Deleted: gone from the node, forgotten here, the name free again.
        let (st, _) = api
            .call(&api.token, Method::DELETE, &path, None, None)
            .await;
        assert_eq!(st, 202);
        api.wait("forgotten", &path, |m| m["forgotten"] == true)
            .await;
        assert_eq!(
            node.runtime.observed(&id),
            towa_node::runtime::Observed::Absent,
            "{name}"
        );
        let list = api.get(&machines).await;
        assert_eq!(list["machines"].as_array().unwrap().len(), 0, "{name}");
        api.post(
            &machines,
            "create-m1-again",
            json!({"name": "m1", "template": "small"}),
        )
        .await;

        // The events tell the story, with who asked.
        let ev = api.get("/v1/events?limit=1000").await;
        let kinds: Vec<&str> = ev["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["kind"].as_str().unwrap())
            .collect();
        for k in [
            "node.registered",
            "image.ready",
            "machine.created",
            "machine.observed",
            "machine.desired",
            "machine.deleted",
        ] {
            assert!(kinds.contains(&k), "{name}: no {k} in {kinds:?}");
        }
        let created = ev["events"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["kind"] == "machine.created")
            .unwrap();
        assert!(
            created["token"].as_str().unwrap().starts_with("tok_"),
            "{name}: {created}"
        );
        api.down().await;
        node.down().await;
    }
}

#[tokio::test]
async fn an_import_interrupted_by_a_restart_is_done_once() {
    for (name, db, _d) in common::dbs().await {
        let node = TestNode::start().await;
        let mut api = TestApi::start(db).await;
        let s = api.setup(&node).await;
        let held = node.images.hold().await;
        let i = api
            .post(
                &format!("/v1/projects/{}/images", s.project),
                "image-2",
                json!({"reference": "registry.example/other:1"}),
            )
            .await;
        let image = i["image"]["id"].as_str().unwrap().to_owned();
        let op = i["operation"]["id"].as_str().unwrap().to_owned();
        // The node has started the import when towa-api goes away.
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        api.down().await;
        api.up().await;
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        drop(held);
        api.wait("ready", &format!("/v1/images/{image}"), |v| {
            v["state"] == "ready"
        })
        .await;
        let o = api
            .wait("the operation", &format!("/v1/operations/{op}"), |v| {
                v["state"] == "succeeded"
            })
            .await;
        assert!(o["finished_ms"].is_i64(), "{name}");
        // One image on the node for it, one operation.
        assert!(node.images.has(&image));
        let ops = api
            .get(&format!("/v1/projects/{}/operations", s.project))
            .await;
        let imports = ops["operations"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|o| o["subject"] == image.as_str())
            .count();
        assert_eq!(imports, 1, "{name}");

        // The same import sent again with its key: the same image and
        // operation, nothing more on the node.
        let again = api
            .post(
                &format!("/v1/projects/{}/images", s.project),
                "image-2",
                json!({"reference": "registry.example/other:1"}),
            )
            .await;
        assert_eq!(
            (
                again["image"]["id"].as_str(),
                again["operation"]["id"].as_str()
            ),
            (Some(image.as_str()), Some(op.as_str())),
            "{name}"
        );

        // Images only from allowed registries; failures are reported.
        let (st, v) = api
            .call(
                &api.token,
                Method::POST,
                &format!("/v1/projects/{}/images", s.project),
                Some("image-3"),
                Some(json!({"reference": "evil.example/x:1"})),
            )
            .await;
        assert_eq!(
            (st, v["error"]["kind"].as_str()),
            (403, Some("PERMISSION_DENIED")),
            "{name}"
        );
        let i = api
            .post(
                &format!("/v1/projects/{}/images", s.project),
                "image-4",
                json!({"reference": "registry.example/missing:1"}),
            )
            .await;
        let failed = i["image"]["id"].as_str().unwrap().to_owned();
        let v = api
            .wait("failed", &format!("/v1/images/{failed}"), |v| {
                v["state"] == "failed"
            })
            .await;
        assert_eq!(v["error"]["kind"], "SOURCE_UNAVAILABLE", "{name}");

        // Deleting an unused image.
        let (st, _) = api
            .call(
                &api.token,
                Method::DELETE,
                &format!("/v1/images/{image}"),
                Some("del-2"),
                None,
            )
            .await;
        assert_eq!(st, 202, "{name}");
        api.wait("deleted", &format!("/v1/images/{image}"), |v| {
            v["state"] == "deleted"
        })
        .await;
        assert!(!node.images.has(&image), "{name}");
        api.down().await;
    }
}

/// An image deleted while machines and templates are made from it: either
/// the deletion is refused or the making is, never both done.
#[tokio::test]
async fn an_image_is_not_deleted_from_under_a_new_machine() {
    for (name, db, _d) in common::dbs().await {
        let node = TestNode::start().await;
        let mut api = TestApi::start(db).await;
        let s = api.setup(&node).await;
        // The template goes, so only the race holds the image.
        let (st, _) = api
            .call(
                &api.token,
                Method::DELETE,
                &format!("/v1/templates/{}", s.template),
                None,
                None,
            )
            .await;
        assert_eq!(st, 204, "{name}");
        let mut images = vec![];
        for i in 0..50 {
            let r = api
                .post(&format!("/v1/projects/{}/images", s.project), &format!("img-{i}"), json!({"name": format!("i{i}"), "reference": format!("registry.example/r:{i}")}))
                .await;
            images.push(r["image"]["id"].as_str().unwrap().to_owned());
        }
        for img in &images {
            api.wait("ready", &format!("/v1/images/{img}"), |v| {
                v["state"] == "ready"
            })
            .await;
        }
        let machines = format!("/v1/projects/{}/machines", s.project);
        let templates = format!("/v1/projects/{}/templates", s.project);
        let mut both = 0;
        let res = json!({"vcpus": 1, "memory_bytes": 128 * MIB, "disk_bytes": 128 * MIB});
        for (i, img) in images.iter().enumerate() {
            // Machines are made from templates: the template goes first,
            // then the image, while a machine is made from the template.
            let pre = if i % 2 == 0 {
                let t = api.post(&templates, &format!("pre-{i}"), json!({"name": format!("t{i}"), "image": img, "runtime_class": CLASS, "resources": res})).await;
                t["id"].as_str().unwrap().to_owned()
            } else {
                String::new()
            };
            let make = async {
                if i % 2 == 0 {
                    api.call(
                        &api.token,
                        Method::POST,
                        &machines,
                        Some(&format!("m-{i}")),
                        Some(json!({"template": format!("t{i}"), "desired_state": "stopped"})),
                    )
                    .await
                } else {
                    api.call(&api.token, Method::POST, &templates, Some(&format!("t-{i}")),
                        Some(json!({"name": format!("t{i}"), "image": img, "runtime_class": CLASS, "resources": res}))).await
                }
            };
            let del = async {
                if i % 2 == 0 {
                    let (st, _) = api
                        .call(
                            &api.token,
                            Method::DELETE,
                            &format!("/v1/templates/{pre}"),
                            None,
                            None,
                        )
                        .await;
                    assert_eq!(st, 204);
                }
                api.call(
                    &api.token,
                    Method::DELETE,
                    &format!("/v1/images/{img}"),
                    Some(&format!("d-{i}")),
                    None,
                )
                .await
            };
            let ((ms, mv), (ds, dv)) = tokio::join!(make, del);
            assert!(ms == 201 || ms == 400, "{name}: {ms} {mv}");
            assert!(ds == 202 || ds == 409, "{name}: {ds} {dv}");
            assert!(
                !(ms == 201 && ds == 202),
                "{name}: image {img} deleted under a new {}",
                if i % 2 == 0 { "machine" } else { "template" }
            );
            if ms == 201 && ds == 409 {
                both += 1;
            }
        }
        eprintln!("{name}: {both} of 50 made first");
        api.down().await;
    }
}

#[tokio::test]
async fn the_same_key_at_once_makes_one_machine() {
    for (name, db, _d) in common::dbs().await {
        let node = TestNode::start().await;
        let mut api = TestApi::start(db).await;
        let s = api.setup(&node).await;
        let machines = format!("/v1/projects/{}/machines", s.project);
        let body = json!({"name": "twin", "template": "small"});
        let (a, b) = tokio::join!(
            api.call(
                &api.token,
                Method::POST,
                &machines,
                Some("same"),
                Some(body.clone())
            ),
            api.call(
                &api.token,
                Method::POST,
                &machines,
                Some("same"),
                Some(body.clone())
            ),
        );
        assert_eq!((a.0, b.0), (201, 201), "{name}: {a:?} {b:?}");
        assert_eq!(a.1["id"], b.1["id"], "{name}");
        let list = api.get(&machines).await;
        assert_eq!(list["machines"].as_array().unwrap().len(), 1, "{name}");
        api.down().await;
    }
}

#[tokio::test]
async fn a_node_that_answers_as_another_gets_nothing() {
    for (name, db, _d) in common::dbs().await {
        let mut node = TestNode::start().await;
        let mut api = TestApi::start(db).await;
        let s = api.setup(&node).await;
        // Another towa-node (another store, another id) at the same address.
        node.down().await;
        let other = tempfile::tempdir().unwrap();
        let old = std::mem::replace(&mut node.dir, other);
        node.up().await;
        let m = api
            .post(
                &format!("/v1/projects/{}/machines", s.project),
                "m",
                json!({"template": "small"}),
            )
            .await;
        let id = m["id"].as_str().unwrap().to_owned();
        api.wait("the mismatch", "/v1/events?limit=1000", |v| {
            v["events"]
                .as_array()
                .is_some_and(|e| e.iter().any(|e| e["kind"] == "node.mismatch"))
        })
        .await;
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert_eq!(
            node.runtime.starts(),
            0,
            "{name}: a machine was made on the wrong node"
        );
        // The right node back: the machine is made there.
        node.down().await;
        node.dir = old;
        node.up().await;
        api.wait("running", &format!("/v1/machines/{id}"), |m| {
            observed(m, "running", 1)
        })
        .await;
        api.down().await;
    }
}

/// One node registered twice: refused by its endpoint when spelled the same, and by its ID at
/// the first hello when spelled otherwise (the second row gets nothing, the first goes on).
#[tokio::test]
async fn a_node_registered_twice_is_refused() {
    for (name, db, _d) in common::dbs().await {
        let node = TestNode::start().await;
        let api = TestApi::start(db).await;
        let s = api.setup(&node).await;
        let (st, v) = api
            .call(
                &api.token,
                Method::POST,
                "/v1/nodes",
                Some("again"),
                Some(json!({"name": "again", "endpoint": format!("{}/", node.endpoint())})),
            )
            .await;
        assert_eq!(st, 409, "{name}: {v}");
        let alias = node.endpoint().replace("127.0.0.1", "localhost");
        let (st, v) = api
            .call(
                &api.token,
                Method::POST,
                "/v1/nodes",
                Some("alias"),
                Some(json!({"name": "alias", "endpoint": alias})),
            )
            .await;
        assert_eq!(st, 201, "{name}: {v}");
        let alias_id = v["id"].as_str().unwrap().to_owned();
        let ev = api
            .wait("the mismatch", "/v1/events?limit=1000", |v| {
                v["events"].as_array().is_some_and(|e| {
                    e.iter()
                        .any(|e| e["kind"] == "node.mismatch" && e["subject"] == alias_id)
                })
            })
            .await;
        let e = ev["events"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["kind"] == "node.mismatch")
            .unwrap()
            .clone();
        assert_eq!(e["data"]["registered_as"], s.node, "{name}: {e}");
        let n = api.get(&format!("/v1/nodes/{alias_id}")).await;
        assert_eq!(n["node_id"], Value::Null, "{name}: {n}");
        let first = api.get(&format!("/v1/nodes/{}", s.node)).await;
        assert!(first["node_id"].is_string(), "{name}: {first}");
    }
}

/// A database from before with one node registered twice: the older row keeps the node's ID,
/// the newer one learns it again (and is refused then).
#[tokio::test]
async fn the_migration_keeps_one_row_per_node_id() {
    let dir = tempfile::tempdir().unwrap();
    let urls = [
        format!("sqlite://{}/towa.db?mode=rwc", dir.path().display()),
        common::empty_pg().await,
    ];
    for url in urls {
        // The schema before nodes' IDs were unique: fifteen migrations.
        let db = towa_api::db::Db::connect_at(&url, 15).await.unwrap();
        sqlx::query(
            "INSERT INTO nodes (id, name, endpoint, node_id, hello, created_ms) VALUES \
             ('nod_old', 'old', 'http://a:1', 'n-1', NULL, 1), \
             ('nod_new', 'new', 'http://b:1', 'n-1', NULL, 2), \
             ('nod_other', 'other', 'http://c:1', 'n-2', NULL, 3)",
        )
        .execute(&db.pool)
        .await
        .unwrap();
        drop(db);
        let db = towa_api::db::Db::connect(&url).await.unwrap();
        let rows: Vec<(String, Option<String>)> =
            sqlx::query("SELECT id, node_id FROM nodes ORDER BY id")
                .fetch_all(&db.pool)
                .await
                .unwrap()
                .iter()
                .map(|r| (r.get(0), r.get(1)))
                .collect();
        assert_eq!(
            rows,
            [
                ("nod_new".to_owned(), None),
                ("nod_old".to_owned(), Some("n-1".to_owned())),
                ("nod_other".to_owned(), Some("n-2".to_owned())),
            ],
            "{url}"
        );
    }
}

/// Machines whose parent went but which the API's deletion did not get to (it is best effort,
/// after its commit): the control loop deletes them, a grandchild too, and one an image is
/// being committed from.
#[tokio::test]
async fn no_machine_outlives_its_parent() {
    for (name, db, _d) in common::dbs().await {
        let node = TestNode::start().await;
        let api = TestApi::start(db).await;
        let s = api.setup(&node).await;
        let machines = format!("/v1/projects/{}/machines", s.project);
        let mut ids = vec![];
        for key in ["p", "c", "g"] {
            let m = api.post(&machines, key, json!({"template": "small"})).await;
            ids.push(m["id"].as_str().unwrap().to_owned());
        }
        let (parent, child, grandchild) = (&ids[0], &ids[1], &ids[2]);
        let (st, _) = api
            .call(
                &api.token,
                Method::DELETE,
                &format!("/v1/machines/{parent}"),
                None,
                None,
            )
            .await;
        assert_eq!(st, 202, "{name}");
        // As if they were made by it and its deletion stopped before them.
        for (id, p) in [(child, parent), (grandchild, child)] {
            sqlx::query("UPDATE machines SET parent = $1 WHERE id = $2")
                .bind(p)
                .bind(id)
                .execute(&api.db.pool)
                .await
                .unwrap();
        }
        // An image being committed from the child does not keep it (the node orders its
        // deletion after the commit).
        sqlx::query("UPDATE machines SET committing = 1 WHERE id = $1")
            .bind(child)
            .execute(&api.db.pool)
            .await
            .unwrap();
        // The loop may have got there first.
        let _ = towa_api::control::delete_orphans(&api.db).await.unwrap();
        for id in [parent, child, grandchild] {
            api.wait("forgotten", &format!("/v1/machines/{id}"), |v| {
                v["forgotten"] == true
            })
            .await;
        }
        assert_eq!(
            towa_api::control::delete_orphans(&api.db).await.unwrap(),
            0,
            "{name}"
        );
        let ev = api.get("/v1/events?limit=1000").await;
        let with: Vec<&Value> = ev["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["kind"] == "machine.desired" && !e["data"]["with_ancestor"].is_null())
            .collect();
        assert_eq!(with.len(), 2, "{name}: {with:?}");
    }
}

/// towa-api forgot a machine on the node and died before writing it down.
#[tokio::test]
async fn a_forget_cut_short_finishes_without_making_the_machine_again() {
    use towa_node_proto::v1::node_client::NodeClient;
    use towa_node_proto::v1::{DesiredState, ForgetMachineRequest, MachineSpec, PutMachineRequest};
    for (name, db, _d) in common::dbs().await {
        let node = TestNode::start().await;
        let mut api = TestApi::start(db).await;
        let s = api.setup(&node).await;
        let m = api
            .post(
                &format!("/v1/projects/{}/machines", s.project),
                "m",
                json!({"template": "small"}),
            )
            .await;
        let id = m["id"].as_str().unwrap().to_owned();
        let path = format!("/v1/machines/{id}");
        api.wait("running", &path, |m| observed(m, "running", 1))
            .await;
        api.down().await;
        // What the loop would have done before dying: delete and forget.
        let mut c = NodeClient::connect(node.endpoint()).await.unwrap();
        c.put_machine(PutMachineRequest {
            spec: Some(MachineSpec {
                id: id.clone(),
                generation: 2,
                desired: DesiredState::Deleted as i32,
                ..Default::default()
            }),
        })
        .await
        .unwrap();
        for _ in 0..100 {
            if c.forget_machine(ForgetMachineRequest { id: id.clone() })
                .await
                .is_ok()
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        sqlx::query("UPDATE machines SET desired = 'deleted', generation = 2 WHERE id = $1")
            .bind(&id)
            .execute(&api.db.pool)
            .await
            .unwrap();
        api.up().await;
        api.wait("forgotten", &path, |m| m["forgotten"] == true)
            .await;
        assert_eq!(
            node.runtime.starts(),
            1,
            "{name}: the machine was made again"
        );
        api.down().await;
    }
}

#[tokio::test]
async fn roles_and_scopes_bound_what_a_token_does() {
    for (name, db, _d) in common::dbs().await {
        let node = TestNode::start().await;
        let mut api = TestApi::start(db).await;
        let s = api.setup(&node).await;
        let p = api
            .post("/v1/principals", "unused", json!({"name": "alice"}))
            .await;
        let alice = p["principal"]["id"].as_str().unwrap().to_owned();
        let alice_token = p["token"]["token"].as_str().unwrap().to_owned();
        let machines = format!("/v1/projects/{}/machines", s.project);
        // Not a member: the project is not there for her.
        let (st, _) = api
            .call(&alice_token, Method::GET, &machines, None, None)
            .await;
        assert_eq!(st, 404, "{name}");
        // A viewer reads, does not create.
        let (st, _) = api
            .call(
                &api.token,
                Method::PUT,
                &format!("/v1/projects/{}/members/{alice}", s.project),
                None,
                Some(json!({"role": "viewer"})),
            )
            .await;
        assert_eq!(st, 200);
        let (st, _) = api
            .call(&alice_token, Method::GET, &machines, None, None)
            .await;
        assert_eq!(st, 200, "{name}");
        let (st, _) = api
            .call(
                &alice_token,
                Method::POST,
                &machines,
                Some("a1"),
                Some(json!({"template": "small"})),
            )
            .await;
        assert_eq!(st, 404, "{name}: a viewer created a machine");
        // A member creates; her narrowed token without machines:write does not.
        api.call(
            &api.token,
            Method::PUT,
            &format!("/v1/projects/{}/members/{alice}", s.project),
            None,
            Some(json!({"role": "member"})),
        )
        .await;
        let (st, _) = api
            .call(
                &alice_token,
                Method::POST,
                &machines,
                Some("a2"),
                Some(json!({"template": "small"})),
            )
            .await;
        assert_eq!(st, 201, "{name}");
        let (st, t) = api
            .call(
                &alice_token,
                Method::POST,
                "/v1/tokens",
                None,
                Some(json!({"scopes": ["machines:read"]})),
            )
            .await;
        assert_eq!(st, 201);
        let read_only = t["token"].as_str().unwrap().to_owned();
        let (st, v) = api
            .call(
                &read_only,
                Method::POST,
                &machines,
                Some("a3"),
                Some(json!({"template": "small"})),
            )
            .await;
        assert_eq!(
            (st, v["error"]["kind"].as_str()),
            (403, Some("PERMISSION_DENIED")),
            "{name}"
        );
        // A token for a project by name reaches it (kept as its ID).
        let (st, t) = api
            .call(
                &alice_token,
                Method::POST,
                "/v1/tokens",
                None,
                Some(json!({"scopes": ["machines:read"], "projects": ["p"]})),
            )
            .await;
        assert_eq!(st, 201, "{name}");
        let (_, list) = api
            .call(&alice_token, Method::GET, "/v1/tokens", None, None)
            .await;
        let shown = list["tokens"]
            .as_array()
            .unwrap()
            .iter()
            .find(|x| x["id"] == t["id"])
            .unwrap()
            .clone();
        assert_eq!(
            shown["projects"][0].as_str(),
            Some(s.project.as_str()),
            "{name}: {shown}"
        );
        let (st, _) = api
            .call(
                t["token"].as_str().unwrap(),
                Method::GET,
                &machines,
                None,
                None,
            )
            .await;
        assert_eq!(st, 200, "{name}");
        let (st, _) = api
            .call(
                &alice_token,
                Method::POST,
                "/v1/tokens",
                None,
                Some(json!({"scopes": ["machines:read"], "projects": ["nope"]})),
            )
            .await;
        assert_eq!(st, 400, "{name}");
        // A project she is not in is answered as one that is not there.
        api.post("/v1/projects", "secret", json!({"name": "secret"}))
            .await;
        let ask = |p: &'static str| {
            api.call(
                &alice_token,
                Method::POST,
                "/v1/tokens",
                None,
                Some(json!({"scopes": ["machines:read"], "projects": [p]})),
            )
        };
        let (a, b) = (ask("secret").await, ask("nope2").await);
        assert_eq!(
            (a.0, a.1["error"]["kind"].clone()),
            (b.0, b.1["error"]["kind"].clone()),
            "{name}"
        );
        assert_eq!(
            a.1["error"]["message"]
                .as_str()
                .map(|m| m.replace("secret", "nope2")),
            b.1["error"]["message"].as_str().map(str::to_owned),
            "{name}"
        );
        // Operators only: nodes, registries, principals.
        let (st, _) = api
            .call(&alice_token, Method::GET, "/v1/nodes", None, None)
            .await;
        assert_eq!(st, 403, "{name}");
        // Her events: her project's only, never the operator's.
        let ev = api
            .call(
                &alice_token,
                Method::GET,
                "/v1/events?limit=1000",
                None,
                None,
            )
            .await
            .1;
        assert!(
            ev["events"]
                .as_array()
                .unwrap()
                .iter()
                .all(|e| e["project"] == s.project.as_str()),
            "{name}"
        );
        let _ = Value::Null;
        api.down().await;
    }
}

/// A declaration the node refuses: told apart from the node's report, not
/// sent again, and gone once a later one is accepted; an error left by a
/// towa-api that died is cleared by the next.
#[tokio::test]
async fn a_refused_declaration_is_kept_apart_and_cleared() {
    for (name, db, _d) in common::dbs().await {
        let node = TestNode::start().await;
        let mut api = TestApi::start(db).await;
        let s = api.setup(&node).await;
        let m = api
            .post(
                &format!("/v1/projects/{}/machines", s.project),
                "m",
                json!({"template": "small"}),
            )
            .await;
        let id = m["id"].as_str().unwrap().to_owned();
        let path = format!("/v1/machines/{id}");
        api.wait("running", &path, |m| observed(m, "running", 1))
            .await;

        // A declaration with a class the node does not have (no API makes
        // one; the database does).
        api.down().await;
        sqlx::query("UPDATE machines SET runtime_class = 'nope', generation = 2 WHERE id = $1")
            .bind(&id)
            .execute(&api.db.pool)
            .await
            .unwrap();
        api.up().await;
        let v = api
            .wait("refused", &path, |m| !m["declaration_error"].is_null())
            .await;
        assert_eq!(v["declaration_error"]["kind"], "UNSUPPORTED", "{name}: {v}");
        assert_eq!(v["declaration_rejected"], true, "{name}: {v}");
        assert!(v["observed"]["error"].is_null(), "{name}: {v}");
        assert_eq!(v["observed"]["phase"], "running", "{name}");
        tokio::time::sleep(std::time::Duration::from_millis(600)).await;
        let ev = api.get("/v1/events?limit=1000").await;
        let refused = ev["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["kind"] == "machine.rejected")
            .count();
        assert_eq!(refused, 1, "{name}: told more than once");
        assert_eq!(node.runtime.starts(), 1, "{name}");

        // Put right: accepted, the error gone.
        sqlx::query("UPDATE machines SET runtime_class = $1, generation = 3, desired = 'stopped' WHERE id = $2")
            .bind(CLASS)
            .bind(&id)
            .execute(&api.db.pool)
            .await
            .unwrap();
        api.wait("accepted", &path, |m| {
            observed(m, "stopped", 3) && m["declaration_error"].is_null()
        })
        .await;
        let v = api.get(&path).await;
        assert_eq!(
            v["declaration_rejected"], false,
            "{name}: a new declaration: {v}"
        );

        // An error left behind for a declaration the node has.
        api.down().await;
        sqlx::query("UPDATE machines SET declaration_error = '{\"kind\":\"GUEST_UNREACHABLE\"}' WHERE id = $1")
            .bind(&id)
            .execute(&api.db.pool)
            .await
            .unwrap();
        api.up().await;
        api.wait("cleared", &path, |m| m["declaration_error"].is_null())
            .await;
        api.down().await;
    }
}

/// A machine's hostname is decided at creation, from its name or else its id, and declared
/// with it ever after; a machine made while its node took none is declared without one (the
/// node makes it from the id), also once the node takes them.
#[tokio::test]
async fn a_machine_is_declared_with_the_hostname_decided_at_creation() {
    for (name, db, _d) in common::dbs().await {
        let mut node = TestNode::start().await;
        let api = TestApi::start(db).await;
        let s = api.setup(&node).await;
        let machines = format!("/v1/projects/{}/machines", s.project);
        let named = api
            .post(
                &machines,
                "m-named",
                json!({"template": s.template, "name": "dev-box"}),
            )
            .await;
        assert_eq!(named["hostname"], "dev-box", "{name}: {named}");
        let unnamed = api
            .post(&machines, "m-unnamed", json!({"template": s.template}))
            .await;
        let id = unnamed["id"].as_str().unwrap().to_owned();
        assert_eq!(
            unnamed["hostname"].as_str(),
            Some(towa_node_proto::hostname_from(&id).as_str()),
            "{name}: {unnamed}"
        );
        for m in [&named, &unnamed] {
            let mid = m["id"].as_str().unwrap();
            api.wait("running", &format!("/v1/machines/{mid}"), |v| {
                observed(v, "running", 1)
            })
            .await;
            assert_eq!(
                node.runtime.started_with(mid).unwrap().hostname,
                m["hostname"].as_str().unwrap(),
                "{name}"
            );
        }

        // Made while the node took no hostname: none, then or later.
        node.down().await;
        sqlx::query("UPDATE nodes SET hello = REPLACE(hello, $1, 'machine.nothing') WHERE id = $2")
            .bind(towa_node_proto::capability::MACHINE_HOSTNAME)
            .bind(&s.node)
            .execute(&api.db.pool)
            .await
            .unwrap();
        let old = api
            .post(
                &machines,
                "m-old",
                json!({"template": s.template, "name": "old"}),
            )
            .await;
        assert_eq!(old["hostname"], Value::Null, "{name}: {old}");
        let oid = old["id"].as_str().unwrap().to_owned();
        node.up().await;
        api.wait("running", &format!("/v1/machines/{oid}"), |v| {
            observed(v, "running", 1)
        })
        .await;
        assert_eq!(
            node.runtime.started_with(&oid).unwrap().hostname,
            "",
            "{name}"
        );
        // Stopped and started again with the node that takes them: the same declaration.
        api.patch(
            &format!("/v1/machines/{oid}"),
            json!({"desired_state": "stopped"}),
        )
        .await;
        api.wait("stopped", &format!("/v1/machines/{oid}"), |v| {
            observed(v, "stopped", 2)
        })
        .await;
        api.patch(
            &format!("/v1/machines/{oid}"),
            json!({"desired_state": "running"}),
        )
        .await;
        let m = api
            .wait("running", &format!("/v1/machines/{oid}"), |v| {
                observed(v, "running", 3)
            })
            .await;
        assert_eq!(m["declaration_error"], Value::Null, "{name}: {m}");
        assert_eq!(m["hostname"], Value::Null, "{name}: {m}");
        assert_eq!(
            node.runtime.started_with(&oid).unwrap().hostname,
            "",
            "{name}"
        );

        // The node went back to a version without hostnames: a machine with one is not
        // declared stopped (the node would keep it without), but it is deleted all the same.
        sqlx::query("UPDATE nodes SET hello = REPLACE(hello, $1, 'machine.nothing') WHERE id = $2")
            .bind(towa_node_proto::capability::MACHINE_HOSTNAME)
            .bind(&s.node)
            .execute(&api.db.pool)
            .await
            .unwrap();
        let nid = named["id"].as_str().unwrap();
        let npath = format!("/v1/machines/{nid}");
        api.patch(&npath, json!({"desired_state": "stopped"})).await;
        let m = api
            .wait("refused", &npath, |v| !v["declaration_error"].is_null())
            .await;
        assert_eq!(m["observed"]["generation"], 1, "{name}: {m}");
        let (st, _) = api
            .call(&api.token, Method::DELETE, &npath, None, None)
            .await;
        assert_eq!(st, 202, "{name}");
        api.wait("forgotten", &npath, |v| v["forgotten"] == true)
            .await;
    }
}
