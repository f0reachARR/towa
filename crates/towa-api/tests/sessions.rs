//! Into a machine through towa-api: a token for the node's data plane, used
//! there directly (towa-api is not in the stream, so its restart does not
//! cut it); Leases. On SQLite and PostgreSQL.
#![allow(clippy::too_many_lines, clippy::cognitive_complexity)] // a test reads as one scenario

mod common;

use std::time::Duration;

use common::stack::*;
use reqwest::Method;
use serde_json::{Value, json};
use tokio_stream::wrappers::ReceiverStream;
use towa_node_proto::v1::data_client::DataClient;
use towa_node_proto::v1::{ExecRequest, ExecStart, exec_request, exec_response};

/// Opens `argv` in the machine with a token from towa-api's answer.
async fn exec(
    endpoint: &str,
    token: &str,
    machine: &str,
    argv: &[&str],
) -> (
    tokio::sync::mpsc::Sender<ExecRequest>,
    tonic::Streaming<towa_node_proto::v1::ExecResponse>,
) {
    let mut client = DataClient::connect(endpoint.to_owned()).await.unwrap();
    let (tx, rx) = tokio::sync::mpsc::channel(8);
    tx.send(ExecRequest {
        msg: Some(exec_request::Msg::Start(ExecStart {
            machine_id: machine.into(),
            argv: argv.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        })),
    })
    .await
    .unwrap();
    let mut req = tonic::Request::new(ReceiverStream::new(rx));
    req.metadata_mut()
        .insert("authorization", format!("Bearer {token}").parse().unwrap());
    (tx, client.exec(req).await.unwrap().into_inner())
}

async fn output_until(rx: &mut tonic::Streaming<towa_node_proto::v1::ExecResponse>, want: &str) {
    let mut seen = String::new();
    while !seen.contains(want) {
        let m = tokio::time::timeout(Duration::from_secs(10), rx.message())
            .await
            .expect("output")
            .unwrap()
            .expect("still open");
        if let Some(exec_response::Msg::Output(o)) = m.msg {
            seen.push_str(&String::from_utf8_lossy(&o.data));
        }
    }
}

#[tokio::test]
async fn a_stream_opened_with_a_token_outlives_towa_api() {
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
        api.wait("running", &format!("/v1/machines/{id}"), |m| {
            observed(m, "running", 1)
        })
        .await;

        let c = api
            .post(&format!("/v1/machines/{id}/connect"), "unused", json!({}))
            .await;
        let (endpoint, token) = (
            c["endpoint"].as_str().unwrap().to_owned(),
            c["token"].as_str().unwrap().to_owned(),
        );
        assert_eq!(
            c["ops"],
            json!(["exec", "files"]),
            "{name}: exec and files unless named"
        );
        let (tx, mut rx) = exec(&endpoint, &token, &id, &["cat"]).await;
        tx.send(ExecRequest {
            msg: Some(exec_request::Msg::Stdin(b"before\n".to_vec().into())),
        })
        .await
        .unwrap();
        output_until(&mut rx, "before").await;

        // towa-api goes away: the stream goes on, and the token still
        // opens new ones (towa-node checks it alone).
        api.down().await;
        tx.send(ExecRequest {
            msg: Some(exec_request::Msg::Stdin(b"while-down\n".to_vec().into())),
        })
        .await
        .unwrap();
        output_until(&mut rx, "while-down").await;
        let (_tx2, mut rx2) = exec(&endpoint, &token, &id, &["echo", "new"]).await;
        output_until(&mut rx2, "new").await;
        api.up().await;
        tx.send(ExecRequest {
            msg: Some(exec_request::Msg::Stdin(b"after\n".to_vec().into())),
        })
        .await
        .unwrap();
        output_until(&mut rx, "after").await;

        // The token is for this machine only.
        let m2 = api
            .post(
                &format!("/v1/projects/{}/machines", s.project),
                "m2",
                json!({"template": "small"}),
            )
            .await;
        let id2 = m2["id"].as_str().unwrap().to_owned();
        api.wait("running", &format!("/v1/machines/{id2}"), |m| {
            observed(m, "running", 1)
        })
        .await;
        let mut client = DataClient::connect(endpoint.clone()).await.unwrap();
        let (txx, rxx) = tokio::sync::mpsc::channel(1);
        txx.send(ExecRequest {
            msg: Some(exec_request::Msg::Start(ExecStart {
                machine_id: id2.clone(),
                argv: vec!["true".into()],
                ..Default::default()
            })),
        })
        .await
        .unwrap();
        let mut req = tonic::Request::new(ReceiverStream::new(rxx));
        req.metadata_mut()
            .insert("authorization", format!("Bearer {token}").parse().unwrap());
        let e = client.exec(req).await.err().unwrap();
        assert_eq!(e.code(), tonic::Code::Unauthenticated, "{name}");

        let ev = api.get("/v1/events?limit=1000").await;
        assert!(
            ev["events"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["kind"] == "machine.connect" && e["subject"] == id.as_str()),
            "{name}"
        );
        api.down().await;
    }
}

