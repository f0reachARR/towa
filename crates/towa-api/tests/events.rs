//! The event stream (SSE): resumed by Last-Event-ID with nothing lost and
//! nothing twice, across a towa-api restart; ended when the token is revoked.
#![allow(clippy::too_many_lines, clippy::cognitive_complexity)] // a test reads as one scenario

mod common;

use std::time::Duration;

use common::stack::*;
use futures_util::StreamExt;
use serde_json::{Value, json};

/// Reads SSE events from `resp` until `n` arrived or `within` passed.
async fn read(
    resp: &mut reqwest::Response,
    buf: &mut String,
    n: usize,
    within: Duration,
) -> Vec<Value> {
    let mut out = vec![];
    let deadline = tokio::time::Instant::now() + within;
    while out.len() < n {
        while let Some(i) = buf.find("\n\n") {
            let block: String = buf.drain(..i + 2).collect();
            if let Some(data) = block.lines().find_map(|l| l.strip_prefix("data:")) {
                out.push(serde_json::from_str(data.trim()).unwrap());
            }
        }
        if out.len() >= n {
            break;
        }
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(left, resp.chunk()).await {
            Ok(Ok(Some(c))) => buf.push_str(&String::from_utf8_lossy(&c)),
            _ => break,
        }
    }
    out
}

async fn open(api: &TestApi, token: &str, last: Option<i64>) -> reqwest::Response {
    let mut r = api
        .http
        .get(format!("{}/v1/events/stream", api.url))
        .bearer_auth(token);
    if let Some(l) = last {
        r = r.header("Last-Event-ID", l.to_string());
    }
    let resp = r.send().await.unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    resp
}

/// A client gone ends its stream at once, even with nothing to send.
#[tokio::test]
async fn a_stream_ends_with_its_client() {
    for (name, db, _d) in common::dbs().await {
        let mut api = TestApi::start(db).await;
        let p = api
            .post("/v1/projects", "quiet", json!({"name": "quiet"}))
            .await;
        let quiet = p["id"].as_str().unwrap().to_owned();
        let resp = api
            .http
            .get(format!(
                "{}/v1/events/stream?project={quiet}&after=1000000",
                api.url
            ))
            .bearer_auth(&api.token)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            api.streams.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "{name}"
        );
        drop(resp);
        // Events elsewhere, none for this stream.
        for i in 0..3 {
            api.post(
                "/v1/projects",
                &format!("other{i}"),
                json!({"name": format!("other{i}")}),
            )
            .await;
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while api.streams.load(std::sync::atomic::Ordering::SeqCst) != 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "{name}: the stream outlived its client"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        api.down().await;
    }
}

#[tokio::test]
async fn the_stream_resumes_where_it_stopped() {
    for (name, db, _d) in common::dbs().await {
        let mut api = TestApi::start(db).await;
        let mut seen: Vec<i64> = vec![];
        for i in 0..5 {
            api.post(
                "/v1/projects",
                &format!("p{i}"),
                json!({"name": format!("p{i}")}),
            )
            .await;
        }
        let mut resp = open(&api, &api.token, None).await;
        let mut buf = String::new();
        let got = read(&mut resp, &mut buf, 3, Duration::from_secs(5)).await;
        seen.extend(got.iter().map(|e| e["seq"].as_i64().unwrap()));
        drop(resp);

        // More while nobody listens, and a towa-api restart.
        for i in 5..8 {
            api.post(
                "/v1/projects",
                &format!("p{i}"),
                json!({"name": format!("p{i}")}),
            )
            .await;
        }
        api.down().await;
        api.up().await;
        let mut resp = open(&api, &api.token, seen.last().copied()).await;
        let mut buf = String::new();
        let got = read(&mut resp, &mut buf, 5, Duration::from_secs(5)).await;
        seen.extend(got.iter().map(|e| e["seq"].as_i64().unwrap()));
        // And one written while it listens.
        api.post("/v1/projects", "p8", json!({"name": "p8"})).await;
        let got = read(&mut resp, &mut buf, 1, Duration::from_secs(5)).await;
        assert_eq!(got.len(), 1, "{name}: a live event did not arrive");
        assert_eq!(got[0]["kind"], "project.created");
        seen.extend(got.iter().map(|e| e["seq"].as_i64().unwrap()));
        assert_eq!(
            seen,
            (1..=9).collect::<Vec<_>>(),
            "{name}: lost or repeated"
        );

        // A revoked token's stream ends.
        let (_, t) = api
            .call(
                &api.token,
                reqwest::Method::POST,
                "/v1/tokens",
                None,
                Some(json!({"scopes": ["machines:read", "tokens:write"]})),
            )
            .await;
        let (tid, tok) = (
            t["id"].as_str().unwrap().to_owned(),
            t["token"].as_str().unwrap().to_owned(),
        );
        let resp = open(&api, &tok, Some(1_000_000)).await;
        let (st, _) = api
            .call(
                &tok,
                reqwest::Method::DELETE,
                &format!("/v1/tokens/{tid}"),
                None,
                None,
            )
            .await;
        assert_eq!(st, 204);
        let ended = tokio::time::timeout(Duration::from_secs(20), async {
            let mut body = resp.bytes_stream();
            while let Some(c) = body.next().await {
                if c.is_err() {
                    break;
                }
            }
        })
        .await;
        assert!(ended.is_ok(), "{name}: a revoked token's stream went on");
        api.down().await;
    }
}
