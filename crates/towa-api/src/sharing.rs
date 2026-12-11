//! Who may operate a machine (docs/design/sharing.md): its tree's list of principals it is
//! shared with (`shared_with`). Empty: a personal machine, which its egress principal alone
//! operates and which may hold their own Credentials. Anything in it: a shared machine, which
//! holds the project's Credentials only.
//!
//! Only a root machine (one without a parent) has a list of its own; its descendants follow
//! it. Each machine's row holds the list of its tree's root (`machines.shared_with`, JSON
//! text): a child takes it when made, and a change of the root's list is written to the whole
//! tree in the same transaction, with the root's row locked. So the row of any machine says
//! what its root says, and readers (the permission check, the egress assembly, towa-broker)
//! need no walk.

use serde_json::Value;
use sqlx::Row;
use sqlx::any::AnyRow;

use crate::api::machines::MAX_DEPTH;
use crate::auth::{Caller, PrincipalKind};
use crate::db::Tx;
use crate::error::{ApiError, ApiResult};

/// The entry that shares a machine with everyone who has the role in its project.
pub const PROJECT: &str = "project";

/// The list's name, in a machine's answer and in requests.
pub const FIELD: &str = "shared_with";

/// A list as stored (JSON text, written by towa only; an unreadable one counts as empty here,
/// which lets only the egress principal operate, and as shared in `shared`).
pub fn parse(text: &str) -> Vec<String> {
    serde_json::from_str(text).unwrap_or_default()
}

/// Whether a stored list shares its tree, for what hands out Credentials (the egress
/// assembly, towa-broker): an unreadable one counts as shared, so that no personal Credential
/// goes out on it.
pub fn shared(text: &str) -> bool {
    serde_json::from_str::<Vec<String>>(text).map_or(true, |l| !l.is_empty())
}

/// A stored list in one form, for the source API's bindings (crate::source_api::assign): a
/// binding changes whenever the list does. Each entry once, sorted, each with its length (8
/// bytes) before it; nothing for a personal tree. An unreadable list (shared, in `shared`) has
/// a form no list has.
pub fn canonical(text: &str) -> Vec<u8> {
    match serde_json::from_str::<Vec<String>>(text) {
        Ok(list) => canonical_list(&list),
        Err(_) => UNREADABLE.to_vec(),
    }
}

/// `canonical` of a list already read.
pub fn canonical_list(list: &[String]) -> Vec<u8> {
    let mut list: Vec<&str> = list.iter().map(String::as_str).collect();
    list.sort_unstable();
    list.dedup();
    let mut out = vec![];
    for e in list {
        out.extend_from_slice(&(e.len() as u64).to_be_bytes());
        out.extend_from_slice(e.as_bytes());
    }
    out
}

/// Shorter than any entry's length: no list's form.
const UNREADABLE: &[u8] = b"?";

pub fn to_text(list: &[String]) -> String {
    serde_json::to_string(list).expect("JSON")
}

/// The list as JSON, for a machine's answer.
pub fn json(text: &str) -> Value {
    Value::from(parse(text))
}

/// Whether the caller may operate a machine with this egress principal and list: the egress
/// principal (and any token with their authority: a delegation, a machine's token), whoever is
/// in the list, everyone with the role if `project` is in it, and an operator.
/// The project role is checked before this.
pub fn operates(caller: &Caller, egress_principal: &str, list: &[String]) -> bool {
    caller.is_operator()
        || caller.authority == egress_principal
        || list.iter().any(|e| e == PROJECT || *e == caller.authority)
}

/// The root of a machine's tree: its ancestor without a parent (itself if it has none).
/// The depth of a tree is bounded (`MAX_DEPTH`); a longer walk is refused.
pub async fn root_of(tx: &mut Tx<'_>, id: &str) -> ApiResult<String> {
    let mut cur = id.to_owned();
    for _ in 0..=MAX_DEPTH {
        let parent: Option<String> = sqlx::query("SELECT parent FROM machines WHERE id = $1")
            .bind(&cur)
            .fetch_optional(&mut **tx)
            .await?
            .ok_or_else(|| ApiError::not_found("machine"))?
            .get(0);
        match parent {
            Some(p) => cur = p,
            None => return Ok(cur),
        }
    }
    Err(ApiError::internal(
        "a line of machines deeper than any spawn policy allows",
    ))
}

