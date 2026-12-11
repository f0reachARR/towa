//! Webhooks (stage 2e): a project's events, signed, in order, tried again until answered, turned
//! off after failing too long, and a project admin's only.
#![allow(clippy::too_many_lines, clippy::cognitive_complexity)] // a test reads as one scenario

mod common;

use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::stack::{TestApi, TestNode};
use reqwest::Method;
use serde_json::{Value, json};

/// What a receiver was sent: the headers and the body of each request.
type Got = Arc<Mutex<Vec<(axum::http::HeaderMap, Vec<u8>)>>>;

#[derive(Clone, Default)]
struct Receiver {
    got: Got,
    status: Arc<AtomicU16>,
}

impl Receiver {
    async fn start() -> (Receiver, String) {
        let r = Receiver::default();
        r.status.store(200, Ordering::SeqCst);
        let state = r.clone();
        let app = axum::Router::new()
            .route(
                "/hook",
                axum::routing::post(
                    |axum::extract::State(s): axum::extract::State<Receiver>,
                     headers: axum::http::HeaderMap,
                     body: axum::body::Bytes| async move {
                        s.got.lock().unwrap().push((headers, body.to_vec()));
                        axum::http::StatusCode::from_u16(s.status.load(Ordering::SeqCst)).unwrap()
                    },
                ),
            )
            .with_state(state);
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/hook", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, app).await });
        (r, url)
    }

    fn answer(&self, status: u16) {
        self.status.store(status, Ordering::SeqCst);
    }

    /// What it was sent, decoded.
    fn bodies(&self) -> Vec<Value> {
        self.got
            .lock()
            .unwrap()
            .iter()
            .map(|(_, b)| serde_json::from_slice(b).unwrap())
            .collect()
    }

