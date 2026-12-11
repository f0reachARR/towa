//! Egress resources (docs/design/egress.md, "API の資源"): kanata's secret sources, rulesets
//! and profiles (an operator's), Credentials, a machine's egress field and grants.
//!
//! Every change that alters an assembled configuration bumps the egress version first, checks
//! the whole result with kanata's library, and only then writes (crate::egress).

use std::collections::{BTreeMap, HashSet};

use axum::Router;
use axum::extract::{OriginalUri, Path, Query, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::routing::{delete, get, post, put};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::Row;

use super::images::{Table, owned};
use super::{AppState, Begun, Reply, check_name, field, idempotent, opt_field};
use crate::auth::{Caller, Scope};
use crate::db::{Tx, flag, now_ms};
use crate::egress::{Fields, Grant, Machine, Network, ResourceKind, World, bump, validate};
use crate::error::{ApiError, ApiResult, Kind};
use crate::events::{EventKind, emit};
use crate::ids::new_id;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/v1/egress/{kind}", get(list_resources))
        .route(
            "/v1/egress/{kind}/{name}",
            put(put_resource).get(show_resource).delete(delete_resource),
        )
        .route(
            "/v1/credentials",
            post(create_credential).get(list_credentials),
        )
        .route(
            "/v1/credentials/{id}",
            get(show_credential).delete(revoke_credential),
        )
        .route(
            "/v1/machines/{id}/egress",
            get(show_machine_egress).put(put_machine_egress),
        )
        .route("/v1/machines/{id}/egress/grants", post(create_grant))
        .route("/v1/grants/{id}", delete(revoke_grant))
}

