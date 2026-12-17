//! Running execs as an implicit Lease (ADR 3): the node reports them
//! (MachineStatus.running_execs), and no idle suspend happens while one runs. On SQLite and
//! PostgreSQL.
#![allow(clippy::too_many_lines, clippy::cognitive_complexity)] // a test reads as one scenario

mod common;

use common::stack::*;
use serde_json::{Value, json};
use sqlx::Row;
use towa_node_proto::v1::{CloseStdin, ExecRequest, ExecResponse, ExecStart, exec_request};

/// Starts `cat` in the machine through the data plane, with a token from towa-api; the stream
/// is kept so that stdin can be closed later.
async fn cat(
    api: &TestApi,
    id: &str,
) -> (
    tokio::sync::mpsc::Sender<ExecRequest>,
    tonic::Streaming<ExecResponse>,
) {
    let c = api
        .post(&format!("/v1/machines/{id}/connect"), "unused", json!({}))
        .await;
    let mut client = towa_node_proto::v1::data_client::DataClient::connect(
        c["endpoint"].as_str().unwrap().to_owned(),
    )
    .await
    .unwrap();
    let (tx, rx) = tokio::sync::mpsc::channel(8);
    tx.send(ExecRequest {
        msg: Some(exec_request::Msg::Start(ExecStart {
            machine_id: id.into(),
            argv: vec!["cat".into()],
            ..Default::default()
        })),
    })
    .await
    .unwrap();
    let mut req = tonic::Request::new(tokio_stream::wrappers::ReceiverStream::new(rx));
    req.metadata_mut().insert(
        "authorization",
        format!("Bearer {}", c["token"].as_str().unwrap())
            .parse()
            .unwrap(),
    );
    (tx, client.exec(req).await.unwrap().into_inner())
}

/// The machine's row: running execs and when it was last active.
async fn execs_row(api: &TestApi, id: &str) -> (i64, i64) {
    let r = sqlx::query("SELECT running_execs, active_ms FROM machines WHERE id = $1")
        .bind(id)
        .fetch_one(&api.db.pool)
        .await
        .unwrap();
    (r.get(0), r.get(1))
}

/// Waits for the row to have `n` running execs; its `active_ms` then.
async fn execs_until(api: &TestApi, id: &str, n: i64) -> i64 {
    for _ in 0..400 {
        let (e, active) = execs_row(api, id).await;
        if e == n {
            return active;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("running execs never {n}: {:?}", execs_row(api, id).await);
}

/// No idle suspend while an exec runs, and idle from its end on. A node that does not report
/// running execs (capability machine.execs) is suspended as before.
#[tokio::test]
async fn running_execs_hold_off_idle_suspend() {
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

        // An exec runs: idle long enough, but not suspended.
        let (tx, _rx) = cat(&api, &id).await;
        execs_until(&api, &id, 1).await;
        set_active(120_000).await;
        assert_eq!(
            towa_api::control::suspend_idle(&api.db).await.unwrap(),
            0,
            "{name}"
        );
        assert_eq!(api.get(&path).await["desired_state"], "running", "{name}");

        // It ends: idle from then on, not suspended at once.
        let before = towa_api::db::now_ms();
        tx.send(ExecRequest {
            msg: Some(exec_request::Msg::CloseStdin(CloseStdin {})),
        })
        .await
        .unwrap();
        let active = execs_until(&api, &id, 0).await;
        assert!(active >= before, "{name}: active from the exec's end");
        assert_eq!(
            towa_api::control::suspend_idle(&api.db).await.unwrap(),
            0,
            "{name}"
        );

        // A node that went back to a version without machine.execs: its count is not trusted
        // (left 0), and the machine is suspended as before.
        let (_tx2, _rx2) = cat(&api, &id).await;
        execs_until(&api, &id, 1).await;
        let hello: String = sqlx::query("SELECT hello FROM nodes")
            .fetch_one(&api.db.pool)
            .await
            .unwrap()
            .get(0);
        let mut older: Value = serde_json::from_str(&hello).unwrap();
        older["capabilities"]
            .as_array_mut()
            .unwrap()
            .retain(|c| c != towa_node_proto::capability::MACHINE_EXECS);
        sqlx::query("UPDATE nodes SET hello = $1")
            .bind(older.to_string())
            .execute(&api.db.pool)
            .await
            .unwrap();
        execs_until(&api, &id, 0).await;
        set_active(120_000).await;
        // The loop may have got there first; either way it happened once.
        let _ = towa_api::control::suspend_idle(&api.db).await.unwrap();
        api.wait("suspended", &path, |v| observed(v, "suspended", 2))
            .await;
    }
}
