//! Egress on the node (docs/design/egress.md): the egress configuration from towa-api, kept in
//! the state store; the address of each machine that goes out through kanata; and kanata's
//! configuration, made from both and applied whole, one change at a time.
//!
//! towa-api leaves the clients' source addresses out: the node allocates them. Grants that
//! expire are taken out here, so they end on time while towa-api is down.

use std::collections::{BTreeMap, BTreeSet};
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use prost::Message;
use serde_json::{Value, json};
use tokio::sync::{Notify, watch};
use towa_node_proto::v1::{EgressConfig, EgressStatus, ErrorKind};

use crate::runtime::Failure;
use crate::store::SharedStore;

mod fallback;
use fallback::{Accepted, fallback};

/// Allocation kind of the machines' addresses.
pub const ADDRESS_KIND: &str = "egress";
/// The node's range, 10.77.0.0/16, as /30s.
pub const ADDRESSES: u64 = 1 << 14;
const BASE: u32 = (10 << 24) | (77 << 16);

/// The address pair of a machine: the host side, and the source kanata sees.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Address {
    pub index: u64,
}

impl Address {
    pub fn host(&self) -> Ipv4Addr {
        Ipv4Addr::from(BASE + (self.index as u32) * 4 + 1)
    }
    pub fn source(&self) -> Ipv4Addr {
        Ipv4Addr::from(BASE + (self.index as u32) * 4 + 2)
    }
}

/// The guest's fixed address and gateway, the same in every machine (so that a machine moved
/// to another address, by a fork, needs nothing changed inside).
pub const GUEST_CIDR: &str = "172.31.255.2/24";
pub const GUEST_GATEWAY: &str = "172.31.255.1";
pub const GUEST_NET: &str = "172.31.255.0/24";

/// Features of kanata the node relies on.
pub const KANATA_FEATURES: &[&str] = &[
    "denials",
    "private.own",
    "warnings.inject-overlap",
    "reach.target",
];

#[derive(Debug)]
pub enum PutError {
    /// The generation is not the one given.
    Conflict,
    /// kanata refused the configuration.
    Refused(String),
    Other(String),
}

/// kanata's admin API, as the node uses it.
#[async_trait]
pub trait Kanata: Send + Sync + 'static {
    async fn features(&self) -> Result<Vec<String>, String>;
    /// The current generation (0 when nothing was committed).
    async fn generation(&self) -> Result<u64, String>;
    /// Replaces the whole configuration if the generation is still `expected`.
    async fn put_config(&self, expected: u64, config: &Value) -> Result<u64, PutError>;
    /// `GET /v1/denials` as kanata answers it.
    async fn denials(&self, after: u64, limit: u32, wait: u32) -> Result<Value, String>;
}

/// kanata over its admin socket.
pub struct HttpKanata {
    client: reqwest::Client,
}

impl HttpKanata {
    pub fn new(socket: PathBuf) -> Self {
        HttpKanata {
            client: reqwest::Client::builder()
                .unix_socket(socket)
                .timeout(Duration::from_secs(90))
                .build()
                .expect("a client"),
        }
    }

    async fn json(&self, r: reqwest::RequestBuilder) -> Result<(u16, Value, Option<u64>), String> {
        let resp = r.send().await.map_err(|e| format!("kanata: {e}"))?;
        let status = resp.status().as_u16();
        let etag = resp
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim_matches('"').parse().ok());
        let body = resp.json().await.unwrap_or(Value::Null);
        Ok((status, body, etag))
    }
}

const URL: &str = "http://kanata";

#[async_trait]
impl Kanata for HttpKanata {
    async fn features(&self) -> Result<Vec<String>, String> {
        let (status, body, _) = self
            .json(self.client.get(format!("{URL}/v1/capabilities")))
            .await?;
        if status != 200 {
            return Err(format!("kanata: capabilities: {status}"));
        }
        Ok(body["features"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|f| f.as_str().map(str::to_owned))
            .collect())
    }

