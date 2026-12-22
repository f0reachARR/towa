//! The control loop: one task per node brings the node to what the database
//! wants (docs/design/api.md, "制御ループ"; ADR 3).
//!
//! Nothing is kept in memory between steps but the node's last report: each
//! step reads the database and acts on the difference. Only this module
//! calls nodes; API handlers write the database and wake the loop.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use sqlx::Row;
use tonic::transport::{Channel, Endpoint};
use towa_node_proto::v1::node_client::NodeClient;
use towa_node_proto::v1::{
    ErrorDetail, ErrorKind, GetStateRequest, HelloRequest, HelloResponse, Image, MachineStatus,
    NodeState, NodeStatus, Operation, WatchRequest, event,
};

use crate::db::{Db, now_ms};
use crate::events::{Actor, EventKind, emit};
use crate::states;

mod denials;
mod egress;
mod images;
mod lineage;
mod machines;
mod storage;

pub use egress::grants_expired;
pub use lineage::delete_orphans;
pub(crate) use storage::accepting as storage_accepting;

#[derive(Clone, Debug)]
pub struct Config {
    /// Steps are taken again this often without any change.
    pub resync: Duration,
    pub connect_timeout: Duration,
    pub max_backoff: Duration,
    /// How long an egress configuration the node refused waits before it is sent again (a
    /// newer version is sent at once).
    pub egress_retry: Duration,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            resync: Duration::from_secs(10),
            connect_timeout: Duration::from_secs(5),
            max_backoff: Duration::from_secs(30),
            egress_retry: Duration::from_secs(10),
        }
    }
}

/// Starts a loop for every node, now and as nodes are added. Ends with the
/// returned handle's abort.
pub fn spawn(db: Db, cfg: Config) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        // Aborting this task aborts the node loops too.
        let mut loops = Loops(HashMap::new());
        let loops = &mut loops.0;
        // Each node's connection, as its session has it now: the denials share it.
        let mut channels: HashMap<String, NodeChannel> = HashMap::new();
        loop {
            let rows = sqlx::query("SELECT id FROM nodes")
                .fetch_all(&db.pool)
                .await;
            for r in logged("listing nodes", rows.map_err(Into::into)).unwrap_or_default() {
                let id: String = r.get(0);
                let ch = channels
                    .entry(id.clone())
                    .or_insert_with(|| Arc::new(tokio::sync::watch::channel(None).0))
                    .clone();
                let (d, c, n) = (db.clone(), cfg.clone(), id.clone());
                let rx = ch.subscribe();
                ensure(loops, id.clone(), || node_loop(d, c, n, ch));
                // kanata's denials, read apart from the session (a long poll).
                let (d, c) = (db.clone(), cfg.clone());
                ensure(loops, format!("{id}/denials"), || {
                    denials::denials_loop(d, c, id, rx)
                });
            }
            let (d, c) = (db.clone(), cfg.clone());
            ensure(loops, "idle".into(), || idle_loop(d, c));
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    })
}

/// A node's connection while its session has one (none between sessions).
type NodeChannel = Arc<tokio::sync::watch::Sender<Option<Channel>>>;

/// Starts the loop under `key` unless it runs.
fn ensure<F>(
    loops: &mut HashMap<String, tokio::task::JoinHandle<()>>,
    key: String,
    f: impl FnOnce() -> F,
) where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    if !loops.get(&key).is_some_and(|h| !h.is_finished()) {
        loops.insert(key, tokio::spawn(f()));
    }
}

/// Suspends machines left idle (ADR 3): running, with `idle_suspend_secs`, no lease running, no
/// exec running (as the node reports), and nothing for that long since the later of the last
/// start, connect, lease release or end of the last exec (`active_ms`) and the last lease's end. Each in its own transaction, under the same
/// conditions it was picked by: a lease taken or a change made meanwhile wins. Also tells the
/// grants that expired, and deletes the machines whose parent was deleted (across nodes: a
/// parent and its child may be on two).
async fn idle_loop(db: Db, cfg: Config) {
    loop {
        logged("suspending idle machines", suspend_idle(&db).await);
        logged("grants that expired", grants_expired(&db).await);
        if logged(
            "machines whose parent was deleted",
            delete_orphans(&db).await,
        )
        .unwrap_or(0)
            > 0
        {
            db.events.notify_waiters();
        }
        tokio::time::sleep(cfg.resync).await;
    }
}

