//! Principals, tokens and the permission check (docs/design/api.md,
//! "認証と権限").
//!
//! A token has two principals: the authority, whose permissions bound what
//! the token may do, and the holder, who presents it (the same for an
//! ordinary token; a service holding a user's delegation for a delegated
//! one). A token made from a token only narrows: scopes a subset, expiry no
//! later, projects a subset; the holder may change (to any principal from an operator's
//! token, to a service from any other), the authority never.
//! Revoking a token ends every token made from it: the chain is walked at
//! every use.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};

use serde::Serialize;
use sqlx::Row;
use sqlx::any::AnyRow;
use subtle::ConstantTimeEq;

use crate::db::{Db, Tx, flag, now_ms};
use crate::error::{ApiError, ApiResult, Kind};
use crate::events::Actor;
use crate::ids::{new_id, new_secret, sha256_hex};

crate::str_enum! {
    /// What a token may do.
    pub enum Scope {
        MachinesRead = "machines:read",
        MachinesWrite = "machines:write",
        /// Exec, PTY sessions and files in a machine: root in it, so apart from
        /// machines:write (docs/design/machine-ops.md).
        MachinesExec = "machines:exec",
        /// TCP connections to ports on a machine's loopback (data plane tokens for `port`
        /// only): for a gateway that forwards ports but runs nothing. machines:exec implies it
        /// (whoever may exec can run a relay).
        MachinesPort = "machines:port",
        ImagesWrite = "images:write",
        ProjectsAdmin = "projects:admin",
        TokensWrite = "tokens:write",
        /// Reading and listing one's own Credentials. credentials:write implies it.
        CredentialsRead = "credentials:read",
        /// Revoking one's own Credentials (stage 1e). Registering them, and the egress
        /// resources, are an operator's (docs/design/egress.md).
        CredentialsWrite = "credentials:write",
        /// Grants: allow rules with an expiry, for a machine (a project admin's).
        EgressGrant = "egress:grant",
        Operator = "operator",
    }
}

crate::str_enum! {
    /// What a principal is.
    pub enum PrincipalKind {
        Human = "human",
        Service = "service",
        Agent = "agent",
        /// A machine that makes machines (ADR 6): the holder of its own token, made and
        /// disabled by towa with the machine; it holds no other token and is no member.
        Machine = "machine",
    }
}

crate::str_enum! {
    /// A role in a project; each includes the ones before it (the order of the variants).
    pub enum Role {
        Viewer = "viewer",
        Member = "member",
        Admin = "admin",
    }
}

/// The role each scope needs in the project it acts on.
pub fn role_for(scope: Scope) -> Role {
    match scope {
        Scope::MachinesRead => Role::Viewer,
        Scope::ProjectsAdmin | Scope::EgressGrant => Role::Admin,
        Scope::MachinesWrite
        | Scope::MachinesExec
        | Scope::MachinesPort
        | Scope::ImagesWrite
        | Scope::TokensWrite
        | Scope::CredentialsRead
        | Scope::CredentialsWrite
        | Scope::Operator => Role::Member,
    }
}

/// Who calls, from a valid token.
#[derive(Clone, Debug)]
pub struct Caller {
    pub token: String,
    pub authority: String,
    pub holder: String,
    pub operator: bool,
    pub scopes: BTreeSet<Scope>,
    /// None: every project the authority may use.
    pub projects: Option<BTreeSet<String>>,
    pub expires_ms: Option<i64>,
    /// The holder is a machine (ADR 6): it acts for that machine and reaches only the machines it
    /// made and theirs.
    pub machine: Option<String>,
    /// The authority is an operator, who has every role in every project: what a machine's
    /// token, which never acts as an operator, still counts as its role.
    pub authority_operator: bool,
    /// The authority's role in each project looked up so far: once per project for the
    /// request this caller is made for (a long stream takes a `fresh` copy to look again).
    roles: Arc<Mutex<HashMap<String, Option<Role>>>>,
}

impl Caller {
    pub fn actor(&self) -> Actor {
        Actor {
            authority: Some(self.authority.clone()),
            holder: Some(self.holder.clone()),
            token: Some(self.token.clone()),
        }
    }

    /// The token has `scope`, or one that implies it (machines:exec implies machines:port,
    /// credentials:write credentials:read).
    pub fn has_scope(&self, scope: Scope) -> bool {
        let implied = match scope {
            Scope::MachinesPort => Some(Scope::MachinesExec),
            Scope::CredentialsRead => Some(Scope::CredentialsWrite),
            _ => None,
        };
        self.scopes.contains(&scope) || implied.is_some_and(|s| self.scopes.contains(&s))
    }

