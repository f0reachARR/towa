//! Stage 2h: the source API for brokers outside towa (docs/design/broker-api.md,
//! docs/features/broker-api.feature). A broker asks over a Unix socket or over TCP with its
//! client certificate whether a Credential of its source and a `ref` is assigned to a machine,
//! lists the assignments and hears of every egress change.
#![allow(clippy::too_many_lines, clippy::cognitive_complexity)] // a test reads as one scenario

mod common;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use common::stack::*;
use hyper_util::rt::TokioIo;
use reqwest::Method;
use serde_json::{Value, json};
use tonic::transport::Channel;
use towa_api::source_api::proto::source_client::SourceClient;
use towa_api::source_api::proto::{
    Assignment, CheckRequest, CheckResponse, ListRequest, ListResponse, Status, WatchRequest,
};
use towa_api::source_api::{Settings, Tls, start};

const OAUTH: &str = "oauth";
const OTHER: &str = "other";
/// An env source: no broker answers for it.
const PLAIN: &str = "plain";
const BROKER_NAME: &str = "oauth-broker.internal";

async fn unix_client(socket: &Path) -> SourceClient<Channel> {
    let socket = socket.to_owned();
    let channel = tonic::transport::Endpoint::from_static("http://source-api")
        .connect_with_connector(tower::service_fn(move |_| {
            let socket = socket.clone();
            async move {
                Ok::<_, std::io::Error>(TokioIo::new(
                    tokio::net::UnixStream::connect(socket).await?,
                ))
            }
        }))
        .await
        .unwrap();
    SourceClient::new(channel)
}

async fn check(
    c: &mut SourceClient<Channel>,
    source: &str,
    reference: &str,
    client: &str,
) -> Result<CheckResponse, tonic::Status> {
    c.check(CheckRequest {
        source: source.into(),
        r#ref: reference.into(),
        client: client.into(),
    })
    .await
    .map(tonic::Response::into_inner)
}

/// The status of a Check that must be answered.
async fn status(c: &mut SourceClient<Channel>, reference: &str, client: &str) -> (Status, Vec<u8>) {
    let r = check(c, OAUTH, reference, client).await.unwrap();
    (r.status(), r.binding)
}

async fn list(c: &mut SourceClient<Channel>, source: &str) -> Result<ListResponse, tonic::Status> {
    c.list(ListRequest {
        source: source.into(),
    })
    .await
    .map(tonic::Response::into_inner)
}

async fn list_of(c: &mut SourceClient<Channel>) -> ListResponse {
    list(c, OAUTH).await.unwrap()
}

fn find<'a>(l: &'a ListResponse, reference: &str, client: &str) -> Option<&'a Assignment> {
    l.assignments
        .iter()
        .find(|a| a.r#ref == reference && a.client == client)
}

async fn call(api: &TestApi, method: Method, path: &str, body: Option<Value>) -> (u16, Value) {
    api.call(&api.token, method, path, None, body).await
}

/// The egress resources of these tests: two outside brokers' sources, their rulesets and a
/// profile, the project's default.
async fn egress_resources(api: &TestApi, project: Option<&str>) {
    for (path, body) in [
        (
            format!("/v1/egress/secret-sources/{OAUTH}"),
            json!({"type": "grpc", "endpoint": "unix:/run/oauth-broker.sock"}),
        ),
        (
            format!("/v1/egress/secret-sources/{OTHER}"),
            json!({"type": "grpc", "endpoint": "unix:/run/other-broker.sock"}),
        ),
        (
            format!("/v1/egress/secret-sources/{PLAIN}"),
            json!({"type": "env"}),
        ),
        (
            "/v1/egress/rulesets/claude".into(),
            json!({"slots": {
                "session": {"placeholder": "cs_{id}"},
                "personal": {"placeholder": "cp_{id}"},
                "extra": {"placeholder": "ce_{id}"},
            }}),
        ),
        (
            "/v1/egress/rulesets/other".into(),
            json!({"slots": {"session": {"placeholder": "os_{id}"}}}),
        ),
        (
            "/v1/egress/profiles/web".into(),
            json!({"rulesets": ["claude"]}),
        ),
    ] {
        let (st, v) = call(api, Method::PUT, &path, Some(body)).await;
        assert_eq!(st, 200, "{path}: {v}");
    }
    let Some(p) = project else { return };
    let (st, v) = call(
        api,
        Method::PATCH,
        &format!("/v1/projects/{p}"),
        // The members add the rulesets themselves (S47).
        Some(json!({"default_profile": "web", "allowed_rulesets": ["claude", "other"]})),
    )
    .await;
    assert_eq!(st, 200, "{v}");
    api.post(
        &format!("/v1/projects/{p}/templates"),
        "template-net",
        json!({"name": "net", "image": "base", "runtime_class": CLASS, "network": "egress",
               "resources": {"vcpus": 1, "memory_bytes": 256 * MIB, "disk_bytes": 1024 * MIB}}),
    )
    .await;
}

