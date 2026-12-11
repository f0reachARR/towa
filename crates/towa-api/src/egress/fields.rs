//! A machine's egress field: as asked for, and checked against the binding rules (ADR 5).

use std::collections::{HashMap, HashSet};

use serde_json::{Value, json};
use sqlx::Row;

use super::{Fields, Machine, ResourceKind, World};
use crate::db::Tx;
use crate::error::{ApiError, ApiResult};

/// The egress field asked for (`egress` in a machine's creation, or the body of a change):
/// the profile defaults to the project's.
pub(crate) async fn fields_from(
    tx: &mut Tx<'_>,
    project: &str,
    v: Option<&Value>,
) -> ApiResult<Fields> {
    let mut fields: Fields = match v {
        None | Some(Value::Null) => Fields::default(),
        Some(v) => {
            let mut v = v.clone();
            if v.get("profile").is_none()
                && let Some(o) = v.as_object_mut()
            {
                o.insert("profile".into(), json!(""));
            }
            serde_json::from_value(v).map_err(|e| ApiError::invalid("egress", e.to_string()))?
        }
    };
    if fields.profile.is_empty() {
        let default: Option<String> =
            sqlx::query("SELECT default_profile FROM projects WHERE id = $1")
                .bind(project)
                .fetch_one(&mut **tx)
                .await?
                .get(0);
        fields.profile = default.ok_or_else(|| {
            ApiError::invalid(
                "egress.profile",
                "no profile, and the project has no default",
            )
        })?;
    }
    Ok(fields)
}

/// The binding rules of ADR 5, before kanata's validation: references that exist, Credentials
/// the machine may use for their own slot, and their rulesets in the machine.
/// A machine's token goes to that machine only (ADR 6).
pub(crate) fn check_machine_tokens(w: &World, id: &str, f: &Fields) -> ApiResult<()> {
    for cid in f.credentials.values() {
        if let Some(own) = w.credentials.get(cid).and_then(|c| c.machine.as_ref())
            && own != id
        {
            return Err(ApiError::invalid(
                "egress.credentials",
                format!("{cid} is another machine's token"),
            ));
        }
    }
    Ok(())
}

pub(crate) fn check_fields(w: &World, m: &Machine) -> ApiResult<()> {
    let f = &m.fields;
    let profile = w
        .of(ResourceKind::Profiles)
        .get(&f.profile)
        .ok_or_else(|| ApiError::invalid("egress.profile", "no such egress profile"))?;
    let mut seen = HashSet::new();
    for r in &f.rulesets {
        if !w.of(ResourceKind::Rulesets).contains_key(r) {
            return Err(ApiError::invalid(
                "egress.rulesets",
                format!("no egress ruleset {r}"),
            ));
        }
        if !seen.insert(r.as_str()) {
            return Err(ApiError::invalid("egress.rulesets", format!("{r} twice")));
        }
    }
    let in_machine: HashSet<&str> = profile["rulesets"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .chain(f.rulesets.iter().map(String::as_str))
        .collect();
    for (slot, cid) in &f.credentials {
        // Not told apart from a Credential the machine may not use.
        let unusable = || {
            ApiError::invalid(
                "egress.credentials",
                format!(
                    "{cid}: no such Credential that this machine's egress principal or project may use"
                ),
            )
        };
        let c = w.credentials.get(cid).ok_or_else(unusable)?;
        if c.personal() && m.shared && c.owner == m.principal {
            // Told apart: the egress principal's own, which their personal machines may use.
            return Err(ApiError::invalid(
                "egress.credentials",
                format!(
                    "{cid} is a personal Credential, and the machine is shared (shared_with): it may use the project's Credentials only"
                ),
            ));
        }
        if !w.usable(c, m) {
            return Err(unusable());
        }
        if c.slot != *slot {
            return Err(ApiError::invalid(
                "egress.credentials",
                format!("{cid} is for the slot {}, not {slot}", c.slot),
            ));
        }
        let ruleset = slot.split_once('.').map_or("", |(r, _)| r);
        if !in_machine.contains(ruleset) {
            return Err(ApiError::invalid(
                "egress.credentials",
                format!(
                    "{slot}: the ruleset {ruleset} is neither in the profile nor in the machine's rulesets"
                ),
            ));
        }
    }
    // After the checks above, so that it names only Credentials the machine may use.
    one_per_ref(w, f)
}

/// One Credential of a source and `ref` per machine (docs/design/broker-api.md): an outside
/// broker keeps one login per source, `ref` and client. Only for sources of kanata's `grpc`
/// type, which a broker answers for: an `env` or `file` source's value may fill two slots.
fn one_per_ref(w: &World, f: &Fields) -> ApiResult<()> {
    let sources = w.of(ResourceKind::SecretSources);
    let mut refs = HashMap::new();
    for (slot, cid) in &f.credentials {
        if let Some(c) = w.credentials.get(cid)
            && sources
                .get(&c.source)
                .is_some_and(|b| b["type"] == crate::broker::SOURCE_TYPE)
            && let Some(other) = refs.insert((&c.source, &c.reference), slot)
        {
            return Err(ApiError::invalid(
                "egress.credentials",
                format!(
                    "{other} and {slot}: Credentials of the same source ({}) and ref ({}): a machine has one",
                    c.source, c.reference
                ),
            ));
        }
    }
    Ok(())
}