    /// Whether the token reaches `project` (None: something of no project, which it does).
    pub fn reaches(&self, project: Option<&str>) -> bool {
        match (project, &self.projects) {
            (Some(p), Some(mine)) => mine.contains(p),
            _ => true,
        }
    }

    /// Whether the caller acts on its authority's own `owner`'s resource (a Credential, a
    /// login) with `scope`: the authority is the owner, the token has the scope and reaches
    /// the project the resource is shared with, if any.
    pub fn owns(&self, owner: &str, project: Option<&str>, scope: Scope) -> bool {
        self.authority == owner && self.has_scope(scope) && self.reaches(project)
    }

    /// An operator acting as one: the scope, an operator as the authority, and a token not
    /// narrowed to projects (one that is acts as a member of them: `member_floor`).
    pub fn is_operator(&self) -> bool {
        self.operator && self.has_scope(Scope::Operator) && self.projects.is_none()
    }

    /// An operator's token narrowed to projects: no operator, but at least a member of each
    /// project it reaches, whether or not the operator is in its members.
    fn member_floor(&self) -> bool {
        self.operator && self.has_scope(Scope::Operator) && self.projects.is_some()
    }

    pub fn require_scope(&self, scope: Scope) -> ApiResult<()> {
        if self.has_scope(scope) {
            Ok(())
        } else {
            Err(ApiError::denied(format!(
                "the token lacks the scope {scope}"
            )))
        }
    }

    /// An operator's action: the scope, an operator as the authority, and a token not narrowed
    /// to projects.
    pub fn require_operator(&self) -> ApiResult<()> {
        self.require_scope(Scope::Operator)?;
        if !self.operator {
            return Err(ApiError::denied("only an operator may do this"));
        }
        if self.projects.is_some() {
            return Err(ApiError::denied(
                "a token narrowed to projects acts as a member of them, not as an operator",
            ));
        }
        Ok(())
    }

    /// An operator's action that makes a principal: from a token that does not expire either,
    /// since what it makes outlives it (a new principal's token has no parent to revoke with,
    /// no expiry and every scope).
    pub fn require_full_operator(&self) -> ApiResult<()> {
        self.require_operator()?;
        if self.expires_ms.is_some() {
            return Err(ApiError::denied(
                "only a token that does not expire may make a principal",
            ));
        }
        Ok(())
    }

    /// `scope` in `project`: the token's scope and project restriction, and
    /// the authority's role there (operators have every role).
    pub async fn require(&self, db: &Db, project: &str, scope: Scope) -> ApiResult<()> {
        self.require_in(&db.pool, project, scope).await
    }

    /// `require`, looking the role up on `conn` (a transaction's, say).
    pub async fn require_in<'c, E>(&self, conn: E, project: &str, scope: Scope) -> ApiResult<()>
    where
        E: sqlx::Executor<'c, Database = sqlx::Any>,
    {
        self.require_scope(scope)?;
        if let Some(p) = &self.projects
            && !p.contains(project)
        {
            // As for a project that is not there: a token does not learn
            // which names exist beyond its reach.
            return Err(ApiError::not_found("project"));
        }
        if self.has_every_role() {
            return Ok(());
        }
        let mut role = self.role(conn, project).await?;
        if self.member_floor() {
            role = Some(role.map_or(Role::Member, |r| r.max(Role::Member)));
        }
        match role {
            Some(r) if r >= role_for(scope) => Ok(()),
            // Not telling apart "no such project" and "not yours".
            _ => Err(ApiError::not_found("project")),
        }
    }

    /// An operator, or a machine's token whose authority is one: every role in every project.
    /// The latter holds even for a machine made from an operator's narrowed token (a member of
    /// its projects only): no escalation while MACHINE_SCOPES need no more than a member.
    pub fn has_every_role(&self) -> bool {
        self.is_operator() || (self.machine.is_some() && self.authority_operator)
    }

    /// Whether the caller has a role in every project its token reaches: `has_every_role`, or
    /// an operator's narrowed token (a member of each). The token's narrowing still applies.
    pub fn sees_every_project(&self) -> bool {
        self.has_every_role() || self.member_floor()
    }

