//! Events: a list by cursor, and the same as a stream (SSE).

use std::collections::BTreeSet;
use std::convert::Infallible;
use std::time::Duration;

use axum::Router;
use axum::extract::{Query, State};
use axum::http::HeaderMap;
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::routing::get;
use futures_util::Stream;
use serde::Deserialize;
use serde_json::{Value, json};

use super::AppState;
use crate::auth::{Caller, Scope, still_valid};
use crate::db::Db;
use crate::error::{ApiError, ApiResult};
use crate::events::{Event, EventKind, from_row};
use crate::retention::{head, oldest_event};
use sqlx::Row;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/v1/events", get(list))
        .route("/v1/events/stream", get(stream))
}

#[derive(Deserialize)]
struct Params {
    after: Option<i64>,
    project: Option<String>,
    limit: Option<i64>,
    /// Only the events of this machine (`subject`), the latest `limit` of them unless `after`
    /// is given.
    machine: Option<String>,
}

/// What of the event log the caller may read: the events of its projects,
/// and for an operator also those of no project (principals, nodes).
struct Filter {
    /// Every project, those made later included (an operator's).
    all: bool,
    projects: BTreeSet<String>,
    global: bool,
    /// A machine's token (ADR 6): only the events of that machine and its descendants,
    /// those made later included (each is added at its `machine.created`).
    lineage: Option<BTreeSet<String>>,
}

async fn filter(db: &Db, caller: &Caller, only: Option<&str>) -> ApiResult<Filter> {
    caller.require_scope(Scope::MachinesRead)?;
    let mut projects: BTreeSet<String> = caller.visible_projects(db).await?.into_iter().collect();
    let mut global = caller.is_operator();
    // An operator's token is never narrowed to projects (a narrowed one is no operator).
    let mut all = global;
    if let Some(p) = only {
        let id = super::project(db, caller, p, Scope::MachinesRead).await?;
        projects = [id].into();
        global = false;
        all = false;
    }
    let lineage = match &caller.machine {
        None => None,
        Some(m) => {
            global = false;
            all = false;
            let rows = sqlx::query(sqlx::AssertSqlSafe(crate::tree::below("$1")))
                .bind(m)
                .fetch_all(&db.pool)
                .await?;
            let mut set: BTreeSet<String> = rows.iter().map(|r| r.get(0)).collect();
            set.insert(m.clone());
            Some(set)
        }
    };
    Ok(Filter {
        all,
        projects,
        global,
        lineage,
    })
}

impl Filter {
    /// The first number from which every event of what the filter reaches is kept.
    async fn oldest(&self, db: &Db) -> Result<i64, sqlx::Error> {
        oldest_event(db, (!self.all).then_some(&self.projects), self.global).await
    }

    /// What `allows` says from the event's columns, before its data is read: false if it
    /// would say false.
    fn may_allow(&self, project: Option<&str>, kind: &str, subject: &str) -> bool {
        let reachable = match project {
            Some(p) => self.all || self.projects.contains(p),
            None => self.global,
        };
        reachable
            && self
                .lineage
                .as_ref()
                .is_none_or(|l| kind == EventKind::MachineCreated.as_str() || l.contains(subject))
    }

    fn allows(&mut self, e: &Event) -> bool {
        let reachable = match &e.project {
            Some(p) => self.all || self.projects.contains(p),
            None => self.global,
        };
        let Some(lineage) = &mut self.lineage else {
            return reachable;
        };
        if !reachable {
            return false;
        }
        if e.kind == EventKind::MachineCreated.as_str()
            && e.data["parent"]
                .as_str()
                .is_some_and(|p| lineage.contains(p))
        {
            lineage.insert(e.subject.clone());
        }
        lineage.contains(&e.subject)
    }
}

/// Beyond this many machines in a line, or projects, the events are picked here from the
/// whole log rather than by the database.
const MAX_BINDS: usize = 1000;

