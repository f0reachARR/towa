//! The nodes' egress configuration and the grants it carries.

use serde_json::{Value, json};
use sqlx::Row;
use std::time::Duration;

use tokio::time::Instant;
use tonic::transport::Channel;
use towa_node_proto::v1::node_client::NodeClient;
use towa_node_proto::v1::{EgressConfig, EgressStatus, PutEgressRequest};

use super::{View, Woke};
use crate::db::{Db, now_ms};
use crate::events::{EventKind, Pending, emit_all};

/// The egress version a node last refused, and until when it is held back: not sent again
/// for `retry` (`Config::egress_retry`), unless a newer one is due; every step would send it
/// again otherwise, up to 16 MiB each time. The node's loop keeps it across sessions, so a push
/// that timed out (which ends the session) is not sent again at once by the next one.
pub(super) struct Gate {
    retry: Duration,
    refused: Option<(i64, Instant)>,
}

/// Steps come at the resync's ticks: a refusal answered at once is timed from when it was asked
/// (early in its step), and the step that comes `retry` after it, a little early, may send
/// again.
const SLACK: Duration = Duration::from_millis(500);

impl Gate {
    pub(super) fn new(retry: Duration) -> Self {
        Gate {
            retry,
            refused: None,
        }
    }

    /// Whether version `latest` is held back now.
    fn holds(&self, latest: i64) -> bool {
        self.refused
            .is_some_and(|(v, until)| v >= latest && Instant::now() < until)
    }

    /// Version `version`, asked at `asked`, failed now with `e`. A push answered at once is
    /// held from when it was asked (the next step `retry` later sends it again); one that took
    /// long (a timeout) from when it failed. A connection that broke is not a refusal: the
    /// node, once back, gets the version at once.
    fn failed(&mut self, version: i64, asked: Instant, e: &tonic::Status) {
        if matches!(e.code(), tonic::Code::Unavailable | tonic::Code::Unknown) {
            self.refused = None;
            return;
        }
        let now = Instant::now();
        let from = if now - asked < SLACK { asked } else { now };
        self.refused = Some((version, from + self.retry - SLACK));
    }
}

fn egress_status_json(e: &EgressStatus) -> Value {
    json!({"version": e.version, "applied_version": e.applied_version,
           "error": (!e.error.is_empty()).then_some(&e.error)})
}

/// Sends the node its egress configuration when it has an older version than the database,
/// and keeps what it reports of applying it.
pub(super) async fn sync(
    db: &Db,
    node: &str,
    client: &mut NodeClient<Channel>,
    view: &mut View,
    gate: &mut Gate,
    woke: &mut Woke,
) -> anyhow::Result<()> {
    let row = sqlx::query("SELECT hello, egress_status FROM nodes WHERE id = $1")
        .bind(node)
        .fetch_one(&db.pool)
        .await?;
    let hello = crate::hello::Hello::parse(row.get::<Option<String>, _>(0).as_deref());
    if !hello.has_cap(towa_node_proto::capability::EGRESS) {
        return Ok(());
    }
    let status = view
        .node
        .as_ref()
        .and_then(|n| n.egress.clone())
        .unwrap_or_default();
    let status_json = egress_status_json(&status).to_string();
    let changed = row.get::<Option<String>, _>(1).as_deref() != Some(status_json.as_str());
    applied(db, node, changed.then_some(&status_json), &status, woke).await?;
    // The version before the rows (crate::egress).
    let mut conn = db.pool.acquire().await?;
    let latest = crate::egress::version(&mut conn).await?;
    if (status.version as i64) >= latest || view.egress_sent >= latest {
        return Ok(());
    }
    // Shared by every node's loop at this version (and newer than `latest`, if it moved since).
    let (latest, world) = crate::egress::World::current(db, &mut conn)
        .await
        .map_err(|e| anyhow::anyhow!("{}", e.message))?;
    drop(conn);
    if gate.holds(latest) {
        return Ok(());
    }
    let a = world.assemble(Some(node));
    // Timed from here: the reads and the assembly before it are not the node's time.
    let asked = Instant::now();
    let sent = client
        .put_egress(PutEgressRequest {
            config: Some(EgressConfig {
                version: latest as u64,
                shared_json: Value::Object(a.shared).to_string(),
                machines: a.machines.into_iter().collect(),
            }),
        })
        .await;
    if let Err(e) = sent {
        gate.failed(latest, asked, &e);
        return Err(e.into());
    }
    view.egress_sent = latest;
    gate.refused = None;
    Ok(())
}

