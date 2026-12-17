//! kanata's denials read from the nodes into events.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use serde_json::{Value, json};
use sqlx::Row;
use tonic::transport::Channel;
use towa_node_proto::v1::node_client::NodeClient;
use towa_node_proto::v1::{HelloRequest, ReadDenialsRequest};

use super::Config;
use crate::db::{Db, Tx, now_ms};
use crate::events::{EventKind, Pending, emit_all};

/// A denial is written as an event once per subject (a machine, or the node), destination,
/// port and reason in this time; repeats in it are counted in `egress.denials_suppressed`, so
/// a guest that keeps retrying does not grow the event log as fast as kanata refuses it, and a
/// destination refused for the first time is never lost among them.
const DENIAL_WINDOW_MS: i64 = 60_000;

/// The most new denials of one subject written from one page: a guest trying many
/// destinations at once is counted past it.
const DENIAL_EVENTS_PER_PAGE: usize = 100;

/// kanata's reason for a request no allow rule matched: the one a grant (allow rules) undoes.
/// Deny rules, internal addresses and the like decide whatever is allowed.
const GRANTABLE_REASON: &str = "not-allowed";

/// How long a read of denials waits for one: under the channel's 30 s timeout.
const DENIALS_WAIT_SECS: u32 = 20;

/// Reads kanata's denials from a node into events (docs/design/egress.md, "拒否のイベント"),
/// apart from the session (a read waits for records), on the session's connection while it has
/// one (`channel`): none between sessions, nor before the node is known to be the right one.
pub(super) async fn denials_loop(
    db: Db,
    cfg: Config,
    node: String,
    mut channel: tokio::sync::watch::Receiver<Option<Channel>>,
) {
    let mut backoff = Duration::from_millis(500);
    loop {
        let Ok(ch) = channel.wait_for(Option::is_some).await.map(|c| c.clone()) else {
            return;
        };
        let Some(ch) = ch else { continue };
        match denials_session(&db, &cfg, &node, ch, &mut channel).await {
            Ok(()) => backoff = Duration::from_millis(500),
            Err(e) => {
                tracing::debug!(node, error = %e, "reading denials");
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(cfg.max_backoff);
            }
        }
    }
}

fn node_has_egress(hello: Option<String>) -> bool {
    hello
        .and_then(|h| serde_json::from_str::<Value>(&h).ok())
        .is_some_and(|h| {
            h["capabilities"]
                .as_array()
                .is_some_and(|a| a.iter().any(|c| c == towa_node_proto::capability::EGRESS))
        })
}

async fn denials_session(
    db: &Db,
    cfg: &Config,
    node: &str,
    channel: Channel,
    session: &mut tokio::sync::watch::Receiver<Option<Channel>>,
) -> anyhow::Result<()> {
    let row = sqlx::query("SELECT hello, node_id FROM nodes WHERE id = $1")
        .bind(node)
        .fetch_optional(&db.pool)
        .await?
        .ok_or_else(|| anyhow::anyhow!("the node was removed"))?;
    let (hello, recorded): (Option<String>, Option<String>) = (row.get(0), row.get(1));
    if !node_has_egress(hello) {
        tokio::time::sleep(cfg.resync.max(Duration::from_secs(1))).await;
        return Ok(());
    }
    let mut client = NodeClient::new(channel);
    // The connection reconnects by itself, to whatever answers at the address now: after an
    // error, the session may not have noticed yet. The node checked again, as the session does,
    // so that another node's store does not reset this one's cursor.
    let answered = client
        .hello(HelloRequest {
            capabilities: vec![],
        })
        .await?
        .into_inner()
        .node_id;
    if recorded.as_deref() != Some(answered.as_str()) {
        anyhow::bail!("the node answered as {answered}");
    }
    loop {
        let cur =
            sqlx::query("SELECT denials_store, denials_after, hello FROM nodes WHERE id = $1")
                .bind(node)
                .fetch_one(&db.pool)
                .await?;
        if !node_has_egress(cur.get(2)) {
            return Ok(());
        }
        let (store, after): (String, i64) = (cur.get(0), cur.get(1));
        let page = client
            .read_denials(ReadDenialsRequest {
                store: store.clone(),
                after: after as u64,
                limit: 500,
                wait_secs: DENIALS_WAIT_SECS,
            })
            .await?
            .into_inner();
        // The session ended or began again meanwhile: the connection may lead to another node
        // now (the session checks it is the right one; this does not). Its next connection.
        if session.has_changed().unwrap_or(true) {
            return Ok(());
        }
        if page.store != store && after != 0 {
            // kanata's store was made again: its numbers start over.
            sqlx::query(
                "UPDATE nodes SET denials_store = $1, denials_after = 0 \
                 WHERE id = $2 AND denials_store = $3 AND denials_after = $4",
            )
            .bind(&page.store)
            .bind(node)
            .bind(&store)
            .bind(after)
            .execute(&db.pool)
            .await?;
            continue;
        }
        ingest_denials(db, node, &store, after, &page).await?;
    }
}

