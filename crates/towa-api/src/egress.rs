//! Egress (docs/design/egress.md): kanata's configuration for each node, assembled from the
//! database, and its validation with kanata's own library before a change is accepted.
//!
//! Every change that can alter an assembled configuration bumps one counter, the egress
//! version, first in its transaction: writers queue on the counter's row, and a node is sent
//! the configuration again when it reports an older version. A reader takes the counter
//! before the rows, so what it sends is at least as new as the version it names.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sqlx::Row;
use towa_node_proto::v1::{EgressRulesetRef, MachineEgress};

use crate::db::{Tx, now_ms};
use crate::error::{ApiError, ApiResult, Kind};

pub(crate) mod fields;

/// What kanata's validation needs to know of the nodes' kanata: the same as their settings
/// files say, or towa-api accepts what the nodes refuse (or the other way round).
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Settings {
    pub dns_mode: kanata_policy::DnsMode,
    pub interception: bool,
    pub env_refs: Vec<String>,
    pub file_refs: Vec<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            dns_mode: kanata_policy::DnsMode::FakeIp,
            interception: true,
            env_refs: vec![],
            file_refs: vec![],
        }
    }
}

impl Settings {
    fn policy(&self) -> kanata_policy::Settings {
        kanata_policy::Settings {
            dns_mode: self.dns_mode,
            interception: self.interception,
            env_refs: self.env_refs.clone(),
            file_refs: self.file_refs.clone(),
        }
    }
}

crate::str_enum! {
    /// The kinds of operator resources, spelled as in their paths (`/v1/egress/<kind>`) and
    /// the database.
    pub enum ResourceKind {
        SecretSources = "secret-sources",
        Rulesets = "rulesets",
        Profiles = "profiles",
    }
}

impl ResourceKind {
    /// Its section in kanata's configuration.
    pub fn section(self) -> &'static str {
        match self {
            ResourceKind::SecretSources => "secret_sources",
            ResourceKind::Rulesets => "rulesets",
            ResourceKind::Profiles => "profiles",
        }
    }
}

crate::str_enum! {
    /// A template's and a machine's network.
    pub enum Network {
        /// No network devices (stage 1a on).
        None = "none",
        /// Out through kanata only.
        Egress = "egress",
    }
}

/// A machine's egress field (ADR 5): three explicit references.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fields {
    pub profile: String,
    /// Added after the profile's, in this order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rulesets: Vec<String>,
    /// `<ruleset>.<slot>` → Credential ID.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub credentials: BTreeMap<String, String>,
}

#[derive(Clone, Debug)]
pub struct Credential {
    pub owner: String,
    /// Shared with this project; personal when none.
    pub project: Option<String>,
    pub source: String,
    pub reference: String,
    pub slot: String,
    pub revoked: bool,
    /// A machine's token (ADR 6): bound to that machine only.
    pub machine: Option<String>,
}

impl Credential {
    /// One person's own (docs/design/sharing.md): of no project, and no machine's token
    /// (which reaches only its machine's tree, and follows the tree's list).
    pub fn personal(&self) -> bool {
        self.project.is_none() && self.machine.is_none()
    }
}

/// Why a machine may not use a Credential bound to it (`World::standing`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unusable {
    Revoked,
    /// Another project's, or another person's own.
    NotForTheMachine,
    /// A personal Credential, and the machine's tree is shared (docs/design/sharing.md).
    SharedMachine,
    /// Its owner is disabled: it may be enabled again.
    OwnerDisabled,
    /// A personal Credential (or a machine's token) whose owner is no longer in the machine's
    /// project: they may come back.
    OwnerLeft,
}

impl Unusable {
    /// Whether it may become usable again without anyone binding it anew.
    pub fn paused(self) -> bool {
        matches!(self, Unusable::OwnerDisabled | Unusable::OwnerLeft)
    }
}

