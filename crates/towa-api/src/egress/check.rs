//! A change to what is assembled, checked with kanata's own library before it is written.

use std::collections::BTreeSet;

use axum::http::StatusCode;

use super::{Settings, World};
use crate::error::{ApiError, ApiResult, Kind};

/// Warnings taken as errors: they are where kanata's order would decide
/// (docs/design/egress-config.md, "順序が効く場面を作らない").
const REFUSED_WARNINGS: &[&str] = &["inject-overlap", "rewrite-overlap", "rewrite-shadowed"];

/// What a check compiles: kanata's configuration for every node at once, the configuration of
/// each node it changes (what its kanata gets, which a node must take as surely as the whole),
/// and, for the reach check, the whole before.
struct Texts {
    all: String,
    nodes: Vec<(String, String)>,
    before: Option<String>,
}

/// The configurations to compile for `new`: only the nodes whose own configuration differs
/// from `old`'s (the others' were taken before, and the whole is compiled anyway).
fn texts(old: &World, new: &World, reach: bool) -> Texts {
    let nodes: BTreeSet<&str> = new.machines.values().map(|m| m.node.as_str()).collect();
    Texts {
        all: new.assemble(None).kanata_json().to_string(),
        nodes: nodes
            .into_iter()
            .filter_map(|node| {
                let a = new.assemble(Some(node));
                (a != old.assemble(Some(node)))
                    .then(|| (node.to_owned(), a.kanata_json().to_string()))
            })
            .collect(),
        before: reach.then(|| old.assemble(None).kanata_json().to_string()),
    }
}

/// Checks `new` before it is written: kanata's errors and the warnings above refuse it; with
/// `reach`, so does a Credential's value reaching more destinations than in `old`, unless
/// confirmed. The configurations are assembled here and compiled on a blocking thread.
pub async fn validate(old: &World, new: &World, settings: &Settings, reach: bool) -> ApiResult<()> {
    let texts = texts(old, new, reach);
    let settings = settings.policy();
    tokio::task::spawn_blocking(move || check(&texts, &settings))
        .await
        .map_err(ApiError::internal)?
}

/// `validate`, on this thread.
pub fn validate_now(old: &World, new: &World, settings: &Settings, reach: bool) -> ApiResult<()> {
    check(&texts(old, new, reach), &settings.policy())
}

fn check(t: &Texts, settings: &kanata_policy::Settings) -> ApiResult<()> {
    let snapshot = compile(&t.all, settings)?;
    for (node, text) in &t.nodes {
        compile(text, settings).map_err(|e| e.with("node", node.as_str()))?;
    }
    if let Some(before) = &t.before {
        let before = compile(before, settings).ok();
        let growth = kanata_policy::reach::reach_growth(before.as_ref(), &snapshot);
        if !growth.is_empty() {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                Kind::ReachGrowth,
                "secrets would reach more destinations: send again with confirm_reach_growth",
            )
            .with(
                "reach_growth",
                serde_json::to_value(&growth).map_err(ApiError::internal)?,
            ));
        }
    }
    Ok(())
}

fn compile(text: &str, settings: &kanata_policy::Settings) -> ApiResult<kanata_policy::Snapshot> {
    let config = kanata_policy::Config::from_json(text.as_bytes()).map_err(|e| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            Kind::EgressInvalid,
            format!("kanata cannot read the configuration: {e}"),
        )
    })?;
    let (snapshot, report) = kanata_policy::compile(&config, settings);
    let refused: Vec<&kanata_policy::Issue> = report
        .errors
        .iter()
        .chain(
            report
                .warnings
                .iter()
                .filter(|i| REFUSED_WARNINGS.contains(&i.code.as_str())),
        )
        .collect();
    match snapshot {
        Some(s) if refused.is_empty() => Ok(s),
        _ => Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            Kind::EgressInvalid,
            "kanata's validation refused the egress configuration",
        )
        .with(
            "issues",
            serde_json::to_value(&refused).map_err(ApiError::internal)?,
        )),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::egress::{Fields, Machine, ResourceKind};

    fn machine(node: &str, profile: &str) -> Machine {
        Machine {
            node: node.into(),
            project: "prj".into(),
            principal: "prn".into(),
            shared: false,
            shared_with: vec![],
            fields: Fields {
                profile: profile.into(),
                ..Fields::default()
            },
        }
    }

    /// A change on one node compiles the whole and that node's configuration, not the others'.
    #[test]
    fn only_the_nodes_a_change_reaches_are_compiled() {
        let mut old = World::default();
        old.resources.insert(
            ResourceKind::Profiles,
            [
                ("a".to_owned(), json!({"rulesets": []})),
                ("b".to_owned(), json!({"rulesets": []})),
            ]
            .into(),
        );
        old.machines.insert("m1".into(), machine("n1", "a"));
        old.machines.insert("m2".into(), machine("n2", "a"));
        let mut new = old.clone();
        new.machines.get_mut("m1").unwrap().fields.profile = "b".into();
        let t = texts(&old, &new, false);
        assert_eq!(
            t.nodes.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(),
            ["n1"]
        );
        assert!(t.before.is_none());
        assert!(texts(&old, &old, true).nodes.is_empty());
        assert!(texts(&old, &old, true).before.is_some());
    }
}
