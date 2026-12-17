//! Retention (crate::retention): events older than the retention go once every webhook of
//! their project has them, readers are told the first number kept (`oldest`, the stream's
//! `gap`), and ended grants go. On SQLite and PostgreSQL.
#![allow(clippy::too_many_lines, clippy::cognitive_complexity)] // a test reads as one scenario

mod common;

use std::time::Duration;

use common::stack::*;
use serde_json::{Value, json};
use sqlx::Row;
use towa_api::db::{Db, now_ms};
use towa_api::events::{Actor, EventKind, emit};
use towa_api::retention::prune;

const RETENTION: Duration = Duration::from_secs(90 * 24 * 3600);
const DAY_MS: i64 = 24 * 3600 * 1000;

/// Writes an event of `project`; its number.
async fn event(db: &Db, project: Option<&str>) -> i64 {
    let mut tx = db.begin().await.unwrap();
    emit(
        &mut tx,
        project,
        EventKind::ProjectCreated,
        project.unwrap_or("none"),
        json!({}),
        &Actor::default(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    sqlx::query("SELECT MAX(seq) FROM events")
        .fetch_one(&db.pool)
        .await
        .unwrap()
        .get(0)
}

async fn seqs(db: &Db) -> Vec<i64> {
    sqlx::query("SELECT seq FROM events ORDER BY seq")
        .fetch_all(&db.pool)
        .await
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect()
}

/// A webhook of `project` with its cursor at `cursor`, turned off (the worker leaves it).
async fn webhook(db: &Db, id: &str, project: &str, cursor: i64) {
    sqlx::query(
        "INSERT INTO webhooks (id, project, url, kinds, description, secret, enabled, cursor, \
         attempts, next_ms, lease_until_ms, created_ms) \
         VALUES ($1, $2, 'http://127.0.0.1:9/', '[]', '', 'x', 0, $3, 0, 0, 0, 0)",
    )
    .bind(id)
    .bind(project)
    .bind(cursor)
    .execute(&db.pool)
    .await
    .unwrap();
}

/// The stream's first SSE frame from `query`.
async fn first_frame(api: &TestApi, query: &str) -> String {
    let mut resp = api
        .http
        .get(format!("{}/v1/events/stream?{query}", api.url))
        .bearer_auth(&api.token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    let mut text = String::new();
    while !text.contains("\n\n") {
        let chunk = tokio::time::timeout(Duration::from_secs(5), resp.chunk())
            .await
            .expect("a frame")
            .unwrap()
            .expect("still open");
        text.push_str(&String::from_utf8_lossy(&chunk));
    }
    text
}

/// What the stream from `query` sends in `wait`.
async fn frames_for(api: &TestApi, query: &str, wait: Duration) -> String {
    let mut resp = api
        .http
        .get(format!("{}/v1/events/stream?{query}", api.url))
        .bearer_auth(&api.token)
        .send()
        .await
        .unwrap();
    let mut text = String::new();
    let deadline = tokio::time::Instant::now() + wait;
    while let Ok(Ok(Some(chunk))) = tokio::time::timeout_at(deadline, resp.chunk()).await {
        text.push_str(&String::from_utf8_lossy(&chunk));
    }
    text
}

#[tokio::test]
async fn old_events_go_once_every_webhook_of_their_project_has_them() {
    for (name, db, _d) in common::dbs().await {
        let api = TestApi::start(db.clone()).await;
        let page = api.get("/v1/events?after=0").await;
        assert_eq!(page["oldest"], 1, "{name}: nothing deleted yet");
        let quiet = api
            .post("/v1/projects", "quiet", json!({"name": "quiet"}))
            .await["id"]
            .as_str()
            .unwrap()
            .to_owned();

        let s1 = event(&db, Some("pa")).await;
        webhook(&db, "wh_a", "pa", s1).await;
        let _s2 = event(&db, Some("pb")).await;
        let _s3 = event(&db, None).await;
        let s4 = event(&db, Some("pa")).await;
        let s5 = event(&db, Some("pb")).await;
        // All of them older than the retention; then one that is not.
        sqlx::query("UPDATE events SET time_ms = $1")
            .bind(now_ms() - 91 * DAY_MS)
            .execute(&db.pool)
            .await
            .unwrap();
        let s6 = event(&db, Some("pa")).await;

        // In batches of two: the webhook of pa holds s4 (after its cursor), nothing holds the
        // others.
        let p = prune(&db, RETENTION, 2).await.unwrap();
        assert_eq!(seqs(&db).await, vec![s4, s6], "{name}");
        assert_eq!(p.events, s5 as u64 - 1, "{name}: all but s4 up to s5");

        // Readers are told: every event from s5 + 1 on is kept.
        let page = api.get("/v1/events?after=0&limit=1000").await;
        assert_eq!(page["oldest"], s5 + 1, "{name}");
        let got: Vec<i64> = page["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["seq"].as_i64().unwrap())
            .collect();
        assert_eq!(got, vec![s4, s6], "{name}");

        // A reader of a quiet project reads to the head of the log, past the others' events:
        // kept on, its cursor stays ahead of what retention deletes.
        let page = api
            .get(&format!("/v1/events?project={quiet}&after=0"))
            .await;
        assert_eq!(page["events"], json!([]), "{name}");
        assert_eq!(page["cursor"], s6, "{name}");

        // The stream from before `oldest` says so first (without an id), from after it does not.
        let gap = first_frame(&api, "after=0").await;
        assert!(
            gap.contains(&format!("event: {}", towa_client::EVENTS_GAP)),
            "{name}: {gap}"
        );
        assert!(!gap.contains("id:"), "{name}: {gap}");
        let data: Value = serde_json::from_str(
            gap.lines()
                .find_map(|l| l.strip_prefix("data:"))
                .unwrap()
                .trim(),
        )
        .unwrap();
        assert_eq!(data, json!({"after": 0, "oldest": s5 + 1}), "{name}");
        // Told once, though the stream reads again every second.
        let all = frames_for(&api, "after=0", Duration::from_millis(2500)).await;
        assert_eq!(all.matches("event: gap").count(), 1, "{name}: {all}");
        let fine = first_frame(&api, &format!("after={s5}")).await;
        assert!(fine.contains(&format!("id: {s6}")), "{name}: {fine}");

        // Delivered: s4 goes; s6 is too young. `oldest` stays (s4 was below it).
        sqlx::query("UPDATE webhooks SET cursor = $1")
            .bind(s6)
            .execute(&db.pool)
            .await
            .unwrap();
        let p = prune(&db, RETENTION, 2).await.unwrap();
        assert_eq!(p.events, 1, "{name}");
        assert_eq!(seqs(&db).await, vec![s6], "{name}");
        assert_eq!(
            api.get("/v1/events?after=0").await["oldest"],
            s5 + 1,
            "{name}"
        );
    }
}

/// Inserts a grant as the API leaves it.
async fn grant(db: &Db, id: &str, expires: Option<i64>, revoked: Option<Option<i64>>, ended: bool) {
    sqlx::query(
        "INSERT INTO grants (id, machine, project, allow, expires_ms, revoked, revoked_ms, \
         created_ms, version, applied, ended) VALUES ($1, 'm', 'p', '[]', $2, $3, $4, 0, 1, 1, $5)",
    )
    .bind(id)
    .bind(expires)
    .bind(i64::from(revoked.is_some()))
    .bind(revoked.flatten())
    .bind(i64::from(ended))
    .execute(&db.pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn grants_go_once_they_ended_longer_than_the_retention_ago() {
    for (name, db, _d) in common::dbs().await {
        let old = now_ms() - 91 * DAY_MS;
        let recent = now_ms() - DAY_MS;
        grant(&db, "revoked_old", None, Some(Some(old)), false).await;
        grant(&db, "revoked_recent", Some(old), Some(Some(recent)), false).await;
        // Revoked before revocations were recorded: from the first pruning on.
        grant(&db, "revoked_unknown", None, Some(None), false).await;
        grant(&db, "expired_old", Some(old), None, true).await;
        // Expired, not told yet (grants_expired tells it first).
        grant(&db, "expired_untold", Some(old), None, false).await;
        grant(&db, "expired_recent", Some(recent), None, true).await;
        grant(&db, "forever", None, None, false).await;
        // A grant of a machine deleted (forgotten) long ago goes; its grants were not revoked.
        sqlx::query(
            "INSERT INTO grants (id, machine, project, allow, expires_ms, revoked, created_ms, \
             version, applied, ended) VALUES ('of_gone', 'gone', 'p', '[]', NULL, 0, 0, 1, 1, 1)",
        )
        .execute(&db.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO machines (id, project, template, image, runtime_class, vcpus, memory_bytes, \
             disk_bytes, node, desired, generation, egress_principal, phase, observed_generation, \
             rejected_generation, forgotten, created_ms, updated_ms) \
             VALUES ('gone', 'p', 't', 'i', 'c', 1, 1, 1, 'n', 'deleted', 1, 'e', 'deleted', 1, 0, 1, 0, $1)",
        )
        .bind(old)
        .execute(&db.pool)
        .await
        .unwrap();
        let p = prune(&db, RETENTION, 1).await.unwrap();
        assert_eq!(p.grants, 3, "{name}");
        let left: Vec<String> = sqlx::query("SELECT id FROM grants ORDER BY id")
            .fetch_all(&db.pool)
            .await
            .unwrap()
            .iter()
            .map(|r| r.get(0))
            .collect();
        assert_eq!(
            left,
            vec![
                "expired_recent",
                "expired_untold",
                "forever",
                "revoked_recent",
                "revoked_unknown"
            ],
            "{name}"
        );
        let stamped: Option<i64> =
            sqlx::query("SELECT revoked_ms FROM grants WHERE id = 'revoked_unknown'")
                .fetch_one(&db.pool)
                .await
                .unwrap()
                .get(0);
        assert!(stamped.is_some_and(|t| t > recent), "{name}");
    }
}
