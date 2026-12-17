//! Grants: allow rules for a machine, for a while or for its life.

use crate::api::Idem;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::Row;

use crate::api::access::{Table, owned};
use crate::api::{AppState, Begun, Reply};
use crate::auth::{Caller, Scope};
use crate::db::{flag, now_ms};
use crate::egress::{Grant, Network, World, bump, validate};
use crate::error::{ApiError, ApiResult};
use crate::events::{EventKind, emit};
use crate::ids::new_id;

pub(super) fn grant_json(r: &sqlx::any::AnyRow) -> Value {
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

/// A grant's expiry as asked for: a time to come, no later than the operator's bound
/// (`max_grant_secs`) from now if there is one; none (until the machine's deletion) only
/// without a bound. Refused, not shortened: the approver decided on the time asked for.
fn grant_expiry(body: &Value, max_secs: Option<u64>) -> ApiResult<Option<i64>> {
    let now = now_ms();
    let expires_ms = match body.get("expires_ms") {
        None | Some(Value::Null) => None,
        Some(v) => Some(v.as_i64().filter(|t| *t > now).ok_or_else(|| {
            ApiError::invalid("expires_ms", "a time to come, in UNIX milliseconds")
        })?),
    };
    let Some(max) = max_secs else {
        return Ok(expires_ms);
    };
    let latest = now.saturating_add(i64::try_from(max).unwrap_or(i64::MAX).saturating_mul(1000));
    match expires_ms {
        Some(t) if t <= latest => Ok(Some(t)),
        _ => Err(ApiError::invalid(
            "expires_ms",
            format!(
                "a grant lasts at most {max} seconds here: an expiry no later than that is required"
            ),
        )),
    }
}

/// A grant for a machine (a project admin's): allow rules, until `expires_ms` or, without it
/// (allowed only when the operator set no `max_grant_secs`), until the machine is deleted.
/// The node takes it out at its expiry, towa-api running or not.
pub(super) async fn create_grant(
    State(s): State<AppState>,
    caller: Caller,
    idem: Idem,
    Path(id): Path<String>,
    axum::Json(body): axum::Json<Value>,
) -> ApiResult<Reply> {
    let r = owned(&s, &caller, Table::Machines, &id, Scope::EgressGrant).await?;
    if r.get::<String, _>("network") != Network::Egress.as_str() {
        return Err(ApiError::precondition("the machine has no egress network"));
    }
    let project: String = r.get("project");
    let allow = grant_allow(body.get("allow"))?;
    let expires_ms = grant_expiry(&body, s.max_grant_secs)?;
    let mut p = match idem.begin(&s.db, &caller, &body).await? {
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
        validate(&old, &new, &egress, false).await?;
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

pub(super) async fn revoke_grant(
    State(s): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    // The scope first: a token without it learns nothing of which IDs exist.
    caller.require_scope(Scope::EgressGrant)?;
    let g = sqlx::query("SELECT machine, project, revoked FROM grants WHERE id = $1")
        .bind(&id)
        .fetch_optional(&s.db.pool)
        .await?
        .ok_or_else(|| ApiError::not_found("grant"))?;
    let (machine, project): (String, String) = (g.get(0), g.get(1));
    caller
        .require(&s.db, &project, Scope::EgressGrant)
        .await
        .map_err(|e| e.or_not_found("grant"))?;
    let mut tx = s.db.begin().await?;
    // The egress version's row first, the order every writer takes; the version goes up only
    // if the grant was in effect.
    super::hold_version(&mut tx).await?;
    let n = sqlx::query(
        "UPDATE grants SET revoked = $1, revoked_ms = $3 WHERE id = $2 AND revoked = 0",
    )
    .bind(flag(true))
    .bind(&id)
    .bind(now_ms())
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if n > 0 {
        let version = bump(&mut tx).await?;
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
    crate::api::done(&s.db, tx).await?;
    Ok(StatusCode::NO_CONTENT)
}
