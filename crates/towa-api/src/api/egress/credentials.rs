//! Credentials: a ref to a value kanata reads, or a value towa-broker holds (ADR 5, ADR 6).

use std::collections::BTreeMap;

use axum::extract::{OriginalUri, Path, State};
use axum::http::{HeaderMap, Method, StatusCode};
use serde_json::{Value, json};
use sqlx::Row;

use crate::api::{AppState, Begun, Reply, field, idempotent, opt_field};
use crate::auth::{Caller, Scope};
use crate::db::now_ms;
use crate::egress::{Fields, ResourceKind, World, bump};
use crate::error::{ApiError, ApiResult, Kind};
use crate::events::{EventKind, emit};
use crate::ids::new_id;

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
pub(super) async fn create_credential(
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
pub(super) async fn create_held_credential(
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
pub(super) async fn may_see(
    s: &AppState,
    caller: &Caller,
    r: &sqlx::any::AnyRow,
) -> ApiResult<bool> {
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

pub(super) async fn list_credentials(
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

pub(super) async fn show_credential(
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
pub(super) async fn revoke_credential(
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
