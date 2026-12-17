//! Principals and tokens.

use std::collections::BTreeSet;

use axum::Router;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{delete, get, post};
use serde_json::{Value, json};
use sqlx::Row;

use super::{AppState, Reply, field, opt_field};
use crate::auth::{self, Caller, PrincipalKind, Scope, TokenSpec};
use crate::db::now_ms;
use crate::error::{ApiError, ApiResult};
use crate::events::{EventKind, emit};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/v1/whoami", get(whoami))
        .route("/v1/principals", post(create_principal))
        .route("/v1/principals/{id}", get(get_principal))
        .route("/v1/tokens", post(create_token).get(list_tokens))
        .route("/v1/tokens/{id}", delete(revoke_token))
}

async fn whoami(caller: Caller) -> Json {
    axum::Json(json!({
        "token": caller.token,
        "authority": caller.authority,
        "holder": caller.holder,
        "operator": caller.operator,
        "scopes": caller.scopes,
        "projects": caller.projects,
        "expires_ms": caller.expires_ms,
    }))
}

type Json = axum::Json<Value>;

/// An operator makes a principal and gets its first token, to hand over. From a token neither
/// narrowed to projects nor expiring, operator or not: the new principal's token has every
/// scope, no expiry and no parent, so it outlives the token that made it.
async fn create_principal(
    State(s): State<AppState>,
    caller: Caller,
    axum::Json(body): axum::Json<Value>,
) -> ApiResult<Reply> {
    caller.require_full_operator()?;
    let name = field(&body, "name")?.to_owned();
    let kind = match opt_field(&body, "kind")? {
        None => PrincipalKind::Human,
        Some(k) => match PrincipalKind::parse(k) {
            // towa makes those with their machines (ADR 6).
            Some(PrincipalKind::Machine) | None => {
                return Err(ApiError::invalid("kind", "human, service or agent"));
            }
            Some(k) => k,
        },
    };
    let operator = match body.get("operator") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err(ApiError::invalid("operator", "true or false")),
    };
    // Not idempotent: the answer holds a token, which is not kept.
    let mut tx = s.db.begin().await?;
    let id = auth::create_principal(&mut tx, &name, kind, operator).await?;
    let token = auth::root_token(&mut tx, &id, operator, "first token").await?;
    emit(
        &mut tx,
        None,
        EventKind::PrincipalCreated,
        &id,
        json!({"name": name, "kind": kind, "operator": operator}),
        &caller.actor(),
    )
    .await?;
    tx.commit().await?;
    s.db.events.notify_waiters();
    Ok(Reply(
        StatusCode::CREATED,
        json!({"principal": {"id": id, "name": name, "kind": kind, "operator": operator}, "token": token}),
    ))
}

async fn get_principal(
    State(s): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
) -> ApiResult<Json> {
    if id != caller.authority && id != caller.holder {
        caller.require_operator()?;
    }
    let r = sqlx::query(
        "SELECT id, name, kind, operator, disabled FROM principals WHERE id = $1 OR name = $1",
    )
    .bind(&id)
    .fetch_optional(&s.db.pool)
    .await?
    .ok_or_else(|| ApiError::not_found("principal"))?;
    Ok(axum::Json(json!({
        "id": r.get::<String, _>("id"),
        "name": r.get::<String, _>("name"),
        "kind": r.get::<String, _>("kind"),
        "operator": r.get::<i64, _>("operator") != 0,
        "disabled": r.get::<i64, _>("disabled") != 0,
    })))
}