fn resource_kind(kind: &str) -> ApiResult<ResourceKind> {
    ResourceKind::parse(kind).ok_or_else(|| ApiError::not_found("egress resource kind"))
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Confirm {
    confirm_reach_growth: bool,
}

async fn list_resources(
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

async fn show_resource(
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
async fn put_resource(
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
    let old = World::load(&mut tx).await?;
    let mut new = old.clone();
    let created = new
        .resources
        .entry(kind)
        .or_default()
        .insert(name.clone(), body.clone())
        .is_none();
    validate(&old, &new, &s.egress, !q.confirm_reach_growth)?;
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
    tx.commit().await?;
    s.db.events.notify_waiters();
    Ok(axum::Json(
        json!({"name": name, "body": body, "updated_ms": now, "version": version}),
    ))
}

async fn delete_resource(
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
    validate(&old, &new, &s.egress, false)?;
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
    tx.commit().await?;
    s.db.events.notify_waiters();
    Ok(StatusCode::NO_CONTENT)
}

// ---- Credentials ----

fn credential_json(r: &sqlx::any::AnyRow) -> Value {
    json!({
        "id": r.get::<String, _>("id"),
        "owner": r.get::<String, _>("owner"),
        "project": r.get::<Option<String>, _>("project"),
        "description": r.get::<String, _>("description"),
        "source": r.get::<String, _>("source"),
        "ref": r.get::<String, _>("ref"),
        "slot": r.get::<String, _>("slot"),
        "revoked": r.get::<i64, _>("revoked") != 0,
        "created_ms": r.get::<i64, _>("created_ms"),
    })
}

/// Registers a Credential for its owner (an operator's in stage 1: a `ref` points at a value
/// kanata can read, so whoever writes it chooses whose secret it is).
async fn create_credential(
    State(s): State<AppState>,
    caller: Caller,
    headers: HeaderMap,
    method: Method,
    OriginalUri(uri): OriginalUri,
    axum::Json(body): axum::Json<Value>,
) -> ApiResult<Reply> {
    if body.get("value").is_some() || body.get("fields").is_some() {
        return create_held_credential(s, caller, headers, method, uri, body).await;
    }
    caller.require_operator()?;
    let owner_ref = field(&body, "owner")?.to_owned();
    let project_ref = opt_field(&body, "project")?.map(str::to_owned);
    let description = opt_field(&body, "description")?
        .unwrap_or_default()
        .to_owned();
    let source = field(&body, "source")?.to_owned();
    if s.broker.as_ref().is_some_and(|b| b.source == source) {
        return Err(ApiError::invalid(
            "source",
            "a Credential of towa-broker's source is made with its value, not a ref",
        ));
    }
    let reference = field(&body, "ref")?.to_owned();
    let slot = field(&body, "slot")?.to_owned();
    let Some((ruleset, slot_name)) = slot.split_once('.') else {
        return Err(ApiError::invalid("slot", "<ruleset>.<slot>"));
    };
    let (ruleset, slot_name) = (ruleset.to_owned(), slot_name.to_owned());
    let mut p = match idempotent(&s.db, &caller, &headers, &method, uri.path(), &body).await? {
        Begun::Replay(r) => return Ok(r),
        Begun::Fresh(p) => p,
    };
    let tx = &mut p.tx;
    let result: ApiResult<Reply> = async move {
        // Not in any assembly yet, but queued with the writers that delete what it names.
        bump(tx).await?;
        let owner: String = sqlx::query("SELECT id FROM principals WHERE id = $1 OR name = $1")
            .bind(&owner_ref)
            .fetch_optional(&mut **tx)
            .await?
            .ok_or_else(|| ApiError::invalid("owner", "no such principal"))?
            .get(0);
        let project: Option<String> = match &project_ref {
            None => None,
            Some(p) => Some(
                sqlx::query("SELECT id FROM projects WHERE id = $1 OR name = $1")
                    .bind(p)
                    .fetch_optional(&mut **tx)
                    .await?
                    .ok_or_else(|| ApiError::invalid("project", "no such project"))?
                    .get(0),
            ),
        };
        let w = World::load(tx).await?;
        if !w.of(ResourceKind::SecretSources).contains_key(&source) {
            return Err(ApiError::invalid("source", "no such egress secret source"));
        }
        let has_slot = w.of(ResourceKind::Rulesets)
            .get(&ruleset)
            .is_some_and(|r| r["slots"].get(&slot_name).is_some());
        if !has_slot {
            return Err(ApiError::invalid("slot", "no such slot in the egress rulesets"));
        }
        let id = new_id("crd");
        sqlx::query(
            "INSERT INTO credentials (id, owner, project, description, source, ref, slot, revoked, created_ms) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, 0, $8)",
        )
        .bind(&id)
        .bind(&owner)
        .bind(project.as_deref())
        .bind(&description)
        .bind(&source)
        .bind(&reference)
        .bind(&slot)
        .bind(now_ms())
        .execute(&mut **tx)
        .await?;
        emit(
            tx,
            project.as_deref(),
            EventKind::CredentialCreated,
            &id,
            json!({"owner": owner, "slot": slot, "shared": project.is_some()}),
            &caller.actor(),
        )
        .await?;
        let r = sqlx::query("SELECT * FROM credentials WHERE id = $1")
            .bind(&id)
            .fetch_one(&mut **tx)
            .await?;
        Ok(Reply(StatusCode::CREATED, credential_json(&r)))
    }
    .await;
    p.finish(result).await
}

/// The fields of a value as sent, checked against the slot it is for: `value` for a slot
/// with one placeholder, `fields` with exactly the slot's fields otherwise.
fn held_value(body: &Value, slot: &Value) -> ApiResult<BTreeMap<String, String>> {
    let want: Option<Vec<String>> = slot
        .get("fields")
        .and_then(Value::as_object)
        .map(|f| f.keys().cloned().collect());
    let out: BTreeMap<String, String> = match (&want, body.get("value"), body.get("fields")) {
        (None, Some(Value::String(v)), None) => {
            BTreeMap::from([(crate::broker::VALUE_FIELD.to_owned(), v.clone())])
        }
        (None, _, _) => {
            return Err(ApiError::invalid(
                "value",
                "this slot has one placeholder: send value, a string",
            ));
        }
        (Some(want), None, Some(Value::Object(got))) => {
            let mut out = BTreeMap::new();
            for (k, v) in got {
                let Some(v) = v.as_str() else {
                    return Err(ApiError::invalid("fields", "every field is a string"));
                };
                out.insert(k.clone(), v.to_owned());
            }
            if out
                .keys()
                .ne(want.iter().collect::<std::collections::BTreeSet<_>>())
            {
                return Err(ApiError::invalid(
                    "fields",
                    format!("this slot's fields are {}", want.join(", ")),
                ));
            }
            out
        }
        (Some(want), _, _) => {
            return Err(ApiError::invalid(
                "fields",
                format!("this slot has fields: send fields with {}", want.join(", ")),
            ));
        }
    };
    if out.values().any(String::is_empty) {
        return Err(ApiError::invalid("value", "a value is not empty"));
    }
    if out.values().map(String::len).sum::<usize>() > crate::broker::MAX_VALUE_BYTES {
        return Err(ApiError::invalid(
            "value",
            format!("at most {} bytes", crate::broker::MAX_VALUE_BYTES),
        ));
    }
    Ok(out)
}

/// Registers a Credential whose value towa-broker holds (ADR 6): its owner sends their own
/// value (`credentials:write`), so no one can name another's. Sharing it with a project
/// takes that project's admin.
async fn create_held_credential(
    s: AppState,
    caller: Caller,
    headers: HeaderMap,
    method: Method,
    uri: axum::http::Uri,
    body: Value,
) -> ApiResult<Reply> {
    let Some(broker) = s.broker.clone() else {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            Kind::Unsupported,
            "towa-broker is not configured: Credentials refer to values elsewhere (source, ref)",
        ));
    };
    caller.require_scope(Scope::CredentialsWrite)?;
    for f in ["source", "ref"] {
        if body.get(f).is_some() {
            return Err(ApiError::invalid(
                f,
                "a Credential with a value has no source or ref",
            ));
        }
    }
    let owner = match opt_field(&body, "owner")? {
        None => caller.authority.clone(),
        Some(o) if o == caller.authority => caller.authority.clone(),
        Some(o) => {
            // Only an operator registers a value as someone else's; asked before the lookup,
            // so that no one learns which names exist.
            caller.require_operator()?;
            let id: String = sqlx::query("SELECT id FROM principals WHERE id = $1 OR name = $1")
                .bind(o)
                .fetch_optional(&s.db.pool)
                .await?
                .ok_or_else(|| ApiError::invalid("owner", "no such principal"))?
                .get(0);
            id
        }
    };
    let project: Option<String> = match opt_field(&body, "project")? {
        None => None,
        Some(p) => {
            let id: String = sqlx::query("SELECT id FROM projects WHERE id = $1 OR name = $1")
                .bind(p)
                .fetch_optional(&s.db.pool)
                .await?
                .ok_or_else(|| ApiError::not_found("project"))?
                .get(0);
            caller.require(&s.db, &id, Scope::ProjectsAdmin).await?;
            Some(id)
        }
    };
    let description = opt_field(&body, "description")?
        .unwrap_or_default()
        .to_owned();
    let slot = field(&body, "slot")?.to_owned();
    let Some((ruleset, slot_name)) = slot.split_once('.') else {
        return Err(ApiError::invalid("slot", "<ruleset>.<slot>"));
    };
    let (ruleset, slot_name) = (ruleset.to_owned(), slot_name.to_owned());
    // What is kept for a replay: the request without the value.
    let mut keyed = body.clone();
    for f in ["value", "fields"] {
        if let Some(v) = keyed.get_mut(f) {
            *v = json!(broker.vault.fingerprint(v.to_string().as_bytes()));
        }
    }
    let mut p = match idempotent(&s.db, &caller, &headers, &method, uri.path(), &keyed).await? {
        Begun::Replay(r) => return Ok(r),
        Begun::Fresh(p) => p,
    };
    let tx = &mut p.tx;
    let result: ApiResult<Reply> = async move {
        bump(tx).await?;
        let w = World::load(tx).await?;
        let grpc = w
            .of(ResourceKind::SecretSources)
            .get(&broker.source)
            .is_some_and(|b| b["type"] == crate::broker::SOURCE_TYPE);
        if !grpc {
            return Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                Kind::Unsupported,
                format!(
                    "towa-broker's egress secret source {} is not registered as a {} source",
                    broker.source,
                    crate::broker::SOURCE_TYPE
                ),
            ));
        }
        let Some(slot_body) = w
            .of(ResourceKind::Rulesets)
            .get(&ruleset)
            .and_then(|r| r["slots"].get(&slot_name))
        else {
            return Err(ApiError::invalid("slot", "no such slot in the egress rulesets"));
        };
        let value = held_value(&body, slot_body)?;
        let id = new_id("crd");
        sqlx::query(
            "INSERT INTO credentials (id, owner, project, description, source, ref, slot, revoked, created_ms) \
             VALUES ($1, $2, $3, $4, $5, $1, $6, 0, $7)",
        )
        .bind(&id)
        .bind(&owner)
        .bind(project.as_deref())
        .bind(&description)
        .bind(&broker.source)
        .bind(&slot)
        .bind(now_ms())
        .execute(&mut **tx)
        .await?;
        let plain = serde_json::to_vec(&value).map_err(ApiError::internal)?;
        sqlx::query("INSERT INTO credential_values (credential, sealed, created_ms) VALUES ($1, $2, $3)")
            .bind(&id)
            .bind(broker.vault.seal(&id, &plain))
            .bind(now_ms())
            .execute(&mut **tx)
            .await?;
        emit(
            tx,
            project.as_deref(),
            EventKind::CredentialCreated,
            &id,
            json!({"owner": owner, "slot": slot, "shared": project.is_some(), "held": true}),
            &caller.actor(),
        )
        .await?;
        let r = sqlx::query("SELECT * FROM credentials WHERE id = $1")
            .bind(&id)
            .fetch_one(&mut **tx)
            .await?;
        Ok(Reply(StatusCode::CREATED, credential_json(&r)))
    }
    .await;
    p.finish(result).await
}

