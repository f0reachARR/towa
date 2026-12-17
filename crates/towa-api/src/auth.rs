//! Principals, tokens and the permission check (docs/design/api.md,
//! "認証と権限").
//!
//! A token has two principals: the authority, whose permissions bound what
//! the token may do, and the holder, who presents it (the same for an
//! ordinary token; a service holding a user's delegation for a delegated
//! one). A token made from a token only narrows: scopes a subset, expiry no
//! later, projects a subset; the holder may change, the authority never.
//! Revoking a token ends every token made from it: the chain is walked at
//! every use.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};

use serde::Serialize;
use sqlx::Row;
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

    /// The token has `scope`, or one that implies it (machines:exec implies machines:port).
    pub fn has_scope(&self, scope: Scope) -> bool {
        self.scopes.contains(&scope)
            || (scope == Scope::MachinesPort && self.scopes.contains(&Scope::MachinesExec))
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

    /// An operator acting as one: the scope, and an operator as the authority.
    pub fn is_operator(&self) -> bool {
        self.operator && self.has_scope(Scope::Operator)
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

    /// An operator's action: the scope, and an operator as the authority.
    pub fn require_operator(&self) -> ApiResult<()> {
        self.require_scope(Scope::Operator)?;
        if !self.operator {
            return Err(ApiError::denied("only an operator may do this"));
        }
        Ok(())
    }

    /// An operator's action that makes a principal: from a token that is neither narrowed to
    /// projects nor expiring, since what it makes outlives it (a new principal's token has no
    /// parent to revoke with, no expiry and every scope).
    pub fn require_full_operator(&self) -> ApiResult<()> {
        self.require_operator()?;
        if self.projects.is_some() || self.expires_ms.is_some() {
            return Err(ApiError::denied(
                "only a token neither narrowed to projects nor expiring may make a principal",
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
        match self.role(conn, project).await? {
            Some(r) if r >= role_for(scope) => Ok(()),
            // Not telling apart "no such project" and "not yours".
            _ => Err(ApiError::not_found("project")),
        }
    }

    /// An operator, or a machine's token whose authority is one: every role in every project.
    fn has_every_role(&self) -> bool {
        self.is_operator() || (self.machine.is_some() && self.authority_operator)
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
        let all: Vec<String> = if self.has_every_role() {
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

/// Checks a bearer token and its whole chain.
pub async fn authenticate(db: &Db, bearer: &str) -> ApiResult<Caller> {
    let bad = || ApiError::unauthenticated("the token is not valid");
    let (id, secret) = parse_token(bearer).ok_or_else(bad)?;
    let now = now_ms();
    let mut caller: Option<Caller> = None;
    let mut next = Some(id.to_owned());
    let mut depth = 0;
    while let Some(id) = next.take() {
        depth += 1;
        if depth > 32 {
            return Err(bad());
        }
        let r = sqlx::query(
            "SELECT t.id, t.secret_hash, t.authority, t.holder, t.parent, t.scopes, t.projects, \
             t.expires_ms, t.revoked, h.machine, a.operator, a.disabled AS a_disabled, h.disabled AS h_disabled \
             FROM tokens t JOIN principals a ON a.id = t.authority JOIN principals h ON h.id = t.holder \
             WHERE t.id = $1",
        )
        .bind(&id)
        .fetch_optional(&db.pool)
        .await?
        .ok_or_else(bad)?;
        if caller.is_none() {
            let want = r.get::<String, _>("secret_hash");
            let got = sha256_hex(secret.as_bytes());
            if !bool::from(want.as_bytes().ct_eq(got.as_bytes())) {
                return Err(bad());
            }
        }
        let revoked: i64 = r.get("revoked");
        let expires: Option<i64> = r.get("expires_ms");
        let disabled = r.get::<i64, _>("a_disabled") != 0 || r.get::<i64, _>("h_disabled") != 0;
        if revoked != 0 || expires.is_some_and(|e| e <= now) || disabled {
            return Err(bad());
        }
        if caller.is_none() {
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
            caller = Some(Caller {
                token: r.get("id"),
                authority: r.get("authority"),
                holder: r.get("holder"),
                // A machine never acts as an operator, whoever it works for.
                operator: machine.is_none() && r.get::<i64, _>("operator") != 0,
                authority_operator: r.get::<i64, _>("operator") != 0,
                scopes,
                projects,
                expires_ms: expires,
                machine,
                roles: Default::default(),
            });
        }
        next = r.get("parent");
    }
    caller.ok_or_else(bad)
}

/// Whether the caller's token and its chain are still good (for long
/// streams, which outlive the check made when they opened).
pub async fn still_valid(db: &Db, caller: &Caller) -> bool {
    let now = now_ms();
    let mut next = Some(caller.token.clone());
    let mut depth = 0;
    while let Some(id) = next.take() {
        depth += 1;
        if depth > 32 {
            return false;
        }
        let Ok(Some(r)) = sqlx::query(
            "SELECT t.parent, t.expires_ms, t.revoked, a.disabled AS a_disabled, h.disabled AS h_disabled \
             FROM tokens t JOIN principals a ON a.id = t.authority JOIN principals h ON h.id = t.holder \
             WHERE t.id = $1",
        )
        .bind(&id)
        .fetch_optional(&db.pool)
        .await
        else {
            return false;
        };
        let expired = r
            .get::<Option<i64>, _>("expires_ms")
            .is_some_and(|e| e <= now);
        if r.get::<i64, _>("revoked") != 0
            || expired
            || r.get::<i64, _>("a_disabled") != 0
            || r.get::<i64, _>("h_disabled") != 0
        {
            return false;
        }
        next = r.get("parent");
    }
    true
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
        "WITH RECURSIVE d(id) AS (SELECT CAST($1 AS TEXT) UNION SELECT m.id FROM machines m JOIN d ON m.parent = d.id) SELECT id FROM d"
    } else {
        "SELECT CAST($1 AS TEXT)"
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
    let allowed = if caller.is_operator() {
        true
    } else {
        // Walk up from `id`: it must reach the caller's token.
        let mut cur = Some(id.to_owned());
        let mut ok = false;
        let mut depth = 0;
        while let Some(t) = cur.take() {
            depth += 1;
            if depth > 32 {
                break;
            }
            if t == caller.token {
                ok = true;
                break;
            }
            let Some(r) = sqlx::query("SELECT parent FROM tokens WHERE id = $1")
                .bind(&t)
                .fetch_optional(&mut **tx)
                .await?
            else {
                break;
            };
            cur = r.get("parent");
        }
        ok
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
