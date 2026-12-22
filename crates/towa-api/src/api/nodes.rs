//! Nodes and the registries images may come from: an operator's.

use axum::Router;
use axum::extract::{OriginalUri, Path, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::routing::{get, post, put};
use serde_json::{Value, json};
use sqlx::Row;

use super::{AppState, Begun, Reply, check_name, field, idempotent};
use crate::auth::{Caller, Scope};
use crate::db::now_ms;
use crate::error::{ApiError, ApiResult, Kind};
use crate::events::{EventKind, emit};
use crate::ids::new_id;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/v1/nodes", post(create).get(list))
        .route("/v1/nodes/{id}", get(show))
        .route("/v1/registries", get(registries))
        .route("/v1/registries/{host}", put(allow).delete(disallow))
}

pub(crate) fn node_json(r: &sqlx::any::AnyRow) -> Value {
    json!({
        "id": r.get::<String, _>("id"),
        "name": r.get::<String, _>("name"),
        "endpoint": r.get::<String, _>("endpoint"),
        "node_id": r.get::<Option<String>, _>("node_id"),
        "hello": r.get::<Option<String>, _>("hello").and_then(|h| serde_json::from_str::<Value>(&h).ok()),
        // What the node last said of applying the egress configuration to kanata: the
        // version it has, the one kanata took, and why not, if it did not.
        "egress": r.get::<Option<String>, _>("egress_status").and_then(|h| serde_json::from_str::<Value>(&h).ok()),
        // How full its storage is, and whether it takes new machines, images and suspends.
        "storage": crate::api::json_col(r, "storage"),
        "denials": {"store": r.get::<String, _>("denials_store"), "after": r.get::<i64, _>("denials_after")},
    })
}

/// A node with the egress version the database is at, to compare with the node's.
async fn with_latest(s: &AppState, r: &sqlx::any::AnyRow) -> ApiResult<Value> {
    let mut v = node_json(r);
    let mut conn = s.db.pool.acquire().await?;
    let latest = crate::egress::version(&mut conn).await?;
    if let Some(e) = v["egress"].as_object_mut() {
        e.insert("latest_version".into(), json!(latest));
    }
    Ok(v)
}

async fn create(
    State(s): State<AppState>,
    caller: Caller,
    headers: HeaderMap,
    method: Method,
    OriginalUri(uri): OriginalUri,
    axum::Json(body): axum::Json<Value>,
) -> ApiResult<Reply> {
    caller.require_operator()?;
    let name = field(&body, "name")?.to_owned();
    check_name("name", &name)?;
    let endpoint = field(&body, "endpoint")?.to_owned();
    if !(endpoint.starts_with("http://") || endpoint.starts_with("https://")) {
        return Err(ApiError::invalid("endpoint", "an http:// or https:// URL"));
    }
    let same = same_endpoint(&endpoint)
        .ok_or_else(|| ApiError::invalid("endpoint", "an http:// or https:// URL"))?;
    let mut p = match idempotent(&s.db, &caller, &headers, &method, uri.path(), &body).await? {
        Begun::Replay(r) => return Ok(r),
        Begun::Fresh(p) => p,
    };
    let tx = &mut p.tx;
    let result: ApiResult<Reply> = async move {
        // One node, one row: two would each send it the egress configuration of their machines
        // only. Another spelling of one node's address is caught at its first hello, by its ID.
        for r in sqlx::query("SELECT name, endpoint FROM nodes").fetch_all(&mut **tx).await? {
            if same_endpoint(&r.get::<String, _>(1)).as_ref() == Some(&same) {
                return Err(ApiError::conflict(Kind::AlreadyExists, "a node has this endpoint")
                    .with("node", r.get::<String, _>(0)));
            }
        }
        let id = new_id("nod");
        let r = sqlx::query("INSERT INTO nodes (id, name, endpoint, node_id, hello, created_ms) VALUES ($1, $2, $3, NULL, NULL, $4)")
            .bind(&id)
            .bind(&name)
            .bind(&endpoint)
            .bind(now_ms())
            .execute(&mut **tx)
            .await;
        if let Err(e) = r {
            if crate::db::is_unique_violation(&e) {
                return Err(ApiError::conflict(Kind::AlreadyExists, "a node has this name"));
            }
            return Err(e.into());
        }
        emit(tx, None, EventKind::NodeCreated, &id, json!({"name": name, "endpoint": endpoint}), &caller.actor()).await?;
        Ok(Reply(StatusCode::CREATED, json!({"id": id, "name": name, "endpoint": endpoint, "node_id": null, "hello": null})))
    }
    .await;
    p.finish(result).await
}