/// A principal who is a member of the project: (ID, token).
async fn member(api: &TestApi, project: &str, name: &str) -> (String, String) {
    let (_, v) = call(
        api,
        Method::POST,
        "/v1/principals",
        Some(json!({"name": name})),
    )
    .await;
    let id = v["principal"]["id"].as_str().unwrap().to_owned();
    let (st, _) = call(
        api,
        Method::PUT,
        &format!("/v1/projects/{project}/members/{id}"),
        Some(json!({"role": "member"})),
    )
    .await;
    assert_eq!(st, 200);
    (id, v["token"]["token"].as_str().unwrap().to_owned())
}

/// A Credential an operator registers: (owner, project, source, ref, slot) → its ID.
async fn credential(
    api: &TestApi,
    key: &str,
    owner: &str,
    project: Option<&str>,
    source: &str,
    reference: &str,
    slot: &str,
) -> String {
    let v = api
        .post(
            "/v1/credentials",
            key,
            json!({"owner": owner, "project": project, "source": source, "ref": reference,
                   "slot": slot, "description": key}),
        )
        .await;
    v["id"].as_str().unwrap().to_owned()
}

/// The next item of a Watch, within a few seconds of polling.
async fn next_tick(
    w: &mut tonic::Streaming<towa_api::source_api::proto::Tick>,
) -> Result<Option<u64>, tonic::Status> {
    tokio::time::timeout(Duration::from_secs(10), w.message())
        .await
        .expect("a tick within 10 seconds")
        .map(|t| t.map(|t| t.version))
}

