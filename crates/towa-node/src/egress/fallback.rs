//! What the node puts when kanata refuses the latest configuration: the last one kanata
//! accepted, narrowed (docs/design/egress.md).

use std::collections::BTreeMap;

use serde_json::Value;
use towa_node_proto::v1::{EgressConfig, EgressRulesetRef, MachineEgress};

use super::{Address, kanata_config};

/// The last egress configuration kanata accepted and the clients it was applied with.
#[derive(Clone)]
pub(super) struct Accepted {
    pub config: EgressConfig,
    pub clients: BTreeMap<String, Address>,
}

/// What a refusal of the latest configuration puts instead: the last accepted configuration
/// with the clients that are still clients of the latest (same address, still named by the
/// latest configuration), each narrowed by its part of the latest, its grants that expired by
/// `now` left out. Grants are allow-only, so this only narrows what kanata had accepted.
pub(super) fn fallback(
    accepted: &Accepted,
    latest: &EgressConfig,
    clients: &BTreeMap<String, Address>,
    now: i64,
) -> Result<(Value, Accepted), String> {
    let kept: BTreeMap<String, Address> = accepted
        .clients
        .iter()
        .filter(|(id, a)| clients.get(*id) == Some(*a) && latest.machines.contains_key(*id))
        .map(|(k, v)| (k.clone(), *v))
        .collect();
    let mut config = accepted.config.clone();
    config.machines = kept
        .keys()
        .filter_map(|id| {
            let m = narrow(accepted.config.machines.get(id)?, latest.machines.get(id)?);
            Some((id.clone(), m))
        })
        .collect();
    let (value, _) = kanata_config(&config, &kept, now)?;
    let narrowed = Accepted {
        config,
        clients: kept,
    };
    Ok((value, narrowed))
}

/// A machine's accepted part, narrowed by its part of the latest configuration: only the
/// rulesets the latest names too (ending at the earlier of the two), only the secrets the
/// latest has the same, so that what the latest takes away is taken away in the fallback too.
/// The profile stays the accepted one.
fn narrow(accepted: &MachineEgress, latest: &MachineEgress) -> MachineEgress {
    let rulesets = accepted
        .rulesets
        .iter()
        .filter_map(|r| {
            let l = latest.rulesets.iter().find(|l| l.name == r.name)?;
            let ends = [r.expires_unix_ms, l.expires_unix_ms]
                .into_iter()
                .filter(|e| *e != 0)
                .min()
                .unwrap_or(0);
            Some(EgressRulesetRef {
                name: r.name.clone(),
                expires_unix_ms: ends,
            })
        })
        .collect();
    let secrets = accepted
        .secrets
        .iter()
        .filter(|(k, v)| latest.secrets.get(*k) == Some(*v))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    MachineEgress {
        profile: accepted.profile.clone(),
        rulesets,
        secrets,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grant(name: &str, ends: i64) -> EgressRulesetRef {
        EgressRulesetRef {
            name: name.into(),
            expires_unix_ms: ends,
        }
    }

    #[test]
    fn a_machine_keeps_only_what_the_latest_still_gives_it() {
        let accepted = MachineEgress {
            profile: "web".into(),
            rulesets: vec![grant("kept", 0), grant("gone", 0), grant("ends", 500)],
            secrets: [
                ("kept".to_string(), "cred-1".to_string()),
                ("gone".to_string(), "cred-2".to_string()),
                ("changed".to_string(), "cred-3".to_string()),
            ]
            .into(),
        };
        let latest = MachineEgress {
            profile: "other".into(),
            rulesets: vec![grant("ends", 300), grant("kept", 900), grant("new", 0)],
            secrets: [
                ("kept".to_string(), "cred-1".to_string()),
                ("changed".to_string(), "cred-4".to_string()),
                ("new".to_string(), "cred-5".to_string()),
            ]
            .into(),
        };
        let m = narrow(&accepted, &latest);
        assert_eq!(m.profile, "web");
        assert_eq!(m.rulesets, vec![grant("kept", 900), grant("ends", 300)]);
        assert_eq!(
            m.secrets,
            [("kept".to_string(), "cred-1".to_string())].into()
        );
    }
}
