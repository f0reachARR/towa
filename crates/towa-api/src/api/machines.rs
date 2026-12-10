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
        // The machine that made it with its own token (ADR 6), and what it may make itself.
        "parent": r.get::<Option<String>, _>("parent"),
        "spawn": r.get::<Option<String>, _>("spawn").and_then(|e| serde_json::from_str::<Value>(&e).ok()),
        "forgotten": r.get::<i64, _>("forgotten") != 0,
        "created_ms": r.get::<i64, _>("created_ms"),
        "updated_ms": r.get::<i64, _>("updated_ms"),
    })
}

/// What a machine may make with its own token (ADR 6), set when it is made.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Spawn {
    /// The runtime classes of the machines it may make.
    pub classes: Vec<String>,
    /// The templates (IDs or names) it may make them from; empty: any of the project's.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub templates: Vec<String>,
    /// How many machines it may have at once.
    pub max_children: i64,
    /// 1: its machines make none; 2: they may, with a policy within this one; and so on.
    #[serde(default = "one")]
    pub depth: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_vcpus: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_memory_bytes: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_disk_bytes: Option<i64>,
}

fn one() -> i64 {
    1
}

/// The deepest a line of machines may go, and the most machines one may have.
const MAX_DEPTH: i64 = 4;
const MAX_CHILDREN: i64 = 64;

impl Spawn {
    fn parse(v: &Value) -> ApiResult<Spawn> {
        let s: Spawn = serde_json::from_value(v.clone())
            .map_err(|e| ApiError::invalid("spawn", e.to_string()))?;
        if s.classes.is_empty() {
            return Err(ApiError::invalid(
                "spawn.classes",
                "at least one runtime class",
            ));
        }
        if !(1..=MAX_DEPTH).contains(&s.depth) {
            return Err(ApiError::invalid(
                "spawn.depth",
                format!("1 to {MAX_DEPTH}"),
            ));
        }
        if !(1..=MAX_CHILDREN).contains(&s.max_children) {
            return Err(ApiError::invalid(
                "spawn.max_children",
                format!("1 to {MAX_CHILDREN}"),
            ));
        }
        Ok(s)
    }

    /// Whether a child's policy asks for nothing this one does not give its children.
    fn within(&self, parent: &Spawn) -> bool {
        let le = |c: Option<i64>, p: Option<i64>| p.is_none_or(|p| c.is_some_and(|c| c <= p));
        self.depth < parent.depth
            && self.classes.iter().all(|c| parent.classes.contains(c))
            && (parent.templates.is_empty()
                || (!self.templates.is_empty()
                    && self.templates.iter().all(|t| parent.templates.contains(t))))
            && self.max_children <= parent.max_children
            && le(self.max_vcpus, parent.max_vcpus)
            && le(self.max_memory_bytes, parent.max_memory_bytes)
            && le(self.max_disk_bytes, parent.max_disk_bytes)
    }
}

/// Whether `id` was made by `ancestor`, or by a machine it made, and so on.
pub(crate) async fn descends(db: &crate::db::Db, ancestor: &str, id: &str) -> ApiResult<bool> {
    let mut cur = id.to_owned();
    for _ in 0..=MAX_DEPTH {
        let parent: Option<String> = sqlx::query("SELECT parent FROM machines WHERE id = $1")
            .bind(&cur)
            .fetch_optional(&db.pool)
            .await?
            .and_then(|r| r.get(0));
        match parent {
            Some(p) if p == ancestor => return Ok(true),
            Some(p) => cur = p,
            None => return Ok(false),
        }
    }
    Ok(false)
}

