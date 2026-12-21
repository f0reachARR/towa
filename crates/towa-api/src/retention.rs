//! Retention: events and egress grants are deleted once they are older than the retention
//! (docs/design/api.md, "保持").
//!
//! An event goes once it is older than the retention and every webhook of its project (enabled
//! or not) has its cursor at or past it: a webhook gets every event of its project, so none is
//! deleted before it is delivered. The highest number deleted of each project is kept in
//! `event_prune_marks` (raised in the transaction that deletes), and readers are told the number
//! after the highest of the projects they read (`oldest`): every event of theirs from it on is
//! kept, and one before it may be gone. A webhook stopped in one project holds that project's
//! events, so the others' deletions are no gap to its readers. A grant
//! goes once it ended (revoked, or expired and told) longer than the retention ago, or once its
//! machine was forgotten that long ago (a deleted machine's grants are not revoked).
//!
//! Deletes are batched, each batch its own short transaction, so that a large table is not held
//! in one long one.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use sqlx::Row;

use crate::db::{Counter, Db, flag, now_ms};

/// The key of `event_prune_marks` for the events of no project (no project's ID is empty).
pub const NO_PROJECT: &str = "";

/// Beyond this many values to bind (projects, or machines in a line), rows are picked here from
/// all of them rather than by the database (crate::api::events too).
pub(crate) const MAX_BINDS: usize = 1000;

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
        // The same condition again: a row held between the first and the last stays. The
        // marks are of the rows this deleted, so none counts a row a webhook still holds.
        let mut tx = db.begin().await?;
        let gone = sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM events WHERE seq >= $2 AND seq <= $3 AND {EVENT_GOES} \
             RETURNING seq, project"
        )))
        .bind(cutoff)
        .bind(first)
        .bind(last)
        .fetch_all(&mut *tx)
        .await?;
        let mut marks: BTreeMap<String, i64> = BTreeMap::new();
        for r in &gone {
            let project = r.get::<Option<String>, _>(1);
            let mark = marks
                .entry(project.unwrap_or_else(|| NO_PROJECT.to_owned()))
                .or_default();
            *mark = (*mark).max(r.get(0));
        }
        for (project, mark) in &marks {
            sqlx::query(
                "INSERT INTO event_prune_marks (project, last) VALUES ($1, $2) \
                 ON CONFLICT (project) DO UPDATE SET last = excluded.last \
                 WHERE event_prune_marks.last < excluded.last",
            )
            .bind(project)
            .bind(mark)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        deleted += gone.len() as u64;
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
    // One condition at a time, each on its index (`grants_revoked`, `grants_ended`,
    // `grants_machine`): an OR of them is a scan of the table on both databases.
    for goes in GRANT_GOES {
        loop {
            let n = sqlx::query(sqlx::AssertSqlSafe(format!(
                "DELETE FROM grants WHERE id IN (SELECT id FROM grants WHERE {goes} LIMIT $2)"
            )))
            .bind(cutoff)
            .bind(batch)
            .execute(&db.pool)
            .await?
            .rows_affected();
            deleted += n;
            if (n as i64) < batch {
                break;
            }
        }
    }
    Ok(deleted)
}

/// The conditions on `grants` for one that may go, older than `$1`: revoked, expired and told,
/// or of a machine forgotten. The flags are written as they are, for the partial index
/// `grants_ended` (SQLite uses one only then).
const GRANT_GOES: [&str; 3] = [
    "revoked = 1 AND revoked_ms < $1",
    "revoked = 0 AND ended = 1 AND expires_ms < $1",
    "machine IN (SELECT id FROM machines WHERE forgotten = 1 AND updated_ms < $1)",
];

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

/// The first event number from which every event a reader reads is kept (`oldest` in the event
/// lists): the one after the highest deleted of `projects` (none: every project), and of the
/// events of no project with `global`. Read after the events it goes with, so that it covers
/// any deletion they missed.
pub async fn oldest_event(
    db: &Db,
    projects: Option<&BTreeSet<String>>,
    global: bool,
) -> Result<i64, sqlx::Error> {
    let last: Option<i64> = match projects {
        None if global => sqlx::query("SELECT MAX(last) FROM event_prune_marks")
            .fetch_one(&db.pool)
            .await?
            .get(0),
        None => sqlx::query("SELECT MAX(last) FROM event_prune_marks WHERE project <> $1")
            .bind(NO_PROJECT)
            .fetch_one(&db.pool)
            .await?
            .get(0),
        Some(projects) if projects.len() < MAX_BINDS => {
            let mut keys: Vec<&str> = projects.iter().map(String::as_str).collect();
            if global {
                keys.push(NO_PROJECT);
            }
            if keys.is_empty() {
                return Ok(1);
            }
            let marks: Vec<String> = (1..=keys.len()).map(|i| format!("${i}")).collect();
            // Only placeholders, one for each key.
            let sql = format!(
                "SELECT MAX(last) FROM event_prune_marks WHERE project IN ({})",
                marks.join(", ")
            );
            let mut q = sqlx::query(sqlx::AssertSqlSafe(sql));
            for k in keys {
                q = q.bind(k);
            }
            q.fetch_one(&db.pool).await?.get(0)
        }
        Some(projects) => sqlx::query("SELECT project, last FROM event_prune_marks")
            .fetch_all(&db.pool)
            .await?
            .iter()
            .filter(|r| {
                let p: String = r.get(0);
                if p == NO_PROJECT {
                    global
                } else {
                    projects.contains(&p)
                }
            })
            .map(|r| r.get::<i64, _>(1))
            .max(),
    };
    Ok(last.unwrap_or(0) + 1)
}