#[tokio::test]
async fn a_broker_learns_which_logins_it_may_use() {
    for (name, db, _d) in common::dbs().await {
        let node = TestNode::with_egress().await;
        let api = TestApi::start(db).await;
        let s = api.setup(&node).await;
        let p = s.project.clone();
        egress_resources(&api, Some(&p)).await;
        let (alice, alice_token) = member(&api, &p, "alice").await;
        let (_bob, _) = member(&api, &p, "bob").await;
        let (_carol, _) = member(&api, &p, "carol").await;
        let as_alice = |method: Method, path: String, key: Option<&'static str>, body: Value| {
            let (api, t) = (&api, alice_token.clone());
            async move { api.call(&t, method, &path, key, Some(body)).await }
        };

        // The registration: an operator's, for a grpc secret source not towa-broker's.
        let path = format!("/v1/source-clients/{OAUTH}");
        for (src, body, want) in [
            (OAUTH, json!({"names": [], "unix": false}), 400),
            (OAUTH, json!({"names": ["bad name"]}), 400),
            (OAUTH, json!({"names": BROKER_NAME}), 400),
            (OAUTH, json!({"names": ["*.internal"]}), 400),
            (BROKER_SOURCE, json!({"unix": true}), 400),
            ("nope", json!({"unix": true}), 404),
        ] {
            let (st, v) = call(
                &api,
                Method::PUT,
                &format!("/v1/source-clients/{src}"),
                Some(body.clone()),
            )
            .await;
            assert_eq!(st, want, "{name}: {src} {body}: {v}");
        }
        let (st, v) = as_alice(Method::PUT, path.clone(), None, json!({"unix": true})).await;
        assert_eq!(st, 403, "{name}: {v}");
        let (st, v) = call(
            &api,
            Method::PUT,
            &path,
            Some(json!({"names": [BROKER_NAME, "OAUTH-broker.internal"], "unix": true})),
        )
        .await;
        assert_eq!(st, 200, "{name}: {v}");
        assert_eq!(v["names"], json!([BROKER_NAME]), "{name}: lower case, once");
        assert_eq!(api.get(&path).await["unix"], true, "{name}");
        // A source an outside broker is registered for stays.
        let (st, v) = call(
            &api,
            Method::DELETE,
            &format!("/v1/egress/secret-sources/{OAUTH}"),
            None,
        )
        .await;
        assert_eq!(st, 409, "{name}: {v}");
        // Nor does it become another type; written again as grpc, it may.
        let source_path = format!("/v1/egress/secret-sources/{OAUTH}");
        for (body, want) in [
            (json!({"type": "env"}), 409),
            (
                json!({"type": "grpc", "endpoint": "unix:/run/oauth-broker.sock"}),
                200,
            ),
        ] {
            let (st, v) = call(&api, Method::PUT, &source_path, Some(body.clone())).await;
            assert_eq!(st, want, "{name}: {body}: {v}");
        }
        assert_eq!(
            api.get(&source_path).await["body"]["type"],
            "grpc",
            "{name}"
        );

        // The listener: a socket only this uid reaches, not taken over while it answers.
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("source.sock");
        let settings = Settings {
            listen: format!("unix:{}", socket.display()),
            tls: None,
        };
        let broker = Arc::new(test_broker());
        let running = start(&settings, api.db.clone(), broker.clone())
            .await
            .unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&socket).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "{name}: {mode:o}");
        }
        assert!(
            start(&settings, api.db.clone(), broker.clone())
                .await
                .is_err(),
            "{name}: a live socket is not taken over"
        );
        let mut c = unix_client(&socket).await;

        let team = credential(
            &api,
            "c1",
            "admin",
            Some(&p),
            OAUTH,
            "claude",
            "claude.session",
        )
        .await;
        let team2 = credential(
            &api,
            "c2",
            "admin",
            Some(&p),
            OAUTH,
            "claude",
            "claude.session",
        )
        .await;
        let dup = credential(
            &api,
            "c3",
            "admin",
            Some(&p),
            OAUTH,
            "claude",
            "claude.extra",
        )
        .await;
        let mine = credential(
            &api,
            "c4",
            &alice,
            None,
            OAUTH,
            "claude-me",
            "claude.personal",
        )
        .await;
        let other = credential(
            &api,
            "c5",
            "admin",
            Some(&p),
            OTHER,
            "claude",
            "other.session",
        )
        .await;

        // alice's personal machine m-1 with the project's Credential and her own.
        let (st, m1) = as_alice(
            Method::POST,
            format!("/v1/projects/{p}/machines"),
            Some("m1"),
            json!({"name": "m-1", "template": "net",
                   "egress": {"credentials": {"claude.session": team, "claude.personal": mine}}}),
        )
        .await;
        assert_eq!(st, 201, "{name}: {m1}");
        let m1 = m1["id"].as_str().unwrap().to_owned();

        // Bound: assigned, with a binding.
        let (st, b1) = status(&mut c, "claude", &m1).await;
        assert_eq!(st, Status::Assigned, "{name}");
        assert_eq!(b1.len(), 32, "{name}");
        assert_eq!(
            status(&mut c, "claude-me", &m1).await.0,
            Status::Assigned,
            "{name}"
        );
        assert_eq!(
            status(&mut c, "claude", "mch_nope").await,
            (Status::NotAssigned, vec![]),
            "{name}"
        );
        assert_eq!(
            status(&mut c, "nope", &m1).await.0,
            Status::NotAssigned,
            "{name}"
        );

        // One machine, one Credential of a source and ref: at creation and in a change.
        let (st, v) = as_alice(
            Method::PUT,
            format!("/v1/machines/{m1}/egress"),
            None,
            json!({"credentials": {"claude.session": team, "claude.personal": mine, "claude.extra": dup}}),
        )
        .await;
        assert_eq!(st, 400, "{name}: {v}");
        assert!(v.to_string().contains("same source"), "{name}: {v}");
        let (st, v) = as_alice(
            Method::POST,
            format!("/v1/projects/{p}/machines"),
            Some("m-dup"),
            json!({"name": "m-dup", "template": "net",
                   "egress": {"credentials": {"claude.session": team, "claude.extra": dup}}}),
        )
        .await;
        assert_eq!(st, 400, "{name}: {v}");
        // Only for a grpc source: an env source's value may fill two slots.
        let plain = credential(
            &api,
            "c8",
            "admin",
            Some(&p),
            PLAIN,
            "KANATA_SECRET_SAME",
            "claude.session",
        )
        .await;
        let plain2 = credential(
            &api,
            "c9",
            "admin",
            Some(&p),
            PLAIN,
            "KANATA_SECRET_SAME",
            "claude.extra",
        )
        .await;
        let (st, v) = as_alice(
            Method::POST,
            format!("/v1/projects/{p}/machines"),
            Some("m-plain"),
            json!({"name": "m-plain", "template": "net",
                   "egress": {"credentials": {"claude.session": plain, "claude.extra": plain2}}}),
        )
        .await;
        assert_eq!(st, 201, "{name}: {v}");

        // Bound to another Credential of the same ref: still assigned, another binding.
        let (st, v) = as_alice(
            Method::PUT,
            format!("/v1/machines/{m1}/egress"),
            None,
            json!({"credentials": {"claude.session": team2, "claude.personal": mine}}),
        )
        .await;
        assert_eq!(st, 200, "{name}: {v}");
        let (st, b2) = status(&mut c, "claude", &m1).await;
        assert_eq!(st, Status::Assigned, "{name}");
        assert_ne!(b1, b2, "{name}: a rebind changes the binding");
        // Bound back: the first binding again (no history: the same assignment's login).
        for (cred, want) in [(&team, &b1), (&team2, &b2)] {
            let (st, v) = as_alice(
                Method::PUT,
                format!("/v1/machines/{m1}/egress"),
                None,
                json!({"credentials": {"claude.session": cred, "claude.personal": mine}}),
            )
            .await;
            assert_eq!(st, 200, "{name}: {v}");
            assert_eq!(
                &status(&mut c, "claude", &m1).await,
                &(Status::Assigned, want.clone()),
                "{name}"
            );
        }

        // Watch and List: the version, then each change, even one that writes no
        // Credential's event.
        let mut w = c
            .watch(WatchRequest {
                source: OAUTH.into(),
            })
            .await
            .unwrap()
            .into_inner();
        let v0 = next_tick(&mut w).await.unwrap().unwrap();
        let l = list(&mut c, OAUTH).await.unwrap();
        assert!(l.version >= v0, "{name}");
        let a = find(&l, "claude", &m1).unwrap();
        assert_eq!((a.status(), &a.binding), (Status::Assigned, &b2), "{name}");
        let mine_binding = find(&l, "claude-me", &m1).unwrap().binding.clone();

        // alice leaves the project: her own Credential is paused, the project's still assigned.
        let (st, _) = call(
            &api,
            Method::DELETE,
            &format!("/v1/projects/{p}/members/{alice}"),
            None,
        )
        .await;
        assert!(st == 200 || st == 204, "{name}: {st}");
        let v1 = loop {
            let v = next_tick(&mut w).await.unwrap().unwrap();
            if v > l.version {
                break v;
            }
        };
        let l = list(&mut c, OAUTH).await.unwrap();
        assert!(l.version >= v1, "{name}");
        let a = find(&l, "claude-me", &m1).unwrap();
        assert_eq!(
            (a.status(), &a.binding),
            (Status::Paused, &mine_binding),
            "{name}"
        );
        assert_eq!(
            find(&l, "claude", &m1).unwrap().status(),
            Status::Assigned,
            "{name}"
        );
        assert_eq!(
            status(&mut c, "claude-me", &m1).await,
            (Status::Paused, vec![]),
            "{name}"
        );
        // Back: assigned again, with the same binding.
        let (st, _) = call(
            &api,
            Method::PUT,
            &format!("/v1/projects/{p}/members/{alice}"),
            Some(json!({"role": "member"})),
        )
        .await;
        assert_eq!(st, 200, "{name}");
        assert_eq!(
            status(&mut c, "claude-me", &m1).await,
            (Status::Assigned, mine_binding),
            "{name}"
        );

        // Out of the egress field: not assigned.
        let (st, v) = as_alice(
            Method::PUT,
            format!("/v1/machines/{m1}/egress"),
            None,
            json!({"credentials": {"claude.session": team2}}),
        )
        .await;
        assert_eq!(st, 200, "{name}: {v}");
        assert_eq!(
            status(&mut c, "claude-me", &m1).await.0,
            Status::NotAssigned,
            "{name}"
        );

        // The tree shared: another binding.
        let (st, v) = as_alice(
            Method::PUT,
            format!("/v1/machines/{m1}/shared-with"),
            None,
            json!({"shared_with": ["bob"]}),
        )
        .await;
        assert_eq!(st, 200, "{name}: {v}");
        let (st, b3) = status(&mut c, "claude", &m1).await;
        assert_eq!(st, Status::Assigned, "{name}");
        assert_ne!(b3, b2, "{name}: sharing changes the binding");
        let l = list(&mut c, OAUTH).await.unwrap();
        assert_eq!(
            find(&l, "claude", &m1).unwrap().binding,
            b3,
            "{name}: List as Check"
        );
        assert!(find(&l, "claude-me", &m1).is_none(), "{name}");
        // Any change of the list, not only personal to shared: another binding, in Check and
        // in List alike, so that a login made under the old list ends.
        let mut seen = vec![b2.clone(), b3.clone()];
        for list in [json!(["carol"]), json!(["project"])] {
            let (st, v) = as_alice(
                Method::PUT,
                format!("/v1/machines/{m1}/shared-with"),
                None,
                json!({"shared_with": list}),
            )
            .await;
            assert_eq!(st, 200, "{name}: {list}: {v}");
            let (st, b) = status(&mut c, "claude", &m1).await;
            assert_eq!(st, Status::Assigned, "{name}: {list}");
            assert!(!seen.contains(&b), "{name}: {list}: a new binding");
            let l = list_of(&mut c).await;
            assert_eq!(
                find(&l, "claude", &m1).unwrap().binding,
                b,
                "{name}: {list}: List as Check"
            );
            seen.push(b);
        }
        let b3 = seen.pop().unwrap();

        // Rows from before the rule, with two Credentials of one source and ref in a machine:
        // no assignment, in Check and in List alike.
        let fields = json!({"profile": "web", "credentials": {"claude.session": team2, "claude.extra": dup}});
        sqlx::query("UPDATE machines SET egress = $1 WHERE id = $2")
            .bind(fields.to_string())
            .bind(&m1)
            .execute(&api.db.pool)
            .await
            .unwrap();
        // As every write to a machine's egress field does (towa-api keeps what it read by it).
        sqlx::query("UPDATE counters SET n = n + 1 WHERE id = 'egress'")
            .execute(&api.db.pool)
            .await
            .unwrap();
        assert_eq!(
            status(&mut c, "claude", &m1).await.0,
            Status::NotAssigned,
            "{name}"
        );
        assert!(
            find(&list(&mut c, OAUTH).await.unwrap(), "claude", &m1).is_none(),
            "{name}"
        );
        let fields = json!({"profile": "web", "credentials": {"claude.session": team2}});
        sqlx::query("UPDATE machines SET egress = $1 WHERE id = $2")
            .bind(fields.to_string())
            .bind(&m1)
            .execute(&api.db.pool)
            .await
            .unwrap();
        // As every write to a machine's egress field does (towa-api keeps what it read by it).
        sqlx::query("UPDATE counters SET n = n + 1 WHERE id = 'egress'")
            .execute(&api.db.pool)
            .await
            .unwrap();
        assert_eq!(
            status(&mut c, "claude", &m1).await,
            (Status::Assigned, b3),
            "{name}"
        );

        // Another source's Credential with the same ref is not this source's assignment, and
        // another source may not be named.
        let (st, m2) = as_alice(
            Method::POST,
            format!("/v1/projects/{p}/machines"),
            Some("m2"),
            json!({"name": "m-2", "template": "net",
                   "egress": {"rulesets": ["other"], "credentials": {"other.session": other}}}),
        )
        .await;
        assert_eq!(st, 201, "{name}: {m2}");
        let m2 = m2["id"].as_str().unwrap().to_owned();
        assert_eq!(
            status(&mut c, "claude", &m2).await,
            (Status::NotAssigned, vec![]),
            "{name}"
        );
        assert!(
            find(&list(&mut c, OAUTH).await.unwrap(), "claude", &m2).is_none(),
            "{name}"
        );
        for source in [OTHER, BROKER_SOURCE, ""] {
            let e = check(&mut c, source, "claude", &m2).await.unwrap_err();
            assert_eq!(e.code(), tonic::Code::PermissionDenied, "{name}: {source}");
            let e = list(&mut c, source).await.unwrap_err();
            assert_eq!(e.code(), tonic::Code::PermissionDenied, "{name}: {source}");
        }

        // Revoked: not assigned.
        let (st, _) = call(
            &api,
            Method::DELETE,
            &format!("/v1/credentials/{team2}"),
            None,
        )
        .await;
        assert_eq!(st, 204, "{name}");
        assert_eq!(
            status(&mut c, "claude", &m1).await.0,
            Status::NotAssigned,
            "{name}"
        );

        // Deleted and forgotten: not assigned, and out of the list.
        let (st, m3) = as_alice(
            Method::POST,
            format!("/v1/projects/{p}/machines"),
            Some("m3"),
            json!({"name": "m-3", "template": "net",
                   "egress": {"credentials": {"claude.session": team}}}),
        )
        .await;
        assert_eq!(st, 201, "{name}: {m3}");
        let m3 = m3["id"].as_str().unwrap().to_owned();
        assert_eq!(
            status(&mut c, "claude", &m3).await.0,
            Status::Assigned,
            "{name}"
        );
        assert!(
            find(&list(&mut c, OAUTH).await.unwrap(), "claude", &m3).is_some(),
            "{name}"
        );
        let mpath = format!("/v1/machines/{m3}");
        api.wait("running", &mpath, |m| observed(m, "running", 1))
            .await;
        let (st, _) = call(&api, Method::DELETE, &mpath, None).await;
        assert!((200..300).contains(&st), "{name}: {st}");
        api.wait("forgotten", &mpath, |m| m["forgotten"] == true)
            .await;
        assert_eq!(
            status(&mut c, "claude", &m3).await.0,
            Status::NotAssigned,
            "{name}"
        );
        assert!(
            find(&list(&mut c, OAUTH).await.unwrap(), "claude", &m3).is_none(),
            "{name}"
        );

        // A change of the registration closes the source's Watch; the broker connects again
        // and is checked anew.
        let (st, _) = call(
            &api,
            Method::PUT,
            &path,
            Some(json!({"names": [BROKER_NAME], "unix": true})),
        )
        .await;
        assert_eq!(st, 200, "{name}");
        let closed = loop {
            match next_tick(&mut w).await {
                Ok(Some(_)) => continue,
                end => break end,
            }
        };
        assert!(
            matches!(&closed, Err(e) if e.code() == tonic::Code::Aborted),
            "{name}: {closed:?}"
        );
        let mut w = c
            .watch(WatchRequest {
                source: OAUTH.into(),
            })
            .await
            .unwrap()
            .into_inner();
        next_tick(&mut w).await.unwrap().unwrap();
        // Only by certificate names now: the socket's broker is refused.
        let (st, _) = call(
            &api,
            Method::PUT,
            &path,
            Some(json!({"names": [BROKER_NAME]})),
        )
        .await;
        assert_eq!(st, 200, "{name}");
        let closed = loop {
            match next_tick(&mut w).await {
                Ok(Some(_)) => continue,
                end => break end,
            }
        };
        assert!(
            matches!(&closed, Err(e) if e.code() == tonic::Code::Aborted),
            "{name}: {closed:?}"
        );
        let e = list(&mut c, OAUTH).await.unwrap_err();
        assert_eq!(e.code(), tonic::Code::PermissionDenied, "{name}");
        let (st, _) = call(&api, Method::DELETE, &path, None).await;
        assert_eq!(st, 204, "{name}");
        let e = c
            .watch(WatchRequest {
                source: OAUTH.into(),
            })
            .await
            .unwrap_err();
        assert_eq!(e.code(), tonic::Code::PermissionDenied, "{name}");
        let e = check(&mut c, OAUTH, "claude", &m1).await.unwrap_err();
        assert_eq!(e.code(), tonic::Code::PermissionDenied, "{name}");

        running.stop().await;
        assert!(!socket.exists(), "{name}: the socket's file is removed");
    }
}