    /// The authority's role in `project`, looked up once per caller.
    async fn role<'c, E>(&self, conn: E, project: &str) -> ApiResult<Option<Role>>
    where
        E: sqlx::Executor<'c, Database = sqlx::Any>,
    {
        if let Some(r) = self.roles.lock().expect("not poisoned").get(project) {
            return Ok(*r);
        }
        let role = sqlx::query("SELECT role FROM members WHERE project = $1 AND principal = $2")
            .bind(project)
            .bind(&self.authority)
            .fetch_optional(conn)
            .await?
            .and_then(|r| Role::parse(&r.get::<String, _>(0)));
        self.roles
            .lock()
            .expect("not poisoned")
            .insert(project.to_owned(), role);
        Ok(role)
    }

    /// This caller with no role looked up yet: for what outlives a request (a stream).
    pub fn fresh(&self) -> Caller {
        Caller {
            roles: Default::default(),
            ..self.clone()
        }
    }

    /// The projects this caller can see.
    pub async fn visible_projects(&self, db: &Db) -> ApiResult<Vec<String>> {
        let all: Vec<String> = if self.sees_every_project() {
            sqlx::query("SELECT id FROM projects")
                .fetch_all(&db.pool)
                .await?
                .iter()
                .map(|r| r.get(0))
                .collect()
        } else {
            sqlx::query("SELECT project FROM members WHERE principal = $1")
                .bind(&self.authority)
                .fetch_all(&db.pool)
                .await?
                .iter()
                .map(|r| r.get(0))
                .collect()
        };
        Ok(all
            .into_iter()
            .filter(|p| self.projects.as_ref().is_none_or(|s| s.contains(p)))
            .collect())
    }
}

fn parse_token(s: &str) -> Option<(&str, &str)> {
    let rest = s.strip_prefix("towa_")?;
    let (kind, rest) = rest.split_at_checked(4)?;
    // The ID is `tok_<20>`; the secret follows after `_`.
    if kind != "tok_" {
        return None;
    }
    let (id_tail, secret) = rest.split_once('_')?;
    if id_tail.len() != 20 || secret.is_empty() {
        return None;
    }
    let id = &s["towa_".len().."towa_".len() + 4 + 20];
    Some((id, secret))
}

/// The longest chain of tokens (a token, its parent, and so on) that is used: a longer one, or
/// a cycle, is refused.
const MAX_CHAIN: i64 = 32;

/// The chain of the token `$1`: it and each parent up to one without, nearest first (`depth`
/// from 1), one link past `MAX_CHAIN` at most. A parent that is not there is a row with no
/// token; a principal that is not there, one with no principal's columns.
macro_rules! chain_cte {
    () => {
        "WITH RECURSIVE chain(id, depth) AS (SELECT CAST($1 AS TEXT), CAST(1 AS BIGINT) \
         UNION ALL SELECT t.parent, c.depth + 1 FROM chain c JOIN tokens t ON t.id = c.id \
         WHERE t.parent IS NOT NULL AND c.depth <= $2) "
    };
}

/// Each link of a chain with what checking it takes, in one query.
const CHAIN: &str = concat!(
    chain_cte!(),
    "SELECT c.depth, t.id, t.secret_hash, t.authority, t.holder, t.parent, t.scopes, t.projects, \
     t.expires_ms, t.revoked, h.machine, a.operator, a.disabled AS a_disabled, h.disabled AS h_disabled \
     FROM chain c LEFT JOIN tokens t ON t.id = c.id LEFT JOIN principals a ON a.id = t.authority \
     LEFT JOIN principals h ON h.id = t.holder ORDER BY c.depth"
);

/// The IDs of a chain, nearest first.
const CHAIN_IDS: &str = concat!(chain_cte!(), "SELECT id FROM chain ORDER BY depth");