fn logged<T>(what: &str, r: anyhow::Result<T>) -> Option<T> {
    r.inspect_err(|e| tracing::warn!(error = %e, "{what}")).ok()
}

/// The idle condition on `machines` at `$1` (now), with `$2` the desired state and `$3` the
/// phase `running`, as a literal for `concat!`. On the row itself, not through a subquery of
/// `machines`: PostgreSQL checks the row's columns again when another transaction changed it
/// meanwhile, and everything that holds a machine off (a lease, a connect, a PATCH, an exec)
/// changes the row (`active_ms`, `idle_suspend_ms`, `desired`, `running_execs`).
macro_rules! idle {
    () => {
        "machines.desired = $2 AND machines.phase = $3 AND machines.forgotten = 0 \
         AND machines.idle_suspend_ms IS NOT NULL AND machines.active_ms + machines.idle_suspend_ms <= $1 \
         AND machines.running_execs = 0 \
         AND COALESCE((SELECT MAX(l.expires_ms) FROM leases l WHERE l.machine = machines.id), 0) \
         + machines.idle_suspend_ms <= $1"
    };
}

pub async fn suspend_idle(db: &Db) -> anyhow::Result<usize> {
    let now = now_ms();
    let rows = sqlx::query(concat!(
        "SELECT machines.id, machines.project, machines.generation, machines.idle_suspend_ms, \
         machines.runtime_class, nodes.hello, nodes.storage FROM machines JOIN nodes ON nodes.id = machines.node WHERE ",
        idle!()
    ))
    .bind(now)
    .bind(states::Desired::Running.as_str())
    .bind(states::Phase::Running.as_str())
    .fetch_all(&db.pool)
    .await?;
    let mut done = 0;
    for r in rows {
        let (id, project, generation, idle): (String, String, i64, i64) =
            (r.get(0), r.get(1), r.get(2), r.get(3));
        // As the API checks a suspend asked for: a node that went back to a version (or a class)
        // without suspend would stop the machine and lose what ran in it. It runs on instead.
        let hello = crate::hello::Hello::parse(r.get::<Option<String>, _>(5).as_deref());
        if !hello.suspends(&r.get::<String, _>(4)) {
            tracing::debug!(machine = %id, "idle, but its node no longer suspends its class");
            continue;
        }
        // Its node would refuse, and it would run on as one that is to be suspended, which
        // nobody can connect to.
        if !storage_accepting(&hello, r.get::<Option<String>, _>(6).as_deref()) {
            tracing::debug!(machine = %id, "idle, but its node's storage is almost full");
            continue;
        }
        let mut tx = db.begin().await?;
        let n = sqlx::query(concat!(
            "UPDATE machines SET desired = $4, generation = generation + 1, updated_ms = $1 \
             WHERE id = $5 AND generation = $6 AND ",
            idle!()
        ))
        .bind(now)
        .bind(states::Desired::Running.as_str())
        .bind(states::Phase::Running.as_str())
        .bind(states::Desired::Suspended.as_str())
        .bind(&id)
        .bind(generation)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if n == 0 {
            continue;
        }
        emit(
            &mut tx,
            Some(&project),
            EventKind::MachineAutoSuspended,
            &id,
            json!({"generation": generation + 1, "idle_suspend_ms": idle}),
            &Actor::default(),
        )
        .await?;
        emit(
            &mut tx,
            Some(&project),
            EventKind::MachineDesired,
            &id,
            json!({"desired_state": states::Desired::Suspended, "generation": generation + 1}),
            &Actor::default(),
        )
        .await?;
        tx.commit().await?;
        db.events.notify_waiters();
        done += 1;
    }
    Ok(done)
}

struct Loops(HashMap<String, tokio::task::JoinHandle<()>>);

impl Drop for Loops {
    fn drop(&mut self) {
        for h in self.0.values() {
            h.abort();
        }
    }
}

