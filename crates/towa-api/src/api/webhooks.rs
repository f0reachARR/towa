//! Webhooks of a project (stage 2e, docs/design/webhooks.md): a project admin's.

use axum::Router;
use axum::extract::{OriginalUri, Path, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::routing::{get, post};
use serde_json::{Value, json};
use sqlx::Row;

use super::{AppState, Begun, Reply, idempotent, opt_field};
use crate::auth::{Caller, Scope};
use crate::db::{flag, now_ms};
use crate::error::{ApiError, ApiResult};
use crate::events::{EventKind, emit};
use crate::ids::new_id;
use crate::webhooks::{KIND_WILDCARD, check_url, json as webhook_json, keep_secret, new_secret};

const MAX_KINDS: usize = 50;
const MAX_URL: usize = 2000;
const MAX_DESCRIPTION: usize = 500;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/v1/projects/{project}/webhooks", post(create).get(list))
        .route("/v1/webhooks/{id}", get(show).patch(change).delete(remove))
}

fn url(s: &AppState, body: &Value) -> ApiResult<Option<String>> {
    let Some(u) = opt_field(body, "url")? else {
        return Ok(None);
    };
    if u.len() > MAX_URL {
        return Err(ApiError::invalid(
            "url",
            format!("at most {MAX_URL} characters"),
        ));
    }
    check_url(&s.webhooks, u)
        .map(|u| Some(u.to_string()))
        .map_err(|m| ApiError::invalid("url", m))
}

/// The URL's host only, for events: a URL may itself be a capability (as many chat webhooks
/// are), and events reach every reader of the project.
fn host(url: &str) -> String {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_owned))
        .unwrap_or_default()
}

/// Kinds as given: each a kind towa writes, or a prefix ending in `*`; none for every kind.
fn kinds(body: &Value) -> ApiResult<Option<Vec<String>>> {
    let bad = || {
        ApiError::invalid(
            "kinds",
            "a list of event kinds, each a kind or a prefix ending in *",
        )
    };
    match body.get("kinds") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(a)) => {
            if a.len() > MAX_KINDS {
                return Err(ApiError::invalid("kinds", format!("at most {MAX_KINDS}")));
            }
            let mut out = vec![];
            for k in a {
                let k = k.as_str().ok_or_else(bad)?;
                let known = match k.strip_suffix(KIND_WILDCARD) {
                    Some(prefix) => !prefix.contains(KIND_WILDCARD),
                    None => EventKind::parse(k).is_some(),
                };
                if !known {
                    return Err(ApiError::invalid(
                        "kinds",
                        format!("{k}: no such kind (a prefix ends in *)"),
                    ));
                }
                out.push(k.to_owned());
            }
            Ok(Some(out))
        }
        Some(_) => Err(bad()),
    }
}

fn description(body: &Value) -> ApiResult<Option<String>> {
    let d = opt_field(body, "description")?;
    if d.is_some_and(|d| d.chars().count() > MAX_DESCRIPTION) {
        return Err(ApiError::invalid(
            "description",
            format!("at most {MAX_DESCRIPTION} characters"),
        ));
    }
    Ok(d.map(str::to_owned))
}

/// The most webhooks one project may have: each is a task delivering its events.
pub const MAX_WEBHOOKS_PER_PROJECT: i64 = 20;

/// `409` if the project has `MAX_WEBHOOKS_PER_PROJECT` webhooks. With the project's row held
/// until the transaction ends: two made at once are counted one after the other.
async fn under_cap(tx: &mut crate::db::Tx<'_>, project: &str) -> ApiResult<()> {
    sqlx::query("UPDATE projects SET name = name WHERE id = $1")
        .bind(project)
        .execute(&mut **tx)
        .await?;
    let n: i64 = sqlx::query("SELECT COUNT(*) FROM webhooks WHERE project = $1")
        .bind(project)
        .fetch_one(&mut **tx)
        .await?
        .get(0);
    if n >= MAX_WEBHOOKS_PER_PROJECT {
        return Err(ApiError::precondition(format!(
            "at most {MAX_WEBHOOKS_PER_PROJECT} webhooks in a project: remove one first"
        ))
        .with("webhooks", n));
    }
    Ok(())
}

/// A webhook for a project's events from now on. Its signing secret is in this answer only
/// (a replay of the request answers without it).
async fn create(
    State(s): State<AppState>,
    caller: Caller,
    headers: HeaderMap,
    method: Method,
    OriginalUri(uri): OriginalUri,
    Path(project): Path<String>,
    axum::Json(body): axum::Json<Value>,
) -> ApiResult<Reply> {
    let project = super::project(&s.db, &caller, &project, Scope::ProjectsAdmin).await?;
    // A webhook brings what reading the events gives: the caller must be able to read them.
    caller.require(&s.db, &project, Scope::MachinesRead).await?;
    let url = url(&s, &body)?.ok_or_else(|| ApiError::invalid("url", "url is required"))?;
    let kinds = kinds(&body)?.unwrap_or_default();
    let description = description(&body)?.unwrap_or_default();
    let mut p = match idempotent(&s.db, &caller, &headers, &method, uri.path(), &body).await? {
        Begun::Replay(r) => return Ok(r),
        Begun::Fresh(p) => p,
    };
    let id = new_id("whk");
    let secret = new_secret();
    let kept = keep_secret(s.broker.as_deref().map(|b| &b.vault), &id, &secret);
    let tx = &mut p.tx;
    let result: ApiResult<Reply> = async {
        under_cap(tx, &project).await?;
        let cursor: i64 = sqlx::query("SELECT COALESCE(MAX(seq), 0) FROM events")
            .fetch_one(&mut **tx)
            .await?
            .get(0);
        sqlx::query(
            "INSERT INTO webhooks (id, project, url, kinds, description, secret, enabled, cursor, attempts, next_ms, lease_until_ms, created_ms) \
             VALUES ($1, $2, $3, $4, $5, $6, 1, $7, 0, 0, 0, $8)",
        )
        .bind(&id)
        .bind(&project)
        .bind(&url)
        .bind(serde_json::to_string(&kinds).expect("JSON"))
        .bind(&description)
        .bind(&kept)
        .bind(cursor)
        .bind(now_ms())
        .execute(&mut **tx)
        .await?;
        emit(tx, Some(&project), EventKind::WebhookCreated, &id,
             json!({"host": host(&url), "kinds": kinds}), &caller.actor()).await?;
        let r = sqlx::query("SELECT * FROM webhooks WHERE id = $1").bind(&id).fetch_one(&mut **tx).await?;
        Ok(Reply(StatusCode::CREATED, webhook_json(&r)))
    }
    .await;
    let mut r = p.finish(result).await?;
    // Only for the webhook made here: a concurrent request with the same key may have made it.
    if r.1["id"] == id.as_str() {
        r.1["secret"] = json!(secret);
    }
    Ok(r)
}

