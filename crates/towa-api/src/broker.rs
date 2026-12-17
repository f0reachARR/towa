//! What towa-broker answers kanata (ADR 6): the value of a Credential towa holds, for a
//! machine it is bound to now. towa-broker is a process of its own; this is the part of it
//! that reads the database, here so that towa-api's tests reach it too.

use std::collections::BTreeMap;

use sqlx::Row;

use crate::db::Db;
use crate::egress::{Credential, Fields, Machine, Network, Unusable, World};
use crate::vault::Vault;

/// A slot without fields has this one (kanata's `Value.fields`).
pub const VALUE_FIELD: &str = "value";

/// The kanata secret source type that reaches towa-broker.
pub const SOURCE_TYPE: &str = "grpc";

/// The longest value one may register, all fields together.
pub const MAX_VALUE_BYTES: usize = 64 * 1024;

pub struct Broker {
    /// The egress secret source that points at towa-broker: Credentials with this source
    /// hold their value in towa, and their `ref` is their own ID.
    pub source: String,
    pub vault: Vault,
    /// Where a machine's token goes (`Settings::machine_token_slot`).
    pub machine_token_slot: Option<String>,
}

/// The `[broker]` table of towa-api's and towa-broker's settings: the same in both.
#[derive(Clone, Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// The name of the egress secret source (type `grpc`) that points at towa-broker.
    pub source: String,
    /// The keys that seal values (`towa-api credential-keygen`); the first seals.
    pub key_files: Vec<std::path::PathBuf>,
    /// `<ruleset>.<slot>` that carries a machine's own token to towa (ADR 6); without it, no
    /// machine is given one.
    #[serde(default)]
    pub machine_token_slot: Option<String>,
}

impl Settings {
    pub fn open(&self) -> anyhow::Result<Broker> {
        Ok(Broker {
            source: self.source.clone(),
            vault: Vault::load(&self.key_files)?,
            machine_token_slot: self.machine_token_slot.clone(),
        })
    }
}

crate::str_enum! {
    /// Why towa-broker gives no value: logged by kanata, never shown to the guest.
    pub enum Refusal {
        NoSuchCredential = "no-such-credential",
        NotHeldHere = "not-held-by-towa-broker",
        NoSuchMachine = "no-such-machine",
        NotBound = "not-bound-to-the-machine",
        NotUsable = "not-usable-by-the-machine",
        /// A personal Credential, and the machine's tree is shared (docs/design/sharing.md).
        SharedMachine = "personal-credential-on-a-shared-machine",
        NoValue = "no-value",
        NotInjected = "no-inject-rule-uses-the-slot",
        Unreadable = "value-unreadable",
        /// A login's access token past its expiry, not refreshed (docs/design/logins.md).
        LoginExpired = "login-expired",
    }
}

pub enum Resolved {
    Value {
        /// Field name → value.
        fields: BTreeMap<String, Vec<u8>>,
        /// When the value stops being valid (a login's access token, UNIX ms); none: never.
        expires_ms: Option<i64>,
    },
    Refused(Refusal),
}

/// Why a machine may not use a Credential (the checking half of `resolve`, which the source
/// API shares: docs/design/broker-api.md).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Denied {
    /// Not in the slot of the machine's egress field (or another machine's token).
    NotBound,
    /// A personal Credential, and the machine's tree is shared.
    SharedMachine,
    Unusable(Unusable),
}

impl Denied {
    /// What towa-broker tells kanata.
    pub fn refusal(self) -> Refusal {
        match self {
            Denied::NotBound => Refusal::NotBound,
            Denied::SharedMachine => Refusal::SharedMachine,
            Denied::Unusable(_) => Refusal::NotUsable,
        }
    }
}

/// Whether machine `client` (`m`) may use Credential `id` (`c`) now: bound in its slot of the
/// machine's egress field, and usable as the assembly has it (`w` holds at least the owner's
/// standing: `owner_world`).
pub fn check(w: &World, id: &str, c: &Credential, client: &str, m: &Machine) -> Result<(), Denied> {
    if m.fields.credentials.get(&c.slot).map(String::as_str) != Some(id)
        || c.machine.as_ref().is_some_and(|own| own != client)
    {
        return Err(Denied::NotBound);
    }
    if c.personal() && m.shared {
        return Err(Denied::SharedMachine);
    }
    w.standing(c, m).map_err(Denied::Unusable)
}