/// The links of `id`'s chain, if every one is there and good now (not revoked, not expired,
/// both principals there and not disabled) and the last has no parent; None otherwise.
async fn good_chain(db: &Db, id: &str) -> Result<Option<Vec<AnyRow>>, sqlx::Error> {
    let rows = sqlx::query(CHAIN)
        .bind(id)
        .bind(MAX_CHAIN)
        .fetch_all(&db.pool)
        .await?;
    let now = now_ms();
    // Whether the link is there and good now, and whether it is a root (has no parent).
    let good = |r: &AnyRow| -> Option<(bool, bool)> {
        let parent: Option<String> = r.try_get("parent").ok()?;
        let _: String = r.try_get::<Option<String>, _>("id").ok().flatten()?;
        let a_disabled: i64 = r.try_get::<Option<i64>, _>("a_disabled").ok().flatten()?;
        let h_disabled: i64 = r.try_get::<Option<i64>, _>("h_disabled").ok().flatten()?;
        let revoked: i64 = r.try_get::<Option<i64>, _>("revoked").ok().flatten()?;
        let expires: Option<i64> = r.try_get("expires_ms").ok()?;
        let ok =
            revoked == 0 && expires.is_none_or(|e| e > now) && a_disabled == 0 && h_disabled == 0;
        Some((ok, parent.is_none()))
    };
    // Every link good, the chain whole (each the parent of the one before), the last a root.
    let whole = !rows.is_empty()
        && rows.len() as i64 <= MAX_CHAIN
        && rows.iter().enumerate().all(|(i, r)| {
            let last = i + 1 == rows.len();
            matches!(good(r), Some((true, root)) if root == last)
        });
    Ok(whole.then_some(rows))
}

/// Checks a bearer token and its whole chain.
pub async fn authenticate(db: &Db, bearer: &str) -> ApiResult<Caller> {
    let bad = || ApiError::unauthenticated("the token is not valid");
    let (id, secret) = parse_token(bearer).ok_or_else(bad)?;
    let rows = good_chain(db, id).await?.ok_or_else(bad)?;
    let r = &rows[0];
    let want = r.get::<String, _>("secret_hash");
    let got = sha256_hex(secret.as_bytes());
    if !bool::from(want.as_bytes().ct_eq(got.as_bytes())) {
        return Err(bad());
    }
    // A scope this version does not know (from a newer one) gives nothing.
    let scopes: BTreeSet<Scope> =
        serde_json::from_str::<Vec<String>>(&r.get::<String, _>("scopes"))
            .map_err(ApiError::internal)?
            .iter()
            .filter_map(|s| Scope::parse(s))
            .collect();
    let projects: Option<BTreeSet<String>> = r
        .get::<Option<String>, _>("projects")
        .map(|p| serde_json::from_str(&p))
        .transpose()
        .map_err(ApiError::internal)?;
    let machine: Option<String> = r.get("machine");
    let operator = r.get::<Option<i64>, _>("operator").unwrap_or(0) != 0;
    Ok(Caller {
        token: r.get("id"),
        authority: r.get("authority"),
        holder: r.get("holder"),
        // A machine never acts as an operator, whoever it works for.
        operator: machine.is_none() && operator,
        authority_operator: operator,
        scopes,
        projects,
        expires_ms: r.get("expires_ms"),
        machine,
        roles: Default::default(),
    })
}

/// Whether the caller's token and its chain are still good (for long
/// streams, which outlive the check made when they opened).
pub async fn still_valid(db: &Db, caller: &Caller) -> bool {
    matches!(good_chain(db, &caller.token).await, Ok(Some(_)))
}

