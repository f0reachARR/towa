//! Projects and their members.

use axum::Router;
use axum::extract::{OriginalUri, Path, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::routing::{get, post, put};
use serde_json::{Value, json};
use sqlx::Row;

use super::{AppState, Begun, Reply, check_name, field, idempotent, project};
use crate::auth::{Caller, Role, Scope};
use crate::db::now_ms;
use crate::error::{ApiError, ApiResult, Kind};
use crate::events::{EventKind, emit};
use crate::ids::new_id;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/v1/projects", post(create).get(list))
        .route("/v1/projects/{project}", get(show).patch(change))
        .route("/v1/projects/{project}/members", get(members))
        .route(
            "/v1/projects/{project}/members/{principal}",
            put(set_member).delete(remove_member),
        )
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
    let mut p = match idempotent(&s.db, &caller, &headers, &method, uri.path(), &body).await? {
        Begun::Replay(r) => return Ok(r),
        Begun::Fresh(p) => p,
    };
    let tx = &mut p.tx;
    let result: ApiResult<Reply> = async move {
        let id = new_id("prj");
        let r = sqlx::query("INSERT INTO projects (id, name, created_ms) VALUES ($1, $2, $3)")
            .bind(&id)
            .bind(&name)
            .bind(now_ms())
            .execute(&mut **tx)
            .await;
        if let Err(e) = r {
            if crate::db::is_unique_violation(&e) {
                return Err(ApiError::conflict(
                    Kind::AlreadyExists,
                    "a project has this name",
                ));
            }
            return Err(e.into());
        }
        emit(
            tx,
            Some(&id),
            EventKind::ProjectCreated,
            &id,
            json!({"name": name}),
            &caller.actor(),
        )
        .await?;
        Ok(Reply(StatusCode::CREATED, json!({"id": id, "name": name})))
    }
    .await;
    p.finish(result).await
}

async fn list(State(s): State<AppState>, caller: Caller) -> ApiResult<axum::Json<Value>> {
    caller.require_scope(Scope::MachinesRead)?;
    // What `Caller::visible_projects` gives, with the names, in one query.
    let rows = if caller.has_every_role() {
        sqlx::query("SELECT id, name FROM projects ORDER BY created_ms")
            .fetch_all(&s.db.pool)
            .await?
    } else {
        sqlx::query(
            "SELECT p.id, p.name FROM projects p JOIN members m ON m.project = p.id \
             WHERE m.principal = $1 ORDER BY p.created_ms",
        )
        .bind(&caller.authority)
        .fetch_all(&s.db.pool)
        .await?
    };
    let out: Vec<Value> = rows
        .iter()
        .map(|r| (r.get::<String, _>("id"), r.get::<String, _>("name")))
        .filter(|(id, _)| caller.reaches(Some(id)))
        .map(|(id, name)| json!({"id": id, "name": name}))
        .collect();
    Ok(axum::Json(json!({"projects": out})))
}

async fn show(
    State(s): State<AppState>,
    caller: Caller,
    Path(p): Path<String>,
) -> ApiResult<axum::Json<Value>> {
    let id = project(&s.db, &caller, &p, Scope::MachinesRead).await?;
    let r = sqlx::query("SELECT id, name, default_profile, created_ms FROM projects WHERE id = $1")
        .bind(&id)
        .fetch_one(&s.db.pool)
        .await?;
    Ok(axum::Json(project_json(&r)))
}

fn project_json(r: &sqlx::any::AnyRow) -> Value {
    json!({
        "id": r.get::<String, _>("id"),
        "name": r.get::<String, _>("name"),
        // Written into a machine's egress field when its creation names no profile; a later
        // change does not follow into machines (ADR 5).
        "default_profile": r.get::<Option<String>, _>("default_profile"),
        "created_ms": r.get::<i64, _>("created_ms"),
    })
}

