//! Machines: a desired state and a generation (ADR 3). The control loop
//! brings the node to it; what the node reports is kept as a cache.

use axum::Router;
use axum::extract::{OriginalUri, Path, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::routing::{get, post};
use serde_json::{Value, json};
use sqlx::Row;

use super::egress::{check_fields, fields_from};
use super::images::{Table, claim_image, node_has_class, node_has_egress, owned, resources};
use super::{AppState, Begun, Reply, check_name, field, idempotent, opt_field, project};
use crate::auth::{Caller, Scope};
use crate::db::now_ms;
use crate::egress::Network;
use crate::error::{ApiError, ApiResult, Kind};
use crate::events::{EventKind, emit};
use crate::ids::new_id;
use crate::states::{Desired, ImageState, Phase, RestorePolicy};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/v1/projects/{project}/machines", post(create).get(list))
        .route("/v1/machines/{id}", get(show).patch(change).delete(delete))
}

pub(crate) fn machine_json(r: &sqlx::any::AnyRow) -> Value {
    json!({
        "id": r.get::<String, _>("id"),
        "project": r.get::<String, _>("project"),
        "name": r.get::<Option<String>, _>("name"),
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

async fn create(
    State(s): State<AppState>,
    caller: Caller,
    headers: HeaderMap,
    method: Method,
    OriginalUri(uri): OriginalUri,
    Path(p): Path<String>,
    axum::Json(body): axum::Json<Value>,
) -> ApiResult<Reply> {
    let project = project(&s.db, &caller, &p, Scope::MachinesWrite).await?;
    let template_ref = field(&body, "template")?.to_owned();
    let name = opt_field(&body, "name")?.map(str::to_owned);
    if let Some(n) = &name {
        check_name("name", n)?;
    }
    let want = match opt_field(&body, "desired_state")? {
        None => Desired::Running,
        Some(d) => match desired(d)? {
            Desired::Deleted | Desired::Suspended => {
                return Err(ApiError::invalid("desired_state", "running or stopped"));
            }
            d => d,
        },
    };
    let policy = restore_policy(&body)?.unwrap_or(RestorePolicy::Require);
    let idle = idle_suspend(&body)?.flatten();
    let overrides = body
        .get("resources")
        .map(|r| resources(Some(r), "resources"))
        .transpose()?;
    let egress_body = body.get("egress").filter(|v| !v.is_null()).cloned();
    let settings = s.egress.clone();
    let mut p = match idempotent(&s.db, &caller, &headers, &method, uri.path(), &body).await? {
        Begun::Replay(r) => return Ok(r),
        Begun::Fresh(p) => p,
    };
    let tx = &mut p.tx;
    let result: ApiResult<Reply> = async move {
        let t = sqlx::query("SELECT * FROM templates WHERE project = $1 AND (id = $2 OR name = $2)")
            .bind(&project)
            .bind(&template_ref)
            .fetch_optional(&mut **tx)
            .await?
            .ok_or_else(|| ApiError::invalid("template", "no such template in this project"))?;
        // A template that follows a tag takes the image the tag names now; the machine keeps it
        // whatever the tag names later (ADR 4).
        let image_id: String = match t.get::<Option<String>, _>("image_tag") {
            None => t.get("image"),
            Some(tag) => sqlx::query("SELECT image FROM image_tags WHERE project = $1 AND tag = $2")
                .bind(&project)
                .bind(&tag)
                .fetch_optional(&mut **tx)
                .await?
                .ok_or_else(|| ApiError::new(StatusCode::CONFLICT, Kind::ImageNotFound, format!("the template's tag {tag} names no image")))?
                .get(0),
        };
        let class: String = t.get("runtime_class");
        let network = Network::parse(&t.get::<String, _>("network"))
            .ok_or_else(|| ApiError::internal("a template with an unknown network"))?;
        let egress = network == Network::Egress;
        if !egress && egress_body.is_some() {
            return Err(ApiError::invalid("egress", "the template's network is none"));
        }
        // The egress version before the node's row (crate::egress): the order every writer takes.
        let version = if egress { Some(crate::egress::bump(tx).await?) } else { None };
        let fields = if egress { Some(fields_from(tx, &project, egress_body.as_ref()).await?) } else { None };
        let (vcpus, memory, disk) = overrides.unwrap_or((t.get("vcpus"), t.get("memory_bytes"), t.get("disk_bytes")));
        let image = sqlx::query("SELECT state, node, size_bytes, guest_written FROM images WHERE id = $1")
            .bind(&image_id)
            .fetch_one(&mut **tx)
            .await?;
        if !claim_image(tx, &image_id, &[ImageState::Ready]).await? {
            return Err(ApiError::new(StatusCode::CONFLICT, Kind::ImageNotFound, "the template's image is not ready"));
        }
        if disk < image.get::<i64, _>("size_bytes") {
            return Err(ApiError::invalid("resources.disk_bytes", "smaller than the image"));
        }
        let node: String = image.get("node");
        // The node's row first: two machines made at once on one node wait
        // for each other here, and the second counts the first.
        sqlx::query("UPDATE nodes SET hello = hello WHERE id = $1")
            .bind(&node)
            .execute(&mut **tx)
            .await?;
        let hello: Option<String> = sqlx::query("SELECT hello FROM nodes WHERE id = $1")
            .bind(&node)
            .fetch_one(&mut **tx)
            .await?
            .get(0);
        let hello: Value = hello.and_then(|h| serde_json::from_str(&h).ok()).unwrap_or(Value::Null);
        if !node_has_class(&hello, &class) {
            return Err(ApiError::new(StatusCode::CONFLICT, Kind::Unsupported, format!("the node no longer offers {class}")));
        }
        if egress && !node_has_egress(&hello, &class) {
            return Err(ApiError::new(StatusCode::CONFLICT, Kind::Unsupported, format!("the node no longer has egress for {class}")));
        }
        super::commits::check_guest_written(&hello, &class, image.get::<i64, _>("guest_written") != 0, "template")?;
        if idle.is_some() && !class_suspends(&hello, &class) {
            return Err(ApiError::new(StatusCode::CONFLICT, Kind::Unsupported, format!("{class} cannot suspend"))
                .with("field", "idle_suspend_secs"));
        }
        // What the node holds for machines not yet forgotten, against what
        // it said it has.
        let used = sqlx::query(
            // CAST: PostgreSQL's SUM is NUMERIC, which Any cannot read.
            "SELECT COUNT(*), CAST(COALESCE(SUM(vcpus), 0) AS BIGINT), CAST(COALESCE(SUM(memory_bytes), 0) AS BIGINT), \
             CAST(COALESCE(SUM(disk_bytes), 0) AS BIGINT) FROM machines WHERE node = $1 AND forgotten = 0",
        )
        .bind(&node)
        .fetch_one(&mut **tx)
        .await?;
        let cap = &hello["capacity"];
        let over = |i: usize, add: i64, key: &str| {
            used.get::<i64, _>(i).checked_add(add).is_none_or(|n| n > cap[key].as_i64().unwrap_or(0))
        };
        if over(0, 1, "machines") || over(1, vcpus, "vcpus") || over(2, memory, "memory_bytes") || over(3, disk, "disk_bytes") {
            return Err(ApiError::new(StatusCode::CONFLICT, Kind::NoCapacity, "the node has no room for this machine"));
        }
        let id = new_id("mch");
        let now = now_ms();
        if let Some(fields) = &fields {
            let old = crate::egress::World::load(tx).await?;
            let mut new = old.clone();
            let m = crate::egress::Machine {
                node: node.clone(),
                project: project.clone(),
                // The egress principal (ADR 5).
                principal: caller.authority.clone(),
                fields: fields.clone(),
            };
            new.machines.insert(id.clone(), m);
            check_fields(&new, &new.machines[&id])?;
            crate::egress::validate(&old, &new, &settings, false)?;
        }
        let r = sqlx::query(
            "INSERT INTO machines (id, project, name, template, image, runtime_class, vcpus, memory_bytes, disk_bytes, \
             node, desired, generation, egress_principal, phase, observed_generation, error, declaration_error, \
             rejected_generation, forgotten, created_ms, updated_ms, network, egress, restore_policy, idle_suspend_ms, active_ms) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, 1, $12, $16, 0, NULL, NULL, 0, 0, $13, $13, $14, $15, $17, $18, $13)",
        )
        .bind(&id)
        .bind(&project)
        .bind(name.as_deref())
        .bind(t.get::<String, _>("id"))
        .bind(&image_id)
        .bind(&class)
        .bind(vcpus)
        .bind(memory)
        .bind(disk)
        .bind(&node)
        .bind(want.as_str())
        // Recorded now, used from stage 1e (ADR 5).
        .bind(&caller.authority)
        .bind(now)
        .bind(network.as_str())
        .bind(fields.as_ref().map(|f| serde_json::to_string(f).expect("JSON")))
        .bind(Phase::Pending.as_str())
        .bind(policy.as_str())
        .bind(idle)
        .execute(&mut **tx)
        .await;
        if let Err(e) = r {
            if crate::db::is_unique_violation(&e) {
                return Err(ApiError::conflict(Kind::AlreadyExists, "a machine in this project has this name"));
            }
            return Err(e.into());
        }
        emit(tx, Some(&project), EventKind::MachineCreated, &id,
             json!({"desired_state": want, "generation": 1, "network": network, "egress": fields, "egress_version": version,
                    "restore_policy": policy, "idle_suspend_ms": idle}),
             &caller.actor()).await?;
        let m = sqlx::query("SELECT * FROM machines WHERE id = $1").bind(&id).fetch_one(&mut **tx).await?;
        Ok(Reply(StatusCode::CREATED, machine_json(&m)))
    }
    .await;
    p.finish(result).await
}

async fn list(
    State(s): State<AppState>,
    caller: Caller,
    Path(p): Path<String>,
) -> ApiResult<axum::Json<Value>> {
    let project = project(&s.db, &caller, &p, Scope::MachinesRead).await?;
    let rows = sqlx::query(
        "SELECT * FROM machines WHERE project = $1 AND forgotten = 0 ORDER BY created_ms",
    )
    .bind(&project)
    .fetch_all(&s.db.pool)
    .await?;
    Ok(axum::Json(
        json!({"machines": rows.iter().map(machine_json).collect::<Vec<_>>()}),
    ))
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
    let r = owned(s, caller, Table::Machines, id, Scope::MachinesWrite).await?;
    let project: String = r.get("project");
    let if_match: Option<i64> = match headers.get(axum::http::header::IF_MATCH) {
        None => None,
        Some(v) => Some(
            v.to_str()
                .ok()
                .map(|v| v.trim().trim_matches('"'))
                .and_then(|v| v.parse().ok())
                .ok_or_else(|| ApiError::invalid("If-Match", "a generation number"))?,
        ),
    };
    let mut tx = s.db.begin().await?;
    let cur = sqlx::query(
        "SELECT m.desired, m.generation, m.restore_policy, m.runtime_class, n.hello \
         FROM machines m JOIN nodes n ON n.id = m.node WHERE m.id = $1",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    let (cur_desired, generation, cur_policy): (String, i64, String) =
        (cur.get(0), cur.get(1), cur.get(2));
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
    let cur_desired = Desired::parse(&cur_desired);
    let cur_policy = RestorePolicy::parse(&cur_policy).unwrap_or(RestorePolicy::Require);
    let want = change.desired.or(cur_desired).unwrap_or(Desired::Running);
    let policy = change.restore_policy.unwrap_or(cur_policy);
    if cur_desired == Some(Desired::Deleted) && want != Desired::Deleted {
        return Err(ApiError::precondition("the machine is being deleted"));
    }
    let hello: Value = cur
        .get::<Option<String>, _>(4)
        .and_then(|h| serde_json::from_str(&h).ok())
        .unwrap_or(Value::Null);
    let class: String = cur.get(3);
    let wants_suspend = (want == Desired::Suspended && cur_desired != Some(want))
        || matches!(change.idle_suspend_ms, Some(Some(_)));
    if wants_suspend && !class_suspends(&hello, &class) {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            Kind::Unsupported,
            format!("{class} cannot suspend"),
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
            let committing: i64 = sqlx::query("SELECT committing FROM machines WHERE id = $1")
                .bind(id)
                .fetch_one(&mut *tx)
                .await?
                .get(0);
            if committing > 0 {
                return Err(ApiError::precondition(
                    "an image is being committed from the machine: it stays as it is until that is done",
                ));
            }
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                Kind::GenerationMismatch,
                "the machine changed meanwhile; retry",
            ));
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
    };
    Ok(axum::Json(apply(&s, &caller, &headers, &id, change).await?))
}

async fn delete(
    State(s): State<AppState>,
    caller: Caller,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<Reply> {
    let change = Change {
        desired: Some(Desired::Deleted),
        ..Default::default()
    };
    let m = apply(&s, &caller, &headers, &id, change).await?;
    Ok(Reply(StatusCode::ACCEPTED, m))
}
