//! Credentials: a ref to a value kanata reads, or a value towa-broker holds (ADR 5, ADR 6).

use crate::api::Idem;
use std::collections::BTreeMap;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::Row;

use super::hold_version;
use crate::api::{AppState, Begun, Reply, field, opt_field};
use crate::auth::{Caller, Scope};
use crate::broker::Broker;
use crate::db::{Tx, now_ms};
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
        "login": login_json(r),
    })
}

/// The Credential's login (stage 2g), when the row was read with it (`WITH_LOGIN`): its app,
/// whether it still refreshes, and when the access token expires.
fn login_json(r: &sqlx::any::AnyRow) -> Value {
    match r.try_get::<Option<String>, _>("login_app").ok().flatten() {
        Some(app) => json!({
            "app": app,
            "state": r.try_get::<Option<String>, _>("login_state").ok().flatten(),
            "expires_ms": r.try_get::<Option<i64>, _>("login_expires_ms").ok().flatten(),
            "error": r.try_get::<Option<String>, _>("login_error").ok().flatten(),
        }),
        None => Value::Null,
    }
}

/// Credentials with their logins' columns.
const WITH_LOGIN: &str = "SELECT c.*, l.app AS login_app, l.state AS login_state, \
     l.access_expires_ms AS login_expires_ms, l.last_error AS login_error \
     FROM credentials c LEFT JOIN credential_logins l ON l.credential = c.id";

/// The longest description a Credential takes.
const MAX_DESCRIPTION: usize = 500;

/// The most Credentials one owner may have in effect (not revoked; a machine's token's aside,
/// which come and go with machines).
pub const MAX_CREDENTIALS_PER_OWNER: i64 = 100;

fn description(body: &Value) -> ApiResult<String> {
    let d = opt_field(body, "description")?.unwrap_or_default();
    if d.len() > MAX_DESCRIPTION {
        return Err(ApiError::invalid(
            "description",
            format!("at most {MAX_DESCRIPTION} bytes"),
        ));
    }
    Ok(d.to_owned())
}

/// `409` if `owner` has `MAX_CREDENTIALS_PER_OWNER` Credentials in effect. In a transaction
/// that holds the egress version (`hold_version`), which every creation takes first: two at
/// once are counted one after the other.
async fn under_cap(tx: &mut Tx<'_>, owner: &str) -> ApiResult<()> {
    let n: i64 = sqlx::query(
        "SELECT COUNT(*) FROM credentials WHERE owner = $1 AND revoked = 0 AND machine IS NULL",
    )
    .bind(owner)
    .fetch_one(&mut **tx)
    .await?
    .get(0);
    if n >= MAX_CREDENTIALS_PER_OWNER {
        return Err(ApiError::precondition(format!(
            "at most {MAX_CREDENTIALS_PER_OWNER} Credentials in effect for one owner: revoke one first"
        ))
        .with("credentials", n));
    }
    Ok(())
}

/// A slot's ruleset and name: `<ruleset>.<slot>`.
fn split_slot(slot: &str) -> ApiResult<(String, String)> {
    let Some((ruleset, slot_name)) = slot.split_once('.') else {
        return Err(ApiError::invalid("slot", "<ruleset>.<slot>"));
    };
    Ok((ruleset.to_owned(), slot_name.to_owned()))
}