/// What a new token may hold.
#[derive(Clone, Debug, Default)]
pub struct TokenSpec {
    pub scopes: BTreeSet<Scope>,
    pub projects: Option<BTreeSet<String>>,
    pub expires_ms: Option<i64>,
    pub holder: Option<String>,
    pub description: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct IssuedToken {
    pub id: String,
    /// Shown once; only its hash is kept.
    pub token: String,
}

/// A token made from `caller`'s, narrowing it.
pub async fn issue(tx: &mut Tx<'_>, caller: &Caller, spec: TokenSpec) -> ApiResult<IssuedToken> {
    caller.require_scope(Scope::TokensWrite)?;
    for s in &spec.scopes {
        if !caller.has_scope(*s) {
            return Err(ApiError::invalid(
                "scopes",
                format!("the token lacks {s}: a new token only narrows"),
            ));
        }
    }
    let projects = match (&caller.projects, spec.projects) {
        (None, p) => p,
        (Some(mine), None) => Some(mine.clone()),
        (Some(mine), Some(p)) => {
            if !p.is_subset(mine) {
                return Err(ApiError::invalid("projects", "a new token only narrows"));
            }
            Some(p)
        }
    };
    let expires_ms = match (caller.expires_ms, spec.expires_ms) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    let holder = spec.holder.unwrap_or_else(|| caller.holder.clone());
    if holder != caller.holder {
        // Another principal is named the holder (and so in the events): any by an operator,
        // a service only by anyone else (a user delegating to a service; to a person or a
        // principal of kind agent, never).
        // Refused alike whether the principal is missing or of another kind, so that no one
        // learns which principals exist.
        if !caller.is_operator() {
            let service = sqlx::query(
                "SELECT id FROM principals WHERE id = $1 AND disabled = 0 AND kind = $2",
            )
            .bind(&holder)
            .bind(PrincipalKind::Service.as_str())
            .fetch_optional(&mut **tx)
            .await?;
            if service.is_none() {
                return Err(ApiError::denied(
                    "only an operator names a principal other than a service as a token's holder",
                ));
            }
        }
        // A machine's principal holds its own token only.
        let exists = sqlx::query(
            "SELECT id FROM principals WHERE id = $1 AND disabled = 0 AND machine IS NULL",
        )
        .bind(&holder)
        .fetch_optional(&mut **tx)
        .await?;
        if exists.is_none() {
            return Err(ApiError::invalid("holder", "no such principal"));
        }
    }
    insert_token(
        tx,
        &caller.authority,
        &holder,
        Some(&caller.token),
        &spec.scopes,
        projects.as_ref(),
        expires_ms,
        &spec.description,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn insert_token(
    tx: &mut Tx<'_>,
    authority: &str,
    holder: &str,
    parent: Option<&str>,
    scopes: &BTreeSet<Scope>,
    projects: Option<&BTreeSet<String>>,
    expires_ms: Option<i64>,
    description: &str,
) -> ApiResult<IssuedToken> {
    let id = new_id("tok");
    let secret = new_secret();
    sqlx::query(
        "INSERT INTO tokens (id, secret_hash, authority, holder, parent, scopes, projects, \
         expires_ms, revoked, description, created_ms) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 0, $9, $10)",
    )
    .bind(&id)
    .bind(sha256_hex(secret.as_bytes()))
    .bind(authority)
    .bind(holder)
    .bind(parent)
    .bind(serde_json::to_string(scopes).expect("JSON"))
    .bind(projects.map(|p| serde_json::to_string(p).expect("JSON")))
    .bind(expires_ms)
    .bind(description)
    .bind(now_ms())
    .execute(&mut **tx)
    .await?;
    Ok(IssuedToken {
        token: format!("towa_{id}_{secret}"),
        id,
    })
}

/// The scopes of a machine's token: its descendants, read, changed and entered.
pub const MACHINE_SCOPES: &[Scope] = &[
    Scope::MachinesRead,
    Scope::MachinesWrite,
    Scope::MachinesExec,
];

/// A token for `machine` (ADR 6): its egress principal's authority, held by a principal of
/// its own (kind `machine`), in its project only. It lives as long as the machine: no expiry,
/// no parent (the token that made the machine may end before it); it ends when the machine
/// is deleted or its Credential revoked. It never has a scope the creating token lacks.
pub async fn issue_machine_token(
    tx: &mut Tx<'_>,
    creator: &Caller,
    project: &str,
    machine: &str,
) -> ApiResult<IssuedToken> {
    let scopes: BTreeSet<Scope> = MACHINE_SCOPES.iter().copied().collect();
    if let Some(s) = scopes.iter().find(|s| !creator.has_scope(**s)) {
        return Err(ApiError::denied(format!(
            "the token lacks {s}, which the machine's token would have"
        )));
    }
    let projects = BTreeSet::from([project.to_owned()]);
    let authority = creator.authority.as_str();
    let holder = new_id("prn");
    sqlx::query(
        "INSERT INTO principals (id, name, kind, operator, disabled, created_ms, machine) VALUES ($1, $2, $3, 0, 0, $4, $5)",
    )
    .bind(&holder)
    .bind(format!("machine-{machine}"))
    .bind(PrincipalKind::Machine.as_str())
    .bind(now_ms())
    .bind(machine)
    .execute(&mut **tx)
    .await?;
    let t = insert_token(
        tx,
        authority,
        &holder,
        None,
        &scopes,
        Some(&projects),
        None,
        &format!("the token of machine {machine}"),
    )
    .await?;
    Ok(t)
}

/// A machine's principal and with it its token end (ADR 6); with `lineage`, those of every
/// machine below it as well (they were made with its authority).
pub async fn end_machine_principal(
    tx: &mut Tx<'_>,
    machine: &str,
    lineage: bool,
) -> Result<(), sqlx::Error> {
    let machines = if lineage {
        crate::tree::self_and_below("$1")
    } else {
        "SELECT CAST($1 AS TEXT)".to_owned()
    };
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE principals SET disabled = 1 WHERE machine IN ({machines})"
    )))
    .bind(machine)
    .execute(&mut **tx)
    .await?;
    // Only the two fixed statements above.
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE tokens SET revoked = 1 WHERE holder IN (SELECT id FROM principals WHERE machine IN ({machines}))"
    )))
    .bind(machine)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Revokes the caller's token or one made from it (down the chain), or any
