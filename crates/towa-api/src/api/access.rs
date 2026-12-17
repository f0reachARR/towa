//! Who reaches a project's resource by its ID: the project's role and the token's scope and
//! projects, a machine's token's line (ADR 6), and a machine's list (docs/design/sharing.md).

use sqlx::Row;
use sqlx::any::AnyRow;

use super::AppState;
use crate::auth::{Caller, Scope};
use crate::db::Tx;
use crate::error::{ApiError, ApiResult};

/// The tables of resources that belong to a project.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Table {
    Images,
    Templates,
    Machines,
    Operations,
}

impl Table {
    fn select(self) -> &'static str {
        match self {
            Table::Images => "SELECT * FROM images WHERE id = $1",
            Table::Templates => "SELECT * FROM templates WHERE id = $1",
            Table::Machines => "SELECT * FROM machines WHERE id = $1",
            Table::Operations => "SELECT * FROM operations WHERE id = $1",
        }
    }

    fn noun(self) -> &'static str {
        match self {
            Table::Images => "image",
            Table::Templates => "template",
            Table::Machines => "machine",
            Table::Operations => "operation",
        }
    }
}

/// A row of a project's resource, NOT_FOUND unless the caller may use its project with
/// `scope`. A machine, to operate (any scope but reading and grants), also NOT_FOUND unless
/// its list lets the caller in (docs/design/sharing.md).
pub(crate) async fn owned(
    s: &AppState,
    caller: &Caller,
    table: Table,
    id: &str,
    scope: Scope,
) -> ApiResult<AnyRow> {
    let r = reach(s, caller, table, id, scope).await?;
    let unlisted = matches!(table, Table::Machines)
        && !matches!(scope, Scope::MachinesRead | Scope::EgressGrant)
        && !crate::sharing::operates_row(caller, &r);
    if unlisted {
        return Err(not_listed(s, caller, &r).await);
    }
    Ok(r)
}

/// The refusal of a caller a machine's list leaves out: 403 to one who may read the machine
/// (they know it is there), 404 to anyone else (docs/design/sharing.md).
async fn not_listed(s: &AppState, caller: &Caller, r: &AnyRow) -> ApiError {
    let project: String = r.get("project");
    if caller
        .require(&s.db, &project, Scope::MachinesRead)
        .await
        .is_ok()
    {
        listed_out()
    } else {
        ApiError::not_found(Table::Machines.noun())
    }
}

fn listed_out() -> ApiError {
    ApiError::denied("the machine is not shared with the caller (shared_with)")
}

/// A machine to delete: as to operate, or by an admin of its project whether its list lets
/// them in or not (to clean up: deleting it reaches no Credential).
pub(crate) async fn deletable(s: &AppState, caller: &Caller, id: &str) -> ApiResult<AnyRow> {
    let r = reach(s, caller, Table::Machines, id, Scope::MachinesWrite).await?;
    let admin = || caller.require(&s.db, r.get::<&str, _>("project"), Scope::ProjectsAdmin);
    if !crate::sharing::operates_row(caller, &r) && admin().await.is_err() {
        return Err(not_listed(s, caller, &r).await);
    }
    Ok(r)
}

/// What `owned` (or `deletable`, with `admin`) found, checked again in the transaction that
/// acts on the machine, with its row locked: its list may have changed since (a change of the
/// list writes every row of the tree, so it waits for this or this sees it). The project role
/// is the one looked up for this request (`Caller::require` keeps it), not read again. The
/// caller passed `owned` with a role at least a viewer's, so the refusal is 403 if the token
/// reads machines.
pub(crate) async fn hold_operated(
    tx: &mut Tx<'_>,
    caller: &Caller,
    id: &str,
    admin: bool,
) -> ApiResult<()> {
    sqlx::query("UPDATE machines SET desired = desired WHERE id = $1")
        .bind(id)
        .execute(&mut **tx)
        .await?;
    let r =
        sqlx::query("SELECT project, egress_principal, shared_with FROM machines WHERE id = $1")
            .bind(id)
            .fetch_optional(&mut **tx)
            .await?
            .ok_or_else(|| ApiError::not_found(Table::Machines.noun()))?;
    if crate::sharing::operates_row(caller, &r) {
        return Ok(());
    }
    let project: String = r.get("project");
    if admin
        && caller
            .require_in(&mut **tx, &project, Scope::ProjectsAdmin)
            .await
            .is_ok()
    {
        return Ok(());
    }
    Err(if caller.has_scope(Scope::MachinesRead) {
        listed_out()
    } else {
        ApiError::not_found(Table::Machines.noun())
    })
}

/// `owned` without the machine's list. The scope first: a token without it learns nothing of
/// which IDs exist.
async fn reach(
    s: &AppState,
    caller: &Caller,
    table: Table,
    id: &str,
    scope: Scope,
) -> ApiResult<AnyRow> {
    caller.require_scope(scope)?;
    let what = table.noun();
    let r = sqlx::query(table.select())
        .bind(id)
        .fetch_optional(&s.db.pool)
        .await?
        .ok_or_else(|| ApiError::not_found(what))?;
    let project: String = r.get("project");
    caller
        .require(&s.db, &project, scope)
        .await
        .map_err(|e| e.or_not_found(what))?;
    // A machine's token: the machines it made and theirs, and itself to read (ADR 6). Any
    // other machine is answered as one that is not there.
    if let Some(me) = &caller.machine {
        let reaches = match table {
            Table::Machines => {
                (id == me && scope == Scope::MachinesRead)
                    || super::machines::descends(&s.db, me, id).await?
            }
            _ => scope == Scope::MachinesRead,
        };
        if !reaches {
            return Err(ApiError::not_found(what));
        }
    }
    Ok(r)
}
