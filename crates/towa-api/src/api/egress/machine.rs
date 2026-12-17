//! A machine's egress field.

use std::collections::BTreeMap;

use axum::extract::{Path, State};
use serde_json::{Value, json};
use sqlx::Row;

use super::grants::grant_json;
use crate::api::AppState;
use crate::api::access::{Table, owned};
use crate::auth::{Caller, Scope};
use crate::db::now_ms;
use crate::egress::fields::{check_fields, check_machine_tokens, fields_from};
use crate::egress::{Network, World, bump, validate};
use crate::error::{ApiError, ApiResult};
use crate::events::{EventKind, emit};

pub(super) async fn show_machine_egress(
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
        "egress": crate::api::json_col(&r, "egress"),
        "grants": grants.iter().map(grant_json).collect::<Vec<_>>(),
        // What the nodes are sent for it (Credentials that may no longer be used left out).
        "effective": effective,
        "version": version,
    })))
}

/// Replaces a machine's egress field. Its generation stays: the field is not part of what the
/// node runs, but of kanata's configuration.
pub(super) async fn put_machine_egress(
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
    // The tree's list as it stands (World reads it from the machine's row): a change of it
    // waits for this binding, or this for it.
    crate::sharing::lock_root(&mut tx, &id).await?;
    let fields = fields_from(&mut tx, &project, Some(&body)).await?;
    let old = World::load(&mut tx).await?;
    let mut new = old.clone();
    let Some(m) = new.machines.get_mut(&id) else {
        return Err(ApiError::precondition("the machine is deleted"));
    };
    let before = std::mem::replace(&mut m.fields, fields.clone());
    // Outside what the project allows needs egress:grant; what the machine has may stay.
    crate::egress::allowed::check_choice(&mut tx, &caller, &project, &fields, Some(&before))
        .await?;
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
    validate(&old, &new, &s.egress, false).await?;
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
    crate::api::done(&s.db, tx).await?;
    Ok(axum::Json(json!({"egress": fields, "version": version})))
}