/// token for an operator. A narrowed token cannot revoke its parent.
pub async fn revoke(tx: &mut Tx<'_>, caller: &Caller, id: &str) -> ApiResult<()> {
    caller.require_scope(Scope::TokensWrite)?;
    let allowed = caller.is_operator() || {
        // `id`'s chain must reach the caller's token.
        sqlx::query(CHAIN_IDS)
            .bind(id)
            .bind(MAX_CHAIN)
            .fetch_all(&mut **tx)
            .await?
            .iter()
            .any(|r| r.get::<String, _>(0) == caller.token)
    };
    if !allowed {
        return Err(ApiError::not_found("token"));
    }
    let n = sqlx::query("UPDATE tokens SET revoked = 1 WHERE id = $1")
        .bind(id)
        .execute(&mut **tx)
        .await?
        .rows_affected();
    if n == 0 {
        return Err(ApiError::not_found("token"));
    }
    Ok(())
}

/// Makes a principal; `operator` principals act on every project.
pub async fn create_principal(
    tx: &mut Tx<'_>,
    name: &str,
    kind: PrincipalKind,
    operator: bool,
) -> ApiResult<String> {
    // No `_`: a name never reads as an ID (`prn_...`), which is looked up
    // in the same place.
    let ok = !name.is_empty()
        && name.len() <= 100
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-.@".contains(&b));
    if !ok {
        return Err(ApiError::invalid(
            "name",
            "1 to 100 of letters, digits, '-', '.' and '@'",
        ));
    }
    // A machine's list names principals and this keyword in one place (crate::sharing).
    if name.eq_ignore_ascii_case(crate::sharing::PROJECT) {
        return Err(ApiError::invalid(
            "name",
            format!(
                "{} is reserved (a machine's list uses it for the whole project)",
                crate::sharing::PROJECT
            ),
        ));
    }
    let id = new_id("prn");
    let r = sqlx::query(
        "INSERT INTO principals (id, name, kind, operator, disabled, created_ms) VALUES ($1, $2, $3, $4, 0, $5)",
    )
    .bind(&id)
    .bind(name)
    .bind(kind.as_str())
    .bind(flag(operator))
    .bind(now_ms())
    .execute(&mut **tx)
    .await;
    match r {
        Ok(_) => Ok(id),
        Err(e) if crate::db::is_unique_violation(&e) => Err(ApiError::conflict(
            Kind::AlreadyExists,
            "a principal has this name",
        )),
        Err(e) => Err(e.into()),
    }
}

/// A token for `principal` with every scope it may hold, made outside the
/// API (bootstrap, and a principal's first token from an operator).
pub async fn root_token(
    tx: &mut Tx<'_>,
    principal: &str,
    operator: bool,
    description: &str,
) -> ApiResult<IssuedToken> {
    let scopes: BTreeSet<Scope> = Scope::ALL
        .iter()
        .copied()
        .filter(|s| operator || *s != Scope::Operator)
        .collect();
    insert_token(
        tx,
        principal,
        principal,
        None,
        &scopes,
        None,
        None,
        description,
    )
    .await
}

/// The first operator and their token, written straight to the database.
pub async fn bootstrap(db: &Db, name: &str) -> ApiResult<(String, IssuedToken)> {
    let mut tx = db.begin().await?;
    let id = create_principal(&mut tx, name, PrincipalKind::Human, true).await?;
    let token = root_token(&mut tx, &id, true, "bootstrap").await?;
    tx.commit().await?;
    Ok((id, token))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_parse() {
        let id = new_id("tok");
        let t = format!("towa_{id}_{}", new_secret());
        let (pid, secret) = parse_token(&t).unwrap();
        assert_eq!(pid, id);
        assert_eq!(secret.len(), 43);
        assert!(parse_token("towa_tok_short_x").is_none());
        assert!(parse_token("bearer").is_none());
    }
}
