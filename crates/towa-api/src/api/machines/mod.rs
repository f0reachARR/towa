//! Machines: a desired state and a generation (ADR 3). The control loop
//! brings the node to it; what the node reports is kept as a cache.

use axum::Router;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post, put};
use serde_json::{Value, json};
use sqlx::Row;
use sqlx::any::AnyRow;

use super::access::{Table, deletable, hold_operated, owned};
use super::{AppState, Reply, opt_field, project};
use crate::auth::{Caller, Scope};
use crate::db::{Tx, now_ms};
use crate::error::{ApiError, ApiResult, Kind};
use crate::events::{EventKind, emit};
use crate::states::{Desired, RestorePolicy};

mod create;
mod share;
mod spawn;

use create::create;

pub(crate) use spawn::{MAX_DEPTH, descends};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/v1/projects/{project}/machines", post(create).get(list))
        .route("/v1/machines/{id}", get(show).patch(change).delete(delete))
        .route("/v1/machines/{id}/shared-with", put(share::put_shared_with))
}

pub(crate) fn machine_json(r: &sqlx::any::AnyRow) -> Value {
    json!({
        "id": r.get::<String, _>("id"),
        "project": r.get::<String, _>("project"),
        "name": r.get::<Option<String>, _>("name"),
        // Null: made before towa-api decided one, or on a node that takes none; the node makes
        // one from the id then (towa_node_proto::hostname_from).
        "hostname": r.get::<Option<String>, _>("hostname"),
        "template": r.get::<String, _>("template"),
        "image": r.get::<String, _>("image"),
        "runtime_class": r.get::<String, _>("runtime_class"),
        "network": r.get::<String, _>("network"),
        // profile, added rulesets and Credentials by slot (GET .../egress has what is in
        // effect).
        "egress": r.get::<Option<String>, _>("egress").and_then(|e| serde_json::from_str::<Value>(&e).ok()),
        "resources": {
            "vcpus": r.get::<i64, _>("vcpus"),
            "memory_bytes": r.get::<i64, _>("memory_bytes"),
            "disk_bytes": r.get::<i64, _>("disk_bytes"),
        },
        "node": r.get::<String, _>("node"),
        "desired_state": r.get::<String, _>("desired"),
        "generation": r.get::<i64, _>("generation"),
        "egress_principal": r.get::<String, _>("egress_principal"),
        // Who else may operate it: its tree's root's list (crate::sharing). Empty: personal.
        "shared_with": crate::sharing::json(&r.get::<String, _>("shared_with")),
        "observed": {
            "phase": r.get::<String, _>("phase"),
            "generation": r.get::<i64, _>("observed_generation"),
            "error": r.get::<Option<String>, _>("error").and_then(|e| serde_json::from_str::<Value>(&e).ok()),
        },
        // Why the latest declaration has not reached the node yet (it is
        // sent again), or why the node refused it (it is not).
        "declaration_error": r.get::<Option<String>, _>("declaration_error").and_then(|e| serde_json::from_str::<Value>(&e).ok()),
        "restore_policy": r.get::<String, _>("restore_policy"),
        // Suspended when idle this long with no lease (null: never).
        "idle_suspend_secs": r.get::<Option<i64>, _>("idle_suspend_ms").map(|ms| ms / 1000),
        // The node's last restore of it: from its image, or afresh (cold_boot).
        "last_restore": r.get::<Option<String>, _>("last_restore").and_then(|e| serde_json::from_str::<Value>(&e).ok()),
        // The machine that made it with its own token (ADR 6), and what it may make itself.
        "parent": r.get::<Option<String>, _>("parent"),
        "spawn": r.get::<Option<String>, _>("spawn").and_then(|e| serde_json::from_str::<Value>(&e).ok()),
        "forgotten": r.get::<i64, _>("forgotten") != 0,
        "created_ms": r.get::<i64, _>("created_ms"),
        "updated_ms": r.get::<i64, _>("updated_ms"),
    })
}

fn desired(v: &str) -> ApiResult<Desired> {
    Desired::parse(v).ok_or_else(|| ApiError::invalid("desired_state", Desired::choices()))
}

fn restore_policy(body: &Value) -> ApiResult<Option<RestorePolicy>> {
    opt_field(body, "restore_policy")?
        .map(|v| {
            RestorePolicy::parse(v)
                .ok_or_else(|| ApiError::invalid("restore_policy", RestorePolicy::choices()))
        })
        .transpose()
}