    async fn generation(&self) -> Result<u64, String> {
        let (status, _, etag) = self
            .json(self.client.get(format!("{URL}/v1/config")))
            .await?;
        match status {
            200 => Ok(etag.unwrap_or(0)),
            // Nothing committed yet.
            404 => Ok(0),
            s => Err(format!("kanata: configuration: {s}")),
        }
    }

    async fn put_config(&self, expected: u64, config: &Value) -> Result<u64, PutError> {
        let r = self
            .client
            .put(format!("{URL}/v1/config"))
            .header(reqwest::header::IF_MATCH, format!("\"{expected}\""))
            .json(config);
        let (status, body, _) = self.json(r).await.map_err(PutError::Other)?;
        match status {
            200 => body["generation"]
                .as_u64()
                .ok_or_else(|| PutError::Other("kanata: no generation".into())),
            412 => Err(PutError::Conflict),
            400 | 409 | 422 => Err(PutError::Refused(body.to_string())),
            s => Err(PutError::Other(format!("kanata: {s}: {body}"))),
        }
    }

    async fn denials(&self, after: u64, limit: u32, wait: u32) -> Result<Value, String> {
        let r = self.client.get(format!(
            "{URL}/v1/denials?after={after}&limit={limit}&wait={wait}"
        ));
        let (status, body, _) = self.json(r).await?;
        match status {
            200 => Ok(body),
            s => Err(format!("kanata: denials: {s}: {body}")),
        }
    }
}

/// The longest the applier waits between two attempts.
pub const REAPPLY: Duration = Duration::from_secs(60);
/// The pause after a failed attempt.
const RETRY: Duration = Duration::from_secs(2);