#[derive(Clone, Debug)]
pub struct Machine {
    pub node: String,
    pub project: String,
    /// The egress principal (ADR 5).
    pub principal: String,
    /// Its tree's list is not empty (crate::sharing): it may use no personal Credential.
    pub shared: bool,
    /// Its tree's list in one form (crate::sharing::canonical): part of the source API's
    /// bindings, which change with the list.
    pub shared_with: Vec<u8>,
    pub fields: Fields,
}

#[derive(Clone, Debug)]
pub struct Grant {
    pub machine: String,
    /// kanata allow rules: hosts and ports only.
    pub allow: Value,
    pub expires_ms: Option<i64>,
}

/// Everything an assembled configuration depends on.
#[derive(Clone, Debug, Default)]
pub struct World {
    /// kind → name → kanata's body.
    pub resources: BTreeMap<ResourceKind, BTreeMap<String, Value>>,
    pub credentials: BTreeMap<String, Credential>,
    /// Machines with egress not forgotten yet.
    pub machines: BTreeMap<String, Machine>,
    /// Grants neither revoked nor expired.
    pub grants: BTreeMap<String, Grant>,
    /// (project, principal).
    pub members: HashSet<(String, String)>,
    pub operators: HashSet<String>,
    pub disabled: HashSet<String>,
}

/// The configuration for one node, or for all of them (validation).
#[derive(Clone, Debug, Default)]
pub struct Assembly {
    /// kanata's configuration without clients.
    pub shared: Map<String, Value>,
    pub machines: BTreeMap<String, MachineEgress>,
}

/// Bumps the egress version: first in a transaction that changes what is assembled.
pub async fn bump(tx: &mut Tx<'_>) -> Result<i64, sqlx::Error> {
    Ok(
        sqlx::query("UPDATE counters SET n = n + 1 WHERE id = 'egress' RETURNING n")
            .fetch_one(&mut **tx)
            .await?
            .get(0),
    )
}

pub async fn version(conn: &mut sqlx::AnyConnection) -> Result<i64, sqlx::Error> {
    Ok(sqlx::query("SELECT n FROM counters WHERE id = 'egress'")
        .fetch_one(&mut *conn)
        .await?
        .get(0))
}

impl World {
    pub async fn load(conn: &mut sqlx::AnyConnection) -> ApiResult<World> {
        let mut w = World::default();
        for kind in ResourceKind::ALL {
            w.resources.insert(*kind, BTreeMap::new());
        }
        for r in sqlx::query("SELECT kind, name, body FROM egress_resources")
            .fetch_all(&mut *conn)
            .await?
        {
            if let Some(kind) = ResourceKind::parse(&r.get::<String, _>(0)) {
                let body =
                    serde_json::from_str(&r.get::<String, _>(2)).map_err(ApiError::internal)?;
                w.resources.entry(kind).or_default().insert(r.get(1), body);
            }
        }
        for r in sqlx::query(
            "SELECT id, owner, project, source, ref, slot, revoked, machine FROM credentials",
        )
        .fetch_all(&mut *conn)
        .await?
        {
            w.credentials.insert(
                r.get(0),
                Credential {
                    owner: r.get(1),
                    project: r.get(2),
                    source: r.get(3),
                    reference: r.get(4),
                    slot: r.get(5),
                    revoked: r.get::<i64, _>(6) != 0,
                    machine: r.get(7),
                },
            );
        }
        for r in sqlx::query(
            "SELECT id, node, project, egress_principal, egress, shared_with FROM machines \
             WHERE network = $1 AND forgotten = 0",
        )
        .bind(Network::Egress.as_str())
        .fetch_all(&mut *conn)
        .await?
        {
            let fields: Option<String> = r.get(4);
            let fields = fields
                .map(|f| serde_json::from_str(&f))
                .transpose()
                .map_err(ApiError::internal)?
                .unwrap_or_default();
            w.machines.insert(
                r.get(0),
                Machine {
                    node: r.get(1),
                    project: r.get(2),
                    principal: r.get(3),
                    shared: crate::sharing::shared(&r.get::<String, _>(5)),
                    shared_with: crate::sharing::canonical(&r.get::<String, _>(5)),
                    fields,
                },
            );
        }
        for r in sqlx::query(
            "SELECT id, machine, allow, expires_ms FROM grants \
             WHERE revoked = 0 AND (expires_ms IS NULL OR expires_ms > $1)",
        )
        .bind(now_ms())
        .fetch_all(&mut *conn)
        .await?
        {
            w.grants.insert(
                r.get(0),
                Grant {
                    machine: r.get(1),
                    allow: serde_json::from_str(&r.get::<String, _>(2))
                        .map_err(ApiError::internal)?,
                    expires_ms: r.get(3),
                },
            );
        }
        for r in sqlx::query("SELECT project, principal FROM members")
            .fetch_all(&mut *conn)
            .await?
        {
            w.members.insert((r.get(0), r.get(1)));
        }
        for r in sqlx::query("SELECT id, operator, disabled FROM principals")
            .fetch_all(&mut *conn)
            .await?
        {
            let id: String = r.get(0);
            if r.get::<i64, _>(1) != 0 {
                w.operators.insert(id.clone());
            }
            if r.get::<i64, _>(2) != 0 {
                w.disabled.insert(id);
            }
        }
        Ok(w)
    }