/// Only `default_profile` changes (an EgressProfile's name, or null).
async fn change(
    State(s): State<AppState>,
    caller: Caller,
    Path(p): Path<String>,
    axum::Json(body): axum::Json<Value>,
) -> ApiResult<axum::Json<Value>> {
    let id = project(&s.db, &caller, &p, Scope::ProjectsAdmin).await?;
    if let Some(obj) = body.as_object()
        && let Some(k) = obj.keys().find(|k| *k != "default_profile")
    {
        return Err(ApiError::invalid(k, "only default_profile can change"));
    }
    let profile = super::opt_field(&body, "default_profile")?.map(str::to_owned);
    let mut tx = s.db.begin().await?;
    // Queued with the writers that delete profiles, so the check below holds at commit. The
    // default is written into machines made later only: nothing assembled changes now.
    super::egress::hold_version(&mut tx).await?;
    if let Some(name) = &profile {
        let found =
            sqlx::query("SELECT name FROM egress_resources WHERE kind = 'profiles' AND name = $1")
                .bind(name)
                .fetch_optional(&mut *tx)
                .await?;
        if found.is_none() {
            return Err(ApiError::invalid(
                "default_profile",
                "no such egress profile",
            ));
        }
    }
    sqlx::query("UPDATE projects SET default_profile = $1 WHERE id = $2")
        .bind(profile.as_deref())
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    emit(
        &mut tx,
        Some(&id),
        EventKind::ProjectChanged,
        &id,
        json!({"default_profile": profile}),
        &caller.actor(),
    )
    .await?;
    let r = sqlx::query("SELECT id, name, default_profile, created_ms FROM projects WHERE id = $1")
        .bind(&id)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    s.db.events.notify_waiters();
    Ok(axum::Json(project_json(&r)))
}

async fn members(
    State(s): State<AppState>,
    caller: Caller,
    Path(p): Path<String>,
) -> ApiResult<axum::Json<Value>> {
    let id = project(&s.db, &caller, &p, Scope::MachinesRead).await?;
    let rows =
        sqlx::query("SELECT principal, role FROM members WHERE project = $1 ORDER BY principal")
            .bind(&id)
            .fetch_all(&s.db.pool)
            .await?;
    let out: Vec<Value> = rows
        .iter()
        .map(|r| json!({"principal": r.get::<String, _>("principal"), "role": r.get::<String, _>("role")}))
        .collect();
    Ok(axum::Json(json!({"members": out})))
}

/// Setting a role is a state, not a creation: no key needed; the same
/// request twice is the same.
async fn set_member(
    State(s): State<AppState>,
    caller: Caller,
    Path((p, principal)): Path<(String, String)>,
    axum::Json(body): axum::Json<Value>,
) -> ApiResult<axum::Json<Value>> {
    let project = project(&s.db, &caller, &p, Scope::ProjectsAdmin).await?;
    let role = Role::parse(field(&body, "role")?)
        .ok_or_else(|| ApiError::invalid("role", "viewer, member or admin"))?;
    let mut tx = s.db.begin().await?;
    // A personal Credential works only while its owner is in the machine's project (ADR 5).
    crate::egress::bump(&mut tx).await?;
    // A machine's principal is no member: its token's reach is its authority's (ADR 6).
    let who: String =
        sqlx::query("SELECT id FROM principals WHERE (id = $1 OR name = $1) AND machine IS NULL")
            .bind(&principal)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| ApiError::not_found("principal"))?
            .get(0);
    // One statement: two of the same request at once both succeed.
    sqlx::query(
        "INSERT INTO members (project, principal, role) VALUES ($1, $2, $3) \
         ON CONFLICT (project, principal) DO UPDATE SET role = excluded.role",
    )
    .bind(&project)
    .bind(&who)
    .bind(role.as_str())
    .execute(&mut *tx)
    .await?;
    emit(
        &mut tx,
        Some(&project),
        EventKind::ProjectMemberSet,
        &who,
        json!({"role": role}),
        &caller.actor(),
    )
    .await?;
    tx.commit().await?;
    s.db.events.notify_waiters();
    Ok(axum::Json(json!({"principal": who, "role": role})))
}

async fn remove_member(
    State(s): State<AppState>,
    caller: Caller,
    Path((p, principal)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    let project = project(&s.db, &caller, &p, Scope::ProjectsAdmin).await?;
    let mut tx = s.db.begin().await?;
    // A personal Credential works only while its owner is in the machine's project (ADR 5).
    crate::egress::bump(&mut tx).await?;
    let who: String = sqlx::query("SELECT id FROM principals WHERE id = $1 OR name = $1")
        .bind(&principal)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| ApiError::not_found("member"))?
        .get(0);
    let n = sqlx::query("DELETE FROM members WHERE project = $1 AND principal = $2")
        .bind(&project)
        .bind(&who)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    if n == 0 {
        return Err(ApiError::not_found("member"));
    }
    emit(
        &mut tx,
        Some(&project),
        EventKind::ProjectMemberRemoved,
        &who,
        json!({}),
        &caller.actor(),
    )
    .await?;
    tx.commit().await?;
    s.db.events.notify_waiters();
    Ok(StatusCode::NO_CONTENT)
}