/// How long the applier waits after an attempt: a pause after a failure; otherwise until the
/// next grant expires (`Ok(Some(at))`, in ms), but never longer than [`REAPPLY`].
fn next_attempt(attempt: Result<Option<i64>, ()>, now: i64) -> Duration {
    match attempt {
        Err(()) => RETRY,
        Ok(Some(at)) => Duration::from_millis((at - now).max(0) as u64 + 1).min(REAPPLY),
        Ok(None) => REAPPLY,
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default()
}

/// kanata's configuration for the egress configuration and the clients that have addresses:
/// grants that expired by `now` left out. Also returns when the next grant expires.
pub fn kanata_config(
    config: &EgressConfig,
    clients: &BTreeMap<String, Address>,
    now: i64,
) -> Result<(Value, Option<i64>), String> {
    let mut out: Value = if config.shared_json.is_empty() {
        json!({})
    } else {
        serde_json::from_str(&config.shared_json).map_err(|e| format!("shared_json: {e}"))?
    };
    let obj = out.as_object_mut().ok_or("shared_json is not an object")?;
    obj.insert("api_version".into(), json!("v1"));
    obj.remove("clients");
    let mut next = None::<i64>;
    let mut list = vec![];
    for (id, addr) in clients {
        let Some(m) = config.machines.get(id) else {
            continue;
        };
        let mut rulesets = vec![];
        for r in &m.rulesets {
            if r.expires_unix_ms != 0 {
                if r.expires_unix_ms <= now {
                    continue;
                }
                next = Some(next.map_or(r.expires_unix_ms, |n| n.min(r.expires_unix_ms)));
            }
            rulesets.push(r.name.clone());
        }
        let mut client = json!({
            "name": id,
            "source": format!("{}/32", addr.source()),
            "profile": m.profile,
        });
        if !rulesets.is_empty() {
            client["rulesets"] = json!(rulesets);
        }
        if !m.secrets.is_empty() {
            client["secrets"] = json!(m.secrets);
        }
        list.push(client);
    }
    obj.insert("clients".into(), Value::Array(list));
    Ok((out, next))
}

#[derive(Default)]
struct State {
    config: EgressConfig,
    /// Machines with an address: kanata's clients when the configuration has them.
    clients: BTreeMap<String, Address>,
    /// kanata's generation as last seen (None after a failure: read it again).
    generation: Option<u64>,
    /// The last configuration put and the generation that holds it: while kanata still has
    /// that generation, the same configuration is not put again (kept across failures, since
    /// the generation shows whether kanata still has it).
    has: Option<(u64, Value)>,
    /// What the last successful change contained.
    applied_clients: BTreeSet<String>,
    applied_version: u64,
    /// The last egress configuration kanata accepted and the clients it was applied with,
    /// narrowed by every fallback since: what a refusal falls back to. Kept in memory only, so
    /// a node that restarts has none until kanata accepts a configuration again.
    accepted: Option<Accepted>,
    /// When kanata last refused the latest configuration of a version (the version, its
    /// reason): that version is not put again before [`RETRY`] has passed, whatever clients
    /// it has, however often the applier is woken (each attach and detach wakes it).
    refused_latest: Option<(u64, String, std::time::Instant)>,
    /// The same for a fallback: none is put again before [`RETRY`] has passed.
    refused_fallback: Option<(String, std::time::Instant)>,
    /// Attempts started, and the number of the last one that finished.
    started: u64,
    finished: u64,
    error: String,
}

/// Which configuration a put is, for [`Egress::put_unless_refused`].
#[derive(Clone, Copy)]
enum Kind {
    /// The latest, of this version.
    Latest(u64),
    Fallback,
}

/// Why an attempt to put a configuration failed.
enum PutFailure {
    Refused(String),
    Other(String),
}

impl PutFailure {
    fn message(&self) -> String {
        match self {
            PutFailure::Refused(r) => format!("kanata refused the configuration: {r}"),
            PutFailure::Other(e) => e.clone(),
        }
    }
}

impl From<String> for PutFailure {
    fn from(e: String) -> Self {
        PutFailure::Other(e)
    }
}

/// How an attempt ended.
enum Attempt {
    /// The latest configuration is what kanata has; when its next grant expires.
    Latest {
        generation: u64,
        value: Value,
        next: Option<i64>,
    },
    /// kanata refused it; the fallback is what kanata has now.
    Fallback {
        generation: u64,
        value: Value,
        accepted: Accepted,
        refusal: String,
    },
    Failed(String),
}

/// The egress side of the node.
#[derive(Clone)]
pub struct Egress {
    inner: Arc<Inner>,
}

struct Inner {
    kanata: Arc<dyn Kanata>,
    /// The node's state store (the node's connection, in towa-node), taken after `state`;
    /// nothing takes `state` while it is held.
    store: SharedStore,
    state: Mutex<State>,
    /// Wakes the applier.
    changed: Notify,
    /// The applier's progress: bumped after every attempt.
    applied: watch::Sender<u64>,
}

const CONFIG_KEY: &str = "egress_config";

impl Egress {
    /// Loads what the store has. Call [`Egress::run`] to apply.
    pub fn open(kanata: Arc<dyn Kanata>, store: impl Into<SharedStore>) -> Result<Egress, String> {
        let store: SharedStore = store.into();
        let (config, clients) = {
            let st = store.lock();
            let config = match st.blob(CONFIG_KEY).map_err(|e| e.to_string())? {
                Some(b) => EgressConfig::decode(&*b).map_err(|e| e.to_string())?,
                None => EgressConfig::default(),
            };
            let clients = st
                .allocations(ADDRESS_KIND)
                .map_err(|e| e.to_string())?
                .into_iter()
                .map(|(index, owner)| (owner, Address { index }))
                .collect();
            (config, clients)
        };
        Ok(Egress {
            inner: Arc::new(Inner {
                kanata,
                store,
                state: Mutex::new(State {
                    config,
                    clients,
                    ..Default::default()
                }),
                changed: Notify::new(),
                applied: watch::Sender::new(0),
            }),
        })
    }

    /// Bumped after every attempt to apply (its status may have changed).
    pub fn subscribe_applied(&self) -> watch::Receiver<u64> {
        self.inner.applied.subscribe()
    }

    pub fn kanata(&self) -> &Arc<dyn Kanata> {
        &self.inner.kanata
    }

    pub fn status(&self) -> EgressStatus {
        let st = self.inner.state.lock().unwrap();
        EgressStatus {
            version: st.config.version,
            applied_version: st.applied_version,
            error: st.error.clone(),
        }
    }

    /// Takes a newer egress configuration (kept before it returns). Returns the version held.
    pub fn put(&self, config: EgressConfig) -> Result<u64, String> {
        {
            let mut st = self.inner.state.lock().unwrap();
            if config.version <= st.config.version {
                return Ok(st.config.version);
            }
            kanata_config(&config, &BTreeMap::new(), 0)?;
            self.inner
                .store
                .lock()
                .put_blob(CONFIG_KEY, &config.encode_to_vec())
                .map_err(|e| e.to_string())?;
            st.config = config;
        }
        self.inner.changed.notify_one();
        Ok(self.inner.state.lock().unwrap().config.version)
    }

    pub fn address(&self, machine: &str) -> Option<Address> {
        self.inner
            .state
            .lock()
            .unwrap()
            .clients
            .get(machine)
            .copied()
    }

    /// The machine's address (allocated now if it has none) once kanata has it as a client.
    /// None while the egress configuration does not name the machine yet.
    pub async fn attach(&self, machine: &str) -> Result<Option<Address>, Failure> {
        if !self
            .inner
            .state
            .lock()
            .unwrap()
            .config
            .machines
            .contains_key(machine)
        {
            return Ok(None);
        }
        let had = self
            .inner
            .state
            .lock()
            .unwrap()
            .clients
            .get(machine)
            .copied();
        let addr = match had {
            Some(a) => a,
            None => self.allocate(machine).await?,
        };
        self.wait_applied(|st| st.applied_clients.contains(machine))
            .await?;
        Ok(Some(addr))
    }

    /// Takes the machine out of kanata, then frees its address (in that order, ADR 2).
    pub async fn detach(&self, machine: &str) -> Result<(), Failure> {
        let had = {
            let mut st = self.inner.state.lock().unwrap();
            st.clients.remove(machine)
        };
        let Some(addr) = had else { return Ok(()) };
        if let Err(e) = self
            .wait_applied(|st| !st.applied_clients.contains(machine))
            .await
        {
            // Keep the address until kanata has let go of it.
            self.inner
                .state
                .lock()
                .unwrap()
                .clients
                .insert(machine.to_owned(), addr);
            return Err(e);
        }
        let store = self.inner.store.clone();
        tokio::task::spawn_blocking(move || {
            store
                .lock()
                .write(|tx| tx.release(ADDRESS_KIND, addr.index))
        })
        .await
        .map_err(|e| Failure::retry(ErrorKind::Internal, e.to_string()))?
        .map_err(|e| Failure::retry(ErrorKind::Internal, e.to_string()))
    }

    /// Allocates the machine an address (written on a blocking thread) and makes it a client.
    /// Only the machine's reconciler attaches it, so no other allocation for it runs at once.
    async fn allocate(&self, machine: &str) -> Result<Address, Failure> {
        let (store, owner) = (self.inner.store.clone(), machine.to_owned());
        let index = tokio::task::spawn_blocking(move || {
            store
                .lock()
                .write(|tx| tx.allocate(ADDRESS_KIND, &owner, 0, ADDRESSES - 1))
        })
        .await
        .map_err(|e| Failure::retry(ErrorKind::Internal, e.to_string()))?
        .map_err(|e| Failure::retry(ErrorKind::Internal, e.to_string()))?
        .ok_or_else(|| Failure::retry(ErrorKind::NoCapacity, "no egress address is left"))?;
        let a = Address { index };
        self.inner
            .state
            .lock()
            .unwrap()
            .clients
            .insert(machine.to_owned(), a);
        Ok(a)
    }

    /// Asks the applier to run and waits until `done` holds, or until an attempt that started
    /// after the call failed (one that started before it may not have seen the change).
    async fn wait_applied(&self, done: impl Fn(&State) -> bool) -> Result<(), Failure> {
        let mut rx = self.inner.applied.subscribe();
        rx.borrow_and_update();
        let mark = self.inner.state.lock().unwrap().started;
        self.inner.changed.notify_one();
        loop {
            {
                let st = self.inner.state.lock().unwrap();
                if done(&st) {
                    return Ok(());
                }
                if st.finished > mark && !st.error.is_empty() {
                    return Err(Failure::retry(ErrorKind::Internal, st.error.clone()));
                }
            }
            if tokio::time::timeout(Duration::from_secs(30), rx.changed())
                .await
                .is_err()
            {
                return Err(Failure::retry(
                    ErrorKind::Internal,
                    "kanata did not take the configuration in time",
                ));
            }
        }
    }

    /// Applies the configuration whenever it changes, a grant expires, or an attempt failed
    /// (again after a pause), and at least every [`REAPPLY`] (kanata may have restarted).
    pub async fn run(self) {
        loop {
            let next = self.apply_once().await;
            let wait = next_attempt(next, now_ms());
            let _ = tokio::time::timeout(wait, self.inner.changed.notified()).await;
        }
    }

    /// Makes `value` kanata's configuration, unless it is what kanata has already (`has`, put
    /// at a generation kanata still has). `generation` is read from kanata when unknown and
    /// left at kanata's generation. Returns the generation that holds `value`.
    async fn put_value(
        &self,
        generation: &mut Option<u64>,
        has: Option<&(u64, Value)>,
        value: &Value,
    ) -> Result<u64, PutFailure> {
        let mut expected = match (*generation, has) {
            // The same as was put: put only if kanata lost it (restarted, its store made
            // again), which its generation shows.
            (_, Some((g, v))) if v == value => {
                let current = self.inner.kanata.generation().await?;
                *generation = Some(current);
                if current == *g {
                    return Ok(current);
                }
                current
            }
            (Some(g), _) => g,
            (None, _) => self.inner.kanata.generation().await?,
        };
        *generation = Some(expected);
        let mut tried_again = false;
        loop {
            match self.inner.kanata.put_config(expected, value).await {
                Ok(g) => return Ok(g),
                // kanata restarted, its store was made again, or someone else wrote it: the
                // node is the only writer, so it writes over it.
                Err(PutError::Conflict) if !tried_again => {
                    tried_again = true;
                    expected = self.inner.kanata.generation().await?;
                    *generation = Some(expected);
                }
                Err(PutError::Conflict) => {
                    return Err("kanata's generation keeps changing".to_owned().into());
                }
                Err(PutError::Refused(r)) => return Err(PutFailure::Refused(r)),
                Err(PutError::Other(e)) => return Err(PutFailure::Other(e)),
            }
        }
    }

    /// [`Egress::put_value`], but if kanata refused a configuration of the same kind (the
    /// latest of the same version, or a fallback) less than [`RETRY`] ago, it is taken as
    /// refused again without asking: at most one of each is put every [`RETRY`]. What kanata
    /// has already is still looked at, not taken as refused.
    async fn put_unless_refused(
        &self,
        kind: Kind,
        generation: &mut Option<u64>,
        has: Option<&(u64, Value)>,
        value: &Value,
    ) -> Result<u64, PutFailure> {
        if !has.is_some_and(|(_, v)| v == value) {
            let st = self.inner.state.lock().unwrap();
            let held = match kind {
                Kind::Latest(version) => st
                    .refused_latest
                    .as_ref()
                    .filter(|(v, _, _)| *v == version)
                    .map(|(_, r, at)| (r, at)),
                Kind::Fallback => st.refused_fallback.as_ref().map(|(r, at)| (r, at)),
            };
            if let Some((r, at)) = held
                && at.elapsed() < RETRY
            {
                return Err(PutFailure::Refused(r.clone()));
            }
        }
        let result = self.put_value(generation, has, value).await;
        if let Err(PutFailure::Refused(r)) = &result {
            let mut st = self.inner.state.lock().unwrap();
            let at = std::time::Instant::now();
            match kind {
                Kind::Latest(version) => st.refused_latest = Some((version, r.clone(), at)),
                Kind::Fallback => st.refused_fallback = Some((r.clone(), at)),
            }
        }
        result
    }

    /// Puts the latest configuration; if kanata refuses it, the fallback from the last
    /// accepted one (once: a refused fallback is an error like any other).
    async fn attempt(
        &self,
        config: &EgressConfig,
        clients: &BTreeMap<String, Address>,
        state: (Option<u64>, Option<(u64, Value)>, Option<Accepted>),
        now: i64,
    ) -> Attempt {
        let (mut generation, has, accepted) = state;
        let (value, next) = match kanata_config(config, clients, now) {
            Ok(v) => v,
            Err(e) => return Attempt::Failed(e),
        };
        let latest = Kind::Latest(config.version);
        let refusal = match self
            .put_unless_refused(latest, &mut generation, has.as_ref(), &value)
            .await
        {
            Ok(g) => {
                return Attempt::Latest {
                    generation: g,
                    value,
                    next,
                };
            }
            Err(e @ PutFailure::Refused(_)) => e.message(),
            Err(PutFailure::Other(e)) => return Attempt::Failed(e),
        };
        let Some(accepted) = accepted else {
            return Attempt::Failed(format!(
                "{refusal}; nothing was accepted since the node started to fall back to"
            ));
        };
        let (fb_value, narrowed) = match fallback(&accepted, config, clients, now) {
            Ok(f) => f,
            Err(e) => {
                return Attempt::Failed(format!("{refusal}; the last accepted configuration: {e}"));
            }
        };
        match self
            .put_unless_refused(Kind::Fallback, &mut generation, has.as_ref(), &fb_value)
            .await
        {
            Ok(g) => Attempt::Fallback {
                generation: g,
                value: fb_value,
                accepted: narrowed,
                refusal,
            },
            Err(e) => Attempt::Failed(format!(
                "{refusal}; the last accepted configuration failed too: {}",
                e.message()
            )),
        }
    }

    /// One attempt. Returns when the next grant expires, or Err after a failure (a refusal
    /// whose fallback kanata took included: the latest is tried again after a pause, and the
    /// refusal stays in the status meanwhile).
    async fn apply_once(&self) -> Result<Option<i64>, ()> {
        let now = now_ms();
        let (config, clients, state, id) = {
            let mut st = self.inner.state.lock().unwrap();
            st.started += 1;
            let clients: BTreeMap<String, Address> = st
                .clients
                .iter()
                .filter(|(id, _)| st.config.machines.contains_key(*id))
                .map(|(k, v)| (k.clone(), *v))
                .collect();
            let state = (st.generation, st.has.clone(), st.accepted.clone());
            (st.config.clone(), clients, state, st.started)
        };
        let attempt = self.attempt(&config, &clients, state, now).await;
        let out = {
            let mut st = self.inner.state.lock().unwrap();
            st.finished = id;
            match attempt {
                Attempt::Latest {
                    generation,
                    value,
                    next,
                } => {
                    st.generation = Some(generation);
                    st.has = Some((generation, value));
                    st.applied_clients = clients.keys().cloned().collect();
                    st.applied_version = config.version;
                    st.accepted = Some(Accepted { config, clients });
                    st.refused_latest = None;
                    st.refused_fallback = None;
                    st.error.clear();
                    Ok(next)
                }
                Attempt::Fallback {
                    generation,
                    value,
                    accepted,
                    refusal,
                } => {
                    let e = format!(
                        "{refusal}; kanata keeps the last accepted configuration (version {}) without its expired grants, what the latest takes away, and the machines gone since",
                        accepted.config.version
                    );
                    tracing::warn!("egress: {e}");
                    st.generation = Some(generation);
                    st.has = Some((generation, value));
                    st.applied_clients = accepted.clients.keys().cloned().collect();
                    st.accepted = Some(accepted);
                    st.error = e;
                    Err(())
                }
                Attempt::Failed(e) => {
                    tracing::warn!("egress: {e}");
                    // Read the generation again next time.
                    st.generation = None;
                    st.error = e;
                    Err(())
                }
            }
        };
        self.inner.applied.send_modify(|n| *n += 1);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use towa_node_proto::v1::{EgressRulesetRef, MachineEgress};

    #[test]
    fn the_applier_waits_for_the_next_grant_but_at_most_a_minute() {
        assert_eq!(next_attempt(Err(()), 0), RETRY);
        assert_eq!(next_attempt(Ok(None), 0), REAPPLY);
        assert_eq!(
            next_attempt(Ok(Some(10_000)), 1_000),
            Duration::from_millis(9_001)
        );
        // A grant a day away: kanata is still looked at every minute.
        assert_eq!(next_attempt(Ok(Some(86_400_000)), 0), REAPPLY);
        // Already past: at once.
        assert_eq!(next_attempt(Ok(Some(5)), 10), Duration::from_millis(1));
    }

    #[test]
    fn addresses_are_slash_30s_of_the_range() {
        assert_eq!(Address { index: 0 }.host(), Ipv4Addr::new(10, 77, 0, 1));
        assert_eq!(Address { index: 0 }.source(), Ipv4Addr::new(10, 77, 0, 2));
        assert_eq!(Address { index: 65 }.source(), Ipv4Addr::new(10, 77, 1, 6));
        assert_eq!(
            Address {
                index: ADDRESSES - 1
            }
            .source(),
            Ipv4Addr::new(10, 77, 255, 254)
        );
    }

    #[test]
    fn the_config_has_the_clients_with_addresses_and_live_grants() {
        let mut machines = std::collections::HashMap::new();
        machines.insert(
            "m1".to_string(),
            MachineEgress {
                profile: "web".into(),
                rulesets: vec![
                    EgressRulesetRef {
                        name: "extra".into(),
                        expires_unix_ms: 0,
                    },
                    EgressRulesetRef {
                        name: "old".into(),
                        expires_unix_ms: 100,
                    },
                    EgressRulesetRef {
                        name: "grant".into(),
                        expires_unix_ms: 300,
                    },
                ],
                secrets: [("github.token".to_string(), "cred-1".to_string())].into(),
            },
        );
        machines.insert(
            "m2".into(),
            MachineEgress {
                profile: "web".into(),
                ..Default::default()
            },
        );
        let config = EgressConfig {
            version: 3,
            shared_json: r#"{"rulesets": {"web": {}}, "clients": [{"name": "stale"}]}"#.into(),
            machines,
        };
        // m2 has no address; m3 has one but no configuration.
        let clients = [
            ("m1".to_string(), Address { index: 1 }),
            ("m3".to_string(), Address { index: 2 }),
        ]
        .into();
        let (v, next) = kanata_config(&config, &clients, 200).unwrap();
        assert_eq!(next, Some(300));
        assert_eq!(v["api_version"], "v1");
        let list = v["clients"].as_array().unwrap();
        assert_eq!(list.len(), 1, "{v}");
        assert_eq!(list[0]["name"], "m1");
        assert_eq!(list[0]["source"], "10.77.0.6/32");
        assert_eq!(list[0]["rulesets"], json!(["extra", "grant"]));
        assert_eq!(list[0]["secrets"]["github.token"], "cred-1");
        // Past the grant: gone, and nothing more to wait for.
        let (v, next) = kanata_config(&config, &clients, 300).unwrap();
        assert_eq!(v["clients"][0]["rulesets"], json!(["extra"]));
        assert_eq!(next, None);
    }
}

/// kanata in memory, for the protocol tests: keeps the configurations it is given, answers
/// denials it is told about, and can be made to refuse or to lose its generation.
#[cfg(any(test, feature = "fake"))]
pub mod fake {
    use super::*;

    #[derive(Default)]
    pub struct FakeKanata {
        pub state: Mutex<FakeState>,
        pub denied: Notify,
    }

    #[derive(Default)]
    pub struct FakeState {
        pub generation: u64,
        pub configs: Vec<Value>,
        /// The next put fails with this.
        pub refuse: Option<String>,
        /// Every put of a configuration this holds for is refused.
        pub refuse_if: Option<fn(&Value) -> bool>,
        /// The puts refused.
        pub refused: u64,
        /// Every put fails, as when kanata is down.
        pub unreachable: bool,
        pub store: String,
        pub denials: Vec<(u64, String, Value)>,
        pub seq: u64,
    }

    impl FakeKanata {
        pub fn new() -> Self {
            let k = FakeKanata::default();
            k.state.lock().unwrap().store = "store-1".into();
            k
        }

        /// The configuration applied last.
        pub fn config(&self) -> Option<Value> {
            self.state.lock().unwrap().configs.last().cloned()
        }

        /// The clients of the last configuration, by name.
        pub fn clients(&self) -> BTreeMap<String, Value> {
            self.config()
                .and_then(|c| c["clients"].as_array().cloned())
                .unwrap_or_default()
                .into_iter()
                .map(|c| (c["name"].as_str().unwrap_or_default().to_owned(), c))
                .collect()
        }

        /// kanata restarted with its store made again: another generation.
        pub fn lose_generation(&self) {
            self.state.lock().unwrap().generation += 100;
        }

        /// Numbers taken by records that kanata's limits dropped before anyone read them.
        pub fn lose_denials(&self, n: u64) {
            self.state.lock().unwrap().seq += n;
        }

        /// The store made again: another `store`, numbers from 1, the old records gone.
        pub fn replace_store(&self, store: &str) {
            let mut st = self.state.lock().unwrap();
            st.store = store.into();
            st.seq = 0;
            st.denials.clear();
        }

        pub fn deny(&self, client: &str, record: Value) -> u64 {
            let mut st = self.state.lock().unwrap();
            st.seq += 1;
            let seq = st.seq;
            st.denials.push((seq, client.into(), record));
            drop(st);
            self.denied.notify_waiters();
            seq
        }
    }

    #[async_trait]
    impl Kanata for FakeKanata {
        async fn features(&self) -> Result<Vec<String>, String> {
            Ok(KANATA_FEATURES.iter().map(|s| s.to_string()).collect())
        }

        async fn generation(&self) -> Result<u64, String> {
            Ok(self.state.lock().unwrap().generation)
        }

        async fn put_config(&self, expected: u64, config: &Value) -> Result<u64, PutError> {
            let mut st = self.state.lock().unwrap();
            if let Some(r) = st.refuse.take() {
                st.refused += 1;
                return Err(PutError::Refused(r));
            }
            if st.refuse_if.is_some_and(|f| f(config)) {
                st.refused += 1;
                return Err(PutError::Refused("refused".into()));
            }
            if st.unreachable {
                return Err(PutError::Other("kanata is down".into()));
            }
            if expected != st.generation {
                return Err(PutError::Conflict);
            }
            st.generation += 1;
            st.configs.push(config.clone());
            Ok(st.generation)
        }

        async fn denials(&self, after: u64, limit: u32, wait: u32) -> Result<Value, String> {
            let page = |st: &FakeState| {
                let records: Vec<Value> = st
                    .denials
                    .iter()
                    .filter(|(s, _, _)| *s > after)
                    .take(limit as usize)
                    .map(|(s, c, r)| json!({"seq": s, "at_ms": 1, "client": c, "record": r}))
                    .collect();
                let next = records.last().map_or(after, |r| r["seq"].as_u64().unwrap());
                let oldest = st.denials.first().map_or(st.seq + 1, |d| d.0);
                json!({"store": st.store, "oldest": oldest, "next": next, "records": records})
            };
            let notified = self.denied.notified();
            {
                let st = self.state.lock().unwrap();
                if wait == 0 || st.denials.iter().any(|(s, _, _)| *s > after) {
                    return Ok(page(&st));
                }
            }
            let _ = tokio::time::timeout(Duration::from_secs(wait.into()), notified).await;
            Ok(page(&self.state.lock().unwrap()))
        }
    }
}