/// A CA, and certificates it signs for `names`.
struct Pki {
    issuer: rcgen::Issuer<'static, rcgen::KeyPair>,
    ca_pem: String,
}

impl Pki {
    fn new() -> Pki {
        let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        params.key_usages = vec![
            rcgen::KeyUsagePurpose::KeyCertSign,
            rcgen::KeyUsagePurpose::DigitalSignature,
        ];
        let key = rcgen::KeyPair::generate().unwrap();
        let ca_pem = params.self_signed(&key).unwrap().pem();
        Pki {
            issuer: rcgen::Issuer::new(params, key),
            ca_pem,
        }
    }

    /// (certificate, key) in PEM.
    fn issue(&self, names: &[&str], purpose: rcgen::ExtendedKeyUsagePurpose) -> (String, String) {
        let mut params =
            rcgen::CertificateParams::new(names.iter().map(|n| n.to_string()).collect::<Vec<_>>())
                .unwrap();
        params.extended_key_usages = vec![purpose];
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = params.signed_by(&key, &self.issuer).unwrap();
        (cert.pem(), key.serialize_pem())
    }
}

async fn tls_client(
    addr: std::net::SocketAddr,
    ca_pem: &str,
    identity: Option<&(String, String)>,
) -> Result<SourceClient<Channel>, tonic::transport::Error> {
    use tonic::transport::{Certificate, ClientTlsConfig, Identity};
    let mut tls = ClientTlsConfig::new()
        .ca_certificate(Certificate::from_pem(ca_pem))
        .domain_name("localhost");
    if let Some((cert, key)) = identity {
        tls = tls.identity(Identity::from_pem(cert, key));
    }
    let channel = tonic::transport::Endpoint::from_shared(format!("https://{addr}"))
        .unwrap()
        .tls_config(tls)?
        .connect()
        .await?;
    Ok(SourceClient::new(channel))
}