    /// The resources of a kind.
    pub fn of(&self, kind: ResourceKind) -> &BTreeMap<String, Value> {
        static EMPTY: BTreeMap<String, Value> = BTreeMap::new();
        self.resources.get(&kind).unwrap_or(&EMPTY)
    }

    /// Whether a machine may use a Credential now (ADR 5): neither revoked nor its owner
    /// disabled; shared with the machine's project, or the egress principal's own while they
    /// are still in that project, and the machine personal (docs/design/sharing.md; a
    /// machine's token is not personal in this sense).
    pub fn usable(&self, c: &Credential, m: &Machine) -> bool {
        self.standing(c, m).is_ok()
    }

    /// `usable`, with why not: what may change back by itself (the owner's standing) told
    /// apart from what does not. The lasting reasons come first, so that a Credential that
    /// could never be used is never said to be only paused.
    pub fn standing(&self, c: &Credential, m: &Machine) -> Result<(), Unusable> {
        if c.revoked {
            return Err(Unusable::Revoked);
        }
        match &c.project {
            Some(p) if *p != m.project => return Err(Unusable::NotForTheMachine),
            Some(_) => {}
            None if c.owner != m.principal => return Err(Unusable::NotForTheMachine),
            None if c.personal() && m.shared => return Err(Unusable::SharedMachine),
            None => {}
        }
        if self.disabled.contains(&c.owner) {
            return Err(Unusable::OwnerDisabled);
        }
        let member = self.operators.contains(&c.owner)
            || self.members.contains(&(m.project.clone(), c.owner.clone()));
        if c.project.is_none() && !member {
            return Err(Unusable::OwnerLeft);
        }
        Ok(())
    }