/// What makes two denials the same for `DENIAL_WINDOW_MS`: destination, port and reason.
fn denial_mark(data: &Value) -> String {
    json!([data["event"], data["host"], data["port"], data["reason"]]).to_string()
}

/// What a denial event carries of kanata's record (ADR 2): a connection's has no method or
/// path, and may have no host.
fn denial_data(seq: u64, at_ms: i64, record: &Value) -> Value {
    let mut out = serde_json::Map::new();
    out.insert("seq".into(), json!(seq));
    out.insert("at_ms".into(), json!(at_ms));
    out.insert(
        "grantable".into(),
        json!(record["reason"] == GRANTABLE_REASON && record["host"].is_string()),
    );
    for k in [
        "event", "host", "port", "tls", "method", "path", "reason", "ruleset", "rule",
    ] {
        if let Some(v) = record.get(k).filter(|v| !v.is_null()) {
            out.insert(k.into(), v.clone());
        }
    }
    Value::Object(out)
}

/// A record of a page as an event to write: a machine's (with its project) or the node's.
type Denial = Pending;

/// What a page's new records come to.
struct Records {
    /// The last record's number: the cursor from now on.
    last: u64,
    /// Records skipped (gaps in the numbers) or `dropped` by kanata.
    lost: u64,
    denials: Vec<Denial>,
}

/// One page: events for the records, `egress.denials_lost` for gaps (kanata's limits) and
/// `dropped` records, and the cursor moved, in one transaction.
async fn ingest_denials(
    db: &Db,
    node: &str,
    store: &str,
    after: i64,
    page: &towa_node_proto::v1::ReadDenialsResponse,
) -> anyhow::Result<()> {
    if page.records.is_empty() {
        if page.store != store {
            // First read: the store is known now.
            sqlx::query(
                "UPDATE nodes SET denials_store = $1 WHERE id = $2 AND denials_store = $3 AND denials_after = $4",
            )
            .bind(&page.store)
            .bind(node)
            .bind(store)
            .bind(after)
            .execute(&db.pool)
            .await?;
        }
        return Ok(());
    }
    // Every write before every event: the events' counter row is taken last, by every
    // transaction that writes events (crate::events), so that two pages (two nodes) never hold
    // a mark the other waits for while waiting for the counter it holds.
    let mut tx = db.begin().await?;
    let records = read_records(&mut tx, node, after, page).await?;
    let n = sqlx::query(
        "UPDATE nodes SET denials_store = $1, denials_after = $2 \
         WHERE id = $3 AND denials_store = $4 AND denials_after = $5",
    )
    .bind(&page.store)
    .bind(records.last as i64)
    .bind(node)
    .bind(store)
    .bind(after)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if n == 0 {
        // Another towa-api read them.
        return Ok(());
    }
    let mut events = vec![];
    if records.lost > 0 {
        events.push(Denial {
            project: None,
            kind: EventKind::EgressDenialsLost,
            subject: node.to_owned(),
            data: json!({"count": records.lost, "store": page.store}),
        });
    }
    events.extend(mark_denials(&mut tx, &page.store, records.denials).await?);
    emit_all(&mut tx, events).await?;
    tx.commit().await?;
    db.events.appended();
    Ok(())
}