/// Locks the root's row and reads its list. In every transaction that reads a tree's list to
/// bind a Credential, and in the one that changes it, after the egress version (the order
/// every writer takes): a binding and a change of the list do not both pass on what the
/// other has not written yet.
pub async fn lock_root(tx: &mut Tx<'_>, id: &str) -> ApiResult<(String, Vec<String>)> {
    let root = root_of(tx, id).await?;
    sqlx::query("UPDATE machines SET shared_with = shared_with WHERE id = $1")
        .bind(&root)
        .execute(&mut **tx)
        .await?;
    let text: String = sqlx::query("SELECT shared_with FROM machines WHERE id = $1")
        .bind(&root)
        .fetch_one(&mut **tx)
        .await?
        .get(0);
    // Read strictly: an unreadable list would pass for a personal one here, where a binding or
    // a change of the list is decided.
    let list = serde_json::from_str(&text).map_err(|_| {
        ApiError::internal(format!("the list of the machine {root} cannot be read"))
    })?;
    Ok((root, list))
}

/// Whether the caller may operate the machine of this row (`operates`).
pub fn operates_row(caller: &Caller, row: &AnyRow) -> bool {
    operates(
        caller,
        &row.get::<String, _>("egress_principal"),
        &parse(&row.get::<String, _>("shared_with")),
    )
}

/// `shared_with` as a request gives it: absent (or null), or a list of strings.
pub fn asked(body: &Value) -> ApiResult<Option<Vec<String>>> {
    match body.get(FIELD) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => serde_json::from_value(v.clone()).map(Some).map_err(|_| {
            ApiError::invalid(
                FIELD,
                format!("a list of principals (IDs or names) and {PROJECT}"),
            )
        }),
    }
}

/// A list as asked for, as stored: principals by ID, each once, or `project` alone (which
/// lets them all in). A principal must be a member of the project, not disabled, and no
/// machine's; the egress principal operates the machine anyway, and is left out (kept, it
/// would make a personal machine shared). Who leaves the project or is disabled later stays.
pub async fn resolve(
    tx: &mut Tx<'_>,
    project: &str,
    egress_principal: &str,
    asked: &[String],
) -> ApiResult<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    for entry in asked {
        let id = if entry == PROJECT {
            entry.clone()
        } else {
            principal(tx, project, entry).await?
        };
        if id != egress_principal && !out.contains(&id) {
            out.push(id);
        }
    }
    if out.iter().any(|e| e == PROJECT) {
        out = vec![PROJECT.to_owned()];
    }
    Ok(out)
}

/// A principal a list may name, by ID or name.
async fn principal(tx: &mut Tx<'_>, project: &str, entry: &str) -> ApiResult<String> {
    let unfit = |why: &str| ApiError::invalid(FIELD, format!("{entry}: {why}"));
    let r = sqlx::query("SELECT id, kind, disabled FROM principals WHERE id = $1 OR name = $1")
        .bind(entry)
        .fetch_optional(&mut **tx)
        .await?
        .ok_or_else(|| unfit("no such principal"))?;
    let id: String = r.get(0);
    if r.get::<String, _>(1) == PrincipalKind::Machine.as_str() {
        return Err(unfit("a machine's principal operates no machine by a list"));
    }
    if r.get::<i64, _>(2) != 0 {
        return Err(unfit("disabled"));
    }
    let member = sqlx::query("SELECT 1 FROM members WHERE project = $1 AND principal = $2")
        .bind(project)
        .bind(&id)
        .fetch_optional(&mut **tx)
        .await?
        .is_some();
    if !member {
        return Err(unfit("not a member of the machine's project"));
    }
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lists_form_changes_with_its_members_only() {
        let form = |l: &[&str]| {
            canonical(&to_text(
                &l.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            ))
        };
        assert!(form(&[]).is_empty());
        assert_eq!(
            form(&["prn_b", "prn_c"]),
            form(&["prn_c", "prn_b", "prn_b"])
        );
        for (a, b) in [
            (&["prn_b"][..], &["prn_c"][..]),
            (&["prn_b"], &[PROJECT]),
            (&["prn_b"], &["prn_b", "prn_c"]),
            (&["prn_bp", "rn_c"], &["prn_b", "prn_c"]),
            (&[], &["prn_b"]),
        ] {
            assert_ne!(form(a), form(b), "{a:?} {b:?}");
        }
        assert_ne!(canonical("not json"), form(&[]));
        assert!(shared("not json"));
    }
}