/// A token made from the caller's, narrowed. Not idempotent: the secret is
/// shown once and not kept (an idempotency record would keep it).
async fn create_token(
    State(s): State<AppState>,
    caller: Caller,
    axum::Json(body): axum::Json<Value>,
) -> ApiResult<Reply> {
    let set = |name: &str| -> ApiResult<Option<BTreeSet<String>>> {
        match body.get(name) {
            None | Some(Value::Null) => Ok(None),
            Some(v) => serde_json::from_value(v.clone())
                .map(Some)
                .map_err(|_| ApiError::invalid(name, format!("{name} is a list of strings"))),
        }
    };
    let scopes = set("scopes")?
        .ok_or_else(|| ApiError::invalid("scopes", "scopes is required"))?
        .iter()
        .map(|s| {
            Scope::parse(s).ok_or_else(|| {
                ApiError::invalid(
                    "scopes",
                    format!("unknown scope {s} (one of {})", Scope::choices()),
                )
            })
        })
        .collect::<ApiResult<BTreeSet<Scope>>>()?;
    // Kept as IDs, which is what use compares with: a name is turned into
    // its project's ID, and a project that is not there is refused (a token
    // for it would reach nothing).
    let projects = match set("projects")? {
        None => None,
        Some(refs) => {
            let mut ids = BTreeSet::new();
            for r in refs {
                // Only among the projects the caller may see (and its token reaches): one it
                // may not is answered as one that is not there.
                let id: Option<String> = if caller.is_operator() {
                    sqlx::query("SELECT id FROM projects WHERE id = $1 OR name = $1")
                        .bind(&r)
                        .fetch_optional(&s.db.pool)
                        .await?
                } else {
                    sqlx::query(
                        "SELECT p.id FROM projects p JOIN members m ON m.project = p.id \
                         WHERE (p.id = $1 OR p.name = $1) AND m.principal = $2",
                    )
                    .bind(&r)
                    .bind(&caller.authority)
                    .fetch_optional(&s.db.pool)
                    .await?
                }
                .map(|row| row.get::<String, _>(0))
                .filter(|id| caller.reaches(Some(id)));
                ids.insert(
                    id.ok_or_else(|| ApiError::invalid("projects", format!("no project {r}")))?,
                );
            }
            Some(ids)
        }
    };
    // Strict: anything but a whole number in range is refused, never read
    // as "no expiry".
    const TEN_YEARS: i64 = 10 * 366 * 24 * 3600;
    let expires_ms = match body.get("expires_in_secs") {
        None | Some(Value::Null) => None,
        Some(v) => match v.as_i64() {
            Some(n) if (1..=TEN_YEARS).contains(&n) && v.is_i64() => Some(now_ms() + n * 1000),
            _ => {
                return Err(ApiError::invalid(
                    "expires_in_secs",
                    "a whole number of seconds, from 1 to ten years",
                ));
            }
        },
    };
    let spec = TokenSpec {
        scopes,
        projects,
        expires_ms,
        holder: opt_field(&body, "holder")?.map(str::to_owned),
        description: opt_field(&body, "description")?.unwrap_or("").to_owned(),
    };
    let mut tx = s.db.begin().await?;
    let t = auth::issue(&mut tx, &caller, spec).await?;
    emit(
        &mut tx,
        None,
        EventKind::TokenCreated,
        &t.id,
        json!({}),
        &caller.actor(),
    )
    .await?;
    tx.commit().await?;
    s.db.events.notify_waiters();
    Ok(Reply(StatusCode::CREATED, json!(t)))
}

/// The caller's token and those made from it.
async fn list_tokens(State(s): State<AppState>, caller: Caller) -> ApiResult<Json> {
    let mut out = vec![];
    let mut frontier = vec![caller.token.clone()];
    while let Some(t) = frontier.pop() {
        let r = sqlx::query(
            "SELECT id, holder, scopes, projects, expires_ms, revoked, description, created_ms FROM tokens WHERE id = $1",
        )
        .bind(&t)
        .fetch_one(&s.db.pool)
        .await?;
        out.push(json!({
            "id": r.get::<String, _>("id"),
            "holder": r.get::<String, _>("holder"),
            "scopes": serde_json::from_str::<Value>(&r.get::<String, _>("scopes")).unwrap_or(Value::Null),
            "projects": r.get::<Option<String>, _>("projects").and_then(|p| serde_json::from_str::<Value>(&p).ok()),
            "expires_ms": r.get::<Option<i64>, _>("expires_ms"),
            "revoked": r.get::<i64, _>("revoked") != 0,
            "description": r.get::<String, _>("description"),
            "created_ms": r.get::<i64, _>("created_ms"),
        }));
        for c in sqlx::query("SELECT id FROM tokens WHERE parent = $1")
            .bind(&t)
            .fetch_all(&s.db.pool)
            .await?
        {
            frontier.push(c.get(0));
        }
    }
    Ok(axum::Json(json!({"tokens": out})))
}

async fn revoke_token(
    State(s): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    // The revocation and its event together.
    let mut tx = s.db.begin().await?;
    auth::revoke(&mut tx, &caller, &id).await?;
    emit(
        &mut tx,
        None,
        EventKind::TokenRevoked,
        &id,
        json!({}),
        &caller.actor(),
    )
    .await?;
    tx.commit().await?;
    s.db.events.notify_waiters();
    Ok(StatusCode::NO_CONTENT)
}
