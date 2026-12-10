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
}

/// What of the event log the caller may read: the events of its projects,
/// and for an operator also those of no project (principals, nodes).
struct Filter {
    /// Every project, those made later included (an operator's).
    all: bool,
    projects: BTreeSet<String>,
    global: bool,
}

async fn filter(db: &Db, caller: &Caller, only: Option<&str>) -> ApiResult<Filter> {
    caller.require_scope(Scope::MachinesRead)?;
    let mut projects: BTreeSet<String> = caller.visible_projects(db).await?.into_iter().collect();
    let mut global = caller.is_operator();
    let mut all = global && caller.projects.is_none();
    if let Some(p) = only {
        let id = super::project(db, caller, p, Scope::MachinesRead).await?;
        projects = [id].into();
        global = false;
        all = false;
    }
    Ok(Filter {
        all,
        projects,
        global,
    })
}

impl Filter {
    fn allows(&self, e: &Event) -> bool {
        match &e.project {
            Some(p) => self.all || self.projects.contains(p),
            None => self.global,
        }
    }
}

/// Up to `limit` readable events after `after`. With `member`, stops
/// before a change of that principal's membership after `refreshed` (the
/// third value is true): the filter is made again, then the change and what
/// follows are judged with it.
async fn page(
    db: &Db,
    f: &Filter,
    after: i64,
    limit: usize,
    member: Option<(&str, i64)>,
) -> ApiResult<(Vec<Event>, i64, bool)> {
    let mut out = vec![];
    let mut cursor = after;
    // Unreadable events are skipped; read on until enough or the end.
    loop {
        let rows = sqlx::query("SELECT * FROM events WHERE seq > $1 ORDER BY seq LIMIT 500")
            .bind(cursor)
            .fetch_all(&db.pool)
            .await?;
        let end = rows.len() < 500;
        for r in &rows {
            let e = from_row(r);
            if let Some((who, refreshed)) = member
                && e.seq > refreshed
                && e.subject == who
                && (e.kind == EventKind::ProjectMemberSet.as_str()
                    || e.kind == EventKind::ProjectMemberRemoved.as_str())
            {
                return Ok((out, cursor, true));
            }
            cursor = e.seq;
            if f.allows(&e) {
                out.push(e);
                if out.len() >= limit {
                    return Ok((out, cursor, false));
                }
            }
        }
        if end {
            return Ok((out, cursor, false));
        }
    }
}

async fn list(
    State(s): State<AppState>,
    caller: Caller,
    Query(q): Query<Params>,
) -> ApiResult<axum::Json<Value>> {
    let f = filter(&s.db, &caller, q.project.as_deref()).await?;
    let limit = q.limit.unwrap_or(100).clamp(1, 1000) as usize;
    let (events, cursor, _) = page(&s.db, &f, q.after.unwrap_or(0), limit, None).await?;
    Ok(axum::Json(json!({"events": events, "cursor": cursor})))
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
        let mut checked = tokio::time::Instant::now();
        loop {
            // Registered before reading, so a commit in between is not lost.
            let woken = db.events.notified();
            let Ok((events, next, member_changed)) =
                page(&db, &f, cursor, 500, Some((&caller.authority, refreshed))).await
            else {
                return;
            };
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
                match filter(&db, &caller, only.as_deref()).await {
                    Ok(nf) => f = nf,
                    Err(_) => return,
                }
                refreshed = cursor + 1;
                continue;
            }
            if checked.elapsed() > Duration::from_secs(10) {
                checked = tokio::time::Instant::now();
                if !still_valid(&db, &caller).await {
                    return;
                }
                // Membership may have changed (a project joined shows within
                // this period).
                match filter(&db, &caller, only.as_deref()).await {
                    Ok(nf) => f = nf,
                    Err(_) => return,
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