/// The columns `credential` reads, in its order.
pub(crate) const CREDENTIAL_COLUMNS: &str = "owner, project, source, ref, slot, revoked, machine";

/// The columns `egress_machine` reads, in its order.
pub(crate) const MACHINE_COLUMNS: &str = "node, project, egress_principal, egress, shared_with";

/// `columns` (one of the lists above), each of table `alias`.
fn of(alias: &str, columns: &str) -> String {
    columns
        .split(", ")
        .map(|c| format!("{alias}.{c}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// A Credential from a row of `CREDENTIAL_COLUMNS`, from column `at` on.
pub(crate) fn credential(r: &sqlx::any::AnyRow, at: usize) -> Credential {
    Credential {
        owner: r.get(at),
        project: r.get(at + 1),
        source: r.get(at + 2),
        reference: r.get(at + 3),
        slot: r.get(at + 4),
        revoked: r.get::<i64, _>(at + 5) != 0,
        machine: r.get(at + 6),
    }
}

/// A machine with egress from a row of `MACHINE_COLUMNS`, from column `at` on; an error when
/// its egress field does not read.
pub(crate) fn egress_machine(
    r: &sqlx::any::AnyRow,
    at: usize,
) -> Result<Machine, serde_json::Error> {
    let fields: Option<String> = r.get(at + 3);
    let fields: Fields = fields
        .map(|f| serde_json::from_str(&f))
        .transpose()?
        .unwrap_or_default();
    let shared_with: String = r.get(at + 4);
    Ok(Machine {
        node: r.get(at),
        project: r.get(at + 1),
        principal: r.get(at + 2),
        shared: crate::sharing::shared(&shared_with),
        shared_with: crate::sharing::canonical(&shared_with),
        fields,
    })
}

/// A machine with egress, not forgotten, as `check` reads it.
pub(crate) enum Found {
    Machine(Machine),
    /// No such machine (with egress, not forgotten).
    Missing,
    /// Its egress field does not read.
    Unreadable,
}

pub(crate) async fn machine(
    conn: &mut sqlx::AnyConnection,
    client: &str,
) -> Result<Found, sqlx::Error> {
    let Some(m) = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {MACHINE_COLUMNS} FROM machines WHERE id = $1 AND network = $2 AND forgotten = 0"
    )))
    .bind(client)
    .bind(Network::Egress.as_str())
    .fetch_optional(&mut *conn)
    .await?
    else {
        return Ok(Found::Missing);
    };
    Ok(match egress_machine(&m, 0) {
        Ok(m) => Found::Machine(m),
        Err(_) => Found::Unreadable,
    })
}

/// The value of Credential `reference` for kanata's client `client` (a machine ID), if that
/// machine may use it now: checked on every call, so that a wrong configuration on a node
/// still gives no machine a value bound to another. Two reads: the Credential with its owner's
/// standing, its value and the machine, then the slot's ruleset.
pub async fn resolve(
    db: &Db,
    broker: &Broker,
    reference: &str,
    client: &str,
) -> Result<Resolved, sqlx::Error> {
    use Resolved::Refused;
    let mut conn = db.pool.acquire().await?;
    // The value and its expiry in one read: a refresh writes both in one transaction.
    let Some(r) = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {}, p.operator, p.disabled, v.sealed, l.access_expires_ms, {}, \
         CAST(CASE WHEN EXISTS (SELECT 1 FROM members mb WHERE mb.project = m.project AND mb.principal = c.owner) \
         THEN 1 ELSE 0 END AS BIGINT) \
         FROM credentials c \
         LEFT JOIN principals p ON p.id = c.owner \
         LEFT JOIN credential_values v ON v.credential = c.id \
         LEFT JOIN credential_logins l ON l.credential = c.id \
         LEFT JOIN machines m ON m.id = $2 AND m.network = $3 AND m.forgotten = 0 \
         WHERE c.id = $1",
        of("c", CREDENTIAL_COLUMNS),
        of("m", MACHINE_COLUMNS),
    )))
    .bind(reference)
    .bind(client)
    .bind(Network::Egress.as_str())
    .fetch_optional(&mut *conn)
    .await?
    else {
        return Ok(Refused(Refusal::NoSuchCredential));
    };
    let c = credential(&r, 0);
    if c.source != broker.source || c.reference != reference {
        return Ok(Refused(Refusal::NotHeldHere));
    }
    if r.get::<Option<String>, _>(11).is_none() {
        return Ok(Refused(Refusal::NoSuchMachine));
    }
    let Ok(m) = egress_machine(&r, 11) else {
        return Ok(Refused(Refusal::NotBound));
    };
    let standing = r
        .get::<Option<i64>, _>(7)
        .map(|op| (op != 0, r.get::<Option<i64>, _>(8).unwrap_or(0) != 0));
    let w = standing_world(&c, &m, standing, r.get::<i64, _>(16) != 0);
    if let Err(d) = check(&w, reference, &c, client, &m) {
        return Ok(Refused(d.refusal()));
    }
    // Only the fields the slot's inject rules write (kanata's broker contract): a refresh
    // token kept for an exchange does not sit in kanata's cache.
    let injected = match injected_fields(&mut conn, &c.slot).await? {
        Some(f) if !f.is_empty() => f,
        _ => return Ok(Refused(Refusal::NotInjected)),
    };
    let Some(sealed) = r.get::<Option<String>, _>(9) else {
        return Ok(Refused(Refusal::NoValue));
    };
    let expires_ms: Option<i64> = r.get(10);
    if expires_ms.is_some_and(|e| crate::db::now_ms() >= e) {
        return Ok(Refused(Refusal::LoginExpired));
    }
    let Ok(plain) = broker.vault.open(reference, &sealed) else {
        return Ok(Refused(Refusal::Unreadable));
    };
    let Ok(fields) = serde_json::from_slice::<BTreeMap<String, String>>(&plain) else {
        return Ok(Refused(Refusal::Unreadable));
    };
    Ok(Resolved::Value {
        fields: fields
            .into_iter()
            .filter(|(k, _)| injected.contains(k))
            .map(|(k, v)| (k, v.into_bytes()))
            .collect(),
        expires_ms,
    })
}