fn write(dir: &Path, file: &str, text: &str, mode: u32) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let p = dir.join(file);
    std::fs::write(&p, text).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
    p
}

#[tokio::test]
async fn a_broker_is_known_by_its_certificates_names() {
    use rcgen::ExtendedKeyUsagePurpose::{ClientAuth, ServerAuth};
    for (name, db, _d) in common::dbs().await {
        let api = TestApi::start(db).await;
        egress_resources(&api, None).await;
        let path = format!("/v1/source-clients/{OAUTH}");
        let (st, v) = call(
            &api,
            Method::PUT,
            &path,
            Some(json!({"names": [BROKER_NAME]})),
        )
        .await;
        assert_eq!(st, 200, "{name}: {v}");

        let pki = Pki::new();
        let dir = tempfile::tempdir().unwrap();
        let (cert, key) = pki.issue(&["localhost"], ServerAuth);
        let tls = Tls {
            cert: write(dir.path(), "server.pem", &cert, 0o644),
            key: write(dir.path(), "server.key", &key, 0o600),
            client_ca: write(dir.path(), "ca.pem", &pki.ca_pem, 0o644),
        };
        let broker = Arc::new(test_broker());
        // What is refused: a key others may read, TLS on a socket, TCP without TLS.
        let loose = Tls {
            key: write(dir.path(), "loose.key", &key, 0o644),
            ..tls.clone()
        };
        let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = free.local_addr().unwrap();
        drop(free);
        for settings in [
            Settings {
                listen: format!("tcp:{addr}"),
                tls: Some(loose),
            },
            Settings {
                listen: format!("unix:{}", dir.path().join("s.sock").display()),
                tls: Some(tls.clone()),
            },
            Settings {
                listen: format!("tcp:{addr}"),
                tls: None,
            },
            Settings {
                listen: "http://x".into(),
                tls: None,
            },
        ] {
            assert!(
                start(&settings, api.db.clone(), broker.clone())
                    .await
                    .is_err(),
                "{name}: {settings:?}"
            );
        }
        let running = start(
            &Settings {
                listen: format!("tcp:{addr}"),
                tls: Some(tls),
            },
            api.db.clone(),
            broker,
        )
        .await
        .unwrap();

        // A connection that never finishes its handshake is closed (tls::HANDSHAKE).
        if name == "sqlite" {
            use tokio::io::AsyncReadExt;
            let mut idle = tokio::net::TcpStream::connect(addr).await.unwrap();
            let mut buf = [0u8; 16];
            let read = tokio::time::timeout(
                towa_api::tls::HANDSHAKE + Duration::from_secs(5),
                idle.read(&mut buf),
            )
            .await
            .expect("closed within the handshake's time");
            assert!(matches!(read, Ok(0) | Err(_)), "{read:?}");
        }

        let known = pki.issue(&["other.example", BROKER_NAME], ClientAuth);
        let mut c = tls_client(addr, &pki.ca_pem, Some(&known)).await.unwrap();
        let l = list(&mut c, OAUTH).await.unwrap();
        assert!(l.assignments.is_empty(), "{name}");
        assert_eq!(
            check(&mut c, OAUTH, "claude", "mch_nope")
                .await
                .unwrap()
                .status(),
            Status::NotAssigned,
            "{name}"
        );
        // Not the sources it is not registered for.
        for source in [OTHER, BROKER_SOURCE] {
            let e = check(&mut c, source, "claude", "mch_nope")
                .await
                .unwrap_err();
            assert_eq!(e.code(), tonic::Code::PermissionDenied, "{name}: {source}");
        }
        // A certificate of the same CA with names not registered.
        let stranger = pki.issue(&["stranger.internal"], ClientAuth);
        let mut s = tls_client(addr, &pki.ca_pem, Some(&stranger))
            .await
            .unwrap();
        let e = list(&mut s, OAUTH).await.unwrap_err();
        assert_eq!(e.code(), tonic::Code::PermissionDenied, "{name}");
        // Another CA's, or none: no call gets through.
        let elsewhere = Pki::new().issue(&[BROKER_NAME], ClientAuth);
        for id in [Some(&elsewhere), None] {
            if let Ok(mut x) = tls_client(addr, &pki.ca_pem, id).await {
                assert!(list(&mut x, OAUTH).await.is_err(), "{name}");
            }
        }

        // Its name taken out of the registration: the Watch closes, and connecting again is
        // refused.
        let mut w = c
            .watch(WatchRequest {
                source: OAUTH.into(),
            })
            .await
            .unwrap()
            .into_inner();
        assert_eq!(next_tick(&mut w).await.unwrap(), Some(l.version), "{name}");
        let (st, _) = call(
            &api,
            Method::PUT,
            &path,
            Some(json!({"names": ["another-broker.internal"]})),
        )
        .await;
        assert_eq!(st, 200, "{name}");
        let closed = loop {
            match next_tick(&mut w).await {
                Ok(Some(_)) => continue,
                end => break end,
            }
        };
        assert!(
            matches!(&closed, Err(e) if e.code() == tonic::Code::Aborted),
            "{name}: {closed:?}"
        );
        let e = c
            .watch(WatchRequest {
                source: OAUTH.into(),
            })
            .await
            .unwrap_err();
        assert_eq!(e.code(), tonic::Code::PermissionDenied, "{name}");
        running.stop().await;
    }
}