/// The query for the next events the filter may allow after the cursor (`$1`), and the values
/// of its other placeholders: the database picks the caller's projects (and the events of no
/// project, for an operator), a machine's token's line (and every creation, by which it grows),
/// and with `member` the changes of that principal's membership, whatever their project (the
/// filter is made again at one).
fn select(f: &Filter, member: Option<&str>) -> (String, Vec<String>) {
    let mut binds: Vec<String> = vec![];
    let mut mark = |v: &str| {
        binds.push(v.to_owned());
        format!("${}", binds.len() + 1)
    };
    let mut any: Vec<String> = vec![];
    match f.lineage.as_ref().filter(|l| l.len() <= MAX_BINDS) {
        Some(lineage) => {
            let created = mark(EventKind::MachineCreated.as_str());
            let marks: Vec<String> = lineage.iter().map(|m| mark(m)).collect();
            any.push(format!(
                "kind = {created} OR subject IN ({})",
                marks.join(", ")
            ));
        }
        None if f.all || f.lineage.is_some() || f.projects.len() > MAX_BINDS => {
            any.push("1 = 1".into());
        }
        None => {
            if !f.projects.is_empty() {
                let marks: Vec<String> = f.projects.iter().map(|p| mark(p)).collect();
                any.push(format!("project IN ({})", marks.join(", ")));
            }
            if f.global {
                any.push("project IS NULL".into());
            }
        }
    }
    if let Some(who) = member {
        let (who, set, removed) = (
            mark(who),
            mark(EventKind::ProjectMemberSet.as_str()),
            mark(EventKind::ProjectMemberRemoved.as_str()),
        );
        any.push(format!("subject = {who} AND kind IN ({set}, {removed})"));
    }
    if any.is_empty() {
        any.push("1 = 0".into());
    }
    // Only the fixed fragments above, with placeholders for every value.
    let sql = format!(
        "SELECT * FROM events WHERE seq > $1 AND (({})) ORDER BY seq LIMIT 500",
        any.join(") OR (")
    );
    (sql, binds)
}

/// Up to `limit` readable events after `after`. With `member`, stops
/// before a change of that principal's membership after `refreshed` (the
/// third value is true): the filter is made again, then the change and what
/// follows are judged with it.
async fn page(
    db: &Db,
    f: &mut Filter,
    after: i64,
    limit: usize,
    member: Option<(&str, i64)>,
) -> ApiResult<(Vec<Event>, i64, bool)> {
    let mut out = vec![];
    let mut cursor = after;
    // Read first: at the end, the cursor goes there, past the events the filter left out (a
    // reader of a quiet project is not left behind the events that retention deletes).
    let top = head(&db.pool).await?;
    // Unreadable events are skipped; read on until enough or the end.
    loop {
        let (sql, binds) = select(f, member.map(|m| m.0));
        let mut q = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(cursor);
        for b in &binds {
            q = q.bind(b);
        }
        let rows = q.fetch_all(&db.pool).await?;
        let end = rows.len() < 500;
        for r in &rows {
            let (seq, kind, subject): (i64, String, String) =
                (r.get("seq"), r.get("kind"), r.get("subject"));
            if let Some((who, refreshed)) = member
                && seq > refreshed
                && subject == who
                && (kind == EventKind::ProjectMemberSet.as_str()
                    || kind == EventKind::ProjectMemberRemoved.as_str())
            {
                // Every event before the change was judged by the filter as it was, those the
                // database left out too.
                return Ok((out, cursor.max(seq - 1), true));
            }
            cursor = seq;
            // The data is read only for what may pass.
            if !f.may_allow(
                r.get::<Option<String>, _>("project").as_deref(),
                &kind,
                &subject,
            ) {
                continue;
            }
            let e = from_row(r);
            if f.allows(&e) {
                out.push(e);
                if out.len() >= limit {
                    return Ok((out, cursor, false));
                }
            }
        }
        if end {
            return Ok((out, cursor.max(top), false));
        }
    }
}

