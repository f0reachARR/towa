//! Events: numbered records in the database, read again by cursor
//! (docs/design/api.md, "Event").
//!
//! The number is taken from a counter row at the end of the writing
//! transaction: the row serializes writers, so numbers commit in order and a
//! reader at `seq > cursor` never skips one (tests/dialect.rs).

use serde::Serialize;
use serde_json::Value;
use sqlx::Row;

use crate::db::{Tx, now_ms};

/// Who caused an event, when a request did.
#[derive(Clone, Debug, Default)]
pub struct Actor {
    pub authority: Option<String>,
    pub holder: Option<String>,
    pub token: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Event {
    pub seq: i64,
    pub time_ms: i64,
    pub project: Option<String>,
    pub kind: String,
    pub subject: String,
    pub data: Value,
    pub authority: Option<String>,
    pub holder: Option<String>,
    pub token: Option<String>,
}

/// Writes an event in `tx`. Call it last in the transaction, and wake the
/// readers (`Db::events`) after the commit.
pub async fn emit(
    tx: &mut Tx<'_>,
    project: Option<&str>,
    kind: &str,
    subject: &str,
    data: Value,
    actor: &Actor,
) -> Result<i64, sqlx::Error> {
    let seq: i64 = sqlx::query("UPDATE counters SET n = n + 1 WHERE id = 'events' RETURNING n")
        .fetch_one(&mut **tx)
        .await?
        .get(0);
    sqlx::query(
        "INSERT INTO events (seq, time_ms, project, kind, subject, data, authority, holder, token) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
    )
    .bind(seq)
    .bind(now_ms())
    .bind(project)
    .bind(kind)
    .bind(subject)
    .bind(data.to_string())
    .bind(actor.authority.as_deref())
    .bind(actor.holder.as_deref())
    .bind(actor.token.as_deref())
    .execute(&mut **tx)
    .await?;
    Ok(seq)
}

pub(crate) fn from_row(r: &sqlx::any::AnyRow) -> Event {
    Event {
        seq: r.get("seq"),
        time_ms: r.get("time_ms"),
        project: r.get("project"),
        kind: r.get("kind"),
        subject: r.get("subject"),
        data: serde_json::from_str(&r.get::<String, _>("data")).unwrap_or(Value::Null),
        authority: r.get("authority"),
        holder: r.get("holder"),
        token: r.get("token"),
    }
}