    async fn until(&self, what: &str, f: impl Fn(&[Value]) -> bool) -> Vec<Value> {
        for _ in 0..200 {
            let b = self.bodies();
            if f(&b) {
                return b;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("{what}: {:?}", self.bodies());
    }
}

fn kinds(b: &[Value]) -> Vec<String> {
    b.iter()
        .map(|v| v["type"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn a_projects_events_reach_its_webhooks() {
    for (name, db, _d) in common::dbs().await {
        let node = TestNode::start().await;
        let api = TestApi::start(db).await;
        let s = api.setup(&node).await;
        let (rx, url) = Receiver::start().await;
        let hooks = format!("/v1/projects/{}/webhooks", s.project);

        // What a webhook may be.
        for (body, why) in [
            (json!({"url": "ftp://x.test/"}), "not http"),
            (
                json!({"url": url, "kinds": ["machine.nope"]}),
                "no such kind",
            ),
            (json!({"url": url, "kinds": ["ma*chine.*"]}), "a * inside"),
            (json!({"kinds": []}), "no url"),
        ] {
            let (st, v) = api
                .call(&api.token, Method::POST, &hooks, Some(why), Some(body))
                .await;
            assert_eq!(st, 400, "{name}: {why}: {v}");
        }

        // Made: its secret once, never again.
        rx.answer(500);
        let body = json!({"url": url, "kinds": ["machine.created", "machine.desired"], "description": "approvals"});
        let (st, w) = api
            .call(
                &api.token,
                Method::POST,
                &hooks,
                Some("hook-1"),
                Some(body.clone()),
            )
            .await;
        assert_eq!(st, 201, "{name}: {w}");
        let secret = w["secret"].as_str().unwrap().to_owned();
        assert!(secret.starts_with("whsec_"), "{name}");
        let id = w["id"].as_str().unwrap().to_owned();
        let (_, again) = api
            .call(&api.token, Method::POST, &hooks, Some("hook-1"), Some(body))
            .await;
        assert_eq!(again["id"], id.as_str(), "{name}");
        assert!(
            again["secret"].is_null(),
            "{name}: a replay showed the secret"
        );
        let shown = api.get(&format!("/v1/webhooks/{id}")).await;
        assert!(
            shown["secret"].is_null() && !shown.to_string().contains(&secret),
            "{name}"
        );
        let kept: String = sqlx::query_scalar("SELECT secret FROM webhooks WHERE id = $1")
            .bind(&id)
            .fetch_one(&api.db.pool)
            .await
            .unwrap();
        assert!(
            !kept.contains(&secret[6..]),
            "{name}: the secret kept as it is, with the broker's keys"
        );
        let opened = common::stack::test_broker().vault.open(&id, &kept).unwrap();
        assert_eq!(
            opened,
            secret.as_bytes(),
            "{name}: the kept secret opens to the one shown"
        );
        // Events say the host only: a URL may be a capability, and every reader sees events.
        let events = api.get(&format!("/v1/events?project={}", s.project)).await;
        assert!(
            !events.to_string().contains("/hook"),
            "{name}: the URL in the events: {events}"
        );

        // An event while the receiver fails: tried again, with the same message ID.
        let m = api
            .post(
                &format!("/v1/projects/{}/machines", s.project),
                "m-1",
                json!({"template": s.template}),
            )
            .await;
        let mid = m["id"].as_str().unwrap().to_owned();
        rx.until("tries", |b| b.len() >= 2).await;
        let w = api.get(&format!("/v1/webhooks/{id}")).await;
        assert!(
            w["attempts"].as_i64().unwrap() >= 1
                && w["last_error"].as_str().unwrap().contains("500"),
            "{name}: {w}"
        );
        rx.answer(200);
        api.patch(
            &format!("/v1/machines/{mid}"),
            json!({"desired_state": "stopped"}),
        )
        .await;
        let got = rx
            .until("both", |b| kinds(b).contains(&"machine.desired".to_owned()))
            .await;
        // In order, the kinds asked for only, each with the event.
        let delivered: Vec<String> = kinds(&got).into_iter().fold(vec![], |mut v, k| {
            if v.last() != Some(&k) {
                v.push(k);
            }
            v
        });
        assert_eq!(
            delivered,
            ["machine.created", "machine.desired"],
            "{name}: {got:?}"
        );
        assert_eq!(got[0]["data"]["subject"], mid.as_str(), "{name}");
        {
            let all = rx.got.lock().unwrap();
            let ids: Vec<&str> = all
                .iter()
                .map(|(h, _)| h["webhook-id"].to_str().unwrap())
                .collect();
            assert_eq!(ids[0], ids[1], "{name}: a retry is the same message");
            for (h, b) in all.iter() {
                let msg = h["webhook-id"].to_str().unwrap();
                let ts: i64 = h["webhook-timestamp"].to_str().unwrap().parse().unwrap();
                assert!((ts - towa_api::db::now_ms() / 1000).abs() < 60, "{name}");
                let want = towa_api::webhooks::sign(&secret, msg, ts, b).unwrap();
                assert_eq!(h["webhook-signature"].to_str().unwrap(), want, "{name}");
            }
        }
        let w = api.get(&format!("/v1/webhooks/{id}")).await;
        assert!(
            w["attempts"] == 0 && w["last_error"].is_null(),
            "{name}: {w}"
        );

        // Failing longer than the operator allows: turned off, said so; enabled, it goes on
        // from where it stopped.
        rx.answer(503);
        api.patch(
            &format!("/v1/machines/{mid}"),
            json!({"desired_state": "running"}),
        )
        .await;
        api.wait("turned off", &format!("/v1/webhooks/{id}"), |w| {
            w["enabled"] == false
        })
        .await;
        let events = api.get(&format!("/v1/events?project={}", s.project)).await;
        assert!(
            events["events"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["kind"] == "webhook.disabled" && e["subject"] == id.as_str()),
            "{name}"
        );
        rx.answer(200);
        let n = rx.bodies().len();
        let w = api
            .patch(&format!("/v1/webhooks/{id}"), json!({"enabled": true}))
            .await;
        assert_eq!(w["enabled"], true, "{name}");
        let got = rx
            .until("after enabling", |b| {
                b.len() > n && b.last().unwrap()["data"]["data"]["desired_state"] == "running"
            })
            .await;
        assert_eq!(got.last().unwrap()["type"], "machine.desired", "{name}");

        // A member who is not admin neither sees nor changes it.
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
        for (m, p) in [
            (Method::GET, format!("/v1/webhooks/{id}")),
            (Method::DELETE, format!("/v1/webhooks/{id}")),
        ] {
            let (st, _) = api.call(&bob_token, m, &p, None, None).await;
            assert!(st == 403 || st == 404, "{name}: {st}");
        }
        let (st, _) = api
            .call(
                &bob_token,
                Method::POST,
                &hooks,
                Some("bob"),
                Some(json!({"url": url})),
            )
            .await;
        assert!(st == 403 || st == 404, "{name}: {st}");

        // Another project's events are not its.
        let other = api
            .post("/v1/projects", "other-project", json!({"name": "other"}))
            .await;
        let n = rx.bodies().len();
        let (st, _) = api
            .call(
                &api.token,
                Method::PATCH,
                &format!("/v1/projects/{}", other["id"].as_str().unwrap()),
                None,
                Some(json!({"default_profile": null})),
            )
            .await;
        assert!(st < 500, "{name}");
        api.patch(
            &format!("/v1/machines/{mid}"),
            json!({"desired_state": "stopped"}),
        )
        .await;
        let got = rx.until("this project's next", |b| b.len() > n).await;
        assert!(
            got[n..]
                .iter()
                .all(|b| b["data"]["project"] == s.project.as_str()),
            "{name}: {got:?}"
        );

        // Deleted: gone, nothing more sent.
        let (st, _) = api
            .call(
                &api.token,
                Method::DELETE,
                &format!("/v1/webhooks/{id}"),
                None,
                None,
            )
            .await;
        assert_eq!(st, 204, "{name}");
        let (st, _) = api
            .call(
                &api.token,
                Method::GET,
                &format!("/v1/webhooks/{id}"),
                None,
                None,
            )
            .await;
        assert_eq!(st, 404, "{name}");
        let n = rx.bodies().len();
        api.patch(
            &format!("/v1/machines/{mid}"),
            json!({"desired_state": "running"}),
        )
        .await;
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(rx.bodies().len(), n, "{name}: sent after it was deleted");
    }
}
