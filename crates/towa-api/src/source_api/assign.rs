//! Whether a Credential of a source and `ref` is assigned to a machine (docs/design/broker-api.md,
//! "Check"; "List と Watch"): the rule of towa-broker (`broker::check`), with the Credential
//! found by its source and `ref` among those the machine binds.

use std::collections::BTreeMap;

use sqlx::Row;

use super::proto::{Assignment, Status};
use crate::broker::{CREDENTIAL_COLUMNS, Denied, Found, check, credential, machine, owner_world};
use crate::egress::{Credential, Machine, World};
use crate::vault::Vault;

/// A machine's assignment of a source and `ref`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    Assigned(Vec<u8>),
    Paused(Vec<u8>),
    NotAssigned,
}

impl Verdict {
    pub fn status(&self) -> Status {
        match self {
            Verdict::Assigned(_) => Status::Assigned,
            Verdict::Paused(_) => Status::Paused,
            Verdict::NotAssigned => Status::NotAssigned,
        }
    }
}

/// The binding of Credential `id` to machine `client`: it changes when the slot holds another
/// Credential (a rebind), or when the list of the machine's tree changes in any way (personal
/// to shared, or who is in it). The slot bound to the same Credential again, on a tree with
/// the same list again, gives the same binding back.
fn binding(vault: &Vault, id: &str, client: &str, c: &Credential, m: &Machine) -> Vec<u8> {
    vault.binding(&[
        id.as_bytes(),
        client.as_bytes(),
        c.slot.as_bytes(),
        &m.shared_with,
    ])
}

/// The assignment to machine `client` (`m`), given the Credentials of one source and `ref`
/// that its egress field binds (`bound`). More than one (rows from before towa refused that)
/// is no assignment: no login may be told apart from another then.
fn verdict(
    w: &World,
    vault: &Vault,
    client: &str,
    m: &Machine,
    bound: &[(&str, &Credential)],
) -> Verdict {
    let [(id, c)] = bound else {
        return Verdict::NotAssigned;
    };
    match check(w, id, c, client, m) {
        Ok(()) => Verdict::Assigned(binding(vault, id, client, c, m)),
        // Not to be used now, but it comes back by itself with the same binding.
        Err(Denied::Unusable(u)) if u.paused() => Verdict::Paused(binding(vault, id, client, c, m)),
        Err(_) => Verdict::NotAssigned,
    }
}

/// `Check`: the assignment of `source` and `reference` to machine `client`, read as towa-broker
/// reads (a few rows, not the whole world: it runs on every call of the broker).
pub async fn check_one(
    conn: &mut sqlx::AnyConnection,
    vault: &Vault,
    source: &str,
    reference: &str,
    client: &str,
) -> Result<Verdict, sqlx::Error> {
    let m = match machine(conn, client).await? {
        Found::Machine(m) => m,
        Found::Missing | Found::Unreadable => return Ok(Verdict::NotAssigned),
    };
    // Only this source's: another source's Credentials are never read.
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT id, {CREDENTIAL_COLUMNS} FROM credentials WHERE source = $1 AND ref = $2"
    )))
    .bind(source)
    .bind(reference)
    .fetch_all(&mut *conn)
    .await?;
    let found: Vec<(String, Credential)> = rows
        .iter()
        .map(|r| (r.get::<String, _>(0), credential(r, 1)))
        .filter(|(id, c)| m.fields.credentials.get(&c.slot) == Some(id))
        .collect();
    let bound: Vec<(&str, &Credential)> = found.iter().map(|(id, c)| (id.as_str(), c)).collect();
    let w = match bound.first() {
        Some((_, c)) => owner_world(conn, c, &m).await?,
        None => World::default(),
    };
    Ok(verdict(&w, vault, client, &m, &bound))
}

/// `List`: every assignment of `source` in `w` (assigned or paused), by machine and `ref`.
pub fn list(w: &World, vault: &Vault, source: &str) -> Vec<Assignment> {
    let mut out = vec![];
    for (client, m) in &w.machines {
        let mut by_ref: BTreeMap<&str, Vec<(&str, &Credential)>> = BTreeMap::new();
        for (slot, cid) in &m.fields.credentials {
            if let Some(c) = w.credentials.get(cid)
                && c.source == source
                && *slot == c.slot
            {
                by_ref
                    .entry(c.reference.as_str())
                    .or_default()
                    .push((cid.as_str(), c));
            }
        }
        for (reference, bound) in by_ref {
            let v = verdict(w, vault, client, m, &bound);
            let status = v.status();
            if let Verdict::Assigned(b) | Verdict::Paused(b) = v {
                out.push(Assignment {
                    r#ref: reference.to_owned(),
                    client: client.clone(),
                    binding: b,
                    status: status as i32,
                });
            }
        }
    }
    out
}
