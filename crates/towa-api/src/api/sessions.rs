//! Into a machine: data plane tokens, and Leases (docs/design/machine-ops.md).

use axum::Router;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{post, put};
use serde_json::{Value, json};
use sqlx::Row;
use towa_node_proto::data_token::{self, Op};

use super::access::{Table, hold_operated, owned};
use super::{AppState, Reply, opt_field};
use crate::auth::{Caller, Scope};
use crate::db::now_ms;
use crate::error::{ApiError, ApiResult};
use crate::events::{EventKind, emit};
use crate::ids::new_id;

/// How long a data plane token may be used to open a stream.
pub const TOKEN_TTL_MS: i64 = 60_000;
const MAX_LEASE_SECS: i64 = 7 * 24 * 3600;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/v1/machines/{id}/connect", post(connect))
        .route(
            "/v1/machines/{id}/leases",
            post(create_lease).get(list_leases),
        )
        .route("/v1/leases/{id}", put(renew_lease).delete(release_lease))
}

/// The ops a connect asks for: those named, or exec and files.
fn requested_ops(body: Option<&Value>) -> ApiResult<Vec<Op>> {
    match body.and_then(|b| b.get("ops")) {
        None | Some(Value::Null) => Ok(Op::DEFAULT.to_vec()),
        Some(v) => serde_json::from_value::<Vec<String>>(v.clone())
            .ok()
            .and_then(|o| o.iter().map(|x| Op::parse(x)).collect::<Option<Vec<Op>>>())
            .filter(|o| !o.is_empty())
            .ok_or_else(|| ApiError::invalid("ops", format!("a list of {}", Op::choices()))),
    }
}

/// The scope `ops` need: machines:port for ports only (which machines:exec implies), else
/// machines:exec. Either way the machine's sharing list applies.
fn scope_for(ops: &[Op]) -> Scope {
    if ops.iter().all(|o| *o == Op::Port) {
        Scope::MachinesPort
    } else {
        Scope::MachinesExec
    }
}

/// A token for the machine's node, and where that node's data plane is.
/// Not idempotent: the answer is a credential, not kept anywhere.
async fn connect(
    State(s): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
    body: Option<axum::Json<Value>>,
) -> ApiResult<Reply> {
    let ops = requested_ops(body.as_ref().map(|b| &b.0))?;
    let m = owned(&s, &caller, Table::Machines, &id, scope_for(&ops)).await?;
    if m.get::<i64, _>("forgotten") != 0 {
        return Err(ApiError::not_found("machine"));
    }
    let key = s
        .signing_key
        .clone()
        .ok_or_else(|| ApiError::precondition("towa-api has no data_signing_key_file"))?;
    let node: String = m.get("node");
    let n = sqlx::query("SELECT node_id, hello FROM nodes WHERE id = $1")
        .bind(&node)
        .fetch_one(&s.db.pool)
        .await?;
    let node_id: Option<String> = n.get("node_id");
    let hello: Value = n
        .get::<Option<String>, _>("hello")
        .and_then(|h| serde_json::from_str(&h).ok())
        .unwrap_or(Value::Null);
    let (Some(node_id), Some(endpoint)) = (
        node_id,
        hello["data_endpoint"].as_str().filter(|e| !e.is_empty()),
    ) else {
        return Err(ApiError::precondition(
            "the machine's node has not reported its data plane",
        ));
    };
    let now = now_ms();
    let mut claims = data_token::Claims::new(&id, &node_id, &ops, now, TOKEN_TTL_MS);
    claims.token = caller.token.clone();
    claims.authority = caller.authority.clone();
    let token = data_token::sign(&key, &claims);
    let project: String = m.get("project");
    let mut tx = s.db.begin().await?;
    // The list again, with the row locked: it may have changed since `owned`.
    hold_operated(&mut tx, &caller, &id, false).await?;
    // A connect is use: the idle time starts again. In the same statement, a suspended machine
    // is refused: it is resumed by asking for it, not by connecting (ADR 3), and an idle
    // suspend that came first wins.
    let n = sqlx::query(
        "UPDATE machines SET active_ms = CASE WHEN active_ms < $1 THEN $1 ELSE active_ms END \
         WHERE id = $2 AND desired <> $3",
    )
    .bind(now)
    .bind(&id)
    .bind(crate::states::Desired::Suspended.as_str())
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if n == 0 {
        return Err(ApiError::precondition(
            "the machine is suspended: set desired_state to running first",
        ));
    }
    emit(
        &mut tx,
        Some(&project),
        EventKind::MachineConnect,
        &id,
        json!({"ops": claims.ops, "expires_ms": claims.exp}),
        &caller.actor(),
    )
    .await?;
    tx.commit().await?;
    s.db.events.notify_waiters();
    Ok(Reply(
        StatusCode::OK,
        json!({"machine": id, "endpoint": endpoint, "token": token, "expires_ms": claims.exp, "ops": claims.ops}),
    ))
}

fn ttl(body: &Value) -> ApiResult<i64> {
    match body.get("ttl_secs") {
        Some(v) if v.is_i64() && (1..=MAX_LEASE_SECS).contains(&v.as_i64().unwrap()) => {
            Ok(v.as_i64().unwrap() * 1000)
        }
        _ => Err(ApiError::invalid(
            "ttl_secs",
            "a whole number of seconds, 1 to 7 days",
        )),
    }
}

fn lease_json(r: &sqlx::any::AnyRow) -> Value {
    json!({
        "id": r.get::<String, _>("id"),
        "machine": r.get::<String, _>("machine"),
        "holder": r.get::<String, _>("holder"),
        "note": r.get::<String, _>("note"),
        "expires_ms": r.get::<i64, _>("expires_ms"),
        "created_ms": r.get::<i64, _>("created_ms"),
    })
}