async fn list(
    State(s): State<AppState>,
    caller: Caller,
    Query(q): Query<Params>,
) -> ApiResult<axum::Json<Value>> {
    let mut f = filter(&s.db, &caller, q.project.as_deref()).await?;
    let limit = q.limit.unwrap_or(100).clamp(1, 1000) as usize;
    if let Some(m) = &q.machine {
        // The machine as the caller reaches it (its project's events are then the caller's).
        let row = super::access::owned(
            &s,
            &caller,
            super::access::Table::Machines,
            m,
            Scope::MachinesRead,
        )
        .await?;
        let (id, project): (String, String) = (row.get("id"), row.get("project"));
        let top = head(&s.db.pool).await?;
        let rows =
            match q.after {
                Some(after) => sqlx::query(
                    "SELECT * FROM events WHERE subject = $1 AND seq > $2 ORDER BY seq LIMIT $3",
                )
                .bind(&id)
                .bind(after)
                .bind(limit as i64)
                .fetch_all(&s.db.pool)
                .await?,
                None => {
                    let mut r = sqlx::query(
                        "SELECT * FROM events WHERE subject = $1 ORDER BY seq DESC LIMIT $2",
                    )
                    .bind(&id)
                    .bind(limit as i64)
                    .fetch_all(&s.db.pool)
                    .await?;
                    r.reverse();
                    r
                }
            };
        let events: Vec<Event> = rows.iter().map(from_row).filter(|e| f.allows(e)).collect();
        let mut cursor = rows
            .last()
            .map(|r| r.get::<i64, _>("seq"))
            .or(q.after)
            .unwrap_or(0);
        // All of the machine's events up to the head were read.
        if rows.len() < limit {
            cursor = cursor.max(top);
        }
        // The machine's events are of its project.
        let oldest = oldest_event(&s.db, Some(&[project].into()), false).await?;
        return Ok(axum::Json(
            json!({"events": events, "cursor": cursor, "oldest": oldest}),
        ));
    }
    let (events, cursor, _) = page(&s.db, &mut f, q.after.unwrap_or(0), limit, None).await?;
    // After the page: a deletion it missed raises it.
    let oldest = f.oldest(&s.db).await?;
    Ok(axum::Json(
        json!({"events": events, "cursor": cursor, "oldest": oldest}),
    ))
}

crate::str_enum! {
    /// SSE events of the stream that are not events of the log.
    pub enum StreamNotice {
        /// Events after the stream's position were deleted by retention before it read them:
        /// `{"after": <position>, "oldest": <first number every event from which is kept>}`.
        Gap = "gap",
    }
}

/// The `gap` notice when events after `cursor` may have been deleted unread, unless this
/// `oldest` was told already (`told`, raised).
async fn gap(db: &Db, f: &Filter, cursor: i64, told: &mut i64) -> Option<SseEvent> {
    let oldest = f.oldest(db).await.ok()?;
    (cursor + 1 < oldest && oldest > *told).then(|| {
        *told = oldest;
        SseEvent::default()
            .event(StreamNotice::Gap.as_str())
            .data(json!({"after": cursor, "oldest": oldest}).to_string())
    })
}

