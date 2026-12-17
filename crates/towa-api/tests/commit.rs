//! Commits and tags through towa-api (stage 1g) on the fake stack: an image from a stopped
//! machine, what is refused, a machine held while its disk is committed, a tag moved by a
//! commit, and templates that follow a tag. On SQLite and PostgreSQL.
#![allow(clippy::too_many_lines, clippy::cognitive_complexity)] // a test reads as one scenario

mod common;

use common::stack::*;
use reqwest::Method;
use serde_json::json;
use towa_node::runtime::Observed;
use towa_node_proto::v1::GetStateRequest;
use towa_node_proto::v1::node_client::NodeClient;

async fn stopped_machine(api: &TestApi, s: &Setup, key: &str) -> String {
    let m = api
        .post(
            &format!("/v1/projects/{}/machines", s.project),
            key,
            json!({"template": s.template, "desired_state": "stopped"}),
        )
        .await;
    let id = m["id"].as_str().unwrap().to_owned();
    api.wait("stopped", &format!("/v1/machines/{id}"), |v| {
        observed(v, "stopped", 1)
    })
    .await;
    id
}

#[tokio::test]
async fn a_stopped_machine_is_committed_and_tagged() {
    for (name, db, _d) in common::dbs().await {
        let node = TestNode::start().await;
        let api = TestApi::start(db).await;
        let s = api.setup(&node).await;
        // Not a running machine.
        let m = api
            .post(
                &format!("/v1/projects/{}/machines", s.project),
                "m-run",
                json!({"template": s.template}),
            )
            .await;
        let running = m["id"].as_str().unwrap().to_owned();
        api.wait("running", &format!("/v1/machines/{running}"), |v| {
            observed(v, "running", 1)
        })
        .await;
        let (st, v) = api
            .call(
                &api.token,
                Method::POST,
                &format!("/v1/machines/{running}/commit"),
                Some("c-run"),
                Some(json!({})),
            )
            .await;
        assert_eq!(
            (st, v["error"]["kind"].as_str()),
            (409, Some("FAILED_PRECONDITION")),
            "{name}: {v}"
        );

        let id = stopped_machine(&api, &s, "m-1").await;
        // Held: the commit waits on the node, and the machine may not change meanwhile.
        let gate = node.images.hold().await;
        let c = api
            .post(
                &format!("/v1/machines/{id}/commit"),
                "c-1",
                json!({"name": "dev", "tag": "latest"}),
            )
            .await;
        let image = c["image"]["id"].as_str().unwrap().to_owned();
        assert_eq!(c["image"]["state"], "importing", "{name}: {c}");
        assert_eq!(c["image"]["parent"], s.image.as_str(), "{name}: {c}");
        assert_eq!(c["image"]["source_machine"], id.as_str(), "{name}: {c}");
        assert_eq!(c["operation"]["kind"], "commit_image", "{name}: {c}");
        let (st, v) = api
            .call(
                &api.token,
                Method::PATCH,
                &format!("/v1/machines/{id}"),
                None,
                Some(json!({"desired_state": "running"})),
            )
            .await;
        assert_eq!(st, 409, "{name}: {v}");
        assert!(
            v["error"]["message"]
                .as_str()
                .unwrap()
                .contains("committed"),
            "{name}: {v}"
        );
        drop(gate);
        let img = api
            .wait("ready", &format!("/v1/images/{image}"), |v| {
                v["state"] == "ready"
            })
            .await;
        assert_eq!(img["guest_written"], false, "{name}: {img}");
        assert_eq!(img["reference"], format!("machine:{id}"), "{name}");
        // The tag moved once the image was ready.
        let t = api
            .get(&format!("/v1/projects/{}/image-tags/latest", s.project))
            .await;
        assert_eq!(t["image"], image.as_str(), "{name}: {t}");
        // And the machine may change again.
        api.patch(
            &format!("/v1/machines/{id}"),
            json!({"desired_state": "running"}),
        )
        .await;
        api.wait("running", &format!("/v1/machines/{id}"), |v| {
            observed(v, "running", 2)
        })
        .await;

        // A template that follows the tag, and one that does not.
        let follow = api
            .post(
                &format!("/v1/projects/{}/templates", s.project),
                "t-follow",
                json!({"name": "follow", "image_tag": "latest", "runtime_class": CLASS,
                       "resources": {"vcpus": 1, "memory_bytes": 256 * MIB, "disk_bytes": 1024 * MIB}}),
            )
            .await;
        assert_eq!(follow["image_tag"], "latest", "{name}: {follow}");
        let child = api
            .post(
                &format!("/v1/projects/{}/machines", s.project),
                "m-child",
                json!({"template": "follow"}),
            )
            .await;
        assert_eq!(child["image"], image.as_str(), "{name}: {child}");

        // A second commit moves the tag; the next machine takes the new image, the first keeps
        // its own.
        api.patch(
            &format!("/v1/machines/{id}"),
            json!({"desired_state": "stopped"}),
        )
        .await;
        api.wait("stopped", &format!("/v1/machines/{id}"), |v| {
            observed(v, "stopped", 3)
        })
        .await;
        let c2 = api
            .post(
                &format!("/v1/machines/{id}/commit"),
                "c-2",
                json!({"tag": "latest"}),
            )
            .await;
        let image2 = c2["image"]["id"].as_str().unwrap().to_owned();
        api.wait("ready", &format!("/v1/images/{image2}"), |v| {
            v["state"] == "ready"
        })
        .await;
        api.wait(
            "moved",
            &format!("/v1/projects/{}/image-tags/latest", s.project),
            |v| v["image"] == image2.as_str(),
        )
        .await;
        let child2 = api
            .post(
                &format!("/v1/projects/{}/machines", s.project),
                "m-child2",
                json!({"template": "follow"}),
            )
            .await;
        assert_eq!(child2["image"], image2.as_str(), "{name}: {child2}");
        let first = api
            .get(&format!("/v1/machines/{}", child["id"].as_str().unwrap()))
            .await;
        assert_eq!(first["image"], image.as_str(), "{name}");

        // The first image: no tag names it, a following template does not pin it, but a
        // machine does.
        let (st, v) = api
            .call(
                &api.token,
                Method::DELETE,
                &format!("/v1/images/{image}"),
                Some("del-1"),
                None,
            )
            .await;
        assert_eq!(st, 409, "{name}: {v}");
        // A tag pins the second.
        let (st, _) = api
            .call(
                &api.token,
                Method::DELETE,
                &format!("/v1/images/{image2}"),
                Some("del-2"),
                None,
            )
            .await;
        assert_eq!(st, 409, "{name}");
        // Tags by hand: moved, listed, removed.
        let (st, v) = api
            .call(
                &api.token,
                Method::PUT,
                &format!("/v1/projects/{}/image-tags/stable", s.project),
                Some("tag-1"),
                Some(json!({"image": "dev"})),
            )
            .await;
        assert_eq!(
            (st, v["image"].as_str()),
            (200, Some(image.as_str())),
            "{name}: {v}"
        );
        let l = api
            .get(&format!("/v1/projects/{}/image-tags", s.project))
            .await;
        let tags: Vec<&str> = l["tags"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["tag"].as_str().unwrap())
            .collect();
        assert_eq!(tags, ["latest", "stable"], "{name}");
        let (st, _) = api
            .call(
                &api.token,
                Method::DELETE,
                &format!("/v1/projects/{}/image-tags/latest", s.project),
                None,
                None,
            )
            .await;
        assert_eq!(st, 200, "{name}");
        // The following template now names no image.
        let (st, v) = api
            .call(
                &api.token,
                Method::POST,
                &format!("/v1/projects/{}/machines", s.project),
                Some("m-child3"),
                Some(json!({"template": "follow"})),
            )
            .await;
        assert_eq!(
            (st, v["error"]["kind"].as_str()),
            (409, Some("IMAGE_NOT_FOUND")),
            "{name}: {v}"
        );

        let kinds: Vec<String> = api.get("/v1/events?after=0&limit=1000").await["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["kind"].as_str().unwrap().to_owned())
            .collect();
        for k in ["image.committing", "image.tagged", "image.untagged"] {
            assert!(kinds.iter().any(|x| x == k), "{name}: no {k}");
        }
    }
}

/// A machine an image is being committed from can be deleted: the node finishes the commit,
/// then deletes the machine, and the image is ready. A deletion the node has before the commit
/// fails the image (the node refuses the commit), and the image does not stay importing.
#[tokio::test]
async fn a_committing_machine_is_deleted_after_its_commit() {
    for (name, db, _d) in common::dbs().await {
        let mut node = TestNode::start().await;
        let api = TestApi::start(db).await;
        let s = api.setup(&node).await;
        let id = stopped_machine(&api, &s, "m-1").await;
        let path = format!("/v1/machines/{id}");
        let gate = node.images.hold().await;
        let c = api
            .post(&format!("{path}/commit"), "c-1", json!({"tag": "t"}))
            .await;
        let image = c["image"]["id"].as_str().unwrap().to_owned();
        let op = c["operation"]["id"].as_str().unwrap().to_owned();
        // The node has the commit (held there) before it has the deletion.
        let mut client = NodeClient::connect(node.endpoint()).await.unwrap();
        let mut started = false;
        for _ in 0..200 {
            let st = client
                .get_state(GetStateRequest::default())
                .await
                .unwrap()
                .into_inner();
            if st.operations.iter().any(|o| o.id == op) {
                started = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(started, "{name}: the node never had the commit");
        let (st, v) = api
            .call(&api.token, Method::DELETE, &path, None, None)
            .await;
        assert_eq!(st, 202, "{name}: {v}");
        assert_eq!(v["desired_state"], "deleted", "{name}: {v}");
        // The node waits for the commit: the disk stays.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let m = api.get(&path).await;
        assert_eq!(m["forgotten"], false, "{name}: {m}");
        assert_eq!(
            node.runtime.observed(&id),
            Observed::Stopped,
            "{name}: deleted during the commit"
        );
        drop(gate);
        let img = api
            .wait("ready", &format!("/v1/images/{image}"), |v| {
                v["state"] == "ready"
            })
            .await;
        assert_eq!(img["source_machine"], id.as_str(), "{name}");
        api.wait("forgotten", &path, |m| m["forgotten"] == true)
            .await;
        let t = api
            .get(&format!("/v1/projects/{}/image-tags/t", s.project))
            .await;
        assert_eq!(t["image"], image.as_str(), "{name}: {t}");

        // The node away: the commit and the deletion both wait for it. The deletion reaches
        // it first, and the commit is refused: the image fails.
        let id2 = stopped_machine(&api, &s, "m-2").await;
        let path2 = format!("/v1/machines/{id2}");
        node.down().await;
        let c = api.post(&format!("{path2}/commit"), "c-2", json!({})).await;
        let image2 = c["image"]["id"].as_str().unwrap().to_owned();
        let (st, v) = api
            .call(&api.token, Method::DELETE, &path2, None, None)
            .await;
        assert_eq!(st, 202, "{name}: {v}");
        node.up().await;
        let img = api
            .wait("failed", &format!("/v1/images/{image2}"), |v| {
                v["state"] == "failed"
            })
            .await;
        // Refused as not stopped, or as gone once the node has deleted it.
        assert!(
            ["MACHINE_NOT_STOPPED", "MACHINE_NOT_FOUND"]
                .contains(&img["error"]["kind"].as_str().unwrap()),
            "{name}: {img}"
        );
        api.wait("forgotten", &path2, |m| m["forgotten"] == true)
            .await;
        let committing: i64 = sqlx::query("SELECT committing FROM machines WHERE id = $1")
            .bind(&id2)
            .fetch_one(&api.db.pool)
            .await
            .map(|r| sqlx::Row::get(&r, 0))
            .unwrap();
        assert_eq!(committing, 0, "{name}");
    }
}

#[tokio::test]
async fn an_image_a_guest_wrote_is_marked_so() {
    for (name, db, _d) in common::dbs().await {
        let node = TestNode::start().await;
        node.runtime.set_guest_blocks();
        let api = TestApi::start(db).await;
        let s = api.setup(&node).await;
        let id = stopped_machine(&api, &s, "m-1").await;
        let c = api
            .post(&format!("/v1/machines/{id}/commit"), "c-1", json!({}))
            .await;
        let image = c["image"]["id"].as_str().unwrap().to_owned();
        assert_eq!(c["image"]["guest_written"], true, "{name}: {c}");
        let img = api
            .wait("ready", &format!("/v1/images/{image}"), |v| {
                v["state"] == "ready"
            })
            .await;
        assert_eq!(img["guest_written"], true, "{name}: {img}");
        // A tag moved by hand while a commit asked for it is not taken back.
        let gate = node.images.hold().await;
        let c2 = api
            .post(
                &format!("/v1/machines/{id}/commit"),
                "c-2",
                json!({"tag": "t"}),
            )
            .await;
        let image2 = c2["image"]["id"].as_str().unwrap().to_owned();
        let (st, v) = api
            .call(
                &api.token,
                reqwest::Method::PUT,
                &format!("/v1/projects/{}/image-tags/t", s.project),
                Some("tag-t"),
                Some(json!({"image": image})),
            )
            .await;
        assert_eq!(st, 200, "{name}: {v}");
        drop(gate);
        api.wait("ready", &format!("/v1/images/{image2}"), |v| {
            v["state"] == "ready"
        })
        .await;
        let t = api
            .get(&format!("/v1/projects/{}/image-tags/t", s.project))
            .await;
        assert_eq!(t["image"], image.as_str(), "{name}: {t}");
        // The fake node has one class, which reports disk.guest_blocks: it takes the image (the
        // refusal on a class without it is the node's test, tests/commit.rs in towa-node).
        api.post(
            &format!("/v1/projects/{}/templates", s.project),
            "t-1",
            json!({"name": "child", "image": image, "runtime_class": CLASS,
                   "resources": {"vcpus": 1, "memory_bytes": 256 * MIB, "disk_bytes": 1024 * MIB}}),
        )
        .await;
    }
}

/// The user an import or a commit names is the image's default user (`user`), kept as
/// `user_override`; one a commit does not name is the parent's. A user that is not one, or a
/// node that would ignore it, is refused.
#[tokio::test]
async fn an_image_takes_the_user_its_import_or_commit_names() {
    for (name, db, _d) in common::dbs().await {
        let mut node = TestNode::start().await;
        let api = TestApi::start(db).await;
        let s = api.setup(&node).await;
        let images = format!("/v1/projects/{}/images", s.project);
        assert_eq!(
            api.get(&format!("/v1/images/{}", s.image)).await["user_override"],
            json!(null)
        );
        for (i, bad) in [json!("a b"), json!("a:b:c"), json!(""), json!(1000)]
            .into_iter()
            .enumerate()
        {
            let (st, v) = api
                .call(
                    &api.token,
                    Method::POST,
                    &images,
                    Some(&format!("bad-{i}")),
                    Some(json!({"reference": "registry.example/base:1", "user": bad})),
                )
                .await;
            assert_eq!(
                (st, v["error"]["kind"].as_str()),
                (400, Some("INVALID_SPEC")),
                "{name}: {v}"
            );
        }
        let i = api
            .post(&images, "i-u", json!({"name": "as-ubuntu", "reference": "registry.example/base:1", "user": "ubuntu"}))
            .await;
        assert_eq!(
            (&i["image"]["user"], &i["image"]["user_override"]),
            (&json!("ubuntu"), &json!("ubuntu")),
            "{name}: {i}"
        );
        let image = i["image"]["id"].as_str().unwrap().to_owned();
        let img = api
            .wait("ready", &format!("/v1/images/{image}"), |v| {
                v["state"] == "ready"
            })
            .await;
        // As the node reported it once ready.
        assert_eq!(img["user"], "ubuntu", "{name}: {img}");

        let t = api
            .post(
                &format!("/v1/projects/{}/templates", s.project),
                "t-u",
                json!({"name": "as-ubuntu", "image": image, "runtime_class": CLASS,
                       "resources": {"vcpus": 1, "memory_bytes": 256 * MIB, "disk_bytes": 1024 * MIB}}),
            )
            .await;
        let m = api
            .post(
                &format!("/v1/projects/{}/machines", s.project),
                "m-u",
                json!({"template": t["id"], "desired_state": "stopped"}),
            )
            .await;
        let id = m["id"].as_str().unwrap().to_owned();
        api.wait("stopped", &format!("/v1/machines/{id}"), |v| {
            observed(v, "stopped", 1)
        })
        .await;
        let inherit = api
            .post(&format!("/v1/machines/{id}/commit"), "c-1", json!({}))
            .await;
        assert_eq!(
            (
                &inherit["image"]["user"],
                &inherit["image"]["user_override"]
            ),
            (&json!("ubuntu"), &json!(null)),
            "{name}: {inherit}"
        );
        let c1 = inherit["image"]["id"].as_str().unwrap().to_owned();
        api.wait("ready", &format!("/v1/images/{c1}"), |v| {
            v["state"] == "ready"
        })
        .await;
        let named = api
            .post(
                &format!("/v1/machines/{id}/commit"),
                "c-2",
                json!({"user": "root"}),
            )
            .await;
        assert_eq!(named["image"]["user"], "root", "{name}: {named}");
        assert_eq!(
            named["operation"]["args"]["user"], "root",
            "{name}: {named}"
        );
        let c2 = named["image"]["id"].as_str().unwrap().to_owned();
        let img = api
            .wait("ready", &format!("/v1/images/{c2}"), |v| {
                v["state"] == "ready"
            })
            .await;
        assert_eq!(
            (&img["user"], &img["user_override"]),
            (&json!("root"), &json!("root")),
            "{name}: {img}"
        );
        let img = api.get(&format!("/v1/images/{c1}")).await;
        assert_eq!(
            img["user"], "ubuntu",
            "{name}: the parent's, from the node: {img}"
        );

        // A node that does not report image.user would ignore the field: refused.
        node.down().await;
        sqlx::query("UPDATE nodes SET hello = REPLACE(hello, $1, 'image.nothing') WHERE id = $2")
            .bind(towa_node_proto::capability::IMAGE_USER)
            .bind(&s.node)
            .execute(&api.db.pool)
            .await
            .unwrap();
        let (st, v) = api
            .call(
                &api.token,
                Method::POST,
                &images,
                Some("i-old"),
                Some(json!({"reference": "registry.example/base:1", "user": "ubuntu"})),
            )
            .await;
        assert_eq!(
            (st, v["error"]["kind"].as_str()),
            (409, Some("UNSUPPORTED")),
            "{name}: {v}"
        );
        let (st, v) = api
            .call(
                &api.token,
                Method::POST,
                &format!("/v1/machines/{id}/commit"),
                Some("c-old"),
                Some(json!({"user": "ubuntu"})),
            )
            .await;
        assert_eq!(
            (st, v["error"]["kind"].as_str()),
            (409, Some("UNSUPPORTED")),
            "{name}: {v}"
        );
        // Without one, it goes on as before.
        api.post(
            &images,
            "i-plain",
            json!({"reference": "registry.example/base:1"}),
        )
        .await;
    }
}