async fn list(
    State(s): State<AppState>,
    caller: Caller,
    Path(project): Path<String>,
) -> ApiResult<axum::Json<Value>> {
    let project = super::project(&s.db, &caller, &project, Scope::ProjectsAdmin).await?;
    let rows = sqlx::query("SELECT * FROM webhooks WHERE project = $1 ORDER BY created_ms")
        .bind(&project)
        .fetch_all(&s.db.pool)
        .await?;
    Ok(axum::Json(
        json!({"webhooks": rows.iter().map(webhook_json).collect::<Vec<_>>()}),
    ))
}

/// The webhook, if the caller administers its project; otherwise as if there were none. The
/// scope first: a token without it learns nothing of which IDs exist.
async fn owned(s: &AppState, caller: &Caller, id: &str) -> ApiResult<sqlx::any::AnyRow> {
    caller.require_scope(Scope::ProjectsAdmin)?;
    let r = sqlx::query("SELECT * FROM webhooks WHERE id = $1")
        .bind(id)
        .fetch_optional(&s.db.pool)
        .await?
        .ok_or_else(|| ApiError::not_found("webhook"))?;
    caller
        .require(&s.db, &r.get::<String, _>("project"), Scope::ProjectsAdmin)
        .await
        .map_err(|e| e.or_not_found("webhook"))?;
    Ok(r)
}

async fn show(
    State(s): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
) -> ApiResult<axum::Json<Value>> {
    Ok(axum::Json(webhook_json(&owned(&s, &caller, &id).await?)))
}

/// Changes the URL, kinds, description, or `enabled`. Enabling one starts its tries afresh, from
/// where it stopped (the events since are delivered).
async fn change(
    State(s): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
    axum::Json(body): axum::Json<Value>,
) -> ApiResult<axum::Json<Value>> {
    let r = owned(&s, &caller, &id).await?;
    let project: String = r.get("project");
    caller.require(&s.db, &project, Scope::MachinesRead).await?;
    let url = url(&s, &body)?;
    let kinds = kinds(&body)?;
    let description = description(&body)?;
    let enabled = match body.get("enabled") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(b)) => Some(*b),
        Some(_) => return Err(ApiError::invalid("enabled", "true or false")),
    };
    let mut tx = s.db.begin().await?;
    if let Some(u) = &url {
        // Tried at once at the new URL.
        sqlx::query("UPDATE webhooks SET url = $1, attempts = 0, failing_since_ms = NULL, next_ms = 0 WHERE id = $2")
            .bind(u)
            .bind(&id)
            .execute(&mut *tx)
            .await?;
    }
    if let Some(k) = &kinds {
        sqlx::query("UPDATE webhooks SET kinds = $1 WHERE id = $2")
            .bind(serde_json::to_string(k).expect("JSON"))
            .bind(&id)
            .execute(&mut *tx)
            .await?;
    }
    if let Some(d) = &description {
        sqlx::query("UPDATE webhooks SET description = $1 WHERE id = $2")
            .bind(d)
            .bind(&id)
            .execute(&mut *tx)
            .await?;
    }
    if let Some(e) = enabled {
        sqlx::query(
            "UPDATE webhooks SET enabled = $1, attempts = 0, failing_since_ms = NULL, next_ms = 0 WHERE id = $2",
        )
        .bind(flag(e))
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    }
    emit(
        &mut tx,
        Some(&project),
        EventKind::WebhookChanged,
        &id,
        json!({"host": url.as_deref().map(host), "kinds": kinds, "enabled": enabled}),
        &caller.actor(),
    )
    .await?;
    // Deleted meanwhile: as if there were none.
    let r = sqlx::query("SELECT * FROM webhooks WHERE id = $1")
        .bind(&id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| ApiError::not_found("webhook"))?;
    tx.commit().await?;
    s.db.events.notify_waiters();
    Ok(axum::Json(webhook_json(&r)))
}

async fn remove(
    State(s): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let r = owned(&s, &caller, &id).await?;
    let mut tx = s.db.begin().await?;
    let n = sqlx::query("DELETE FROM webhooks WHERE id = $1")
        .bind(&id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    if n > 0 {
        emit(
            &mut tx,
            Some(&r.get::<String, _>("project")),
            EventKind::WebhookDeleted,
            &id,
            json!({}),
            &caller.actor(),
        )
        .await?;
    }
    tx.commit().await?;
    s.db.events.notify_waiters();
    Ok(StatusCode::NO_CONTENT)
}