/// What the node reports of applying its configuration, kept (`status`, when it changed), and
/// the grants of this node's machines that its applied configuration has: each gets
/// `machine.egress_grant_applied` once (a retry from the machine passes from then on). In one
/// transaction.
async fn applied(
    db: &Db,
    node: &str,
    status_json: Option<&str>,
    status: &EgressStatus,
    woke: &mut Woke,
) -> anyhow::Result<()> {
    let applied = status.applied_version as i64;
    let due = sqlx::query(
        "SELECT g.id, g.machine, g.project, g.version FROM grants g JOIN machines m ON m.id = g.machine \
         WHERE g.applied = 0 AND g.revoked = 0 AND g.version <= $1 AND m.node = $2 \
         AND m.forgotten = 0 AND (g.expires_ms IS NULL OR g.expires_ms > $3)",
    )
    .bind(applied)
    .bind(node)
    .bind(now_ms())
    .fetch_all(&db.pool)
    .await?;
    if status_json.is_none() && due.is_empty() {
        return Ok(());
    }
    let mut tx = db.begin().await?;
    if let Some(s) = status_json {
        sqlx::query("UPDATE nodes SET egress_status = $1 WHERE id = $2")
            .bind(s)
            .bind(node)
            .execute(&mut *tx)
            .await?;
    }
    let mut events = vec![];
    for g in due {
        let (id, machine, project, version): (String, String, String, i64) =
            (g.get(0), g.get(1), g.get(2), g.get(3));
        // Once, whichever towa-api sees it first; never for one revoked or expired meanwhile
        // (the configuration the node applied left it out).
        let n = sqlx::query(
            "UPDATE grants SET applied = 1 WHERE id = $1 AND applied = 0 AND revoked = 0 \
             AND (expires_ms IS NULL OR expires_ms > $2)",
        )
        .bind(&id)
        .bind(now_ms())
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if n > 0 {
            events.push(Pending::new(
                Some(&project),
                EventKind::MachineEgressGrantApplied,
                &machine,
                json!({"grant": id, "version": version, "applied_version": applied}),
            ));
        }
    }
    woke.events |= !events.is_empty();
    emit_all(&mut tx, events).await?;
    tx.commit().await?;
    Ok(())
}

/// Grants whose time came: `machine.egress_grant_expired` once each. The node takes them out
/// by itself, at their time (towa-api running or not); this only says so.
pub async fn grants_expired(db: &Db) -> anyhow::Result<usize> {
    let due = sqlx::query(
        "SELECT id, machine, project, expires_ms FROM grants WHERE ended = 0 AND revoked = 0 AND expires_ms <= $1",
    )
    .bind(now_ms())
    .fetch_all(&db.pool)
    .await?;
    if due.is_empty() {
        return Ok(0);
    }
    // In one transaction, the events last.
    let mut tx = db.begin().await?;
    let mut events = vec![];
    for g in due {
        let (id, machine, project, expires): (String, String, String, i64) =
            (g.get(0), g.get(1), g.get(2), g.get(3));
        let done =
            sqlx::query("UPDATE grants SET ended = 1 WHERE id = $1 AND ended = 0 AND revoked = 0")
                .bind(&id)
                .execute(&mut *tx)
                .await?
                .rows_affected();
        if done > 0 {
            events.push(Pending::new(
                Some(&project),
                EventKind::MachineEgressGrantExpired,
                &machine,
                json!({"grant": id, "expires_ms": expires}),
            ));
        }
    }
    let n = events.len();
    emit_all(&mut tx, events).await?;
    tx.commit().await?;
    if n > 0 {
        db.events.appended();
    }
    Ok(n)
}
