//! What towa-broker answers kanata (ADR 6): the value of a Credential towa holds, for a
//! machine it is bound to now. towa-broker is a process of its own; this is the part of it
//! that reads the database, here so that towa-api's tests reach it too.

use std::collections::BTreeMap;

use sqlx::Row;

use crate::db::Db;
use crate::egress::{Credential, Fields, Machine, Network, World};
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

/// The value of Credential `reference` for kanata's client `client` (a machine ID), if that
/// machine may use it now: checked on every call, so that a wrong configuration on a node
/// still gives no machine a value bound to another.
pub async fn resolve(
    db: &Db,
    broker: &Broker,
    reference: &str,
    client: &str,
) -> Result<Resolved, sqlx::Error> {
    use Resolved::Refused;
    let mut conn = db.pool.acquire().await?;
    let Some(c) = sqlx::query(
        "SELECT owner, project, source, ref, slot, revoked, machine FROM credentials WHERE id = $1",
    )
    .bind(reference)
    .fetch_optional(&mut *conn)
    .await?
    else {
        return Ok(Refused(Refusal::NoSuchCredential));
    };
    let c = Credential {
        owner: c.get(0),
        project: c.get(1),
        source: c.get(2),
        reference: c.get(3),
        slot: c.get(4),
        revoked: c.get::<i64, _>(5) != 0,
        machine: c.get(6),
    };
    if c.source != broker.source || c.reference != reference {
        return Ok(Refused(Refusal::NotHeldHere));
    }
    let Some(m) = sqlx::query(
        "SELECT node, project, egress_principal, egress, shared_with FROM machines \
         WHERE id = $1 AND network = $2 AND forgotten = 0",
    )
    .bind(client)
    .bind(Network::Egress.as_str())
    .fetch_optional(&mut *conn)
    .await?
    else {
        return Ok(Refused(Refusal::NoSuchMachine));
    };
    let fields: Option<String> = m.get(3);
    let fields: Fields = match fields.map(|f| serde_json::from_str(&f)).transpose() {
        Ok(f) => f.unwrap_or_default(),
        Err(_) => return Ok(Refused(Refusal::NotBound)),
    };
    let m = Machine {
        node: m.get(0),
        project: m.get(1),
        principal: m.get(2),
        shared: crate::sharing::shared(&m.get::<String, _>(4)),
        fields,
    };
    if m.fields.credentials.get(&c.slot).map(String::as_str) != Some(reference)
        || c.machine.as_ref().is_some_and(|own| own != client)
    {
        return Ok(Refused(Refusal::NotBound));
    }
    if c.personal() && m.shared {
        return Ok(Refused(Refusal::SharedMachine));
    }
    let w = owner_world(&mut conn, &c, &m).await?;
    if !w.usable(&c, &m) {
        return Ok(Refused(Refusal::NotUsable));
    }
    // Only the fields the slot's inject rules write (kanata's broker contract): a refresh
    // token kept for an exchange does not sit in kanata's cache.
    let injected = match injected_fields(&mut conn, &c.slot).await? {
        Some(f) if !f.is_empty() => f,
        _ => return Ok(Refused(Refusal::NotInjected)),
    };
    // The value and its expiry in one read: a refresh writes both in one transaction.
    let Some(sealed) = sqlx::query(
        "SELECT v.sealed, l.access_expires_ms FROM credential_values v \
         LEFT JOIN credential_logins l ON l.credential = v.credential WHERE v.credential = $1",
    )
    .bind(reference)
    .fetch_optional(&mut *conn)
    .await?
    else {
        return Ok(Refused(Refusal::NoValue));
    };
    let expires_ms: Option<i64> = sealed.get(1);
    if expires_ms.is_some_and(|e| crate::db::now_ms() >= e) {
        return Ok(Refused(Refusal::LoginExpired));
    }
    let Ok(plain) = broker.vault.open(reference, &sealed.get::<String, _>(0)) else {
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
async fn owner_world(
    conn: &mut sqlx::AnyConnection,
    c: &Credential,
    m: &Machine,
) -> Result<World, sqlx::Error> {
    let mut w = World::default();
    if let Some(p) = sqlx::query("SELECT operator, disabled FROM principals WHERE id = $1")
        .bind(&c.owner)
        .fetch_optional(&mut *conn)
        .await?
    {
        if p.get::<i64, _>(0) != 0 {
            w.operators.insert(c.owner.clone());
        }
        if p.get::<i64, _>(1) != 0 {
            w.disabled.insert(c.owner.clone());
        }
    } else {
        w.disabled.insert(c.owner.clone());
    }
    if sqlx::query("SELECT 1 FROM members WHERE project = $1 AND principal = $2")
        .bind(&m.project)
        .bind(&c.owner)
        .fetch_optional(&mut *conn)
        .await?
        .is_some()
    {
        w.members.insert((m.project.clone(), c.owner.clone()));
    }
    Ok(w)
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