/// `idle_suspend_secs`: absent (None), null to turn it off (Some(None)), or at least a minute.
fn idle_suspend(body: &Value) -> ApiResult<Option<Option<i64>>> {
    match body.get("idle_suspend_secs") {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(v) => match v.as_i64() {
            Some(n) if (60..=30 * 86_400).contains(&n) => Ok(Some(Some(n * 1000))),
            _ => Err(ApiError::invalid(
                "idle_suspend_secs",
                "null, or a whole number of seconds from 60 to 30 days",
            )),
        },
    }
}

/// Whether the node's runtime class reports `suspend`.
pub(crate) fn class_suspends(hello: &Value, class: &str) -> bool {
    hello["runtime_classes"].as_array().is_some_and(|a| {
        a.iter().any(|c| {
            c["name"] == class
                && c["capabilities"].as_array().is_some_and(|caps| {
                    caps.iter()
                        .any(|x| x == towa_node_proto::capability::CLASS_SUSPEND)
                })
        })
    })
}

async fn list(
    State(s): State<AppState>,
    caller: Caller,
    Path(p): Path<String>,
) -> ApiResult<axum::Json<Value>> {
    let project = project(&s.db, &caller, &p, Scope::MachinesRead).await?;
    let rows = match &caller.machine {
        None => {
            sqlx::query(
                "SELECT * FROM machines WHERE project = $1 AND forgotten = 0 ORDER BY created_ms",
            )
            .bind(&project)
            .fetch_all(&s.db.pool)
            .await?
        }
        // A machine's token sees the machines it made and theirs.
        Some(me) => {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "SELECT * FROM machines WHERE project = $1 AND forgotten = 0 AND id IN ({}) ORDER BY created_ms",
                crate::tree::below("$2")
            )))
            .bind(&project)
            .bind(me)
            .fetch_all(&s.db.pool)
            .await?
        }
    };
    let out: Vec<Value> = rows.iter().map(machine_json).collect();
    Ok(axum::Json(json!({"machines": out})))
}

async fn show(
    State(s): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
) -> ApiResult<axum::Json<Value>> {
    let r = owned(&s, &caller, Table::Machines, &id, Scope::MachinesRead).await?;
    Ok(axum::Json(machine_json(&r)))
}

/// What a PATCH changes; absent fields stay.
#[derive(Default)]
struct Change {
    desired: Option<Desired>,
    restore_policy: Option<RestorePolicy>,
    /// Some(None) turns it off.
    idle_suspend_ms: Option<Option<i64>>,
    /// `DELETE /v1/machines/{id}` (and the children that go with what it deletes): a project
    /// admin's too, whoever operates the machine.
    by_delete: bool,
}

impl Change {
    /// The machine, if the caller may make this change: a DELETE is a project admin's too,
    /// whoever operates it (docs/design/sharing.md). A PATCH to deleted, which may change more,
    /// follows the list.
    async fn target(&self, s: &AppState, caller: &Caller, id: &str) -> ApiResult<AnyRow> {
        if self.by_delete {
            deletable(s, caller, id).await
        } else {
            owned(s, caller, Table::Machines, id, Scope::MachinesWrite).await
        }
    }
}