/// Registers a Credential for its owner (an operator's in stage 1: a `ref` points at a value
/// kanata can read, so whoever writes it chooses whose secret it is).
pub(super) async fn create_credential(
    State(s): State<AppState>,
    caller: Caller,
    idem: Idem,
    axum::Json(body): axum::Json<Value>,
) -> ApiResult<Reply> {
    if body.get("value").is_some() || body.get("fields").is_some() {
        return create_held_credential(s, caller, idem, body).await;
    }
    caller.require_operator()?;
    let owner_ref = field(&body, "owner")?.to_owned();
    let project_ref = opt_field(&body, "project")?.map(str::to_owned);
    let description = description(&body)?;
    let source = field(&body, "source")?.to_owned();
    if s.broker.as_ref().is_some_and(|b| b.source == source) {
        return Err(ApiError::invalid(
            "source",
            "a Credential of towa-broker's source is made with its value, not a ref",
        ));
    }
    let reference = field(&body, "ref")?.to_owned();
    let slot = field(&body, "slot")?.to_owned();
    let (ruleset, slot_name) = split_slot(&slot)?;
    let mut p = match idem.begin(&s.db, &caller, &body).await? {
        Begun::Replay(r) => return Ok(r),
        Begun::Fresh(p) => p,
    };
    let tx = &mut p.tx;
    let result: ApiResult<Reply> = async move {
        // Not in any assembly yet, but queued with the writers that delete what it names (and
        // with the other creations, for the count below).
        hold_version(tx).await?;
        let owner: String = sqlx::query("SELECT id FROM principals WHERE id = $1 OR name = $1")
            .bind(&owner_ref)
            .fetch_optional(&mut **tx)
            .await?
            .ok_or_else(|| ApiError::invalid("owner", "no such principal"))?
            .get(0);
        under_cap(tx, &owner).await?;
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
    // A new Credential is in no assembly until a machine's egress names it (which bumps):
    // nothing a node is told changes.
    p.finish_appended(result).await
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
    idem: Idem,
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
    let c = Held {
        owner: held_owner(&s, &caller, &body).await?,
        project: shared_with(&s, &caller, &body).await?,
        description: description(&body)?,
        slot: field(&body, "slot")?.to_owned(),
    };
    let (ruleset, slot_name) = split_slot(&c.slot)?;
    // What is kept for a replay: the request without the value.
    let mut keyed = body.clone();
    for f in ["value", "fields"] {
        if let Some(v) = keyed.get_mut(f) {
            *v = json!(broker.vault.fingerprint(v.to_string().as_bytes()));
        }
    }
    let mut p = match idem.begin(&s.db, &caller, &keyed).await? {
        Begun::Replay(r) => return Ok(r),
        Begun::Fresh(p) => p,
    };
    let tx = &mut p.tx;
    let result: ApiResult<Reply> = async move {
        // As in `create_credential`: queued, and counted.
        hold_version(tx).await?;
        under_cap(tx, &c.owner).await?;
        let w = World::load(tx).await?;
        check_broker_source(&w, &broker)?;
        let Some(slot_body) = w
            .of(ResourceKind::Rulesets)
            .get(&ruleset)
            .and_then(|r| r["slots"].get(&slot_name))
        else {
            return Err(ApiError::invalid(
                "slot",
                "no such slot in the egress rulesets",
            ));
        };
        let value = held_value(&body, slot_body)?;
        let id = new_id("crd");
        insert_held(tx, &broker, &id, &c, &value).await?;
        emit(
            tx,
            c.project.as_deref(),
            EventKind::CredentialCreated,
            &id,
            json!({"owner": c.owner, "slot": c.slot, "shared": c.project.is_some(), "held": true}),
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
    // A new Credential is in no assembly until a machine's egress names it (which bumps):
    // nothing a node is told changes.
    p.finish_appended(result).await
}

/// A Credential with a value, as asked for.
struct Held {
    owner: String,
    project: Option<String>,
    description: String,
    slot: String,
}

/// The owner of a value sent: the caller, unless an operator names another.
async fn held_owner(s: &AppState, caller: &Caller, body: &Value) -> ApiResult<String> {
    Ok(match opt_field(body, "owner")? {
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
    })
}

/// The project a value is shared with, if any: its admin's to share.
async fn shared_with(s: &AppState, caller: &Caller, body: &Value) -> ApiResult<Option<String>> {
    Ok(match opt_field(body, "project")? {
        None => None,
        // The scope before the lookup: no one learns which names exist.
        Some(p) => Some(crate::api::project(&s.db, caller, p, Scope::ProjectsAdmin).await?),
    })
}

/// towa-broker's source must be registered as a source of its type.
fn check_broker_source(w: &World, broker: &Broker) -> ApiResult<()> {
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
    Ok(())
}

/// The Credential (its `ref` its own ID) and its value, sealed.
async fn insert_held(
    tx: &mut Tx<'_>,
    broker: &Broker,
    id: &str,
    c: &Held,
    value: &BTreeMap<String, String>,
) -> ApiResult<()> {
    sqlx::query(
        "INSERT INTO credentials (id, owner, project, description, source, ref, slot, revoked, created_ms) \
         VALUES ($1, $2, $3, $4, $5, $1, $6, 0, $7)",
    )
    .bind(id)
    .bind(&c.owner)
    .bind(c.project.as_deref())
    .bind(&c.description)
    .bind(&broker.source)
    .bind(&c.slot)
    .bind(now_ms())
    .execute(&mut **tx)
    .await?;
    let plain = serde_json::to_vec(value).map_err(ApiError::internal)?;
    sqlx::query(
        "INSERT INTO credential_values (credential, sealed, created_ms) VALUES ($1, $2, $3)",
    )
    .bind(id)
    .bind(broker.vault.seal(id, &plain))
    .bind(now_ms())
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Whether the caller may see a Credential: an operator, its owner (a token with
/// credentials:read, or write, that reaches its project, if any), or one who sees the project it is
/// shared with. What `list_credentials` picks in SQL.
pub(super) async fn may_see(
    s: &AppState,
    caller: &Caller,
    r: &sqlx::any::AnyRow,
) -> ApiResult<bool> {
    if caller.is_operator() {
        return Ok(true);
    }
    let project = r.get::<Option<String>, _>("project");
    if caller.owns(
        &r.get::<String, _>("owner"),
        project.as_deref(),
        Scope::CredentialsRead,
    ) {
        return Ok(true);
    }
    match project {
        Some(p) => Ok(caller.require(&s.db, &p, Scope::MachinesRead).await.is_ok()),
        None => Ok(false),
    }
}

/// The Credentials the caller may see (`may_see`), picked by the database: an operator's are
/// all of them; anyone else's, their authority's own and those of the projects they see.
pub(super) async fn list_credentials(
    State(s): State<AppState>,
    caller: Caller,
) -> ApiResult<axum::Json<Value>> {
    let rows = if caller.is_operator() {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "{WITH_LOGIN} ORDER BY c.created_ms"
        )))
        .fetch_all(&s.db.pool)
        .await?
    } else {
        let mut binds: Vec<String> = vec![];
        let mut mark = |v: &str| {
            binds.push(v.to_owned());
            format!("${}", binds.len())
        };
        let mut any: Vec<String> = vec![];
        if caller.has_scope(Scope::CredentialsRead) {
            let owner = mark(&caller.authority);
            any.push(match &caller.projects {
                None => format!("c.owner = {owner}"),
                Some(ps) if ps.is_empty() => format!("(c.owner = {owner} AND c.project IS NULL)"),
                Some(ps) => {
                    let ps: Vec<String> = ps.iter().map(|p| mark(p)).collect();
                    format!(
                        "(c.owner = {owner} AND (c.project IS NULL OR c.project IN ({})))",
                        ps.join(", ")
                    )
                }
            });
        }
        if caller.has_scope(Scope::MachinesRead) {
            let ps: Vec<String> = caller
                .visible_projects(&s.db)
                .await?
                .iter()
                .map(|p| mark(p))
                .collect();
            if !ps.is_empty() {
                any.push(format!("c.project IN ({})", ps.join(", ")));
            }
        }
        if any.is_empty() {
            return Ok(axum::Json(json!({ "credentials": [] })));
        }
        // Only the fixed fragments above, with placeholders for every value.
        let sql = format!(
            "{WITH_LOGIN} WHERE {} ORDER BY c.created_ms",
            any.join(" OR ")
        );
        let mut q = sqlx::query(sqlx::AssertSqlSafe(sql));
        for b in &binds {
            q = q.bind(b);
        }
        q.fetch_all(&s.db.pool).await?
    };
    let out: Vec<Value> = rows.iter().map(credential_json).collect();
    Ok(axum::Json(json!({ "credentials": out })))
}

pub(super) async fn show_credential(
    State(s): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
) -> ApiResult<axum::Json<Value>> {
    let r = sqlx::query(sqlx::AssertSqlSafe(format!("{WITH_LOGIN} WHERE c.id = $1")))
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
    let project = r.get::<Option<String>, _>("project");
    let owner = r.get::<String, _>("owner");
    if !caller.is_operator() && !caller.owns(&owner, project.as_deref(), Scope::CredentialsWrite) {
        if owner == caller.authority && caller.reaches(project.as_deref()) {
            caller.require_scope(Scope::CredentialsWrite)?;
        }
        return Err(ApiError::not_found("credential"));
    }
    if r.get::<i64, _>("revoked") != 0 {
        return Ok(StatusCode::NO_CONTENT);
    }
    // A machine's token: the machine's row before the Credential's, the order in which
    // deleting the machine takes them (machines::end_own_token); the other order deadlocks.
    if let Some(m) = r.get::<Option<String>, _>("machine") {
        sqlx::query("UPDATE machines SET desired = desired WHERE id = $1")
            .bind(&m)
            .execute(&mut *tx)
            .await?;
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
    // A login's tokens and a value towa held go with it: nothing can bring them back. The
    // login's row before the value's, the order a refresh takes them in.
    sqlx::query("DELETE FROM credential_logins WHERE credential = $1")
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM credential_values WHERE credential = $1")
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    // The bindings go too, so that the machines' fields say what is in effect.
    let changed = unbind(&mut tx, &id).await?;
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
    crate::api::done(&s.db, tx).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Takes the Credential out of the machines bound to it: each one's ID, project and the slots
/// it was bound to.
async fn unbind(tx: &mut Tx<'_>, id: &str) -> ApiResult<Vec<(String, String, Vec<String>)>> {
    let rows = sqlx::query(
        "SELECT id, project, egress FROM machines WHERE forgotten = 0 AND egress LIKE $1",
    )
    .bind(format!("%{id}%"))
    .fetch_all(&mut **tx)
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
            .filter(|(_, c)| *c == id)
            .map(|(s, _)| s.clone())
            .collect();
        if slots.is_empty() {
            continue;
        }
        fields.credentials.retain(|_, c| c != id);
        let mid: String = m.get("id");
        sqlx::query("UPDATE machines SET egress = $1, updated_ms = $2 WHERE id = $3")
            .bind(serde_json::to_string(&fields).expect("JSON"))
            .bind(now_ms())
            .bind(&mid)
            .execute(&mut **tx)
            .await?;
        changed.push((mid, m.get::<String, _>("project"), slots));
    }
    Ok(changed)
}