/// An endpoint in one spelling (host in lower case, the default port and path left out), to
/// tell two registrations of one address apart from two nodes.
fn same_endpoint(endpoint: &str) -> Option<String> {
    let u = reqwest::Url::parse(endpoint).ok()?;
    Some(format!(
        "{}://{}:{}{}",
        u.scheme(),
        u.host_str()?,
        u.port_or_known_default()?,
        u.path().trim_end_matches('/')
    ))
}

async fn list(State(s): State<AppState>, caller: Caller) -> ApiResult<axum::Json<Value>> {
    caller.require_operator()?;
    let rows = sqlx::query("SELECT * FROM nodes ORDER BY created_ms")
        .fetch_all(&s.db.pool)
        .await?;
    let mut nodes = vec![];
    for r in &rows {
        nodes.push(with_latest(&s, r).await?);
    }
    Ok(axum::Json(json!({ "nodes": nodes })))
}

async fn show(
    State(s): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
) -> ApiResult<axum::Json<Value>> {
    caller.require_operator()?;
    let r = sqlx::query("SELECT * FROM nodes WHERE id = $1 OR name = $1")
        .bind(&id)
        .fetch_optional(&s.db.pool)
        .await?
        .ok_or_else(|| ApiError::not_found("node"))?;
    Ok(axum::Json(with_latest(&s, &r).await?))
}

async fn registries(State(s): State<AppState>, caller: Caller) -> ApiResult<axum::Json<Value>> {
    caller.require_scope(Scope::MachinesRead)?;
    let rows = sqlx::query("SELECT host FROM registries ORDER BY host")
        .fetch_all(&s.db.pool)
        .await?;
    Ok(axum::Json(
        json!({"registries": rows.iter().map(|r| r.get::<String, _>(0)).collect::<Vec<_>>()}),
    ))
}

/// A registry host images may be imported from (`docker.io`,
/// `ghcr.io`, `registry.example:5000`). None is allowed until listed.
async fn allow(
    State(s): State<AppState>,
    caller: Caller,
    Path(host): Path<String>,
) -> ApiResult<StatusCode> {
    caller.require_operator()?;
    if !towa_node_proto::reference::is_host(&host) {
        return Err(ApiError::invalid("host", "a host name, with a port if any"));
    }
    let host = host.to_ascii_lowercase();
    let mut tx = s.db.begin().await?;
    sqlx::query(
        "INSERT INTO registries (host, created_ms) VALUES ($1, $2) ON CONFLICT (host) DO NOTHING",
    )
    .bind(&host)
    .bind(now_ms())
    .execute(&mut *tx)
    .await?;
    emit(
        &mut tx,
        None,
        EventKind::RegistryAllowed,
        &host,
        json!({}),
        &caller.actor(),
    )
    .await?;
    tx.commit().await?;
    s.db.events.notify_waiters();
    Ok(StatusCode::NO_CONTENT)
}

async fn disallow(
    State(s): State<AppState>,
    caller: Caller,
    Path(host): Path<String>,
) -> ApiResult<StatusCode> {
    caller.require_operator()?;
    let host = host.to_ascii_lowercase();
    let mut tx = s.db.begin().await?;
    let n = sqlx::query("DELETE FROM registries WHERE host = $1")
        .bind(&host)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    if n == 0 {
        return Err(ApiError::not_found("registry"));
    }
    emit(
        &mut tx,
        None,
        EventKind::RegistryDisallowed,
        &host,
        json!({}),
        &caller.actor(),
    )
    .await?;
    tx.commit().await?;
    s.db.events.notify_waiters();
    Ok(StatusCode::NO_CONTENT)
}