/// A new desired state or restore policy: the generation goes up by one (both are part of the
/// node's declaration), unless nothing changes. `If-Match: <generation>` makes the change
/// conditional. `idle_suspend_secs` is towa-api's own and changes no generation.
async fn apply(
    s: &AppState,
    caller: &Caller,
    headers: &HeaderMap,
    id: &str,
    change: Change,
) -> ApiResult<Value> {
    let r = change.target(s, caller, id).await?;
    let project: String = r.get("project");
    let if_match = if_match(headers)?;
    let mut tx = s.db.begin().await?;
    let Some(cur) = hold(&mut tx, caller, id, &change).await? else {
        // Deleted again: as it is, nothing changed.
        return Ok(machine_json(&r));
    };
    let (cur_desired, generation, cur_policy) = (cur.desired, cur.generation, cur.policy);
    if let Some(g) = if_match
        && g != generation
    {
        return Err(ApiError::new(
            StatusCode::PRECONDITION_FAILED,
            Kind::GenerationMismatch,
            "the machine changed since",
        )
        .with("generation", generation));
    }
    let want = change.desired.or(cur_desired).unwrap_or(Desired::Running);
    let policy = change.restore_policy.unwrap_or(cur_policy);
    let wants_suspend = (want == Desired::Suspended && cur_desired != Some(want))
        || matches!(change.idle_suspend_ms, Some(Some(_)));
    if wants_suspend && !class_suspends(&cur.hello, &cur.class) {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            Kind::Unsupported,
            format!("{} cannot suspend", cur.class),
        ));
    }
    let now = now_ms();
    if cur_desired != Some(want) || policy != cur_policy {
        let changed = sqlx::query(
            "UPDATE machines SET desired = $1, restore_policy = $2, generation = generation + 1, updated_ms = $3, \
             active_ms = CASE WHEN $1 = $6 THEN $3 ELSE active_ms END WHERE id = $4 AND generation = $5 AND committing = 0",
        )
        .bind(want.as_str())
        .bind(policy.as_str())
        .bind(now)
        .bind(id)
        .bind(generation)
        .bind(Desired::Running.as_str())
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if changed == 0 {
            return Err(not_changed(&mut tx, id).await?);
        }
        if want == Desired::Deleted {
            end_own_token(&mut tx, id).await?;
        }
        emit(
            &mut tx,
            Some(&project),
            EventKind::MachineDesired,
            id,
            json!({"desired_state": want, "restore_policy": policy, "generation": generation + 1}),
            &caller.actor(),
        )
        .await?;
    }
    if let Some(idle) = change.idle_suspend_ms {
        // Counted from now: turning it on does not suspend a machine at once.
        sqlx::query(
            "UPDATE machines SET idle_suspend_ms = $1, active_ms = $2, updated_ms = $2 WHERE id = $3",
        )
        .bind(idle)
        .bind(now)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    }
    let m = sqlx::query("SELECT * FROM machines WHERE id = $1")
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    s.db.events.notify_waiters();
    Ok(machine_json(&m))
}

/// The machine as a change finds it, its row locked.
struct Current {
    desired: Option<Desired>,
    generation: i64,
    policy: RestorePolicy,
    class: String,
    hello: Value,
}

/// The machine's row locked for `change`, after the egress version if deleting it revokes its
/// Credentials (which changes what is assembled; the order every writer takes), and the list
/// read again: it may have changed since `Change::target`. None: deleted already, and `change`
/// is a DELETE, which then changes nothing; a PATCH of a deleted machine is refused.
async fn hold(
    tx: &mut Tx<'_>,
    caller: &Caller,
    id: &str,
    change: &Change,
) -> ApiResult<Option<Current>> {
    if change.desired == Some(Desired::Deleted) && holds_credentials(tx, id).await? {
        crate::egress::bump(tx).await?;
    }
    hold_operated(tx, caller, id, change.by_delete).await?;
    let cur = sqlx::query(
        "SELECT m.desired, m.generation, m.restore_policy, m.runtime_class, n.hello, m.forgotten \
         FROM machines m JOIN nodes n ON n.id = m.node WHERE m.id = $1",
    )
    .bind(id)
    .fetch_one(&mut **tx)
    .await?;
    let desired = Desired::parse(&cur.get::<String, _>(0));
    if desired == Some(Desired::Deleted) || cur.get::<i64, _>(5) != 0 {
        if change.by_delete {
            return Ok(None);
        }
        return Err(ApiError::precondition(
            "the machine is deleted or being deleted: nothing of it changes any more",
        ));
    }
    Ok(Some(Current {
        desired,
        generation: cur.get(1),
        policy: RestorePolicy::parse(&cur.get::<String, _>(2)).unwrap_or(RestorePolicy::Require),
        class: cur.get(3),
        hello: cur
            .get::<Option<String>, _>(4)
            .and_then(|h| serde_json::from_str(&h).ok())
            .unwrap_or(Value::Null),
    }))
}

/// `If-Match: <generation>`, if sent.
fn if_match(headers: &HeaderMap) -> ApiResult<Option<i64>> {
    Ok(match headers.get(axum::http::header::IF_MATCH) {
        None => None,
        Some(v) => Some(
            v.to_str()
                .ok()
                .map(|v| v.trim().trim_matches('"'))
                .and_then(|v| v.parse().ok())
                .ok_or_else(|| ApiError::invalid("If-Match", "a generation number"))?,
        ),
    })
}