/// The page's records after `after`, each a machine's denial or, if no machine of this node
/// made it, the node's.
async fn read_records(
    tx: &mut Tx<'_>,
    node: &str,
    after: i64,
    page: &towa_node_proto::v1::ReadDenialsResponse,
) -> anyhow::Result<Records> {
    let mut prev = after as u64;
    let mut lost = 0u64;
    let mut events = vec![];
    // A client's project, read once per page.
    let mut projects: HashMap<String, Option<String>> = HashMap::new();
    for r in &page.records {
        if r.seq <= prev {
            continue;
        }
        lost += r.seq - prev - 1;
        prev = r.seq;
        let record: Value = serde_json::from_str(&r.record_json).unwrap_or(Value::Null);
        if record["event"] == "dropped" {
            lost += record["count"].as_u64().unwrap_or(0);
            continue;
        }
        let data = denial_data(r.seq, r.at_unix_ms, &record);
        let project = if r.client.is_empty() {
            None
        } else if let Some(p) = projects.get(&r.client) {
            p.clone()
        } else {
            let p: Option<String> =
                sqlx::query("SELECT project FROM machines WHERE id = $1 AND node = $2")
                    .bind(&r.client)
                    .bind(node)
                    .fetch_optional(&mut **tx)
                    .await?
                    .map(|p| p.get(0));
            projects.insert(r.client.clone(), p.clone());
            p
        };
        events.push(match project {
            Some(p) => Denial {
                project: Some(p),
                kind: EventKind::MachineEgressDenied,
                subject: r.client.clone(),
                data,
            },
            // Not a machine's: the node's (traffic from no client, or a client towa forgot).
            None => {
                let mut data = data;
                data["client"] = json!((!r.client.is_empty()).then_some(&r.client));
                Denial {
                    project: None,
                    kind: EventKind::NodeEgressDenied,
                    subject: node.to_owned(),
                    data,
                }
            }
        });
    }
    Ok(Records {
        last: prev,
        lost,
        denials: events,
    })
}

/// The denials to write as events, but once per subject and mark in `DENIAL_WINDOW_MS` and at
/// most `DENIAL_EVENTS_PER_PAGE` per subject; the rest counted in `egress.denials_suppressed`.
/// The marks are written here; the events are the caller's to emit, after every other write.
async fn mark_denials(
    tx: &mut Tx<'_>,
    store: &str,
    denials: Vec<Denial>,
) -> anyhow::Result<Vec<Denial>> {
    let mut written: HashMap<String, usize> = HashMap::new();
    let mut suppressed: std::collections::BTreeMap<(Option<String>, String), u64> =
        Default::default();
    let now = now_ms();
    sqlx::query("DELETE FROM denial_marks WHERE last_ms <= $1")
        .bind(now - DENIAL_WINDOW_MS)
        .execute(&mut **tx)
        .await?;
    // Each subject's marks, read once per page (and kept up to date with those written).
    let mut marks: HashMap<String, HashSet<String>> = HashMap::new();
    let mut out = vec![];
    for d in denials {
        let mark = denial_mark(&d.data);
        if !marks.contains_key(&d.subject) {
            let seen = sqlx::query("SELECT mark FROM denial_marks WHERE subject = $1")
                .bind(&d.subject)
                .fetch_all(&mut **tx)
                .await?
                .iter()
                .map(|r| r.get(0))
                .collect();
            marks.insert(d.subject.clone(), seen);
        }
        let seen = marks.get_mut(&d.subject).expect("read above");
        let n = written.entry(d.subject.clone()).or_default();
        if seen.contains(&mark) || *n >= DENIAL_EVENTS_PER_PAGE {
            *suppressed.entry((d.project, d.subject)).or_default() += 1;
            continue;
        }
        *n += 1;
        sqlx::query("INSERT INTO denial_marks (subject, mark, last_ms) VALUES ($1, $2, $3)")
            .bind(&d.subject)
            .bind(&mark)
            .bind(now)
            .execute(&mut **tx)
            .await?;
        seen.insert(mark);
        out.push(d);
    }
    for ((project, subject), count) in suppressed {
        out.push(Denial {
            project,
            kind: EventKind::EgressDenialsSuppressed,
            subject,
            data: json!({"count": count, "store": store}),
        });
    }
    Ok(out)
}