/// Whether the caller may see a Credential: an operator, its owner, or one who sees the
/// project it is shared with.
async fn may_see(s: &AppState, caller: &Caller, r: &sqlx::any::AnyRow) -> ApiResult<bool> {
    if caller.is_operator() {
        return Ok(true);
    }
    if r.get::<String, _>("owner") == caller.authority {
        return Ok(true);
    }
    match r.get::<Option<String>, _>("project") {
        Some(p) => Ok(caller.require(&s.db, &p, Scope::MachinesRead).await.is_ok()),
        None => Ok(false),
    }
}

async fn list_credentials(
    State(s): State<AppState>,
    caller: Caller,
) -> ApiResult<axum::Json<Value>> {
    let rows = sqlx::query("SELECT * FROM credentials ORDER BY created_ms")
        .fetch_all(&s.db.pool)
        .await?;
    let mut out = vec![];
    for r in &rows {
        if may_see(&s, &caller, r).await? {
            out.push(credential_json(r));
        }
    }
    Ok(axum::Json(json!({ "credentials": out })))
}

async fn show_credential(
    State(s): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
) -> ApiResult<axum::Json<Value>> {
    let r = sqlx::query("SELECT * FROM credentials WHERE id = $1")
        .bind(&id)
        .fetch_optional(&s.db.pool)
        .await?
        .ok_or_else(|| ApiError::not_found("credential"))?;
    if !may_see(&s, &caller, &r).await? {
        return Err(ApiError::not_found("credential"));
    }
    Ok(axum::Json(credential_json(&r)))
}