async fn node_loop(db: Db, cfg: Config, node: String, channel: NodeChannel) {
    let mut backoff = Duration::from_millis(500);
    // Across sessions: one that ends on a refused PutEgress (a timeout counts as a lost
    // connection) does not send the same configuration again at once.
    let mut gate = egress::Gate::new(cfg.egress_retry);
    loop {
        let started = tokio::time::Instant::now();
        // Every end is logged the same way, a clean one included.
        match session(&db, &cfg, &node, &channel, &mut gate).await {
            Err(e) => tracing::warn!(node, error = %e, "node session ended"),
            Ok(()) => tracing::warn!(node, error = "the stream closed", "node session ended"),
        }
        channel.send_replace(None);
        if started.elapsed() > Duration::from_secs(30) {
            backoff = Duration::from_millis(500);
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(cfg.max_backoff);
    }
}

/// What the node last reported.
#[derive(Default)]
struct View {
    revision: u64,
    node: Option<NodeStatus>,
    /// The egress version this session sent last.
    egress_sent: i64,
    machines: HashMap<String, MachineStatus>,
    images: HashMap<String, Image>,
    operations: HashMap<String, Operation>,
}

impl View {
    fn from_state(s: NodeState) -> View {
        View {
            revision: s.revision,
            node: s.node,
            egress_sent: 0,
            machines: s.machines.into_iter().map(|m| (m.id.clone(), m)).collect(),
            images: s.images.into_iter().map(|i| (i.id.clone(), i)).collect(),
            operations: s
                .operations
                .into_iter()
                .map(|o| (o.id.clone(), o))
                .collect(),
        }
    }

    fn apply(&mut self, e: towa_node_proto::v1::Event) {
        self.revision = self.revision.max(e.revision);
        match e.object {
            Some(event::Object::Machine(m)) => {
                self.machines.insert(m.id.clone(), m);
            }
            Some(event::Object::MachineRemoved(id)) => {
                self.machines.remove(&id);
            }
            Some(event::Object::Image(i)) => {
                self.images.insert(i.id.clone(), i);
            }
            Some(event::Object::ImageRemoved(id)) => {
                self.images.remove(&id);
            }
            Some(event::Object::Operation(o)) => {
                self.operations.insert(o.id.clone(), o);
            }
            Some(event::Object::Node(n)) => self.node = Some(n),
            None => {}
        }
    }
}

async fn session(
    db: &Db,
    cfg: &Config,
    node: &str,
    shared: &NodeChannel,
    gate: &mut egress::Gate,
) -> anyhow::Result<()> {
    let row = sqlx::query("SELECT endpoint, node_id FROM nodes WHERE id = $1")
        .bind(node)
        .fetch_optional(&db.pool)
        .await?
        .ok_or_else(|| anyhow::anyhow!("the node was removed"))?;
    let (endpoint, recorded): (String, Option<String>) = (row.get(0), row.get(1));
    let channel = Endpoint::from_shared(endpoint)?
        .connect_timeout(cfg.connect_timeout)
        .timeout(Duration::from_secs(30))
        // A node that vanished without closing the connection (power, network)
        // is noticed, and the session starts again.
        .http2_keep_alive_interval(Duration::from_secs(10))
        .keep_alive_timeout(Duration::from_secs(5))
        .keep_alive_while_idle(true)
        .connect()
        .await?;
    let mut client = NodeClient::new(channel.clone());
    let hello = client
        .hello(HelloRequest {
            capabilities: vec![],
        })
        .await?
        .into_inner();
    check_node(db, cfg, node, recorded.as_deref(), &hello).await?;
    record_hello(db, node, recorded.is_none(), &hello).await?;
    // The right node: the denials may read from it now, on this connection.
    shared.send_replace(Some(channel.clone()));

    let state = client.get_state(GetStateRequest {}).await?.into_inner();
    let mut view = View::from_state(state);
    report_unknown(db, node, &view).await?;
    step(db, node, &mut client, &mut view, gate).await?;
    follow(db, cfg, node, &mut client, view, gate).await
}

/// The node behind the address must be the one recorded: a mistyped
/// address must not make every machine anew on another node.
async fn check_node(
    db: &Db,
    cfg: &Config,
    node: &str,
    recorded: Option<&str>,
    hello: &HelloResponse,
) -> anyhow::Result<()> {
    if let Some(id) = recorded
        && *id != hello.node_id
    {
        mismatch(
            db,
            cfg,
            node,
            json!({"expected": id, "answered": hello.node_id}),
        )
        .await?;
        anyhow::bail!("node {node} answered as {}, not {id}", hello.node_id);
    }
    // Registered twice (two addresses of one node): the other row has it, this one gets nothing.
    let other: Option<String> = sqlx::query("SELECT id FROM nodes WHERE node_id = $1 AND id <> $2")
        .bind(&hello.node_id)
        .bind(node)
        .fetch_optional(&db.pool)
        .await?
        .map(|r| r.get(0));
    if let Some(other) = other {
        mismatch(
            db,
            cfg,
            node,
            json!({"expected": recorded, "answered": hello.node_id, "registered_as": other}),
        )
        .await?;
        anyhow::bail!(
            "node {node} answered as {}, which is node {other}",
            hello.node_id
        );
    }
    Ok(())
}

/// `node.mismatch`, then a wait: not again at once.
async fn mismatch(db: &Db, cfg: &Config, node: &str, data: Value) -> anyhow::Result<()> {
    let mut tx = db.begin().await?;
    emit(
        &mut tx,
        None,
        EventKind::NodeMismatch,
        node,
        data,
        &Actor::default(),
    )
    .await?;
    tx.commit().await?;
    db.events.appended();
    tokio::time::sleep(cfg.max_backoff).await;
    Ok(())
}

/// Keeps what the node said of itself; the node is registered at its first answer.
async fn record_hello(
    db: &Db,
    node: &str,
    first: bool,
    hello: &HelloResponse,
) -> anyhow::Result<()> {
    let hello_json = json!({
        "node_id": hello.node_id,
        "version": hello.node_version,
        "capabilities": hello.capabilities,
        "runtime_classes": hello.runtime_classes.iter()
            .map(|c| json!({"name": c.name, "capabilities": c.capabilities}))
            .collect::<Vec<_>>(),
        "data_endpoint": hello.data_endpoint,
        "capacity": hello.capacity.as_ref().map(|c| json!({
            "vcpus": c.vcpus, "memory_bytes": c.memory_bytes, "disk_bytes": c.disk_bytes, "machines": c.machines,
        })),
    });
    let mut tx = db.begin().await?;
    sqlx::query("UPDATE nodes SET node_id = $1, hello = $2 WHERE id = $3 AND (node_id IS NULL OR node_id = $1)")
        .bind(&hello.node_id)
        .bind(hello_json.to_string())
        .bind(node)
        .execute(&mut *tx)
        .await?;
    if first {
        emit(
            &mut tx,
            None,
            EventKind::NodeRegistered,
            node,
            json!({"node_id": hello.node_id}),
            &Actor::default(),
        )
        .await?;
    }
    tx.commit().await?;
    db.events.appended();
    Ok(())
}

/// Follows the node's changes from the revision `view` has, and takes a step after each, at
/// every resync and whenever the database changes. Ends only with an error.
async fn follow(
    db: &Db,
    cfg: &Config,
    node: &str,
    client: &mut NodeClient<Channel>,
    mut view: View,
    gate: &mut egress::Gate,
) -> anyhow::Result<()> {
    let mut stream = client
        .watch(WatchRequest {
            from_revision: view.revision,
        })
        .await?
        .into_inner();
    let mut tick = tokio::time::interval(cfg.resync);
    tick.tick().await;
    // Registered before each step, so a commit during the step wakes the
    // next one (notify_waiters keeps no permit). Only commits that may change what a node is to
    // be told: not the events of the loops' own writes.
    let mut woken = std::pin::pin!(db.events.node_work());
    woken.as_mut().enable();
    loop {
        tokio::select! {
            m = stream.message() => {
                match m? {
                    Some(e) => view.apply(e),
                    None => anyhow::bail!("the node ended the watch"),
                }
                // Take everything already there before acting.
                while let Some(Some(e)) = futures_util::FutureExt::now_or_never(stream.message()).transpose()? {
                    view.apply(e);
                }
            }
            _ = tick.tick() => {}
            _ = woken.as_mut() => {}
        }
        woken.set(db.events.node_work());
        woken.as_mut().enable();
        step(db, node, client, &mut view, gate).await?;
    }
}

/// Machines the node has and the database does not: told, never removed
/// (adopt, do not kill to match).
async fn report_unknown(db: &Db, node: &str, view: &View) -> anyhow::Result<()> {
    let known: HashSet<String> = sqlx::query("SELECT id FROM machines WHERE node = $1")
        .bind(node)
        .fetch_all(&db.pool)
        .await?
        .iter()
        .map(|r| r.get(0))
        .collect();
    let unknown: Vec<&String> = view
        .machines
        .keys()
        .filter(|id| !known.contains(*id))
        .collect();
    if !unknown.is_empty() {
        let mut tx = db.begin().await?;
        for id in unknown {
            emit(
                &mut tx,
                None,
                EventKind::NodeUnknownMachine,
                id,
                json!({"node": node}),
                &Actor::default(),
            )
            .await?;
        }
        tx.commit().await?;
        db.events.appended();
    }
    Ok(())
}

/// Whether the node, as it last said hello, reports capability `cap`: checked again before
/// sending what a node without it would drop (a node can go back to an older version).
async fn node_reports(db: &Db, node: String, cap: &str) -> anyhow::Result<bool> {
    let hello: Option<String> = sqlx::query("SELECT hello FROM nodes WHERE id = $1")
        .bind(node)
        .fetch_optional(&db.pool)
        .await?
        .and_then(|r| r.get(0));
    Ok(crate::hello::Hello::parse(hello.as_deref()).has_cap(cap))
}

fn error_json(e: &ErrorDetail) -> Value {
    json!({
        "kind": e.kind().as_str_name().trim_start_matches("ERROR_KIND_"),
        "message": e.message,
        "metadata": e.metadata,
    })
}

/// Errors that sending the same declaration again will not fix.
fn permanent(kind: ErrorKind) -> bool {
    matches!(
        kind,
        ErrorKind::InvalidSpec
            | ErrorKind::AlreadyExists
            | ErrorKind::Unsupported
            | ErrorKind::ImageNotFound
            | ErrorKind::StaleGeneration
    )
}

/// One step: everything the database wants of this node, against `view`. Egress first: a
/// machine with egress waits on the node until its configuration names it. The machines and
/// images go on when the egress configuration could not be sent (a node that refuses it, too
/// big or not stored, still gets the deletions that may free what it lacks); the session ends
/// for it only when the connection is gone (`lost`), after the rest was tried.
async fn step(
    db: &Db,
    node: &str,
    client: &mut NodeClient<Channel>,
    view: &mut View,
    gate: &mut egress::Gate,
) -> anyhow::Result<()> {
    let mut woke = Woke::default();
    let egress = egress::sync(db, node, client, view, gate, &mut woke).await;
    let r = async {
        storage::sync(db, node, view, &mut woke).await?;
        machines::sync(db, node, client, view, &mut woke).await?;
        images::sync(db, node, client, view, &mut woke).await
    }
    .await;
    woke.wake(db);
    match egress {
        Err(e) if !lost(&e) => {
            tracing::warn!(node, error = %e, "the egress configuration was not sent");
            r
        }
        Err(e) => r.and(Err(e)),
        Ok(()) => r,
    }
}

/// Whether an error says the connection to the node is gone (the session starts again), not
/// that the node answered with a refusal.
fn lost(e: &anyhow::Error) -> bool {
    e.downcast_ref::<tonic::Status>().is_some_and(|s| {
        matches!(
            s.code(),
            tonic::Code::Unavailable | tonic::Code::Cancelled | tonic::Code::Unknown
        )
    })
}

/// What a step's commits call for, woken once at its end.
#[derive(Default)]
struct Woke {
    /// Events were written.
    events: bool,
    /// What other nodes are to be told changed too (the egress configuration).
    nodes: bool,
}

impl Woke {
    fn wake(&self, db: &Db) {
        if self.nodes {
            db.events.notify_waiters();
        } else if self.events {
            db.events.appended();
        }
    }
}