/// Only what `usable` reads: the owner's standing and membership.
pub(crate) async fn owner_world(
    conn: &mut sqlx::AnyConnection,
    c: &Credential,
    m: &Machine,
) -> Result<World, sqlx::Error> {
    let standing = sqlx::query("SELECT operator, disabled FROM principals WHERE id = $1")
        .bind(&c.owner)
        .fetch_optional(&mut *conn)
        .await?
        .map(|p| (p.get::<i64, _>(0) != 0, p.get::<i64, _>(1) != 0));
    let member = sqlx::query("SELECT 1 FROM members WHERE project = $1 AND principal = $2")
        .bind(&m.project)
        .bind(&c.owner)
        .fetch_optional(&mut *conn)
        .await?
        .is_some();
    Ok(standing_world(c, m, standing, member))
}

/// The World `usable` needs of a Credential's owner: `standing` (operator, disabled), none
/// when the owner is gone (as disabled), and whether they are in the machine's project.
fn standing_world(
    c: &Credential,
    m: &Machine,
    standing: Option<(bool, bool)>,
    member: bool,
) -> World {
    let mut w = World::default();
    match standing {
        Some((operator, disabled)) => {
            if operator {
                w.operators.insert(c.owner.clone());
            }
            if disabled {
                w.disabled.insert(c.owner.clone());
            }
        }
        None => {
            w.disabled.insert(c.owner.clone());
        }
    }
    if member {
        w.members.insert((m.project.clone(), c.owner.clone()));
    }
    w
}

/// The fields of `<ruleset>.<slot>` that the ruleset's inject rules write (`value` for a
/// rule without `field`); `None` without such a ruleset.
async fn injected_fields(
    conn: &mut sqlx::AnyConnection,
    slot: &str,
) -> Result<Option<std::collections::BTreeSet<String>>, sqlx::Error> {
    let Some((ruleset, name)) = slot.split_once('.') else {
        return Ok(None);
    };
    let Some(body) = sqlx::query("SELECT body FROM egress_resources WHERE kind = $1 AND name = $2")
        .bind(crate::egress::ResourceKind::Rulesets.as_str())
        .bind(ruleset)
        .fetch_optional(&mut *conn)
        .await?
    else {
        return Ok(None);
    };
    let Ok(body) = serde_json::from_str::<serde_json::Value>(&body.get::<String, _>(0)) else {
        return Ok(None);
    };
    Ok(Some(
        body["inject"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|r| r["slot"] == name)
            .map(|r| r["field"].as_str().unwrap_or(VALUE_FIELD).to_owned())
            .collect(),
    ))
}