/// The registrations cannot be read for a while: the Watch stays open and goes on ticking;
/// once they read again, a changed registration closes it, with no further write.
#[tokio::test]
async fn a_watch_outlives_registrations_it_cannot_read() {
    for (name, db, _d) in common::dbs().await {
        let api = TestApi::start(db).await;
        egress_resources(&api, None).await;
        let (st, v) = call(
            &api,
            Method::PUT,
            &format!("/v1/source-clients/{OAUTH}"),
            Some(json!({"unix": true})),
        )
        .await;
        assert_eq!(st, 200, "{name}: {v}");
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("source.sock");
        let settings = Settings {
            listen: format!("unix:{}", socket.display()),
            tls: None,
        };
        let running = start(&settings, api.db.clone(), Arc::new(test_broker()))
            .await
            .unwrap();
        let mut c = unix_client(&socket).await;
        let mut w = c
            .watch(WatchRequest {
                source: OAUTH.into(),
            })
            .await
            .unwrap()
            .into_inner();
        let mut seen = next_tick(&mut w).await.unwrap().unwrap();
        let exec = |q: &'static str| {
            let pool = api.db.pool.clone();
            async move {
                sqlx::query(q).execute(&pool).await.unwrap();
            }
        };

        exec("ALTER TABLE source_clients RENAME TO source_clients_away").await;
        exec("UPDATE counters SET n = n + 1 WHERE id = 'source_clients'").await;
        // Two polls at least, each failing to read the registrations: ticks, no ABORTED.
        for _ in 0..2 {
            exec("UPDATE counters SET n = n + 1 WHERE id = 'egress'").await;
            let v = loop {
                let v = next_tick(&mut w)
                    .await
                    .unwrap_or_else(|e| panic!("{name}: {e:?}"))
                    .unwrap();
                if v > seen {
                    break v;
                }
            };
            seen = v;
        }

        // Changed while unreadable, the counter not bumped again: closed once read.
        exec("UPDATE source_clients_away SET generation = generation + 1000").await;
        exec("ALTER TABLE source_clients_away RENAME TO source_clients").await;
        let closed = loop {
            match next_tick(&mut w).await {
                Ok(Some(_)) => continue,
                end => break end,
            }
        };
        assert!(
            matches!(&closed, Err(e) if e.code() == tonic::Code::Aborted),
            "{name}: {closed:?}"
        );
        running.stop().await;
    }
}
