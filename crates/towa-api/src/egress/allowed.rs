//! What a project's members may choose for a machine's egress without egress:grant: the
//! project's default profile, and the profiles and rulesets in its allowed lists
//! (docs/design/egress.md, "Project が許す profile と ruleset").

use std::collections::BTreeSet;

use serde_json::Value;
use sqlx::Row;

use super::{Fields, ResourceKind};
use crate::auth::{Caller, Scope};
use crate::db::Tx;
use crate::error::{ApiError, ApiResult};

/// The project's allowed list of `kind` (profiles or rulesets), sorted.
pub(crate) async fn list<'c, E>(
    conn: E,
    project: &str,
    kind: ResourceKind,
) -> ApiResult<Vec<String>>
where
    E: sqlx::Executor<'c, Database = sqlx::Any>,
{
    Ok(sqlx::query(
        "SELECT name FROM project_egress_allowed WHERE project = $1 AND kind = $2 ORDER BY name",
    )
    .bind(project)
    .bind(kind.as_str())
    .fetch_all(conn)
    .await?
    .iter()
    .map(|r| r.get(0))
    .collect())
}

/// The names asked for as `field` of a project's change: a list of strings (null: none).
pub(crate) fn names(body: &Value, field: &str) -> ApiResult<Option<BTreeSet<String>>> {
    match body.get(field) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(BTreeSet::new())),
        Some(v) => {
            let names: Vec<String> = serde_json::from_value(v.clone())
                .map_err(|_| ApiError::invalid(field, format!("{field} is a list of names")))?;
            if names.len() > 100 {
                return Err(ApiError::invalid(field, "at most 100 names"));
            }
            Ok(Some(names.into_iter().collect()))
        }
    }
}

/// Replaces the project's allowed list of `kind` with `names`, each a resource there is. The
/// caller holds the egress version's row (`hold_version`), as the deletion of a resource does,
/// so that the check holds at commit.
pub(crate) async fn replace(
    tx: &mut Tx<'_>,
    project: &str,
    kind: ResourceKind,
    names: &BTreeSet<String>,
) -> ApiResult<()> {
    let field = format!("allowed_{}", kind.section());
    for name in names {
        let found = sqlx::query("SELECT name FROM egress_resources WHERE kind = $1 AND name = $2")
            .bind(kind.as_str())
            .bind(name)
            .fetch_optional(&mut **tx)
            .await?;
        if found.is_none() {
            return Err(ApiError::invalid(
                &field,
                format!("no egress {kind} {name}"),
            ));
        }
    }
    sqlx::query("DELETE FROM project_egress_allowed WHERE project = $1 AND kind = $2")
        .bind(project)
        .bind(kind.as_str())
        .execute(&mut **tx)
        .await?;
    for name in names {
        sqlx::query("INSERT INTO project_egress_allowed (project, kind, name) VALUES ($1, $2, $3)")
            .bind(project)
            .bind(kind.as_str())
            .bind(name)
            .execute(&mut **tx)
            .await?;
    }
    Ok(())
}

/// A machine's egress field as chosen by `caller`: a profile or ruleset outside what the
/// project allows (its default profile, its allowed lists) needs egress:grant in the project.
/// What the machine has already (`before`, for a change) may stay.
pub(crate) async fn check_choice(
    tx: &mut Tx<'_>,
    caller: &Caller,
    project: &str,
    f: &Fields,
    before: Option<&Fields>,
) -> ApiResult<()> {
    let default: Option<String> = sqlx::query("SELECT default_profile FROM projects WHERE id = $1")
        .bind(project)
        .fetch_one(&mut **tx)
        .await?
        .get(0);
    let kept_profile = before.is_some_and(|b| b.profile == f.profile);
    let mut outside: Vec<String> = vec![];
    if !kept_profile && default.as_deref() != Some(f.profile.as_str()) {
        let profiles = list(&mut **tx, project, ResourceKind::Profiles).await?;
        if !profiles.contains(&f.profile) {
            outside.push(format!("profile {}", f.profile));
        }
    }
    let kept: BTreeSet<&String> = before.iter().flat_map(|b| &b.rulesets).collect();
    if f.rulesets.iter().any(|r| !kept.contains(r)) {
        let rulesets = list(&mut **tx, project, ResourceKind::Rulesets).await?;
        outside.extend(
            f.rulesets
                .iter()
                .filter(|r| !kept.contains(r) && !rulesets.contains(r))
                .map(|r| format!("ruleset {r}")),
        );
    }
    if outside.is_empty()
        || caller
            .require_in(&mut **tx, project, Scope::EgressGrant)
            .await
            .is_ok()
    {
        return Ok(());
    }
    Err(ApiError::denied(format!(
        "{} not allowed in the project: choosing it needs egress:grant",
        outside.join(", ")
    )))
}