fn denied_spawn(msg: impl Into<String>) -> ApiError {
    ApiError::denied(format!(
        "a machine makes no machine beyond its own (ADR 6): {}",
        msg.into()
    ))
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
    let mut egress_body = body.get("egress").filter(|v| !v.is_null()).cloned();
    let settings = s.egress.clone();
    let spawn = body
        .get("spawn")
        .filter(|v| !v.is_null())
        .map(Spawn::parse)
        .transpose()?;
    if spawn.is_some() {
        // Whoever gives a machine a policy can do all of it themself.
        caller.require(&s.db, &project, Scope::MachinesExec).await?;
    }
    let broker = s.broker.clone();
    // A machine's token: the machine that makes this one, and what it may make.
    let parent = match &caller.machine {
        None => None,
        Some(me) => {
            let r = sqlx::query("SELECT desired, spawn, network, egress, egress_principal, project FROM machines WHERE id = $1")
                .bind(me)
                .fetch_optional(&s.db.pool)
                .await?
                .ok_or_else(|| denied_spawn("its machine is gone"))?;
            if r.get::<String, _>(0) == Desired::Deleted.as_str()
                || r.get::<String, _>(5) != project
            {
                return Err(denied_spawn("its machine is going, or of another project"));
            }
            let policy: Spawn = r
                .get::<Option<String>, _>(1)
                .and_then(|p| serde_json::from_str(&p).ok())
                .ok_or_else(|| denied_spawn("its machine was given no spawn policy"))?;
            let fields: Option<crate::egress::Fields> = r
                .get::<Option<String>, _>(3)
                .and_then(|f| serde_json::from_str(&f).ok());
            // The child's profile is the parent's unless named (and then it must be the same).
            if let (Some(f), Some(Value::Object(o))) = (&fields, egress_body.as_mut())
                && !o.contains_key("profile")
            {
                o.insert("profile".into(), json!(f.profile));
            }
            if let (Some(f), None) = (&fields, &egress_body)
                && body.get("egress").is_none()
            {
                egress_body = Some(json!({"profile": f.profile}));
            }
            Some((
                me.clone(),
                policy,
                r.get::<String, _>(2),
                fields,
                r.get::<String, _>(4),
            ))
        }
    };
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
            if parent.is_some() && body.get("egress").is_none() {
                // Only the parent's profile filled in: a child without network needs none.
                egress_body = None;
            } else {
                return Err(ApiError::invalid("egress", "the template's network is none"));
            }
        }
        // The parent's row, locked before anything about it is read again: its deletion and
        // other children made at once wait here (or this waits for them), so that none outlives
        // it and max_children holds. After the egress version, the order every writer takes.
        let parent = match parent {
            None => None,
            Some((me, _, _, _, principal)) => {
                crate::egress::bump(tx).await?;
                let locked = sqlx::query("UPDATE machines SET spawn = spawn WHERE id = $1 AND desired != $2")
                    .bind(&me)
                    .bind(Desired::Deleted.as_str())
                    .execute(&mut **tx)
                    .await?
                    .rows_affected();
                if locked == 0 {
                    return Err(denied_spawn("its machine is going"));
                }
                let r = sqlx::query("SELECT spawn, network, egress, egress_principal FROM machines WHERE id = $1")
                    .bind(&me)
                    .fetch_one(&mut **tx)
                    .await?;
                let policy: Spawn = r
                    .get::<Option<String>, _>(0)
                    .and_then(|p| serde_json::from_str(&p).ok())
                    .ok_or_else(|| denied_spawn("its machine was given no spawn policy"))?;
                let parent_network: String = r.get(1);
                let fields: Option<crate::egress::Fields> =
                    r.get::<Option<String>, _>(2).and_then(|f| serde_json::from_str(&f).ok());
                if parent_network == Network::Egress.as_str() && fields.is_none() {
                    return Err(denied_spawn("its machine's egress cannot be read"));
                }
                if r.get::<String, _>(3) != principal || principal != caller.authority {
                    return Err(denied_spawn("its machine works for someone else"));
                }
                Some((me, policy, parent_network, fields, principal))
            }
        };
        if let Some((me, policy, parent_network, _, _)) = &parent {
            if !policy.classes.contains(&class) {
                return Err(denied_spawn(format!("{class} is not in its policy's classes")));
            }
            let tid: String = t.get("id");
            let tname: String = t.get("name");
            if !policy.templates.is_empty() && !policy.templates.iter().any(|x| *x == tid || *x == tname) {
                return Err(denied_spawn(format!("template {tname} is not in its policy")));
            }
            if egress && parent_network != Network::Egress.as_str() {
                return Err(denied_spawn("a machine without network makes none with it"));
            }
            let live: i64 = sqlx::query("SELECT COUNT(*) FROM machines WHERE parent = $1 AND forgotten = 0 AND desired != $2")
                .bind(me)
                .bind(Desired::Deleted.as_str())
                .fetch_one(&mut **tx)
                .await?
                .get(0);
            if live >= policy.max_children {
                return Err(denied_spawn(format!("it has {live} machines, its policy's most")));
            }
            match &spawn {
                Some(sp) if !sp.within(policy) => {
                    return Err(denied_spawn("the new machine's policy asks for more than its own gives"));
                }
                _ => {}
            }
        }
        // The egress version before the node's row (crate::egress): the order every writer takes.
        let version = if egress { Some(crate::egress::bump(tx).await?) } else { None };
        let fields = if egress { Some(fields_from(tx, &project, egress_body.as_ref()).await?) } else { None };
        let (vcpus, memory, disk) = overrides.unwrap_or((t.get("vcpus"), t.get("memory_bytes"), t.get("disk_bytes")));
        if let Some((_, policy, _, parent_fields, _)) = &parent {
            let over = |v: i64, max: Option<i64>| max.is_some_and(|m| v > m);
            if over(vcpus, policy.max_vcpus) || over(memory, policy.max_memory_bytes) || over(disk, policy.max_disk_bytes) {
                return Err(denied_spawn("larger than its policy allows"));
            }
            // Never wider than the parent: its profile, some of its rulesets, some of its
            // Credentials (not its own token).
            if fields.is_some() && parent_fields.is_none() {
                return Err(denied_spawn("its machine has no egress to share"));
            }
            if let (Some(f), Some(pf)) = (&fields, parent_fields) {
                if f.profile != pf.profile {
                    return Err(denied_spawn("another egress profile than its own"));
                }
                if let Some(r) = f.rulesets.iter().find(|r| !pf.rulesets.contains(r)) {
                    return Err(denied_spawn(format!("ruleset {r}, which it does not have")));
                }
                for (slot, cid) in &f.credentials {
                    let own_token: Option<String> = sqlx::query("SELECT machine FROM credentials WHERE id = $1")
                        .bind(cid)
                        .fetch_optional(&mut **tx)
                        .await?
                        .and_then(|r| r.get(0));
                    if pf.credentials.get(slot) != Some(cid) || own_token.is_some() {
                        return Err(denied_spawn(format!("Credential {cid} for {slot}, which it does not have")));
                    }
                }
            }
        }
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
        // A policy comes with the machine's own token, carried by kanata (ADR 6).
        let mut fields = fields;
        if spawn.is_some() {
            let (Some(b), Some(f)) = (&broker, fields.as_mut()) else {
                return Err(ApiError::invalid("spawn", "a machine that makes machines needs egress (its token goes through kanata)"));
            };
            let Some(slot) = &b.machine_token_slot else {
                return Err(ApiError::new(StatusCode::BAD_REQUEST, Kind::Unsupported, "towa-broker has no machine_token_slot: no machine gets a token"));
            };
            let token = crate::auth::issue_machine_token(tx, &caller, &project, &id).await?;
            let cid = new_id("crd");
            sqlx::query(
                "INSERT INTO credentials (id, owner, project, description, source, ref, slot, revoked, created_ms, machine) \
                 VALUES ($1, $2, NULL, $3, $4, $1, $5, 0, $6, $7)",
            )
            .bind(&cid)
            .bind(&caller.authority)
            .bind(format!("the token of machine {id}"))
            .bind(&b.source)
            .bind(slot)
            .bind(now)
            .bind(&id)
            .execute(&mut **tx)
            .await?;
            let plain = serde_json::to_vec(&std::collections::BTreeMap::from([(crate::broker::VALUE_FIELD, &token.token)]))
                .map_err(ApiError::internal)?;
            sqlx::query("INSERT INTO credential_values (credential, sealed, created_ms) VALUES ($1, $2, $3)")
                .bind(&cid)
                .bind(b.vault.seal(&cid, &plain))
                .bind(now)
                .execute(&mut **tx)
                .await?;
            if f.credentials.insert(slot.clone(), cid).is_some() {
                return Err(ApiError::invalid("egress.credentials", format!("{slot} carries the machine's own token")));
            }
        }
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
            super::egress::check_machine_tokens(&new, &id, fields)?;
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
        let parent_id = parent.as_ref().map(|p| p.0.clone());
        if parent_id.is_some() || spawn.is_some() {
            sqlx::query("UPDATE machines SET parent = $1, spawn = $2 WHERE id = $3")
                .bind(parent_id.as_deref())
                .bind(spawn.as_ref().map(|s| serde_json::to_string(s).expect("JSON")))
                .bind(&id)
                .execute(&mut **tx)
                .await?;
        }
        emit(tx, Some(&project), EventKind::MachineCreated, &id,
             json!({"desired_state": want, "generation": 1, "network": network, "egress": fields, "egress_version": version,
                    "restore_policy": policy, "idle_suspend_ms": idle, "parent": parent_id, "spawn": spawn}),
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
    let mut out = Vec::new();
    for r in &rows {
        // A machine's token sees the machines it made and theirs.
        if let Some(me) = &caller.machine
            && !descends(&s.db, me, &r.get::<String, _>("id")).await?
        {
            continue;
        }
        out.push(machine_json(r));
    }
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
        if want == Desired::Deleted {
            // Its own token goes with it, and with the token what it could reach (ADR 6).
            sqlx::query("UPDATE tokens SET revoked = 1 WHERE machine = $1")
                .bind(id)
                .execute(&mut *tx)
                .await?;
            sqlx::query("DELETE FROM credential_values WHERE credential IN (SELECT id FROM credentials WHERE machine = $1)")
                .bind(id)
                .execute(&mut *tx)
                .await?;
            sqlx::query("UPDATE credentials SET revoked = 1 WHERE machine = $1")
                .bind(id)
                .execute(&mut *tx)
                .await?;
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
                ..Default::default()
            };
            if let Err(e) = apply(s, caller, &HeaderMap::new(), &child, change).await {
                tracing::warn!(machine = %child, parent = %parent, error = %e.message, "not deleted with its parent");
            }
            queue.push(child);
        }
    }
}
