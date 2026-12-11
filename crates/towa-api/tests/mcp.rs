//! Stage 2b: towa-mcp in front of towa-api and a node, through an MCP client: the client's own
//! token decides what it may do; a machine is made, used (exec, files) and committed.
#![allow(clippy::too_many_lines, clippy::cognitive_complexity)] // a test reads as one scenario

mod common;

use std::time::Duration;

use common::stack::*;
use rmcp::ServiceExt;
use rmcp::model::{CallToolRequestParams, CallToolResult};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use serde_json::{Value, json};

async fn serve_mcp(api: &TestApi) -> String {
    let app = towa_mcp::router(&towa_mcp::Settings {
        api_url: api.url.clone(),
        allowed_hosts: vec!["127.0.0.1".into()],
    });
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await });
    format!("http://{addr}{}", towa_mcp::PATH)
}

type Client = rmcp::service::RunningService<rmcp::RoleClient, ()>;

async fn client(url: &str, token: &str) -> Client {
    ().serve(StreamableHttpClientTransport::from_config(
        StreamableHttpClientTransportConfig::with_uri(url).auth_header(token),
    ))
    .await
    .unwrap()
}

fn text(r: &CallToolResult) -> String {
    r.content
        .iter()
        .filter_map(|c| c.as_text().map(|t| t.text.clone()))
        .collect()
}

/// A tool's answer as JSON, and whether it was an error.
async fn call(c: &Client, tool: &'static str, args: Value) -> (bool, Value) {
    let r = c
        .call_tool(
            CallToolRequestParams::new(tool).with_arguments(args.as_object().unwrap().clone()),
        )
        .await
        .unwrap();
    let t = text(&r);
    (
        r.is_error == Some(true),
        serde_json::from_str(&t).unwrap_or(Value::String(t)),
    )
}

