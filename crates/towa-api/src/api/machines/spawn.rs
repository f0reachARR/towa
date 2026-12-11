//! What a machine may make with its own token (ADR 6): its spawn policy, and the line of
//! machines it heads.

use serde_json::{Value, json};
use sqlx::Row;
use sqlx::any::AnyRow;

use crate::auth::Caller;
use crate::db::{Db, Tx};
use crate::egress::{Fields, Network};
use crate::error::{ApiError, ApiResult};
use crate::states::Desired;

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
pub(crate) const MAX_DEPTH: i64 = 4;
const MAX_CHILDREN: i64 = 64;

impl Spawn {
    pub(super) fn parse(v: &Value) -> ApiResult<Spawn> {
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
pub(crate) async fn descends(db: &Db, ancestor: &str, id: &str) -> ApiResult<bool> {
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

/// The machine whose token makes a machine, and what it may make.
pub(super) struct Parent {
    pub(super) id: String,
    policy: Spawn,
    network: String,
    fields: Option<Fields>,
    principal: String,
    /// Its tree's list (crate::sharing), the child's too: read with the root locked.
    pub(super) shared_with: Vec<String>,
}

/// The parent as read before the transaction: live, of the project, with a policy. The child's
/// profile is the parent's unless named (and then it must be the same).
pub(super) async fn read_parent(
    db: &Db,
    project: &str,
    me: &str,
    body: &Value,
    egress_body: &mut Option<Value>,
) -> ApiResult<Parent> {
    let r = sqlx::query("SELECT desired, spawn, network, egress, egress_principal, project FROM machines WHERE id = $1")
        .bind(me)
        .fetch_optional(&db.pool)
        .await?
        .ok_or_else(|| denied_spawn("its machine is gone"))?;
    if r.get::<String, _>(0) == Desired::Deleted.as_str() || r.get::<String, _>(5) != project {
        return Err(denied_spawn("its machine is going, or of another project"));
    }
    let policy: Spawn = r
        .get::<Option<String>, _>(1)
        .and_then(|p| serde_json::from_str(&p).ok())
        .ok_or_else(|| denied_spawn("its machine was given no spawn policy"))?;
    let fields: Option<Fields> = r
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
        *egress_body = Some(json!({"profile": f.profile}));
    }
    Ok(Parent {
        id: me.to_owned(),
        policy,
        network: r.get::<String, _>(2),
        fields,
        principal: r.get::<String, _>(4),
        shared_with: vec![],
    })
}

/// The parent's row, locked before anything about it is read again: its deletion and
/// other children made at once wait here (or this waits for them), so that none outlives
/// it and max_children holds. After the egress version and the root's row (whose list the
/// child takes), the order every writer takes.
pub(super) async fn lock_parent(
    tx: &mut Tx<'_>,
    caller: &Caller,
    before: Parent,
) -> ApiResult<Parent> {
    let Parent {
        id: me, principal, ..
    } = before;
    crate::egress::bump(tx).await?;
    let (_, shared_with) = crate::sharing::lock_root(tx, &me).await?;
    let locked = sqlx::query("UPDATE machines SET spawn = spawn WHERE id = $1 AND desired != $2")
        .bind(&me)
        .bind(Desired::Deleted.as_str())
        .execute(&mut **tx)
        .await?
        .rows_affected();
    if locked == 0 {
        return Err(denied_spawn("its machine is going"));
    }
    let r =
        sqlx::query("SELECT spawn, network, egress, egress_principal FROM machines WHERE id = $1")
            .bind(&me)
            .fetch_one(&mut **tx)
            .await?;
    let policy: Spawn = r
        .get::<Option<String>, _>(0)
        .and_then(|p| serde_json::from_str(&p).ok())
        .ok_or_else(|| denied_spawn("its machine was given no spawn policy"))?;
    let parent_network: String = r.get(1);
    let fields: Option<Fields> = r
        .get::<Option<String>, _>(2)
        .and_then(|f| serde_json::from_str(&f).ok());
    if parent_network == Network::Egress.as_str() && fields.is_none() {
        return Err(denied_spawn("its machine's egress cannot be read"));
    }
    if r.get::<String, _>(3) != principal || principal != caller.authority {
        return Err(denied_spawn("its machine works for someone else"));
    }
    Ok(Parent {
        id: me,
        policy,
        network: parent_network,
        fields,
        principal,
        shared_with,
    })
}

/// What the parent's policy says of the child: its class, its template, its network, how many
/// the parent has, and the child's own policy.
pub(super) async fn check_policy(
    tx: &mut Tx<'_>,
    parent: &Parent,
    t: &AnyRow,
    class: &str,
    egress: bool,
    spawn: Option<&Spawn>,
) -> ApiResult<()> {
    let policy = &parent.policy;
    if !policy.classes.iter().any(|c| c == class) {
        return Err(denied_spawn(format!(
            "{class} is not in its policy's classes"
        )));
    }
    let tid: String = t.get("id");
    let tname: String = t.get("name");
    if !policy.templates.is_empty() && !policy.templates.iter().any(|x| *x == tid || *x == tname) {
        return Err(denied_spawn(format!(
            "template {tname} is not in its policy"
        )));
    }
    if egress && parent.network != Network::Egress.as_str() {
        return Err(denied_spawn("a machine without network makes none with it"));
    }
    let live: i64 = sqlx::query(
        "SELECT COUNT(*) FROM machines WHERE parent = $1 AND forgotten = 0 AND desired != $2",
    )
    .bind(&parent.id)
    .bind(Desired::Deleted.as_str())
    .fetch_one(&mut **tx)
    .await?
    .get(0);
    if live >= policy.max_children {
        return Err(denied_spawn(format!(
            "it has {live} machines, its policy's most"
        )));
    }
    match spawn {
        Some(sp) if !sp.within(policy) => {
            return Err(denied_spawn(
                "the new machine's policy asks for more than its own gives",
            ));
        }
        _ => {}
    }
    Ok(())
}

/// The child no larger than the parent's policy allows, nor wider than the parent.
pub(super) async fn check_within(
    tx: &mut Tx<'_>,
    parent: &Parent,
    (vcpus, memory, disk): (i64, i64, i64),
    fields: Option<&Fields>,
) -> ApiResult<()> {
    let policy = &parent.policy;
    let over = |v: i64, max: Option<i64>| max.is_some_and(|m| v > m);
    if over(vcpus, policy.max_vcpus)
        || over(memory, policy.max_memory_bytes)
        || over(disk, policy.max_disk_bytes)
    {
        return Err(denied_spawn("larger than its policy allows"));
    }
    // Never wider than the parent: its profile, some of its rulesets, some of its
    // Credentials (not its own token).
    if fields.is_some() && parent.fields.is_none() {
        return Err(denied_spawn("its machine has no egress to share"));
    }
    if let (Some(f), Some(pf)) = (fields, &parent.fields) {
        if f.profile != pf.profile {
            return Err(denied_spawn("another egress profile than its own"));
        }
        if let Some(r) = f.rulesets.iter().find(|r| !pf.rulesets.contains(r)) {
            return Err(denied_spawn(format!("ruleset {r}, which it does not have")));
        }
        for (slot, cid) in &f.credentials {
            let own_token: Option<String> =
                sqlx::query("SELECT machine FROM credentials WHERE id = $1")
                    .bind(cid)
                    .fetch_optional(&mut **tx)
                    .await?
                    .and_then(|r| r.get(0));
            if pf.credentials.get(slot) != Some(cid) || own_token.is_some() {
                return Err(denied_spawn(format!(
                    "Credential {cid} for {slot}, which it does not have"
                )));
            }
        }
    }
    Ok(())
}