#[tokio::test]
async fn only_tokens_with_machines_exec_get_in() {
    for (name, db, _d) in common::dbs().await {
        let node = TestNode::start().await;
        let mut api = TestApi::start(db).await;
        let s = api.setup(&node).await;
        let m = api
            .post(
                &format!("/v1/projects/{}/machines", s.project),
                "m",
                json!({"template": "small", "desired_state": "stopped"}),
            )
            .await;
        let id = m["id"].as_str().unwrap().to_owned();
        let connect = format!("/v1/machines/{id}/connect");
        // A token that may change machines, not get into them.
        let (_, t) = api
            .call(
                &api.token,
                Method::POST,
                "/v1/tokens",
                None,
                Some(json!({"scopes": ["machines:read", "machines:write"]})),
            )
            .await;
        let (st, v) = api
            .call(
                t["token"].as_str().unwrap(),
                Method::POST,
                &connect,
                None,
                Some(json!({})),
            )
            .await;
        assert_eq!(
            (st, v["error"]["kind"].as_str()),
            (403, Some("PERMISSION_DENIED")),
            "{name}"
        );
        // A viewer of the project: as for the API, a role too low answers as not there.
        let p = api
            .post("/v1/principals", "unused", json!({"name": "vic"}))
            .await;
        let (vic, vic_token) = (
            p["principal"]["id"].as_str().unwrap().to_owned(),
            p["token"]["token"].as_str().unwrap().to_owned(),
        );
        api.call(
            &api.token,
            Method::PUT,
            &format!("/v1/projects/{}/members/{vic}", s.project),
            None,
            Some(json!({"role": "viewer"})),
        )
        .await;
        let (st, _) = api
            .call(&vic_token, Method::POST, &connect, None, Some(json!({})))
            .await;
        assert_eq!(st, 404, "{name}: a viewer reached into the machine");
        // Not in the project at all: not there.
        let p = api
            .post("/v1/principals", "unused", json!({"name": "eve"}))
            .await;
        let (st, _) = api
            .call(
                p["token"]["token"].as_str().unwrap(),
                Method::POST,
                &connect,
                None,
                Some(json!({})),
            )
            .await;
        assert_eq!(st, 404, "{name}");
        // Operations: only exec and files.
        let (st, _) = api
            .call(
                &api.token,
                Method::POST,
                &connect,
                None,
                Some(json!({"ops": ["ports"]})),
            )
            .await;
        assert_eq!(st, 400, "{name}");
        let c = api
            .post(&connect, "unused", json!({"ops": ["files"]}))
            .await;
        assert_eq!(c["ops"], json!(["files"]), "{name}");
        let c = api
            .post(&connect, "unused", json!({"ops": ["port", "exec"]}))
            .await;
        assert_eq!(c["ops"], json!(["port", "exec"]), "{name}");
        api.down().await;
    }
}

/// A token made from `from`'s with `scopes`.
async fn mint(api: &TestApi, from: &str, scopes: Value) -> String {
    let (st, t) = api
        .call(
            from,
            Method::POST,
            "/v1/tokens",
            None,
            Some(json!({"scopes": scopes})),
        )
        .await;
    assert_eq!(st, 201, "{t}");
    t["token"].as_str().unwrap().to_owned()
}