/// Revokes a Credential (its owner with `credentials:write`, or an operator): the machines
/// using it lose the assignment, effective once each node has applied the next version.
async fn revoke_credential(
    State(s): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let mut tx = s.db.begin().await?;
    let version = bump(&mut tx).await?;
    let r = sqlx::query("SELECT * FROM credentials WHERE id = $1")
        .bind(&id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| ApiError::not_found("credential"))?;
    let operator = caller.is_operator();
    let owner = r.get::<String, _>("owner") == caller.authority;
    if !operator && !(owner && caller.has_scope(Scope::CredentialsWrite)) {
        if owner {
            caller.require_scope(Scope::CredentialsWrite)?;
        }
        return Err(ApiError::not_found("credential"));
    }
    if r.get::<i64, _>("revoked") != 0 {
        return Ok(StatusCode::NO_CONTENT);
    }
    sqlx::query("UPDATE credentials SET revoked = 1 WHERE id = $1")
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    // A machine's token carried by it ends with it.
    if let Some(m) = r.get::<Option<String>, _>("machine") {
        // Its children were made with it: they stop too (deleting goes down the line the same way).
        crate::auth::end_machine_principal(&mut tx, &m, true).await?;
    }
    // A value towa held goes with it: nothing can bring it back.
    sqlx::query("DELETE FROM credential_values WHERE credential = $1")
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    // The bindings go too, so that the machines' fields say what is in effect.
    let rows = sqlx::query(
        "SELECT id, project, egress FROM machines WHERE forgotten = 0 AND egress LIKE $1",
    )
    .bind(format!("%{id}%"))
    .fetch_all(&mut *tx)
    .await?;
    let mut changed = vec![];
    for m in rows {
        let Some(text) = m.get::<Option<String>, _>("egress") else {
            continue;
        };
        let mut fields: Fields = serde_json::from_str(&text).map_err(ApiError::internal)?;
        let slots: Vec<String> = fields
            .credentials
            .iter()
            .filter(|(_, c)| **c == id)
            .map(|(s, _)| s.clone())
            .collect();
        if slots.is_empty() {
            continue;
        }
        fields.credentials.retain(|_, c| *c != id);
        let mid: String = m.get("id");
        sqlx::query("UPDATE machines SET egress = $1, updated_ms = $2 WHERE id = $3")
            .bind(serde_json::to_string(&fields).expect("JSON"))
            .bind(now_ms())
            .bind(&mid)
            .execute(&mut *tx)
            .await?;
        changed.push((mid, m.get::<String, _>("project"), slots));
    }
    emit(
        &mut tx,
        r.get::<Option<String>, _>("project").as_deref(),
        EventKind::CredentialRevoked,
        &id,
        json!({"machines": changed.iter().map(|c| &c.0).collect::<Vec<_>>(), "version": version}),
        &caller.actor(),
    )
    .await?;
    for (mid, project, slots) in &changed {
        emit(
            &mut tx,
            Some(project),
            EventKind::MachineEgressChanged,
            mid,
            json!({"unbound": slots, "credential": id, "reason": EventKind::CredentialRevoked, "version": version}),
            &caller.actor(),
        )
        .await?;
    }
    tx.commit().await?;
    s.db.events.notify_waiters();
    Ok(StatusCode::NO_CONTENT)
}