    /// The configuration for `node`, or for every node (`None`), with every resource for
    /// validation then. A node gets only what its machines reference, so that a personal
    /// Credential reaches only the kanata that needs it (ADR 5).
    pub fn assemble(&self, node: Option<&str>) -> Assembly {
        let mut out = Assembly::default();
        let (mut profiles, mut rulesets, mut secrets) =
            (BTreeSet::new(), BTreeSet::new(), BTreeSet::new());
        let mut grant_rulesets = Map::new();
        for (id, m) in &self.machines {
            if node.is_some_and(|n| n != m.node) {
                continue;
            }
            profiles.insert(m.fields.profile.clone());
            let mut refs: Vec<EgressRulesetRef> = m
                .fields
                .rulesets
                .iter()
                .map(|r| {
                    rulesets.insert(r.clone());
                    EgressRulesetRef {
                        name: r.clone(),
                        expires_unix_ms: 0,
                    }
                })
                .collect();
            for (gid, g) in self.grants.iter().filter(|(_, g)| g.machine == *id) {
                grant_rulesets.insert(gid.clone(), json!({"allow": g.allow}));
                refs.push(EgressRulesetRef {
                    name: gid.clone(),
                    expires_unix_ms: g.expires_ms.unwrap_or(0),
                });
            }
            let mut assigned = BTreeMap::new();
            for (slot, cid) in &m.fields.credentials {
                if let Some(c) = self.credentials.get(cid)
                    && self.usable(c, m)
                {
                    assigned.insert(slot.clone(), cid.clone());
                    secrets.insert(cid.clone());
                }
            }
            out.machines.insert(
                id.clone(),
                MachineEgress {
                    profile: m.fields.profile.clone(),
                    rulesets: refs,
                    secrets: assigned.into_iter().collect(),
                },
            );
        }
        let all = node.is_none();
        let profile_bodies = self.of(ResourceKind::Profiles);
        for p in &profiles {
            if let Some(names) = profile_bodies.get(p).and_then(|b| b["rulesets"].as_array()) {
                rulesets.extend(names.iter().filter_map(|n| n.as_str().map(str::to_owned)));
            }
        }
        let mut secret_map = Map::new();
        for cid in &secrets {
            let c = &self.credentials[cid];
            secret_map.insert(cid.clone(), json!({"source": c.source, "ref": c.reference}));
        }
        let pick = |k: ResourceKind, names: &BTreeSet<String>| -> Map<String, Value> {
            self.of(k)
                .iter()
                .filter(|(n, _)| all || names.contains(*n))
                .map(|(n, b)| (n.clone(), b.clone()))
                .collect()
        };
        let mut ruleset_map = pick(ResourceKind::Rulesets, &rulesets);
        ruleset_map.extend(grant_rulesets);
        // Every secret source: they say where values are, not what they are, and rulesets
        // refer to them too (a broker rule's source), not only Credentials.
        let sources: Map<String, Value> = self
            .of(ResourceKind::SecretSources)
            .iter()
            .map(|(n, b)| (n.clone(), b.clone()))
            .collect();
        let profiles = pick(ResourceKind::Profiles, &profiles);
        out.shared.insert(
            ResourceKind::SecretSources.section().into(),
            Value::Object(sources),
        );
        out.shared
            .insert("secrets".into(), Value::Object(secret_map));
        out.shared.insert(
            ResourceKind::Rulesets.section().into(),
            Value::Object(ruleset_map),
        );
        out.shared.insert(
            ResourceKind::Profiles.section().into(),
            Value::Object(profiles),
        );
        out
    }
}

impl Assembly {
    /// kanata's whole configuration, with addresses made up for the clients (validation only:
    /// a node puts its own).
    fn kanata_json(&self) -> Value {
        let mut out = self.shared.clone();
        out.insert("api_version".into(), json!("v1"));
        let clients: Vec<Value> = self
            .machines
            .iter()
            .enumerate()
            .map(|(i, (id, m))| {
                let addr = std::net::Ipv4Addr::from(0x0a00_0001u32 + i as u32);
                let mut c =
                    json!({"name": id, "source": format!("{addr}/32"), "profile": m.profile});
                if !m.rulesets.is_empty() {
                    c["rulesets"] = json!(m.rulesets.iter().map(|r| &r.name).collect::<Vec<_>>());
                }
                if !m.secrets.is_empty() {
                    c["secrets"] = json!(m.secrets);
                }
                c
            })
            .collect();
        out.insert("clients".into(), Value::Array(clients));
        Value::Object(out)
    }
}

/// Warnings taken as errors: they are where kanata's order would decide
/// (docs/design/egress-config.md, "順序が効く場面を作らない").
const REFUSED_WARNINGS: &[&str] = &["inject-overlap", "rewrite-overlap", "rewrite-shadowed"];

/// Compiles the configuration for every node at once (`None`), or for one node: what its
/// kanata gets, which a node must take as surely as the whole.
fn compile(
    w: &World,
    node: Option<&str>,
    settings: &Settings,
) -> ApiResult<kanata_policy::Snapshot> {
    let text = w.assemble(node).kanata_json().to_string();
    let config = kanata_policy::Config::from_json(text.as_bytes()).map_err(|e| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            Kind::EgressInvalid,
            format!("kanata cannot read the configuration: {e}"),
        )
    })?;
    let (snapshot, report) = kanata_policy::compile(&config, &settings.policy());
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