#[tokio::test]
async fn an_mcp_client_makes_and_uses_a_machine_with_its_own_token() {
    let (_, db, _d) = common::dbs().await.remove(0);
    let node = TestNode::start().await;
    let api = TestApi::start(db).await;
    let s = api.setup(&node).await;
    let url = serve_mcp(&api).await;

    // No token: refused before MCP.
    let r = reqwest::Client::new()
        .post(&url)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .body(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 401);
    assert_eq!(r.headers()["www-authenticate"], "Bearer");

    let c = client(&url, &api.token).await;
    let tools: Vec<String> = c
        .list_all_tools()
        .await
        .unwrap()
        .into_iter()
        .map(|t| t.name.to_string())
        .collect();
    for want in [
        "create_machine",
        "exec",
        "exec_output",
        "list_execs",
        "read_file",
        "write_file",
        "commit_machine",
    ] {
        assert!(tools.iter().any(|t| t == want), "{want} not in {tools:?}");
    }

    let (err, projects) = call(&c, "list_projects", json!({})).await;
    assert!(!err, "{projects}");
    assert!(projects.to_string().contains(&s.project));

    let (err, m) = call(
        &c,
        "create_machine",
        json!({"project": s.project, "template": "small", "name": "via-mcp"}),
    )
    .await;
    assert!(!err, "{m}");
    let id = m["id"].as_str().unwrap().to_owned();
    api.wait("running", &format!("/v1/machines/{id}"), |m| {
        observed(m, "running", 1)
    })
    .await;

    // exec: status, output, stdin.
    let (err, r) = call(
        &c,
        "exec",
        json!({"machine": id, "command": "cat; echo err >&2; exit 3", "stdin": "hello"}),
    )
    .await;
    assert!(!err, "{r}");
    assert_eq!(r["exit_code"], 3, "{r}");
    assert_eq!(r["running"], false, "{r}");
    assert_eq!(r["stdout"]["text"], "hello", "{r}");
    assert_eq!(r["stderr"]["text"], "err\n", "{r}");

    // Only the last bytes of a long output; the offset says how much there was.
    let (_, r) = call(
        &c,
        "exec",
        json!({"machine": id, "argv": ["sh", "-c", "seq 1 2000"], "max_output_bytes": 10}),
    )
    .await;
    assert_eq!(r["stdout"]["text"], "1999\n2000\n", "{r}");
    assert_eq!(
        r["stdout"]["omitted"].as_u64().unwrap() + 10,
        r["stdout"]["offset"].as_u64().unwrap()
    );

    // Not finished within the wait: it goes on, and exec_output reads on from the offsets.
    let (_, r) = call(
        &c,
        "exec",
        json!({"machine": id, "command": "echo one; sleep 2; echo two", "wait_secs": 1}),
    )
    .await;
    assert_eq!(r["running"], true, "{r}");
    assert_eq!(r["stdout"]["text"], "one\n", "{r}");
    // Listed while it runs, the newest first, with where its output ends.
    let (err, l) = call(&c, "list_execs", json!({"machine": id, "running": true})).await;
    assert!(!err, "{l}");
    let first = &l["execs"][0];
    assert_eq!(first["exec_id"], r["exec_id"], "{l}");
    assert_eq!(first["state"], "running", "{l}");
    assert_eq!(first["argv"][2], "echo one; sleep 2; echo two", "{l}");
    assert_eq!(first["stdout_end"], r["stdout"]["offset"], "{l}");
    assert_eq!(
        l["execs"].as_array().unwrap().len(),
        1,
        "only the running one: {l}"
    );
    let (_, r2) = call(
        &c,
        "exec_output",
        json!({"machine": id, "exec_id": r["exec_id"], "stdout_offset": r["stdout"]["offset"],
               "stderr_offset": r["stderr"]["offset"], "wait_secs": 10}),
    )
    .await;
    assert_eq!(r2["running"], false, "{r2}");
    assert_eq!(r2["exit_code"], 0, "{r2}");
    assert_eq!(r2["stdout"]["text"], "two\n", "{r2}");
    let (_, l) = call(&c, "list_execs", json!({"machine": id})).await;
    assert_eq!(l["execs"][0]["exec_id"], r["exec_id"], "{l}");
    assert_eq!(l["execs"][0]["state"], "exited", "{l}");
    assert_eq!(l["execs"][0]["exit_code"], 0, "{l}");
    assert!(
        l["execs"].as_array().unwrap().len() >= 3,
        "the finished ones too: {l}"
    );

    // Files: text and bytes, in pieces.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("note.txt");
    let path = path.to_str().unwrap();
    let (err, w) = call(
        &c,
        "write_file",
        json!({"machine": id, "path": path, "content": "abcdef"}),
    )
    .await;
    assert!(!err, "{w}");
    assert_eq!(w["size"], 6);
    let (_, f) = call(
        &c,
        "read_file",
        json!({"machine": id, "path": path, "max_bytes": 4}),
    )
    .await;
    assert_eq!(
        f,
        json!({"content": "abcd", "encoding": "utf8", "next_offset": 4})
    );
    let (_, f) = call(
        &c,
        "read_file",
        json!({"machine": id, "path": path, "offset": 4}),
    )
    .await;
    assert_eq!(f, json!({"content": "ef", "encoding": "utf8"}));
    let bin = dir.path().join("bin");
    let bin = bin.to_str().unwrap();
    call(
        &c,
        "write_file",
        json!({"machine": id, "path": bin, "content": "/wA=", "encoding": "base64"}),
    )
    .await;
    let (_, f) = call(&c, "read_file", json!({"machine": id, "path": bin})).await;
    assert_eq!(f, json!({"content": "/wA=", "encoding": "base64"}));

    // towa-api's refusals come back as tool errors the model can read.
    let (err, r) = call(&c, "commit_machine", json!({"machine": id})).await;
    assert!(err, "a running machine was committed: {r}");
    assert!(
        r.to_string().contains("409") || r.to_string().contains("stopped"),
        "{r}"
    );
    // Its egress: grants and the latest egress events, with a cursor for what follows.
    let (err, r) = call(&c, "egress_status", json!({"machine": id})).await;
    assert!(!err, "{r}");
    assert!(
        r["grants"].is_array() && r["cursor"].is_i64() && r["events"].is_array(),
        "{r}"
    );
    let (err, r) = call(
        &c,
        "egress_status",
        json!({"machine": id, "after": r["cursor"]}),
    )
    .await;
    assert!(!err && r["events"].as_array().unwrap().is_empty(), "{r}");
    // An ID spelled to reach another route once a URL parser reads it: refused.
    for bad in [
        "../projects",
        "x\\..\\..\\projects",
        ".\t.",
        "a/b",
        "a%2Fb",
        "",
    ] {
        let (err, r) = call(&c, "get_machine", json!({"machine": bad})).await;
        assert!(
            err && r.to_string().contains("not an ID or name"),
            "{bad:?}: {r}"
        );
    }

    // More standard input than a channel holds still goes.
    let big = "x".repeat(1024 * 1024);
    let (err, r) = call(
        &c,
        "exec",
        json!({"machine": id, "command": "wc -c", "stdin": big, "wait_secs": 30}),
    )
    .await;
    assert!(!err, "{r}");
    assert_eq!(
        r["stdout"]["text"].as_str().unwrap().trim(),
        "1048576",
        "{r}"
    );

    // No wait at all: the exec is still known, and read on.
    let (_, r) = call(
        &c,
        "exec",
        json!({"machine": id, "command": "sleep 1; echo late", "wait_secs": 0}),
    )
    .await;
    assert!(!r["exec_id"].as_str().unwrap().is_empty(), "{r}");
    let (_, r2) = call(
        &c,
        "exec_output",
        json!({"machine": id, "exec_id": r["exec_id"], "stdout_offset": 0, "stderr_offset": 0,
               "wait_secs": 10}),
    )
    .await;
    assert_eq!(r2["stdout"]["text"], "late\n", "{r2}");

    // Each request is its own caller: the same client's next request with bob's token is
    // bob's (no session holds a token).
    let (_, bob) = api
        .call(
            &api.token,
            reqwest::Method::POST,
            "/v1/principals",
            None,
            Some(json!({"name": "bob"})),
        )
        .await;
    let bob_token = bob["token"]["token"].as_str().unwrap().to_owned();
    let raw = |token: String| {
        let (url, id) = (url.clone(), id.clone());
        async move {
            let r = reqwest::Client::new()
                .post(&url)
                .bearer_auth(token)
                .header("content-type", "application/json")
                .header("accept", "application/json, text/event-stream")
                .header("mcp-protocol-version", "2025-06-18")
                .json(&json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call",
                              "params": {"name": "get_machine", "arguments": {"machine": id}}}))
                .send()
                .await
                .unwrap();
            assert!(
                r.headers().get("mcp-session-id").is_none(),
                "a session was made"
            );
            r.json::<Value>().await.unwrap()
        }
    };
    let mine = raw(api.token.clone()).await;
    assert_eq!(mine["result"]["isError"], false, "{mine}");
    let bobs = raw(bob_token.clone()).await;
    assert_eq!(bobs["result"]["isError"], true, "{bobs}");

    // Stopped, then committed.
    let (err, r) = call(
        &c,
        "set_machine_state",
        json!({"machine": id, "state": "stopped"}),
    )
    .await;
    assert!(!err, "{r}");
    api.wait("stopped", &format!("/v1/machines/{id}"), |m| {
        observed(m, "stopped", 2)
    })
    .await;
    let (err, r) = call(
        &c,
        "commit_machine",
        json!({"machine": id, "name": "from-mcp"}),
    )
    .await;
    assert!(!err, "{r}");
    let image = r["image"]["id"].as_str().unwrap().to_owned();
    api.wait("the image", &format!("/v1/images/{image}"), |v| {
        v["state"] == "ready"
    })
    .await;

    // Another principal's token reaches nothing of this project.
    let bob = client(&url, &bob_token).await;
    let (err, r) = call(&bob, "get_machine", json!({"machine": id})).await;
    assert!(err, "{r}");
    let (err, r) = call(&bob, "exec", json!({"machine": id, "command": "true"})).await;
    assert!(err, "{r}");

    let (err, r) = call(&c, "delete_machine", json!({"machine": id})).await;
    assert!(!err, "{r}");
    tokio::time::sleep(Duration::from_millis(10)).await;
}
