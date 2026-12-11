//! Commits and tags through towa-api (stage 1g) on the fake stack: an image from a stopped
//! machine, what is refused, a machine held while its disk is committed, a tag moved by a
//! commit, and templates that follow a tag. On SQLite and PostgreSQL.
#![allow(clippy::too_many_lines, clippy::cognitive_complexity)] // a test reads as one scenario

mod common;

use common::stack::*;
use reqwest::Method;
use serde_json::json;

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