/// machines:port: data plane tokens for ports and nothing else, for a gateway that forwards
/// ports but runs nothing. machines:exec implies it, so an exec token narrows to it.
#[tokio::test]
async fn a_port_token_forwards_ports_only() {
    for (name, db, _d) in common::dbs().await {
        let node = TestNode::start().await;
        let mut api = TestApi::start(db).await;
        let s = api.setup(&node).await;
        // A member of the project, whose machine it is.
        let p = api
            .post("/v1/principals", "unused", json!({"name": "pat"}))
            .await;
        let pat = p["token"]["token"].as_str().unwrap().to_owned();
        api.call(
            &api.token,
            Method::PUT,
            &format!(
                "/v1/projects/{}/members/{}",
                s.project,
                p["principal"]["id"].as_str().unwrap()
            ),
            None,
            Some(json!({"role": "member"})),
        )
        .await;
        let (st, m) = api
            .call(
                &pat,
                Method::POST,
                &format!("/v1/projects/{}/machines", s.project),
                Some("k-m"),
                Some(json!({"template": "small"})),
            )
            .await;
        assert_eq!(st, 201, "{m}");
        let id = m["id"].as_str().unwrap().to_owned();
        api.wait("running", &format!("/v1/machines/{id}"), |m| {
            observed(m, "running", 1)
        })
        .await;
        let connect = format!("/v1/machines/{id}/connect");
        // Narrowed from a token with machines:exec but not machines:port.
        let exec = mint(
            &api,
            &pat,
            json!(["machines:exec", "machines:read", "tokens:write"]),
        )
        .await;
        let port = mint(&api, &exec, json!(["machines:port", "machines:read"])).await;
        let ask = |ops: Value| {
            api.call(
                &port,
                Method::POST,
                &connect,
                None,
                Some(json!({"ops": ops})),
            )
        };
        let (st, c) = ask(json!(["port"])).await;
        assert_eq!((st, &c["ops"]), (200, &json!(["port"])), "{name}: {c}");
        for ops in [
            json!(["exec"]),
            json!(["files"]),
            json!(["port", "files"]),
            json!(null),
        ] {
            let (st, v) = ask(ops.clone()).await;
            assert_eq!(
                (st, v["error"]["kind"].as_str()),
                (403, Some("PERMISSION_DENIED")),
                "{name}: {ops}"
            );
        }
        // Nor anything else machines:exec allows, such as a commit.
        let (st, _) = api
            .call(
                &port,
                Method::POST,
                &format!("/v1/machines/{id}/commit"),
                Some("k-commit"),
                Some(json!({})),
            )
            .await;
        assert_eq!(st, 403, "{name}: a commit with machines:port");
        // On the node, the port token opens no exec.
        let mut client = DataClient::connect(c["endpoint"].as_str().unwrap().to_owned())
            .await
            .unwrap();
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        tx.send(ExecRequest {
            msg: Some(exec_request::Msg::Start(ExecStart {
                machine_id: id.clone(),
                argv: vec!["true".into()],
                ..Default::default()
            })),
        })
        .await
        .unwrap();
        let mut req = tonic::Request::new(ReceiverStream::new(rx));
        let t = c["token"].as_str().unwrap();
        req.metadata_mut()
            .insert("authorization", format!("Bearer {t}").parse().unwrap());
        let e = client.exec(req).await.err().unwrap();
        assert_eq!(e.code(), tonic::Code::Unauthenticated, "{name}");
        api.down().await;
    }
}

#[tokio::test]
async fn leases_run_out_unless_renewed() {
    for (name, db, _d) in common::dbs().await {
        let node = TestNode::start().await;
        let mut api = TestApi::start(db).await;
        let s = api.setup(&node).await;
        let m = api
            .post(
                &format!("/v1/projects/{}/machines", s.project),
                "m",
                json!({"template": "small", "desired_state": "stopped"}),
            )
            .await;
        let id = m["id"].as_str().unwrap().to_owned();
        let leases = format!("/v1/machines/{id}/leases");
        let long = api
            .post(
                &leases,
                "unused",
                json!({"ttl_secs": 600, "note": "editing"}),
            )
            .await;
        let short = api.post(&leases, "unused", json!({"ttl_secs": 1})).await;
        assert_eq!(
            api.get(&leases).await["leases"].as_array().unwrap().len(),
            2,
            "{name}"
        );
        tokio::time::sleep(Duration::from_millis(1300)).await;
        let l = api.get(&leases).await;
        assert_eq!(
            l["leases"].as_array().unwrap().len(),
            1,
            "{name}: an expired lease is listed"
        );
        assert_eq!(l["leases"][0]["note"], "editing");
        // A run-out lease is not renewed; a live one is.
        let (st, _) = api
            .call(
                &api.token,
                Method::PUT,
                &format!("/v1/leases/{}", short["id"].as_str().unwrap()),
                None,
                Some(json!({"ttl_secs": 60})),
            )
            .await;
        assert_eq!(st, 409, "{name}");
        let (st, v) = api
            .call(
                &api.token,
                Method::PUT,
                &format!("/v1/leases/{}", long["id"].as_str().unwrap()),
                None,
                Some(json!({"ttl_secs": 1200})),
            )
            .await;
        assert_eq!(st, 200, "{name}");
        assert!(
            v["expires_ms"].as_i64().unwrap() > long["expires_ms"].as_i64().unwrap(),
            "{name}"
        );
        let (st, _) = api
            .call(
                &api.token,
                Method::POST,
                &leases,
                None,
                Some(json!({"ttl_secs": 0})),
            )
            .await;
        assert_eq!(st, 400, "{name}");
        let (st, _) = api
            .call(
                &api.token,
                Method::DELETE,
                &format!("/v1/leases/{}", long["id"].as_str().unwrap()),
                None,
                None,
            )
            .await;
        assert_eq!(st, 204, "{name}");
        assert!(
            api.get(&leases).await["leases"]
                .as_array()
                .unwrap()
                .is_empty(),
            "{name}"
        );
        api.down().await;
    }
}