/// "This machine is in use" until the lease runs out or is released.
async fn create_lease(
    State(s): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
    axum::Json(body): axum::Json<Value>,
) -> ApiResult<Reply> {
    let m = owned(&s, &caller, Table::Machines, &id, Scope::MachinesWrite).await?;
    if m.get::<i64, _>("forgotten") != 0 {
        return Err(ApiError::not_found("machine"));
    }
    let ttl = ttl(&body)?;
    let note = opt_field(&body, "note")?.unwrap_or("").to_owned();
    if note.len() > 200 {
        return Err(ApiError::invalid("note", "at most 200 bytes"));
    }
    let project: String = m.get("project");
    let lease = new_id("lse");
    let now = now_ms();
    let mut tx = s.db.begin().await?;
    hold_operated(&mut tx, &caller, &id, false).await?;
    sqlx::query(
        "INSERT INTO leases (id, machine, project, holder, note, expires_ms, created_ms) VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(&lease)
    .bind(&id)
    .bind(&project)
    .bind(&caller.holder)
    .bind(&note)
    .bind(now + ttl)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    // The machine's row too: an idle suspend deciding at the same time sees it changed and
    // checks again (see control::idle).
    sqlx::query(
        "UPDATE machines SET active_ms = CASE WHEN active_ms < $1 THEN $1 ELSE active_ms END WHERE id = $2",
    )
    .bind(now)
    .bind(&id)
    .execute(&mut *tx)
    .await?;
    emit(
        &mut tx,
        Some(&project),
        EventKind::LeaseCreated,
        &lease,
        json!({"machine": id, "expires_ms": now + ttl}),
        &caller.actor(),
    )
    .await?;
    let r = sqlx::query("SELECT * FROM leases WHERE id = $1")
        .bind(&lease)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    s.db.events.notify_waiters();
    Ok(Reply(StatusCode::CREATED, lease_json(&r)))
}

/// The leases still running (expiry is compared when read; nothing sweeps).
async fn list_leases(
    State(s): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
) -> ApiResult<axum::Json<Value>> {
    owned(&s, &caller, Table::Machines, &id, Scope::MachinesRead).await?;
    let rows = sqlx::query(
        "SELECT * FROM leases WHERE machine = $1 AND expires_ms > $2 ORDER BY created_ms",
    )
    .bind(&id)
    .bind(now_ms())
    .fetch_all(&s.db.pool)
    .await?;
    Ok(axum::Json(
        json!({"leases": rows.iter().map(lease_json).collect::<Vec<_>>()}),
    ))
}

/// A lease and its machine, if the caller may change the machine. The scope first: a token
/// without it learns nothing of which IDs exist.
async fn lease(s: &AppState, caller: &Caller, id: &str) -> ApiResult<sqlx::any::AnyRow> {
    caller.require_scope(Scope::MachinesWrite)?;
    let r = sqlx::query("SELECT * FROM leases WHERE id = $1")
        .bind(id)
        .fetch_optional(&s.db.pool)
        .await?
        .ok_or_else(|| ApiError::not_found("lease"))?;
    owned(
        s,
        caller,
        Table::Machines,
        &r.get::<String, _>("machine"),
        Scope::MachinesWrite,
    )
    .await
    .map_err(|e| e.or_not_found("lease"))?;
    Ok(r)
}

async fn renew_lease(
    State(s): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
    axum::Json(body): axum::Json<Value>,
) -> ApiResult<axum::Json<Value>> {
    let r = lease(&s, &caller, &id).await?;
    let ttl = ttl(&body)?;
    let now = now_ms();
    if r.get::<i64, _>("expires_ms") <= now {
        return Err(ApiError::precondition(
            "the lease has run out: make a new one",
        ));
    }
    let project: String = r.get("project");
    let mut tx = s.db.begin().await?;
    sqlx::query("UPDATE leases SET expires_ms = $1 WHERE id = $2")
        .bind(now + ttl)
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    // The machine's row too: an idle suspend deciding at the same time sees it changed and
    // checks again (see control::idle).
    sqlx::query(
        "UPDATE machines SET active_ms = CASE WHEN active_ms < $1 THEN $1 ELSE active_ms END WHERE id = $2",
    )
    .bind(now)
    .bind(r.get::<String, _>("machine"))
    .execute(&mut *tx)
    .await?;

    emit(
        &mut tx,
        Some(&project),
        EventKind::LeaseRenewed,
        &id,
        json!({"expires_ms": now + ttl}),
        &caller.actor(),
    )
    .await?;
    let r = sqlx::query("SELECT * FROM leases WHERE id = $1")
        .bind(&id)
        .fetch_optional(&mut *tx)
        .await?
        // Released meanwhile: gone.
        .ok_or_else(|| ApiError::not_found("lease"))?;
    tx.commit().await?;
    s.db.events.notify_waiters();
    Ok(axum::Json(lease_json(&r)))
}

async fn release_lease(
    State(s): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let r = lease(&s, &caller, &id).await?;
    let project: String = r.get("project");
    let mut tx = s.db.begin().await?;
    sqlx::query("DELETE FROM leases WHERE id = $1")
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    // The machine's idle time starts now, not when the lease would have run out.
    sqlx::query("UPDATE machines SET active_ms = $1 WHERE id = $2 AND active_ms < $1")
        .bind(now_ms())
        .bind(r.get::<String, _>("machine"))
        .execute(&mut *tx)
        .await?;
    emit(
        &mut tx,
        Some(&project),
        EventKind::LeaseReleased,
        &id,
        json!({}),
        &caller.actor(),
    )
    .await?;
    tx.commit().await?;
    s.db.events.notify_waiters();
    Ok(StatusCode::NO_CONTENT)
}