/// Why a change found the machine otherwise than it was read: an image being committed from
/// it, or another change.
async fn not_changed(tx: &mut Tx<'_>, id: &str) -> ApiResult<ApiError> {
    let committing: i64 = sqlx::query("SELECT committing FROM machines WHERE id = $1")
        .bind(id)
        .fetch_one(&mut **tx)
        .await?
        .get(0);
    if committing > 0 {
        return Ok(ApiError::precondition(
            "an image is being committed from the machine: it stays as it is until that is done",
        ));
    }
    Ok(ApiError::new(
        StatusCode::CONFLICT,
        Kind::GenerationMismatch,
        "the machine changed meanwhile; retry",
    ))
}

/// Whether Credentials of the machine (its own token's) are still in effect.
async fn holds_credentials(tx: &mut Tx<'_>, id: &str) -> ApiResult<bool> {
    Ok(
        sqlx::query("SELECT 1 FROM credentials WHERE machine = $1 AND revoked = 0")
            .bind(id)
            .fetch_optional(&mut **tx)
            .await?
            .is_some(),
    )
}

/// Its own token goes with it, and with the token what it could reach (ADR 6); so do the
/// tokens of every machine below it, made with its authority, at once: their own deletion
/// follows after this commits and may fail (an image being committed from one).
async fn end_own_token(tx: &mut Tx<'_>, id: &str) -> ApiResult<()> {
    crate::auth::end_machine_principal(tx, id, true).await?;
    sqlx::query("DELETE FROM credential_values WHERE credential IN (SELECT id FROM credentials WHERE machine = $1)")
        .bind(id)
        .execute(&mut **tx)
        .await?;
    sqlx::query("UPDATE credentials SET revoked = 1 WHERE machine = $1")
        .bind(id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

async fn change(
    State(s): State<AppState>,
    caller: Caller,
    headers: HeaderMap,
    Path(id): Path<String>,
    axum::Json(body): axum::Json<Value>,
) -> ApiResult<axum::Json<Value>> {
    if let Some(obj) = body.as_object()
        && let Some(k) = obj.keys().find(|k| {
            !["desired_state", "restore_policy", "idle_suspend_secs"].contains(&k.as_str())
        })
    {
        // The node refuses to change the rest of a machine once made.
        return Err(ApiError::invalid(
            k,
            "only desired_state, restore_policy and idle_suspend_secs can change",
        ));
    }
    let change = Change {
        desired: opt_field(&body, "desired_state")?
            .map(desired)
            .transpose()?,
        restore_policy: restore_policy(&body)?,
        idle_suspend_ms: idle_suspend(&body)?,
        by_delete: false,
    };
    let deleting = change.desired == Some(Desired::Deleted);
    let m = apply(&s, &caller, &headers, &id, change).await?;
    if deleting {
        delete_children(&s, &caller, &id).await;
    }
    Ok(axum::Json(m))
}

async fn delete(
    State(s): State<AppState>,
    caller: Caller,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<Reply> {
    let change = Change {
        desired: Some(Desired::Deleted),
        by_delete: true,
        ..Default::default()
    };
    let m = apply(&s, &caller, &headers, &id, change).await?;
    delete_children(&s, &caller, &id).await;
    Ok(Reply(StatusCode::ACCEPTED, m))
}

/// The machines a machine made go with it (ADR 6), and theirs. Best effort: one that cannot
/// go now (an image being committed from it) is logged and stays for its owner to delete.
async fn delete_children(s: &AppState, caller: &Caller, id: &str) {
    let mut queue = vec![id.to_owned()];
    while let Some(parent) = queue.pop() {
        let children: Vec<String> = match sqlx::query(
            "SELECT id FROM machines WHERE parent = $1 AND forgotten = 0 AND desired != $2",
        )
        .bind(&parent)
        .bind(Desired::Deleted.as_str())
        .fetch_all(&s.db.pool)
        .await
        {
            Ok(rows) => rows.iter().map(|r| r.get(0)).collect(),
            Err(e) => {
                tracing::warn!(machine = %parent, error = %e, "the machines it made");
                continue;
            }
        };
        for child in children {
            let change = Change {
                desired: Some(Desired::Deleted),
                by_delete: true,
                ..Default::default()
            };
            if let Err(e) = apply(s, caller, &HeaderMap::new(), &child, change).await {
                tracing::warn!(machine = %child, parent = %parent, error = %e.message, "not deleted with its parent");
            }
            queue.push(child);
        }
    }
}
