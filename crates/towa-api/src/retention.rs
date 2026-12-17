//! Retention: events and egress grants are deleted once they are older than the retention
//! (docs/design/api.md, "保持").
//!
//! An event goes once it is older than the retention and every webhook of its project (enabled
//! or not) has its cursor at or past it: a webhook gets every event of its project, so none is
//! deleted before it is delivered. The highest number deleted is kept in `counters`
//! (`events_pruned`, raised in the transaction that deletes), and readers are told the number
//! after it (`oldest`): every event from it on is kept, and one before it may be gone. A grant
//! goes once it ended (revoked, or expired and told) longer than the retention ago, or once its
//! machine was forgotten that long ago (a deleted machine's grants are not revoked).
//!
//! Deletes are batched, each batch its own short transaction, so that a large table is not held
//! in one long one.

use std::time::Duration;

use sqlx::Row;

use crate::db::{Counter, Db, flag, now_ms};

/// The row of `counters` that holds the highest event number deleted.
pub const EVENTS_PRUNED: &str = "events_pruned";

/// Rows deleted per transaction.
pub const BATCH: i64 = 1000;

/// What one run deleted.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Pruned {
    pub events: u64,
    pub grants: u64,
}

/// The condition on `events` for one that may go: older than `$1`, and delivered to every
/// webhook of its project.
const EVENT_GOES: &str = "events.time_ms < $1 AND NOT EXISTS (SELECT 1 FROM webhooks w \
     WHERE w.project = events.project AND w.cursor < events.seq)";

/// Deletes the events and grants older than `retention`, `batch` rows per transaction.
pub async fn prune(db: &Db, retention: Duration, batch: i64) -> anyhow::Result<Pruned> {
    let cutoff = now_ms() - i64::try_from(retention.as_millis()).unwrap_or(i64::MAX);
    Ok(Pruned {
        events: prune_events(db, cutoff, batch).await?,
        grants: prune_grants(db, cutoff, batch).await?,
    })
}

async fn prune_events(db: &Db, cutoff: i64, batch: i64) -> anyhow::Result<u64> {
    // The last old event, found by age (`events_time`): the batches stop there instead of
    // reading through the young events.
    let upto: Option<i64> = sqlx::query("SELECT MAX(seq) FROM events WHERE time_ms < $1")
        .bind(cutoff)
        .fetch_one(&db.pool)
        .await?
        .get(0);
    let Some(upto) = upto else {
        return Ok(0);
    };
    let mut deleted = 0;
    let mut after = 0i64;
    loop {
        let seqs: Vec<i64> = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT seq FROM events WHERE seq > $2 AND seq <= $4 AND {EVENT_GOES} \
             ORDER BY seq LIMIT $3"
        )))
        .bind(cutoff)
        .bind(after)
        .bind(batch)
        .bind(upto)
        .fetch_all(&db.pool)
        .await?
        .iter()
        .map(|r| r.get(0))
        .collect();
        let (Some(&first), Some(&last)) = (seqs.first(), seqs.last()) else {
            return Ok(deleted);
        };
        // The same condition again: a row held between the first and the last stays.
        let mut tx = db.begin().await?;
        let n = sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM events WHERE seq >= $2 AND seq <= $3 AND {EVENT_GOES}"
        )))
        .bind(cutoff)
        .bind(first)
        .bind(last)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        sqlx::query("UPDATE counters SET n = $1 WHERE id = $2 AND n < $1")
            .bind(last)
            .bind(EVENTS_PRUNED)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        deleted += n;
        after = last;
        if (seqs.len() as i64) < batch {
            return Ok(deleted);
        }
    }
}

async fn prune_grants(db: &Db, cutoff: i64, batch: i64) -> anyhow::Result<u64> {
    // Grants revoked before their revocation was recorded: from now on.
    sqlx::query("UPDATE grants SET revoked_ms = $1 WHERE revoked = $2 AND revoked_ms IS NULL")
        .bind(now_ms())
        .bind(flag(true))
        .execute(&db.pool)
        .await?;
    let mut deleted = 0;
    loop {
        let n = sqlx::query(
            "DELETE FROM grants WHERE id IN (SELECT id FROM grants WHERE \
             (revoked = $2 AND revoked_ms < $1) \
             OR (revoked = $3 AND ended = $2 AND expires_ms IS NOT NULL AND expires_ms < $1) \
             OR machine IN (SELECT id FROM machines WHERE forgotten = $2 AND updated_ms < $1) \
             ORDER BY id LIMIT $4)",
        )
        .bind(cutoff)
        .bind(flag(true))
        .bind(flag(false))
        .bind(batch)
        .execute(&db.pool)
        .await?
        .rows_affected();
        deleted += n;
        if (n as i64) < batch {
            return Ok(deleted);
        }
    }
}

/// The last event number given out. Every event up to it has committed (the counter's row
/// orders the commits), so a reader that found nothing more may take its cursor there.
pub async fn head<'e, E>(db: E) -> Result<i64, sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Any>,
{
    Ok(sqlx::query("SELECT n FROM counters WHERE id = $1")
        .bind(Counter::Events.as_str())
        .fetch_one(db)
        .await?
        .get(0))
}

/// The first event number every event from which is kept (`oldest` in the event lists). Read
/// after the events it goes with, so that it covers any deletion they missed.
pub async fn oldest_event<'e, E>(db: E) -> Result<i64, sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Any>,
{
    let n: i64 = sqlx::query("SELECT n FROM counters WHERE id = $1")
        .bind(EVENTS_PRUNED)
        .fetch_one(db)
        .await?
        .get(0);
    Ok(n + 1)
}
