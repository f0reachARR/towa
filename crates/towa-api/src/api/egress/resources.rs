//! kanata's secret sources, rulesets and profiles: an operator's.

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::Row;

use crate::api::{AppState, check_name};
use crate::auth::Caller;
use crate::db::{Tx, now_ms};
use crate::egress::{ResourceKind, World, bump, validate};
use crate::error::{ApiError, ApiResult};
use crate::events::{EventKind, emit};

fn resource_kind(kind: &str) -> ApiResult<ResourceKind> {
    ResourceKind::parse(kind).ok_or_else(|| ApiError::not_found("egress resource kind"))
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct Confirm {
    confirm_reach_growth: bool,
}

pub(super) async fn list_resources(
    State(s): State<AppState>,
    caller: Caller,
    Path(kind): Path<String>,
) -> ApiResult<axum::Json<Value>> {
    caller.require_operator()?;
    let kind = resource_kind(&kind)?;
    let rows = sqlx::query(
        "SELECT name, body, updated_ms FROM egress_resources WHERE kind = $1 ORDER BY name",
    )
    .bind(kind.as_str())
    .fetch_all(&s.db.pool)
    .await?;
    let items: Vec<Value> = rows.iter().map(resource_json).collect();
    Ok(axum::Json(json!({ "items": items })))
}

fn resource_json(r: &sqlx::any::AnyRow) -> Value {
    json!({
        "name": r.get::<String, _>("name"),
        "body": serde_json::from_str::<Value>(&r.get::<String, _>("body")).unwrap_or(Value::Null),
        "updated_ms": r.get::<i64, _>("updated_ms"),
    })
}

pub(super) async fn show_resource(
    State(s): State<AppState>,
    caller: Caller,
    Path((kind, name)): Path<(String, String)>,
) -> ApiResult<axum::Json<Value>> {
    caller.require_operator()?;
    let kind = resource_kind(&kind)?;
    let r = sqlx::query(
        "SELECT name, body, updated_ms FROM egress_resources WHERE kind = $1 AND name = $2",
    )
    .bind(kind.as_str())
    .bind(&name)
    .fetch_optional(&s.db.pool)
    .await?
    .ok_or_else(|| ApiError::not_found("egress resource"))?;
    Ok(axum::Json(resource_json(&r)))
}

/// Writes a resource whole (kanata's JSON for it). A change that lets a secret reach more
/// destinations needs `?confirm_reach_growth=true`.
pub(super) async fn put_resource(
    State(s): State<AppState>,
    caller: Caller,
    Path((kind, name)): Path<(String, String)>,
    Query(q): Query<Confirm>,
    axum::Json(body): axum::Json<Value>,
) -> ApiResult<axum::Json<Value>> {
    caller.require_operator()?;
    let kind = resource_kind(&kind)?;
    // No `_`: grants (`grt_...`) and Credentials (`crd_...`) are named by their IDs in kanata.
    check_name("name", &name)?;
    if !body.is_object() {
        return Err(ApiError::invalid(
            "body",
            "kanata's JSON for the resource, an object",
        ));
    }
    if kind == ResourceKind::Profiles && body.get("secrets").is_some() {
        return Err(ApiError::invalid(
            "secrets",
            "a profile assigns no secrets: machines bind Credentials (ADR 5)",
        ));
    }
    let mut tx = s.db.begin().await?;
    let version = bump(&mut tx).await?;
    if kind == ResourceKind::SecretSources && body["type"] != crate::broker::SOURCE_TYPE {
        stays_grpc(&mut tx, &name).await?;
    }
    let old = World::load(&mut tx).await?;
    let mut new = old.clone();
    let created = new
        .resources
        .entry(kind)
        .or_default()
        .insert(name.clone(), body.clone())
        .is_none();
    validate(&old, &new, &s.egress, !q.confirm_reach_growth).await?;
    let now = now_ms();
    sqlx::query(
        "INSERT INTO egress_resources (kind, name, body, created_ms, updated_ms) VALUES ($1, $2, $3, $4, $4) \
         ON CONFLICT (kind, name) DO UPDATE SET body = excluded.body, updated_ms = excluded.updated_ms",
    )
    .bind(kind.as_str())
    .bind(&name)
    .bind(body.to_string())
    .bind(now)
    .execute(&mut *tx)
    .await?;
    emit(
        &mut tx,
        None,
        EventKind::EgressResourceChanged,
        &format!("{kind}/{name}"),
        json!({"kind": kind, "name": name, "created": created, "version": version}),
        &caller.actor(),
    )
    .await?;
    crate::api::done(&s.db, tx).await?;
    Ok(axum::Json(
        json!({"name": name, "body": body, "updated_ms": now, "version": version}),
    ))
}

/// A secret source an outside broker is registered for stays, and stays of kanata's `grpc`
/// type (`409`): its broker answers for it. Queued with the writers of registrations (their
/// counter's row first), so that none is made for it meanwhile.
async fn stays_grpc(tx: &mut Tx<'_>, name: &str) -> ApiResult<()> {
    sqlx::query("UPDATE counters SET n = n + 1 WHERE id = $1")
        .bind(crate::db::Counter::SourceClients.as_str())
        .execute(&mut **tx)
        .await?;
    let registered = sqlx::query("SELECT 1 FROM source_clients WHERE source = $1")
        .bind(name)
        .fetch_optional(&mut **tx)
        .await?
        .is_some();
    if registered {
        return Err(ApiError::precondition(format!(
            "an outside broker is registered for it: it stays a {} source (delete /v1/source-clients/{{source}} first)",
            crate::broker::SOURCE_TYPE
        )));
    }
    Ok(())
}

pub(super) async fn delete_resource(
    State(s): State<AppState>,
    caller: Caller,
    Path((kind, name)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    caller.require_operator()?;
    let kind = resource_kind(&kind)?;
    let mut tx = s.db.begin().await?;
    let version = bump(&mut tx).await?;
    if kind == ResourceKind::Profiles {
        let used = sqlx::query("SELECT id FROM projects WHERE default_profile = $1")
            .bind(&name)
            .fetch_optional(&mut *tx)
            .await?;
        if let Some(p) = used {
            return Err(
                ApiError::precondition("a project has this profile as its default")
                    .with("project", p.get::<String, _>(0)),
            );
        }
    }
    // A project's allowed lists name only what there is (projects::change checks the same).
    let allowed =
        sqlx::query("SELECT project FROM project_egress_allowed WHERE kind = $1 AND name = $2")
            .bind(kind.as_str())
            .bind(&name)
            .fetch_optional(&mut *tx)
            .await?;
    if let Some(p) = allowed {
        return Err(ApiError::precondition(format!(
            "a project's allowed_{} names it",
            kind.section()
        ))
        .with("project", p.get::<String, _>(0)));
    }
    if kind == ResourceKind::SecretSources {
        stays_grpc(&mut tx, &name).await?;
    }
    let credential_column = match kind {
        ResourceKind::SecretSources => Some(("source", name.clone())),
        ResourceKind::Rulesets => Some(("slot", format!("{name}.%"))),
        ResourceKind::Profiles => None,
    };
    if let Some((col, pattern)) = credential_column {
        // Credentials name them without being in an assembled configuration yet.
        let used = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT id FROM credentials WHERE revoked = 0 AND {col} LIKE $1"
        )))
        .bind(&pattern)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(c) = used {
            return Err(ApiError::precondition("a Credential refers to it")
                .with("credential", c.get::<String, _>(0)));
        }
    }
    let old = World::load(&mut tx).await?;
    let mut new = old.clone();
    if new
        .resources
        .entry(kind)
        .or_default()
        .remove(&name)
        .is_none()
    {
        return Err(ApiError::not_found("egress resource"));
    }
    validate(&old, &new, &s.egress, false).await?;
    sqlx::query("DELETE FROM egress_resources WHERE kind = $1 AND name = $2")
        .bind(kind.as_str())
        .bind(&name)
        .execute(&mut *tx)
        .await?;
    emit(
        &mut tx,
        None,
        EventKind::EgressResourceDeleted,
        &format!("{kind}/{name}"),
        json!({"kind": kind, "name": name, "version": version}),
        &caller.actor(),
    )
    .await?;
    crate::api::done(&s.db, tx).await?;
    Ok(StatusCode::NO_CONTENT)
}
