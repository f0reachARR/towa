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

/// The longest value one may register, all fields together.
pub const MAX_VALUE_BYTES: usize = 64 * 1024;

pub struct Broker {
    /// The egress secret source that points at towa-broker: Credentials with this source
    /// hold their value in towa, and their `ref` is their own ID.
    pub source: String,
    pub vault: Vault,
}

/// The `[broker]` table of towa-api's and towa-broker's settings: the same in both.
#[derive(Clone, Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// The name of the egress secret source (type `grpc`) that points at towa-broker.
    pub source: String,
    /// The keys that seal values (`towa-api credential-keygen`); the first seals.
    pub key_files: Vec<std::path::PathBuf>,
}

impl Settings {
    pub fn open(&self) -> anyhow::Result<Broker> {
        Ok(Broker {
            source: self.source.clone(),
            vault: Vault::load(&self.key_files)?,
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
        NoValue = "no-value",
        Unreadable = "value-unreadable",
    }
}

pub enum Resolved {
    /// Field name → value.
    Value(BTreeMap<String, Vec<u8>>),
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
        "SELECT owner, project, source, ref, slot, revoked FROM credentials WHERE id = $1",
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
    };
    if c.source != broker.source || c.reference != reference {
        return Ok(Refused(Refusal::NotHeldHere));
    }
    let Some(m) = sqlx::query(
        "SELECT node, project, egress_principal, egress FROM machines \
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
        fields,
    };
    if m.fields.credentials.get(&c.slot).map(String::as_str) != Some(reference) {
        return Ok(Refused(Refusal::NotBound));
    }
    // Only what `usable` reads: the owner's standing and membership.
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
    if !w.usable(&c, &m) {
        return Ok(Refused(Refusal::NotUsable));
    }
    let Some(sealed) = sqlx::query("SELECT sealed FROM credential_values WHERE credential = $1")
        .bind(reference)
        .fetch_optional(&mut *conn)
        .await?
    else {
        return Ok(Refused(Refusal::NoValue));
    };
    let Ok(plain) = broker.vault.open(reference, &sealed.get::<String, _>(0)) else {
        return Ok(Refused(Refusal::Unreadable));
    };
    let Ok(fields) = serde_json::from_slice::<BTreeMap<String, String>>(&plain) else {
        return Ok(Refused(Refusal::Unreadable));
    };
    Ok(Resolved::Value(
        fields
            .into_iter()
            .map(|(k, v)| (k, v.into_bytes()))
            .collect(),
    ))
}