/// Checks `new` before it is written: kanata's errors and the warnings above refuse it; with
/// `reach`, so does a Credential's value reaching more destinations than in `old`, unless
/// confirmed.
pub fn validate(old: &World, new: &World, settings: &Settings, reach: bool) -> ApiResult<()> {
    let snapshot = compile(new, None, settings)?;
    let nodes: BTreeSet<&str> = new.machines.values().map(|m| m.node.as_str()).collect();
    for node in nodes {
        compile(new, Some(node), settings).map_err(|e| e.with("node", node))?;
    }
    if reach {
        let before = compile(old, None, settings).ok();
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

#[cfg(test)]
mod tests {
    use super::*;

    fn world() -> World {
        let mut w = World::default();
        w.resources.insert(
            ResourceKind::SecretSources,
            [("env".to_owned(), json!({"type": "env"}))].into(),
        );
        w.resources.insert(
            ResourceKind::Rulesets,
            [
                (
                    "web".to_owned(),
                    json!({
                        "slots": {"token": {"placeholder": "tok_{id}"}},
                        "allow": [{"hosts": ["example.com"]}],
                        "inject": [{"slot": "token", "hosts": ["api.example.com"], "header": "authorization"}],
                    }),
                ),
                ("other".to_owned(), json!({"allow": [{"hosts": ["other.example"]}]})),
            ]
            .into(),
        );
        w.resources.insert(
            ResourceKind::Profiles,
            [("web".to_owned(), json!({"rulesets": ["web"]}))].into(),
        );
        w.credentials.insert(
            "cred_a".into(),
            Credential {
                owner: "prn_a".into(),
                project: None,
                source: "env".into(),
                reference: "KANATA_SECRET_A".into(),
                slot: "web.token".into(),
                revoked: false,
                machine: None,
            },
        );
        w.members.insert(("prj_1".into(), "prn_a".into()));
        w.machines.insert(
            "mch_1".into(),
            Machine {
                node: "nod_1".into(),
                project: "prj_1".into(),
                principal: "prn_a".into(),
                shared: false,
                shared_with: vec![],
                fields: Fields {
                    profile: "web".into(),
                    rulesets: vec![],
                    credentials: [("web.token".to_owned(), "cred_a".to_owned())].into(),
                },
            },
        );
        w
    }

    fn settings() -> Settings {
        Settings {
            env_refs: vec!["KANATA_SECRET_".into()],
            ..Settings::default()
        }
    }

    #[test]
    fn a_node_gets_what_its_machines_reference() {
        let w = world();
        let a = w.assemble(Some("nod_1"));
        assert_eq!(a.machines["mch_1"].secrets["web.token"], "cred_a");
        assert!(
            a.shared["rulesets"].get("other").is_none(),
            "{:?}",
            a.shared
        );
        assert_eq!(a.shared["secrets"]["cred_a"]["ref"], "KANATA_SECRET_A");
        let none = w.assemble(Some("nod_2"));
        assert!(none.machines.is_empty());
        assert_eq!(none.shared["secrets"], json!({}));
        validate(&w, &w, &settings(), true).unwrap();
    }

    /// A source that only a ruleset names (a broker rule's): a node's kanata needs it too,
    /// and each node's configuration is validated as well as the whole.
    #[test]
    fn a_source_only_a_ruleset_names_reaches_the_node() {
        let mut w = world();
        w.resources
            .get_mut(&ResourceKind::SecretSources)
            .unwrap()
            .insert(
                "brk".into(),
                json!({"type": "grpc", "endpoint": "unix:/run/brk.sock"}),
            );
        w.resources
            .get_mut(&ResourceKind::Rulesets)
            .unwrap()
            .insert(
                "svc".into(),
                json!({
                    "slots": {"signing_key": {"placeholder": "sk-{id}"}},
                    "broker": [{"name": "hmac", "source": "brk", "slots": ["signing_key"],
                                "hosts": ["api.example.com"], "may_change": ["headers"]}],
                }),
            );
        w.resources
            .get_mut(&ResourceKind::Profiles)
            .unwrap()
            .insert("web".into(), json!({"rulesets": ["web", "svc"]}));
        let a = w.assemble(Some("nod_1"));
        assert!(
            a.shared["secret_sources"].get("brk").is_some(),
            "{:?}",
            a.shared
        );
        validate(&w, &w, &settings(), false).unwrap();
    }

    #[test]
    fn a_revoked_credential_or_one_whose_owner_left_is_not_assigned() {
        let mut w = world();
        w.credentials.get_mut("cred_a").unwrap().revoked = true;
        assert!(w.assemble(None).machines["mch_1"].secrets.is_empty());
        let mut w = world();
        w.members.clear();
        assert!(w.assemble(None).machines["mch_1"].secrets.is_empty());
        let mut w = world();
        w.disabled.insert("prn_a".into());
        assert!(w.assemble(None).machines["mch_1"].secrets.is_empty());
    }

    /// What may come back by itself is paused; a lasting reason wins over it.
    #[test]
    fn standing_tells_paused_from_gone() {
        let standing = |w: &World| w.standing(&w.credentials["cred_a"], &w.machines["mch_1"]);
        let mut w = world();
        assert_eq!(standing(&w), Ok(()));
        w.members.clear();
        assert_eq!(standing(&w), Err(Unusable::OwnerLeft));
        w.disabled.insert("prn_a".into());
        assert_eq!(standing(&w), Err(Unusable::OwnerDisabled));
        assert!(standing(&w).unwrap_err().paused());
        w.machines.get_mut("mch_1").unwrap().shared = true;
        assert_eq!(standing(&w), Err(Unusable::SharedMachine));
        w.credentials.get_mut("cred_a").unwrap().revoked = true;
        assert_eq!(standing(&w), Err(Unusable::Revoked));
        assert!(!standing(&w).unwrap_err().paused());
    }

    #[test]
    fn errors_overlaps_and_reach_growth_are_refused() {
        let old = world();
        let mut new = old.clone();
        new.machines.get_mut("mch_1").unwrap().fields.profile = "missing".into();
        let e = validate(&old, &new, &settings(), false).unwrap_err();
        assert_eq!(e.kind, Kind::EgressInvalid, "{e:?}");

        // The same header of the same host, written by two rulesets of one machine.
        let mut new = old.clone();
        // (Replacing different placeholders does not compete; `set` does.)
        let dup = json!({
            "slots": {"token": {"placeholder": "dup_{id}"}},
            "inject": [{"slot": "token", "hosts": ["api.example.com"], "header": "authorization", "mode": "set"}],
        });
        new.resources
            .get_mut(&ResourceKind::Rulesets)
            .unwrap()
            .insert("dup".into(), dup);
        let m = new.machines.get_mut("mch_1").unwrap();
        m.fields.rulesets = vec!["dup".into()];
        m.fields
            .credentials
            .insert("dup.token".into(), "cred_a".into());
        let e = validate(&old, &new, &settings(), false).unwrap_err();
        assert_eq!(e.kind, Kind::EgressInvalid, "{e:?}");
        assert!(
            e.details["issues"].to_string().contains("inject-overlap"),
            "{e:?}"
        );

        // The token written to one more host.
        let mut new = old.clone();
        new.resources
            .get_mut(&ResourceKind::Rulesets)
            .unwrap()
            .get_mut("web")
            .unwrap()["inject"][0]["hosts"] = json!(["api.example.com", "evil.example"]);
        let e = validate(&old, &new, &settings(), true).unwrap_err();
        assert_eq!(e.kind, Kind::ReachGrowth, "{e:?}");
        validate(&old, &new, &settings(), false).unwrap();
    }
}
