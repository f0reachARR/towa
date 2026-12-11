//! A root machine's list of who else may operate its tree (docs/design/sharing.md).

use axum::extract::{Path, State};
use serde_json::{Value, json};
use sqlx::Row;

use super::machine_json;
use crate::api::AppState;
use crate::api::images::{Table, owned};
use crate::auth::{Caller, Scope};
use crate::db::{Tx, now_ms};
use crate::egress::Fields;
use crate::error::{ApiError, ApiResult};
use crate::events::{EventKind, emit};
use crate::sharing::{FIELD, lock_root, resolve, to_text};

/// The machines of a tree: the root `$1` and its descendants, as a subquery.
const TREE: &str = "WITH RECURSIVE d(id) AS (SELECT CAST($1 AS TEXT) UNION SELECT m.id FROM machines m JOIN d ON m.parent = d.id) SELECT id FROM d";

/// Replaces a root machine's list, for its whole tree. Its egress principal's (an operator's
/// too); never through a machine's token (nor is the route one of a machine's token's). A
/// list that shares the tree is refused while a machine of it binds a personal Credential:
/// they are named, and stay bound. A shared tree is never made personal again.
pub(super) async fn put_shared_with(
    State(s): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
    axum::Json(body): axum::Json<Value>,
) -> ApiResult<axum::Json<Value>> {
    if caller.machine.is_some() {
        return Err(ApiError::denied(
            "a machine's token does not change who may operate machines",
        ));
    }
    let r = owned(&s, &caller, Table::Machines, &id, Scope::MachinesWrite).await?;
    let principal: String = r.get("egress_principal");
    if caller.authority != principal && !caller.is_operator() {
        return Err(ApiError::denied(
            "only the machine's egress principal (or an operator) changes who may operate it",
        ));
    }
    if r.get::<Option<String>, _>("parent").is_some() {
        return Err(ApiError::invalid(
            FIELD,
            "a machine made by a machine follows its root's list: change it there",
        ));
    }
    let asked = crate::sharing::asked(&body)?
        .ok_or_else(|| ApiError::invalid(FIELD, "the whole list (empty: personal)"))?;
    let project: String = r.get("project");
    let mut tx = s.db.begin().await?;
    // The egress version first: what kanata is given depends on the list (a personal
    // Credential of a shared tree is not), and every binding takes it first too.
    let version = crate::egress::bump(&mut tx).await?;
    let (_, before) = lock_root(&mut tx, &id).await?;
    let list = resolve(&mut tx, &project, &principal, &asked).await?;
    if list == before {
        // Nothing changes: no new egress version, no event (the transaction is dropped).
        return Ok(axum::Json(machine_json(&r)));
    }
    if !before.is_empty() && list.is_empty() {
        // Whoever was in it may have left something behind in the tree (an open session, a
        // process) that a personal Credential would serve.
        return Err(ApiError::precondition(
            "a tree once shared stays shared: make a new personal machine instead",
        ));
    }
    if !list.is_empty() {
        let bound = personal_bindings(&mut tx, &id).await?;
        if !bound.is_empty() {
            return Err(ApiError::precondition(
                "a machine of the tree binds a personal Credential: take it out first",
            )
            .with("bound", bound));
        }
    }
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE machines SET shared_with = $2, updated_ms = $3 WHERE id IN ({TREE})"
    )))
    .bind(&id)
    .bind(to_text(&list))
    .bind(now_ms())
    .execute(&mut *tx)
    .await?;
    // Every machine of the tree: who may operate each changed.
    let tree: Vec<String> = sqlx::query(sqlx::AssertSqlSafe(TREE))
        .bind(&id)
        .fetch_all(&mut *tx)
        .await?
        .iter()
        .map(|t| t.get(0))
        .collect();
    for machine in &tree {
        emit(
            &mut tx,
            Some(&project),
            EventKind::MachineSharedWithChanged,
            machine,
            json!({FIELD: list, "version": version, "root": id}),
            &caller.actor(),
        )
        .await?;
    }
    let m = sqlx::query("SELECT * FROM machines WHERE id = $1")
        .bind(&id)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    s.db.events.notify_waiters();
    Ok(axum::Json(machine_json(&m)))
}

/// The personal Credentials the tree's machines (not yet forgotten) bind: machine, slot and
/// Credential of each.
async fn personal_bindings(tx: &mut Tx<'_>, root: &str) -> ApiResult<Vec<Value>> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT id, egress FROM machines WHERE id IN ({TREE}) AND forgotten = 0 AND egress IS NOT NULL ORDER BY created_ms"
    )))
    .bind(root)
    .fetch_all(&mut **tx)
    .await?;
    let mut out = vec![];
    for r in rows {
        let machine: String = r.get(0);
        let fields: Fields =
            serde_json::from_str(&r.get::<String, _>(1)).map_err(ApiError::internal)?;
        for (slot, cid) in &fields.credentials {
            let personal = sqlx::query(
                "SELECT 1 FROM credentials WHERE id = $1 AND project IS NULL AND machine IS NULL",
            )
            .bind(cid)
            .fetch_optional(&mut **tx)
            .await?
            .is_some();
            if personal {
                out.push(json!({"machine": machine, "slot": slot, "credential": cid}));
            }
        }
    }
    Ok(out)
}