/// The events after `Last-Event-ID` (or `after`), then each new one as it
/// is written. Ends when the token stops being valid.
async fn stream(
    State(s): State<AppState>,
    caller: Caller,
    headers: HeaderMap,
    Query(q): Query<Params>,
) -> ApiResult<Sse<impl Stream<Item = Result<SseEvent, Infallible>>>> {
    let last = match headers.get("last-event-id") {
        Some(v) => Some(
            v.to_str()
                .ok()
                .and_then(|v| v.trim().parse::<i64>().ok())
                .ok_or_else(|| ApiError::invalid("Last-Event-ID", "an event number"))?,
        ),
        None => None,
    };
    let start = last.or(q.after).unwrap_or(0);
    let only = q.project.clone();
    let mut f = filter(&s.db, &caller, only.as_deref()).await?;
    let db = s.db.clone();
    let open = s.streams.clone();
    let stream = async_stream(move |tx| async move {
        struct Open(std::sync::Arc<std::sync::atomic::AtomicUsize>);
        impl Drop for Open {
            fn drop(&mut self) {
                self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            }
        }
        open.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let _open = Open(open);
        let mut cursor = start;
        let mut refreshed = start;
        let mut told = 0;
        let mut checked = tokio::time::Instant::now();
        loop {
            // Registered before reading, so a commit in between is not lost.
            let woken = db.events.notified();
            let Ok((events, next, member_changed)) = page(
                &db,
                &mut f,
                cursor,
                500,
                Some((&caller.authority, refreshed)),
            )
            .await
            else {
                return;
            };
            // Read after the page, so that a deletion it missed is told (once for each `oldest`).
            if let Some(notice) = gap(&db, &f, cursor, &mut told).await
                && tx.send(notice).await.is_err()
            {
                return;
            }
            cursor = next;
            for e in events {
                let ev = SseEvent::default()
                    .id(e.seq.to_string())
                    .event(e.kind.clone())
                    .data(serde_json::to_string(&e).expect("JSON"));
                if tx.send(ev).await.is_err() {
                    return;
                }
            }
            if member_changed {
                // Projects joined or left: judged from the change on.
                match filter(&db, &caller.fresh(), only.as_deref()).await {
                    Ok(nf) => f = nf,
                    Err(_) => return,
                }
                refreshed = cursor + 1;
                continue;
            }
            // The filter is made again only at a change of membership, which the database
            // picks whatever its project (`select`).
            if checked.elapsed() > Duration::from_secs(10) {
                checked = tokio::time::Instant::now();
                if !still_valid(&db, &caller).await {
                    return;
                }
            }
            // Another towa-api process writes without waking this one: read
            // again every second as well.
            // A client gone ends the task at once, not at the next event.
            tokio::select! {
                _ = tokio::time::timeout(Duration::from_secs(1), woken) => {}
                _ = tx.closed() => return,
            }
        }
    });
    Ok(Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15))))
}

/// A stream fed by a task through a channel.
fn async_stream<F, Fut>(f: F) -> impl Stream<Item = Result<SseEvent, Infallible>>
where
    F: FnOnce(tokio::sync::mpsc::Sender<SseEvent>) -> Fut,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let (tx, rx) = tokio::sync::mpsc::channel(64);
    tokio::spawn(f(tx));
    futures_util::StreamExt::map(tokio_stream::wrappers::ReceiverStream::new(rx), Ok)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(kind: EventKind, subject: &str, data: Value) -> Event {
        Event {
            seq: 1,
            time_ms: 0,
            project: Some("p".into()),
            kind: kind.as_str().into(),
            subject: subject.into(),
            data,
            authority: None,
            holder: None,
            token: None,
        }
    }

    /// A stream for a machine's token follows children made after it opened, and their own.
    #[test]
    fn a_machines_lineage_grows_as_it_makes_machines() {
        let mut f = Filter {
            all: false,
            projects: ["p".to_owned()].into(),
            global: false,
            lineage: Some(["me".to_owned()].into()),
        };
        assert!(f.allows(&ev(EventKind::MachineObserved, "me", json!({}))));
        assert!(!f.allows(&ev(
            EventKind::MachineCreated,
            "other",
            json!({"parent": null})
        )));
        assert!(!f.allows(&ev(EventKind::MachineObserved, "other", json!({}))));
        assert!(f.allows(&ev(
            EventKind::MachineCreated,
            "kid",
            json!({"parent": "me"})
        )));
        assert!(f.allows(&ev(
            EventKind::MachineCreated,
            "grandkid",
            json!({"parent": "kid"})
        )));
        assert!(f.allows(&ev(EventKind::MachineObserved, "grandkid", json!({}))));
        assert!(!f.allows(&ev(EventKind::CredentialCreated, "crd_x", json!({}))));
        let mut elsewhere = ev(EventKind::MachineObserved, "kid", json!({}));
        elsewhere.project = Some("q".into());
        assert!(!f.allows(&elsewhere));
    }
}