// ---- a machine's egress ----

/// The egress field asked for (`egress` in a machine's creation, or the body of a change):
/// the profile defaults to the project's.
pub(crate) async fn fields_from(
    tx: &mut Tx<'_>,
    project: &str,
    v: Option<&Value>,
) -> ApiResult<Fields> {
    let mut fields: Fields = match v {
        None | Some(Value::Null) => Fields::default(),
        Some(v) => {
            let mut v = v.clone();
            if v.get("profile").is_none()
                && let Some(o) = v.as_object_mut()
            {
                o.insert("profile".into(), json!(""));
            }
            serde_json::from_value(v).map_err(|e| ApiError::invalid("egress", e.to_string()))?
        }
    };
    if fields.profile.is_empty() {
        let default: Option<String> =
            sqlx::query("SELECT default_profile FROM projects WHERE id = $1")
                .bind(project)
                .fetch_one(&mut **tx)
                .await?
                .get(0);
        fields.profile = default.ok_or_else(|| {
            ApiError::invalid(
                "egress.profile",
                "no profile, and the project has no default",
            )
        })?;
    }
    Ok(fields)
}

/// The binding rules of ADR 5, before kanata's validation: references that exist, Credentials
/// the machine may use for their own slot, and their rulesets in the machine.
/// A machine's token goes to that machine only (ADR 6).
pub(crate) fn check_machine_tokens(w: &World, id: &str, f: &Fields) -> ApiResult<()> {
    for cid in f.credentials.values() {
        if let Some(own) = w.credentials.get(cid).and_then(|c| c.machine.as_ref())
            && own != id
        {
            return Err(ApiError::invalid(
                "egress.credentials",
                format!("{cid} is another machine's token"),
            ));
        }
    }
    Ok(())
}

pub(crate) fn check_fields(w: &World, m: &Machine) -> ApiResult<()> {
    let f = &m.fields;
    let profile = w
        .of(ResourceKind::Profiles)
        .get(&f.profile)
        .ok_or_else(|| ApiError::invalid("egress.profile", "no such egress profile"))?;
    let mut seen = HashSet::new();
    for r in &f.rulesets {
        if !w.of(ResourceKind::Rulesets).contains_key(r) {
            return Err(ApiError::invalid(
                "egress.rulesets",
                format!("no egress ruleset {r}"),
            ));
        }
        if !seen.insert(r.as_str()) {
            return Err(ApiError::invalid("egress.rulesets", format!("{r} twice")));
        }
    }
    let in_machine: HashSet<&str> = profile["rulesets"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .chain(f.rulesets.iter().map(String::as_str))
        .collect();
    for (slot, cid) in &f.credentials {
        // Not told apart from a Credential the machine may not use.
        let unusable = || {
            ApiError::invalid(
                "egress.credentials",
                format!(
                    "{cid}: no such Credential that this machine's egress principal or project may use"
                ),
            )
        };
        let c = w.credentials.get(cid).ok_or_else(unusable)?;
        if !w.usable(c, m) {
            return Err(unusable());
        }
        if c.slot != *slot {
            return Err(ApiError::invalid(
                "egress.credentials",
                format!("{cid} is for the slot {}, not {slot}", c.slot),
            ));
        }
        let ruleset = slot.split_once('.').map_or("", |(r, _)| r);
        if !in_machine.contains(ruleset) {
            return Err(ApiError::invalid(
                "egress.credentials",
                format!(
                    "{slot}: the ruleset {ruleset} is neither in the profile nor in the machine's rulesets"
                ),
            ));
        }
    }
    Ok(())
}

async fn show_machine_egress(
    State(s): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
) -> ApiResult<axum::Json<Value>> {
    let r = owned(&s, &caller, Table::Machines, &id, Scope::MachinesRead).await?;
    let mut conn = s.db.pool.acquire().await?;
    let version = crate::egress::version(&mut conn).await?;
    let w = World::load(&mut conn).await?;
    drop(conn);
    let assembled = w.assemble(Some(&r.get::<String, _>("node")));
    let effective = assembled.machines.get(&id).map(|m| {
        json!({
            "profile": m.profile,
            "rulesets": m.rulesets.iter().map(|r| json!({"name": r.name,
                "expires_ms": (r.expires_unix_ms != 0).then_some(r.expires_unix_ms)})).collect::<Vec<_>>(),
            "secrets": m.secrets.iter().collect::<BTreeMap<_, _>>(),
        })
    });
    let grants =
        sqlx::query("SELECT * FROM grants WHERE machine = $1 AND revoked = 0 ORDER BY created_ms")
            .bind(&id)
            .fetch_all(&s.db.pool)
            .await?;
    Ok(axum::Json(json!({
        "network": r.get::<String, _>("network"),
        "egress": r.get::<Option<String>, _>("egress").and_then(|e| serde_json::from_str::<Value>(&e).ok()),
        "grants": grants.iter().map(grant_json).collect::<Vec<_>>(),
        // What the nodes are sent for it (Credentials that may no longer be used left out).
        "effective": effective,
        "version": version,
    })))
}

/// Replaces a machine's egress field. Its generation stays: the field is not part of what the
/// node runs, but of kanata's configuration.
async fn put_machine_egress(
    State(s): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
    axum::Json(body): axum::Json<Value>,
) -> ApiResult<axum::Json<Value>> {
    let r = owned(&s, &caller, Table::Machines, &id, Scope::MachinesWrite).await?;
    if r.get::<String, _>("network") != Network::Egress.as_str() {
        return Err(ApiError::precondition("the machine has no egress network"));
    }
    let project: String = r.get("project");
    let mut tx = s.db.begin().await?;
    let version = bump(&mut tx).await?;
    let fields = fields_from(&mut tx, &project, Some(&body)).await?;
    let old = World::load(&mut tx).await?;
    let mut new = old.clone();
    let Some(m) = new.machines.get_mut(&id) else {
        return Err(ApiError::precondition("the machine is deleted"));
    };
    let before = std::mem::replace(&mut m.fields, fields.clone());
    // A personal Credential is bound by its owner only (ADR 5): another member who may change
    // the machine may not add the egress principal's Credentials for them. Bindings already
    // there may stay.
    for (slot, cid) in &fields.credentials {
        let kept = before.credentials.get(slot) == Some(cid);
        let personal_of_another = new
            .credentials
            .get(cid)
            .is_some_and(|c| c.project.is_none() && c.owner != caller.authority);
        if !kept && personal_of_another {
            return Err(ApiError::invalid(
                "egress.credentials",
                format!("{cid}: a personal Credential is bound by its owner only"),
            ));
        }
    }
    check_fields(&new, &new.machines[&id])?;
    check_machine_tokens(&new, &id, &fields)?;
    validate(&old, &new, &s.egress, false)?;
    sqlx::query("UPDATE machines SET egress = $1, updated_ms = $2 WHERE id = $3")
        .bind(serde_json::to_string(&fields).expect("JSON"))
        .bind(now_ms())
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    emit(
        &mut tx,
        Some(&project),
        EventKind::MachineEgressChanged,
        &id,
        json!({"egress": fields, "version": version}),
        &caller.actor(),
    )
    .await?;
    tx.commit().await?;
    s.db.events.notify_waiters();
    Ok(axum::Json(json!({"egress": fields, "version": version})))
}

// ---- grants ----

fn grant_json(r: &sqlx::any::AnyRow) -> Value {
    json!({
        "id": r.get::<String, _>("id"),
        "machine": r.get::<String, _>("machine"),
        "allow": serde_json::from_str::<Value>(&r.get::<String, _>("allow")).unwrap_or(Value::Null),
        "expires_ms": r.get::<Option<i64>, _>("expires_ms"),
        "revoked": r.get::<i64, _>("revoked") != 0,
        "created_ms": r.get::<i64, _>("created_ms"),
        // In effect on the machine's node: a retry from the machine passes.
        "applied": r.get::<i64, _>("applied") != 0,
        "expired": r.get::<Option<i64>, _>("expires_ms").is_some_and(|t| t <= now_ms()),
    })
}

/// Allow rules of a grant: hosts and ports, nothing that injects or denies, so that adding or
/// removing one only widens or narrows what passes (docs/design/egress-config.md).
fn grant_allow(v: Option<&Value>) -> ApiResult<Value> {
    let rules = v
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
        .ok_or_else(|| ApiError::invalid("allow", "a list of {hosts, ports}"))?;
    for r in rules {
        let o = r
            .as_object()
            .ok_or_else(|| ApiError::invalid("allow", "a list of {hosts, ports}"))?;
        if let Some(k) = o.keys().find(|k| *k != "hosts" && *k != "ports") {
            return Err(ApiError::invalid(
                "allow",
                format!("{k}: a grant has hosts and ports only"),
            ));
        }
        if !o
            .get("hosts")
            .and_then(Value::as_array)
            .is_some_and(|h| !h.is_empty())
        {
            return Err(ApiError::invalid("allow", "each rule needs hosts"));
        }
    }
    Ok(Value::Array(rules.clone()))
}

/// A grant for a machine (a project admin's): allow rules, until `expires_ms` or, without it,
/// until the machine is deleted. The node takes it out at its expiry, towa-api running or not.
async fn create_grant(
    State(s): State<AppState>,
    caller: Caller,
    headers: HeaderMap,
    method: Method,
    OriginalUri(uri): OriginalUri,
    Path(id): Path<String>,
    axum::Json(body): axum::Json<Value>,
) -> ApiResult<Reply> {
    let r = owned(&s, &caller, Table::Machines, &id, Scope::EgressGrant).await?;
    if r.get::<String, _>("network") != Network::Egress.as_str() {
        return Err(ApiError::precondition("the machine has no egress network"));
    }
    let project: String = r.get("project");
    let allow = grant_allow(body.get("allow"))?;
    let expires_ms = match body.get("expires_ms") {
        None | Some(Value::Null) => None,
        Some(v) => Some(v.as_i64().filter(|t| *t > now_ms()).ok_or_else(|| {
            ApiError::invalid("expires_ms", "a time to come, in UNIX milliseconds")
        })?),
    };
    let mut p = match idempotent(&s.db, &caller, &headers, &method, uri.path(), &body).await? {
        Begun::Replay(r) => return Ok(r),
        Begun::Fresh(p) => p,
    };
    let tx = &mut p.tx;
    let egress = s.egress.clone();
    let result: ApiResult<Reply> = async move {
        let version = bump(tx).await?;
        let old = World::load(tx).await?;
        if !old.machines.contains_key(&id) {
            return Err(ApiError::precondition("the machine is deleted"));
        }
        let gid = new_id("grt");
        let mut new = old.clone();
        new.grants.insert(
            gid.clone(),
            Grant {
                machine: id.clone(),
                allow: allow.clone(),
                expires_ms,
            },
        );
        validate(&old, &new, &egress, false)?;
        sqlx::query(
            "INSERT INTO grants (id, machine, project, allow, expires_ms, revoked, created_ms, version, applied, ended) \
             VALUES ($1, $2, $3, $4, $5, 0, $6, $7, 0, $8)",
        )
        .bind(&gid)
        .bind(&id)
        .bind(&project)
        .bind(allow.to_string())
        .bind(expires_ms)
        .bind(now_ms())
        .bind(version)
        .bind(flag(expires_ms.is_none()))
        .execute(&mut **tx)
        .await?;
        emit(
            tx,
            Some(&project),
            EventKind::MachineEgressGranted,
            &id,
            json!({"grant": gid, "allow": allow, "expires_ms": expires_ms, "version": version}),
            &caller.actor(),
        )
        .await?;
        let g = sqlx::query("SELECT * FROM grants WHERE id = $1")
            .bind(&gid)
            .fetch_one(&mut **tx)
            .await?;
        Ok(Reply(StatusCode::CREATED, grant_json(&g)))
    }
    .await;
    p.finish(result).await
}

async fn revoke_grant(
    State(s): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let g = sqlx::query("SELECT machine, project, revoked FROM grants WHERE id = $1")
        .bind(&id)
        .fetch_optional(&s.db.pool)
        .await?
        .ok_or_else(|| ApiError::not_found("grant"))?;
    let (machine, project): (String, String) = (g.get(0), g.get(1));
    caller
        .require(&s.db, &project, Scope::EgressGrant)
        .await
        .map_err(|e| {
            if e.kind == Kind::NotFound {
                ApiError::not_found("grant")
            } else {
                e
            }
        })?;
    let mut tx = s.db.begin().await?;
    let version = bump(&mut tx).await?;
    let n = sqlx::query("UPDATE grants SET revoked = $1 WHERE id = $2 AND revoked = 0")
        .bind(flag(true))
        .bind(&id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    if n > 0 {
        emit(
            &mut tx,
            Some(&project),
            EventKind::MachineEgressGrantRevoked,
            &machine,
            json!({"grant": id, "version": version}),
            &caller.actor(),
        )
        .await?;
    }
    tx.commit().await?;
    s.db.events.notify_waiters();
    Ok(StatusCode::NO_CONTENT)
}
