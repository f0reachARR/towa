//! The control loop: one task per node brings the node to what the database
//! wants (docs/design/api.md, "制御ループ"; ADR 3).
//!
//! Nothing is kept in memory between steps but the node's last report: each
//! step reads the database and acts on the difference. Only this module
//! calls nodes; API handlers write the database and wake the loop.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use serde_json::{Value, json};
use sqlx::Row;
use tonic::transport::{Channel, Endpoint};
use towa_node_proto::v1::node_client::NodeClient;
use towa_node_proto::v1::{
    CommitImage, DeleteImage, EgressConfig, EgressMode, EgressStatus, ErrorDetail, ErrorKind,
    ForgetMachineRequest, GetStateRequest, HelloRequest, Image, ImageState, ImportImage,
    MachineSpec, MachineStatus, NetworkSpec, NodeState, NodeStatus, OciSource, Operation,
    OperationSpec, OperationState, Phase, PutEgressRequest, PutMachineRequest, ReadDenialsRequest,
    Resources, StartOperationRequest, WatchRequest, event, import_image, operation_spec,
};

use crate::db::{Db, now_ms};
use crate::egress::Network;
use crate::events::{Actor, EventKind, emit};
use crate::states;

#[derive(Clone, Debug)]
pub struct Config {
    /// Steps are taken again this often without any change.
    pub resync: Duration,
    pub connect_timeout: Duration,
    pub max_backoff: Duration,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            resync: Duration::from_secs(10),
            connect_timeout: Duration::from_secs(5),
            max_backoff: Duration::from_secs(30),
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
        loop {
            match sqlx::query("SELECT id FROM nodes")
                .fetch_all(&db.pool)
                .await
            {
                Ok(rows) => {
                    for r in rows {
                        let id: String = r.get(0);
                        let alive = loops.get(&id).is_some_and(|h| !h.is_finished());
                        if !alive {
                            let (db, cfg, node) = (db.clone(), cfg.clone(), id.clone());
                            loops.insert(id.clone(), tokio::spawn(node_loop(db, cfg, node)));
                        }
                        // kanata's denials, read apart from the session (a long poll).
                        let key = format!("{id}/denials");
                        let alive = loops.get(&key).is_some_and(|h| !h.is_finished());
                        if !alive {
                            let (db, cfg) = (db.clone(), cfg.clone());
                            loops.insert(key, tokio::spawn(denials_loop(db, cfg, id)));
                        }
                    }
                }
                Err(e) => tracing::warn!(error = %e, "listing nodes"),
            }
            let idle_alive = loops.get("idle").is_some_and(|h| !h.is_finished());
            if !idle_alive {
                let (db, cfg) = (db.clone(), cfg.clone());
                loops.insert("idle".into(), tokio::spawn(idle_loop(db, cfg)));
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    })
}

/// Suspends machines left idle (ADR 3): running, with `idle_suspend_secs`, no lease running,
/// and nothing for that long since the later of the last start, connect or lease release
/// (`active_ms`) and the last lease's end. Each in its own transaction, under the same
/// conditions it was picked by: a lease taken or a change made meanwhile wins.
async fn idle_loop(db: Db, cfg: Config) {
    loop {
        if let Err(e) = suspend_idle(&db).await {
            tracing::warn!(error = %e, "suspending idle machines");
        }
        if let Err(e) = grants_expired(&db).await {
            tracing::warn!(error = %e, "grants that expired");
        }
        tokio::time::sleep(cfg.resync).await;
    }
}

/// The idle condition on `machines` at `$1` (now), with `$2` the desired state and `$3` the
/// phase `running`, as a literal for `concat!`. On the row itself, not through a subquery of
/// `machines`: PostgreSQL checks the row's columns again when another transaction changed it
/// meanwhile, and everything that holds a machine off (a lease, a connect, a PATCH) changes the
/// row (`active_ms`, `idle_suspend_ms`, `desired`).
macro_rules! idle {
    () => {
        "machines.desired = $2 AND machines.phase = $3 AND machines.forgotten = 0 \
         AND machines.idle_suspend_ms IS NOT NULL AND machines.active_ms + machines.idle_suspend_ms <= $1 \
         AND COALESCE((SELECT MAX(l.expires_ms) FROM leases l WHERE l.machine = machines.id), 0) \
         + machines.idle_suspend_ms <= $1"
    };
}

pub async fn suspend_idle(db: &Db) -> anyhow::Result<usize> {
    let now = now_ms();
    let rows = sqlx::query(concat!(
        "SELECT machines.id, machines.project, machines.generation, machines.idle_suspend_ms FROM machines WHERE ",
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

async fn node_loop(db: Db, cfg: Config, node: String) {
    let mut backoff = Duration::from_millis(500);
    loop {
        let started = tokio::time::Instant::now();
        // Every end is logged the same way, a clean one included.
        match session(&db, &cfg, &node).await {
            Err(e) => tracing::warn!(node, error = %e, "node session ended"),
            Ok(()) => tracing::warn!(node, error = "the stream closed", "node session ended"),
        }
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

async fn session(db: &Db, cfg: &Config, node: &str) -> anyhow::Result<()> {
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

    // The node behind the address must be the one recorded: a mistyped
    // address must not make every machine anew on another node.
    match &recorded {
        Some(id) if *id != hello.node_id => {
            let mut tx = db.begin().await?;
            emit(
                &mut tx,
                None,
                EventKind::NodeMismatch,
                node,
                json!({"expected": id, "answered": hello.node_id}),
                &Actor::default(),
            )
            .await?;
            tx.commit().await?;
            db.events.notify_waiters();
            // Not again at once.
            tokio::time::sleep(cfg.max_backoff).await;
            anyhow::bail!("node {node} answered as {}, not {id}", hello.node_id);
        }
        _ => {}
    }
    let hello_json = json!({
        "node_id": hello.node_id,
        "version": hello.node_version,
        "capabilities": hello.capabilities,
        "runtime_classes": hello.runtime_classes.iter()
            .map(|c| json!({"name": c.name, "capabilities": c.capabilities}))
            .collect::<Vec<_>>(),
        "data_endpoint": hello.data_endpoint,
        "capacity": hello.capacity.map(|c| json!({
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
    if recorded.is_none() {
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
    db.events.notify_waiters();

    let state = client.get_state(GetStateRequest {}).await?.into_inner();
    let mut view = View::from_state(state);
    report_unknown(db, node, &view).await?;
    step(db, node, &mut client, &mut view).await?;

    let mut stream = client
        .watch(WatchRequest {
            from_revision: view.revision,
        })
        .await?
        .into_inner();
    let mut tick = tokio::time::interval(cfg.resync);
    tick.tick().await;
    // Registered before each step, so a commit during the step wakes the
    // next one (notify_waiters keeps no permit).
    let mut woken = std::pin::pin!(db.events.notified());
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
        woken.set(db.events.notified());
        woken.as_mut().enable();
        step(db, node, &mut client, &mut view).await?;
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
        db.events.notify_waiters();
    }
    Ok(())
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
/// machine with egress waits on the node until its configuration names it.
async fn step(
    db: &Db,
    node: &str,
    client: &mut NodeClient<Channel>,
    view: &mut View,
) -> anyhow::Result<()> {
    egress(db, node, client, view).await?;
    machines(db, node, client, view).await?;
    images(db, node, client, view).await
}

fn egress_status_json(e: &EgressStatus) -> Value {
    json!({"version": e.version, "applied_version": e.applied_version,
           "error": (!e.error.is_empty()).then_some(&e.error)})
}

/// Sends the node its egress configuration when it has an older version than the database,
/// and keeps what it reports of applying it.
async fn egress(
    db: &Db,
    node: &str,
    client: &mut NodeClient<Channel>,
    view: &mut View,
) -> anyhow::Result<()> {
    let row = sqlx::query("SELECT hello, egress_status FROM nodes WHERE id = $1")
        .bind(node)
        .fetch_one(&db.pool)
        .await?;
    let hello: Value = row
        .get::<Option<String>, _>(0)
        .and_then(|h| serde_json::from_str(&h).ok())
        .unwrap_or(Value::Null);
    let has_egress = hello["capabilities"]
        .as_array()
        .is_some_and(|a| a.iter().any(|c| c == towa_node_proto::capability::EGRESS));
    if !has_egress {
        return Ok(());
    }
    let status = view
        .node
        .as_ref()
        .and_then(|n| n.egress.clone())
        .unwrap_or_default();
    let status_json = egress_status_json(&status).to_string();
    if row.get::<Option<String>, _>(1).as_deref() != Some(status_json.as_str()) {
        sqlx::query("UPDATE nodes SET egress_status = $1 WHERE id = $2")
            .bind(&status_json)
            .bind(node)
            .execute(&db.pool)
            .await?;
    }
    grants_applied(db, node, status.applied_version as i64).await?;
    // The version before the rows (crate::egress).
    let mut conn = db.pool.acquire().await?;
    let latest = crate::egress::version(&mut conn).await?;
    if (status.version as i64) >= latest || view.egress_sent >= latest {
        return Ok(());
    }
    let world = crate::egress::World::load(&mut conn)
        .await
        .map_err(|e| anyhow::anyhow!("{}", e.message))?;
    drop(conn);
    let a = world.assemble(Some(node));
    client
        .put_egress(PutEgressRequest {
            config: Some(EgressConfig {
                version: latest as u64,
                shared_json: Value::Object(a.shared).to_string(),
                machines: a.machines.into_iter().collect(),
            }),
        })
        .await?;
    view.egress_sent = latest;
    Ok(())
}

/// The grants of this node's machines that the node's applied configuration has: each gets
/// `machine.egress_grant_applied` once (a retry from the machine passes from then on).
async fn grants_applied(db: &Db, node: &str, applied: i64) -> anyhow::Result<()> {
    let due = sqlx::query(
        "SELECT g.id, g.machine, g.project, g.version FROM grants g JOIN machines m ON m.id = g.machine \
         WHERE g.applied = 0 AND g.revoked = 0 AND g.version <= $1 AND m.node = $2 \
         AND m.forgotten = 0 AND (g.expires_ms IS NULL OR g.expires_ms > $3)",
    )
    .bind(applied)
    .bind(node)
    .bind(now_ms())
    .fetch_all(&db.pool)
    .await?;
    for g in due {
        let (id, machine, project, version): (String, String, String, i64) =
            (g.get(0), g.get(1), g.get(2), g.get(3));
        let mut tx = db.begin().await?;
        // Once, whichever towa-api sees it first; never for one revoked or expired meanwhile
        // (the configuration the node applied left it out).
        let n = sqlx::query(
            "UPDATE grants SET applied = 1 WHERE id = $1 AND applied = 0 AND revoked = 0 \
             AND (expires_ms IS NULL OR expires_ms > $2)",
        )
        .bind(&id)
        .bind(now_ms())
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if n > 0 {
            emit(
                &mut tx,
                Some(&project),
                EventKind::MachineEgressGrantApplied,
                &machine,
                json!({"grant": id, "version": version, "applied_version": applied}),
                &Actor::default(),
            )
            .await?;
        }
        tx.commit().await?;
        db.events.notify_waiters();
    }
    Ok(())
}

/// Grants whose time came: `machine.egress_grant_expired` once each. The node takes them out
/// by itself, at their time (towa-api running or not); this only says so.
pub async fn grants_expired(db: &Db) -> anyhow::Result<usize> {
    let due = sqlx::query(
        "SELECT id, machine, project, expires_ms FROM grants WHERE ended = 0 AND revoked = 0 AND expires_ms <= $1",
    )
    .bind(now_ms())
    .fetch_all(&db.pool)
    .await?;
    let mut n = 0;
    for g in due {
        let (id, machine, project, expires): (String, String, String, i64) =
            (g.get(0), g.get(1), g.get(2), g.get(3));
        let mut tx = db.begin().await?;
        let done =
            sqlx::query("UPDATE grants SET ended = 1 WHERE id = $1 AND ended = 0 AND revoked = 0")
                .bind(&id)
                .execute(&mut *tx)
                .await?
                .rows_affected();
        if done > 0 {
            emit(
                &mut tx,
                Some(&project),
                EventKind::MachineEgressGrantExpired,
                &machine,
                json!({"grant": id, "expires_ms": expires}),
                &Actor::default(),
            )
            .await?;
            n += 1;
        }
        tx.commit().await?;
        db.events.notify_waiters();
    }
    Ok(n)
}

async fn machines(
    db: &Db,
    node: &str,
    client: &mut NodeClient<Channel>,
    view: &View,
) -> anyhow::Result<()> {
    let rows = sqlx::query("SELECT * FROM machines WHERE node = $1 AND forgotten = 0")
        .bind(node)
        .fetch_all(&db.pool)
        .await?;
    for m in rows {
        let id: String = m.get("id");
        let project: String = m.get("project");
        let generation: i64 = m.get("generation");
        let desired = states::Desired::parse(&m.get::<String, _>("desired"))
            .ok_or_else(|| anyhow::anyhow!("machine {id}: an unknown desired state"))?;
        let status = view.machines.get(&id);

        // The report, kept as a cache.
        if let Some(st) = status {
            let phase = states::Phase::from(st.phase()).as_str();
            let observed = st.observed_generation as i64;
            let error = st.error.as_ref().map(|e| error_json(e).to_string());
            let (old_phase, old_observed, old_error) = (
                m.get::<String, _>("phase"),
                m.get::<i64, _>("observed_generation"),
                m.get::<Option<String>, _>("error"),
            );
            if old_phase != phase || old_observed != observed || old_error != error {
                let mut tx = db.begin().await?;
                // Only from what was read: of two loops on one machine (two
                // towa-api), one writes and tells.
                let n = sqlx::query(
                    "UPDATE machines SET phase = $1, observed_generation = $2, error = $3, updated_ms = $4 \
                     WHERE id = $5 AND phase = $6 AND observed_generation = $7 AND COALESCE(error, '') = $8",
                )
                .bind(phase)
                .bind(observed)
                .bind(error.as_deref())
                .bind(now_ms())
                .bind(&id)
                .bind(&old_phase)
                .bind(old_observed)
                .bind(old_error.as_deref().unwrap_or(""))
                .execute(&mut *tx)
                .await?
                .rows_affected();
                if n == 0 {
                    continue;
                }
                emit(
                    &mut tx,
                    Some(&project),
                    EventKind::MachineObserved,
                    &id,
                    json!({"phase": phase, "observed_generation": observed,
                           "error": st.error.as_ref().map(error_json)}),
                    &Actor::default(),
                )
                .await?;
                tx.commit().await?;
                db.events.notify_waiters();
            }
        }

        // The node's last restore, told once.
        if let Some(r) = status.and_then(|s| s.last_restore.as_ref()) {
            let seen = json!({
                "generation": r.generation,
                "cold_boot": r.cold_boot,
                "reason": r.reason,
                "at_ms": r.at.as_ref().map(|t| t.seconds * 1000 + t.nanos as i64 / 1_000_000),
            })
            .to_string();
            let old: Option<String> = m.get("last_restore");
            if old.as_deref() != Some(seen.as_str()) {
                let mut tx = db.begin().await?;
                let n = sqlx::query(
                    "UPDATE machines SET last_restore = $1 WHERE id = $2 AND COALESCE(last_restore, '') = $3",
                )
                .bind(&seen)
                .bind(&id)
                .bind(old.as_deref().unwrap_or(""))
                .execute(&mut *tx)
                .await?
                .rows_affected();
                if n == 1 {
                    let kind = if r.cold_boot {
                        EventKind::MachineColdBooted
                    } else {
                        EventKind::MachineRestored
                    };
                    let data: Value = serde_json::from_str(&seen).expect("JSON");
                    emit(&mut tx, Some(&project), kind, &id, data, &Actor::default()).await?;
                    tx.commit().await?;
                    db.events.notify_waiters();
                }
            }
        }

        // Deleted on the node: forget it there, then here.
        if desired == states::Desired::Deleted
            && status.is_some_and(|s| s.phase() == Phase::Deleted)
        {
            client
                .forget_machine(ForgetMachineRequest { id: id.clone() })
                .await?;
            let mut tx = db.begin().await?;
            // Out of the nodes' egress configuration from now on (its Credentials with it).
            if m.get::<String, _>("network") == Network::Egress.as_str() {
                crate::egress::bump(&mut tx).await?;
            }
            let n = sqlx::query(
                "UPDATE machines SET forgotten = 1, name = NULL, phase = $3, updated_ms = $1 WHERE id = $2 AND forgotten = 0",
            )
            .bind(now_ms())
            .bind(&id)
            .bind(states::Phase::Deleted.as_str())
            .execute(&mut *tx)
            .await?
            .rows_affected();
            if n == 0 {
                continue;
            }
            emit(
                &mut tx,
                Some(&project),
                EventKind::MachineDeleted,
                &id,
                json!({}),
                &Actor::default(),
            )
            .await?;
            tx.commit().await?;
            db.events.notify_waiters();
            continue;
        }

        // The declaration, unless the node has it or refused this one.
        let accepted = status.map_or(0, |s| s.generation as i64);
        if accepted >= generation || m.get::<i64, _>("rejected_generation") == generation {
            // Accepted, perhaps by a towa-api that died before clearing the
            // error of an earlier try.
            if accepted >= generation && m.get::<Option<String>, _>("declaration_error").is_some() {
                sqlx::query(
                    "UPDATE machines SET declaration_error = NULL, updated_ms = $1 WHERE id = $2 AND generation = $3",
                )
                .bind(now_ms())
                .bind(&id)
                .bind(generation)
                .execute(&db.pool)
                .await?;
            }
            continue;
        }
        let spec = MachineSpec {
            id: id.clone(),
            generation: generation as u64,
            desired: desired.proto() as i32,
            runtime_class: m.get("runtime_class"),
            image_id: m.get("image"),
            resources: Some(Resources {
                vcpus: m.get::<i64, _>("vcpus") as u32,
                memory_bytes: m.get::<i64, _>("memory_bytes") as u64,
                disk_bytes: m.get::<i64, _>("disk_bytes") as u64,
            }),
            network: Some(NetworkSpec {
                mode: if m.get::<String, _>("network") == Network::Egress.as_str() {
                    EgressMode::Managed
                } else {
                    EgressMode::None
                } as i32,
            }),
            restore_policy: states::RestorePolicy::parse(&m.get::<String, _>("restore_policy"))
                .unwrap_or(states::RestorePolicy::Require)
                .proto() as i32,
        };
        let put = client
            .put_machine(PutMachineRequest { spec: Some(spec) })
            .await;
        if put.is_ok() && m.get::<Option<String>, _>("declaration_error").is_some() {
            sqlx::query(
                "UPDATE machines SET declaration_error = NULL, updated_ms = $1 WHERE id = $2 AND generation = $3",
            )
            .bind(now_ms())
            .bind(&id)
            .bind(generation)
            .execute(&db.pool)
            .await?;
        }
        if let Err(status) = put {
            let Some(e) = ErrorDetail::from_status(&status) else {
                return Err(status.into());
            };
            let mut tx = db.begin().await?;
            if permanent(e.kind()) {
                sqlx::query("UPDATE machines SET rejected_generation = $1, declaration_error = $2, updated_ms = $3 WHERE id = $4")
                    .bind(generation)
                    .bind(error_json(&e).to_string())
                    .bind(now_ms())
                    .bind(&id)
                    .execute(&mut *tx)
                    .await?;
                emit(
                    &mut tx,
                    Some(&project),
                    EventKind::MachineRejected,
                    &id,
                    json!({"generation": generation, "error": error_json(&e)}),
                    &Actor::default(),
                )
                .await?;
            } else {
                // Tried again at the next step; told once per kind of error.
                let error = error_json(&e).to_string();
                if m.get::<Option<String>, _>("declaration_error").as_deref()
                    != Some(error.as_str())
                {
                    sqlx::query(
                        "UPDATE machines SET declaration_error = $1, updated_ms = $2 WHERE id = $3",
                    )
                    .bind(&error)
                    .bind(now_ms())
                    .bind(&id)
                    .execute(&mut *tx)
                    .await?;
                    emit(
                        &mut tx,
                        Some(&project),
                        EventKind::MachineDeclarationFailed,
                        &id,
                        json!({"error": error_json(&e)}),
                        &Actor::default(),
                    )
                    .await?;
                }
            }
            tx.commit().await?;
            db.events.notify_waiters();
        }
    }
    Ok(())
}

async fn images(
    db: &Db,
    node: &str,
    client: &mut NodeClient<Channel>,
    view: &View,
) -> anyhow::Result<()> {
    let rows = sqlx::query("SELECT * FROM images WHERE node = $1 AND state IN ($2, $3)")
        .bind(node)
        .bind(states::ImageState::Importing.as_str())
        .bind(states::ImageState::Deleting.as_str())
        .fetch_all(&db.pool)
        .await?;
    for r in rows {
        let id: String = r.get("id");
        let project: String = r.get("project");
        let state: String = r.get("state");
        if state == states::ImageState::Importing.as_str() {
            let op_id: String = r.get("import_op");
            if let Some(img) = view
                .images
                .get(&id)
                .filter(|i| i.state() == ImageState::Ready)
            {
                image_ready(db, &project, &id, &op_id, img).await?;
                continue;
            }
            let op = match view.operations.get(&op_id) {
                Some(op) => op.clone(),
                None => {
                    let reference: String = r.get("reference");
                    let kind = match r.get::<Option<String>, _>("source_machine") {
                        Some(machine) => operation_spec::Kind::CommitImage(CommitImage {
                            image_id: id.clone(),
                            machine_id: machine,
                            generation: r.get::<i64, _>("source_generation") as u64,
                        }),
                        None => operation_spec::Kind::ImportImage(ImportImage {
                            image_id: id.clone(),
                            source: Some(import_image::Source::Oci(OciSource {
                                reference,
                                platform: String::new(),
                            })),
                        }),
                    };
                    let spec = OperationSpec { kind: Some(kind) };
                    // The same ID again does not import twice.
                    match client
                        .start_operation(StartOperationRequest {
                            id: op_id.clone(),
                            spec: Some(spec),
                        })
                        .await
                    {
                        Ok(op) => op.into_inner(),
                        Err(status) => match ErrorDetail::from_status(&status) {
                            // A commit the node refuses for its machine (not stopped, or gone)
                            // fails too: the machine must not stay held for ever.
                            Some(e)
                                if permanent(e.kind())
                                    || (r.get::<Option<String>, _>("source_machine").is_some()
                                        && matches!(
                                            e.kind(),
                                            ErrorKind::MachineNotStopped
                                                | ErrorKind::MachineNotFound
                                        )) =>
                            {
                                image_failed(db, &project, &id, &op_id, &e).await?;
                                continue;
                            }
                            _ => return Err(status.into()),
                        },
                    }
                }
            };
            match op.state() {
                OperationState::Failed => {
                    let e = op
                        .error
                        .clone()
                        .unwrap_or_else(|| ErrorDetail::new(ErrorKind::Unspecified, "failed"));
                    image_failed(db, &project, &id, &op_id, &e).await?;
                }
                OperationState::Succeeded => {
                    if let Some(towa_node_proto::v1::operation::Result::Image(img)) = &op.result {
                        image_ready(db, &project, &id, &op_id, img).await?;
                    }
                }
                _ => {}
            }
        } else {
            let op_id: Option<String> = r.get("delete_op");
            let op_id = op_id.unwrap_or_default();
            if !view.images.contains_key(&id) {
                let mut tx = db.begin().await?;
                sqlx::query("UPDATE images SET state = $2, name = NULL WHERE id = $1")
                    .bind(&id)
                    .bind(states::ImageState::Deleted.as_str())
                    .execute(&mut *tx)
                    .await?;
                finish_op(&mut tx, &op_id, None).await?;
                emit(
                    &mut tx,
                    Some(&project),
                    EventKind::ImageDeleted,
                    &id,
                    json!({"operation": op_id}),
                    &Actor::default(),
                )
                .await?;
                tx.commit().await?;
                db.events.notify_waiters();
                continue;
            }
            // The node failed to delete it: the operation fails, the image
            // goes back to failed (still on the node, unusable for new
            // machines), and a new deletion may be asked for.
            if let Some(op) = view.operations.get(&op_id)
                && op.state() == OperationState::Failed
            {
                let e = op.error.clone().unwrap_or_default();
                let mut tx = db.begin().await?;
                let n = sqlx::query(
                    "UPDATE images SET state = $4, error = $1, delete_op = NULL WHERE id = $2 AND state = $5 AND delete_op = $3",
                )
                .bind(error_json(&e).to_string())
                .bind(&id)
                .bind(&op_id)
                .bind(states::ImageState::Failed.as_str())
                .bind(states::ImageState::Deleting.as_str())
                .execute(&mut *tx)
                .await?
                .rows_affected();
                if n == 1 {
                    finish_op(&mut tx, &op_id, Some(&e)).await?;
                    emit(
                        &mut tx,
                        Some(&project),
                        EventKind::ImageDeleteFailed,
                        &id,
                        json!({"operation": op_id, "error": error_json(&e)}),
                        &Actor::default(),
                    )
                    .await?;
                }
                tx.commit().await?;
                db.events.notify_waiters();
                continue;
            }
            if !view.operations.contains_key(&op_id) {
                let spec = OperationSpec {
                    kind: Some(operation_spec::Kind::DeleteImage(DeleteImage {
                        image_id: id.clone(),
                    })),
                };
                client
                    .start_operation(StartOperationRequest {
                        id: op_id,
                        spec: Some(spec),
                    })
                    .await?;
            }
        }
    }
    Ok(())
}

async fn finish_op(
    tx: &mut crate::db::Tx<'_>,
    op: &str,
    error: Option<&ErrorDetail>,
) -> anyhow::Result<()> {
    sqlx::query("UPDATE operations SET state = $1, error = $2, finished_ms = $3 WHERE id = $4 AND finished_ms IS NULL")
        .bind(if error.is_some() { states::OperationState::Failed } else { states::OperationState::Succeeded }.as_str())
        .bind(error.map(|e| error_json(e).to_string()))
        .bind(now_ms())
        .bind(op)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

async fn image_ready(
    db: &Db,
    project: &str,
    id: &str,
    op: &str,
    img: &Image,
) -> anyhow::Result<()> {
    let mut tx = db.begin().await?;
    let n = sqlx::query(
        // The mark only ever goes up: what the commit knew stays, whatever the node says.
        "UPDATE images SET state = $5, digest = $1, size_bytes = $2, user_name = $3, \
         guest_written = CASE WHEN guest_written <> 0 OR $7 <> 0 THEN 1 ELSE 0 END \
         WHERE id = $4 AND state = $6",
    )
    .bind(&img.digest)
    .bind(img.size_bytes as i64)
    .bind(&img.user)
    .bind(id)
    .bind(states::ImageState::Ready.as_str())
    .bind(states::ImageState::Importing.as_str())
    .bind(img.guest_written as i64)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if n > 0 {
        finish_op(&mut tx, op, None).await?;
        if let Some((tag, was)) = commit_done(&mut tx, id, op).await? {
            let now: Option<String> =
                sqlx::query("SELECT image FROM image_tags WHERE project = $1 AND tag = $2")
                    .bind(project)
                    .bind(&tag)
                    .fetch_optional(&mut *tx)
                    .await?
                    .map(|r| r.get(0));
            if now != was {
                tracing::info!(
                    image = id,
                    tag,
                    "the tag moved since the commit was asked for; left as it is"
                );
            } else {
                let before = crate::api::put_tag(&mut tx, project, &tag, id)
                    .await
                    .map_err(|e| anyhow::anyhow!(e.message))?;
                emit(
                    &mut tx,
                    Some(project),
                    EventKind::ImageTagged,
                    id,
                    json!({"tag": tag, "previous": before}),
                    &Actor::default(),
                )
                .await?;
            }
        }
        emit(
            &mut tx,
            Some(project),
            EventKind::ImageReady,
            id,
            json!({"digest": img.digest, "operation": op}),
            &Actor::default(),
        )
        .await?;
    }
    tx.commit().await?;
    db.events.notify_waiters();
    Ok(())
}

/// A commit's image is ready or failed: its machine may change again. The tag the commit asked
/// for, if any, and the image it named then (moved only to a ready image, and only if it still
/// names that one).
async fn commit_done(
    tx: &mut crate::db::Tx<'_>,
    image: &str,
    op: &str,
) -> anyhow::Result<Option<(String, Option<String>)>> {
    sqlx::query(
        "UPDATE machines SET committing = committing - 1 \
         WHERE id = (SELECT source_machine FROM images WHERE id = $1) AND committing > 0",
    )
    .bind(image)
    .execute(&mut **tx)
    .await?;
    let args: Option<String> =
        sqlx::query("SELECT args FROM operations WHERE id = $1 AND kind = $2")
            .bind(op)
            .bind(states::OperationKind::CommitImage.as_str())
            .fetch_optional(&mut **tx)
            .await?
            .map(|r| r.get(0));
    Ok(args
        .and_then(|a| serde_json::from_str::<Value>(&a).ok())
        .and_then(|a| {
            let tag = a["tag"].as_str()?.to_owned();
            Some((tag, a["tag_was"].as_str().map(str::to_owned)))
        }))
}

async fn image_failed(
    db: &Db,
    project: &str,
    id: &str,
    op: &str,
    e: &ErrorDetail,
) -> anyhow::Result<()> {
    let mut tx = db.begin().await?;
    let n = sqlx::query("UPDATE images SET state = $3, error = $1 WHERE id = $2 AND state = $4")
        .bind(error_json(e).to_string())
        .bind(id)
        .bind(states::ImageState::Failed.as_str())
        .bind(states::ImageState::Importing.as_str())
        .execute(&mut *tx)
        .await?
        .rows_affected();
    if n > 0 {
        finish_op(&mut tx, op, Some(e)).await?;
        commit_done(&mut tx, id, op).await?;
        emit(
            &mut tx,
            Some(project),
            EventKind::ImageFailed,
            id,
            json!({"error": error_json(e), "operation": op}),
            &Actor::default(),
        )
        .await?;
    }
    tx.commit().await?;
    db.events.notify_waiters();
    Ok(())
}

/// A denial is written as an event once per subject (a machine, or the node), destination,
/// port and reason in this time; repeats in it are counted in `egress.denials_suppressed`, so
/// a guest that keeps retrying does not grow the event log as fast as kanata refuses it, and a
/// destination refused for the first time is never lost among them.
const DENIAL_WINDOW_MS: i64 = 60_000;

/// The most new denials of one subject written from one page: a guest trying many
/// destinations at once is counted past it.
const DENIAL_EVENTS_PER_PAGE: usize = 100;

/// kanata's reason for a request no allow rule matched: the one a grant (allow rules) undoes.
/// Deny rules, internal addresses and the like decide whatever is allowed.
const GRANTABLE_REASON: &str = "not-allowed";

/// How long a read of denials waits for one: under the channel's 30 s timeout.
const DENIALS_WAIT_SECS: u32 = 20;

/// Reads kanata's denials from a node into events (docs/design/egress.md, "拒否のイベント"),
/// apart from the session: a read waits for records.
async fn denials_loop(db: Db, cfg: Config, node: String) {
    let mut backoff = Duration::from_millis(500);
    loop {
        match denials_session(&db, &cfg, &node).await {
            Ok(()) => backoff = Duration::from_millis(500),
            Err(e) => {
                tracing::debug!(node, error = %e, "reading denials");
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(cfg.max_backoff);
            }
        }
    }
}

fn node_has_egress(hello: Option<String>) -> bool {
    hello
        .and_then(|h| serde_json::from_str::<Value>(&h).ok())
        .is_some_and(|h| {
            h["capabilities"]
                .as_array()
                .is_some_and(|a| a.iter().any(|c| c == towa_node_proto::capability::EGRESS))
        })
}

async fn denials_session(db: &Db, cfg: &Config, node: &str) -> anyhow::Result<()> {
    let row = sqlx::query("SELECT endpoint, hello FROM nodes WHERE id = $1")
        .bind(node)
        .fetch_optional(&db.pool)
        .await?
        .ok_or_else(|| anyhow::anyhow!("the node was removed"))?;
    if !node_has_egress(row.get(1)) {
        tokio::time::sleep(cfg.resync.max(Duration::from_secs(1))).await;
        return Ok(());
    }
    let channel = Endpoint::from_shared(row.get::<String, _>(0))?
        .connect_timeout(cfg.connect_timeout)
        .timeout(Duration::from_secs(30))
        .connect()
        .await?;
    let mut client = NodeClient::new(channel);
    loop {
        let cur =
            sqlx::query("SELECT denials_store, denials_after, hello FROM nodes WHERE id = $1")
                .bind(node)
                .fetch_one(&db.pool)
                .await?;
        if !node_has_egress(cur.get(2)) {
            return Ok(());
        }
        let (store, after): (String, i64) = (cur.get(0), cur.get(1));
        let page = client
            .read_denials(ReadDenialsRequest {
                store: store.clone(),
                after: after as u64,
                limit: 500,
                wait_secs: DENIALS_WAIT_SECS,
            })
            .await?
            .into_inner();
        if page.store != store && after != 0 {
            // kanata's store was made again: its numbers start over.
            sqlx::query(
                "UPDATE nodes SET denials_store = $1, denials_after = 0 \
                 WHERE id = $2 AND denials_store = $3 AND denials_after = $4",
            )
            .bind(&page.store)
            .bind(node)
            .bind(&store)
            .bind(after)
            .execute(&db.pool)
            .await?;
            continue;
        }
        ingest_denials(db, node, &store, after, &page).await?;
    }
}

/// What a denial event carries of kanata's record (ADR 2): a connection's has no method or
/// path, and may have no host.
/// What makes two denials the same for `DENIAL_WINDOW_MS`: destination, port and reason.
fn denial_mark(data: &Value) -> String {
    json!([data["event"], data["host"], data["port"], data["reason"]]).to_string()
}

fn denial_data(seq: u64, at_ms: i64, record: &Value) -> Value {
    let mut out = serde_json::Map::new();
    out.insert("seq".into(), json!(seq));
    out.insert("at_ms".into(), json!(at_ms));
    out.insert(
        "grantable".into(),
        json!(record["reason"] == GRANTABLE_REASON && record["host"].is_string()),
    );
    for k in [
        "event", "host", "port", "tls", "method", "path", "reason", "ruleset", "rule",
    ] {
        if let Some(v) = record.get(k).filter(|v| !v.is_null()) {
            out.insert(k.into(), v.clone());
        }
    }
    Value::Object(out)
}

/// One page: events for the records, `egress.denials_lost` for gaps (kanata's limits) and
/// `dropped` records, and the cursor moved, in one transaction.
async fn ingest_denials(
    db: &Db,
    node: &str,
    store: &str,
    after: i64,
    page: &towa_node_proto::v1::ReadDenialsResponse,
) -> anyhow::Result<()> {
    if page.records.is_empty() {
        if page.store != store {
            // First read: the store is known now.
            sqlx::query(
                "UPDATE nodes SET denials_store = $1 WHERE id = $2 AND denials_store = $3 AND denials_after = $4",
            )
            .bind(&page.store)
            .bind(node)
            .bind(store)
            .bind(after)
            .execute(&db.pool)
            .await?;
        }
        return Ok(());
    }
    let mut tx = db.begin().await?;
    let mut prev = after as u64;
    let mut lost = 0u64;
    let mut events: Vec<(Option<String>, EventKind, String, Value)> = vec![];
    for r in &page.records {
        if r.seq <= prev {
            continue;
        }
        lost += r.seq - prev - 1;
        prev = r.seq;
        let record: Value = serde_json::from_str(&r.record_json).unwrap_or(Value::Null);
        if record["event"] == "dropped" {
            lost += record["count"].as_u64().unwrap_or(0);
            continue;
        }
        let data = denial_data(r.seq, r.at_unix_ms, &record);
        let project: Option<String> = if r.client.is_empty() {
            None
        } else {
            sqlx::query("SELECT project FROM machines WHERE id = $1 AND node = $2")
                .bind(&r.client)
                .bind(node)
                .fetch_optional(&mut *tx)
                .await?
                .map(|p| p.get(0))
        };
        match project {
            Some(p) => events.push((
                Some(p),
                EventKind::MachineEgressDenied,
                r.client.clone(),
                data,
            )),
            // Not a machine's: the node's (traffic from no client, or a client towa forgot).
            None => {
                let mut data = data;
                data["client"] = json!((!r.client.is_empty()).then_some(&r.client));
                events.push((None, EventKind::NodeEgressDenied, node.to_owned(), data));
            }
        }
    }
    let n = sqlx::query(
        "UPDATE nodes SET denials_store = $1, denials_after = $2 \
         WHERE id = $3 AND denials_store = $4 AND denials_after = $5",
    )
    .bind(&page.store)
    .bind(prev as i64)
    .bind(node)
    .bind(store)
    .bind(after)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if n == 0 {
        // Another towa-api read them.
        return Ok(());
    }
    if lost > 0 {
        emit(
            &mut tx,
            None,
            EventKind::EgressDenialsLost,
            node,
            json!({"count": lost, "store": page.store}),
            &Actor::default(),
        )
        .await?;
    }
    let mut written: HashMap<String, usize> = HashMap::new();
    let mut suppressed: std::collections::BTreeMap<(Option<String>, String), u64> =
        Default::default();
    let now = now_ms();
    sqlx::query("DELETE FROM denial_marks WHERE last_ms <= $1")
        .bind(now - DENIAL_WINDOW_MS)
        .execute(&mut *tx)
        .await?;
    for (project, kind, subject, data) in events {
        let mark = denial_mark(&data);
        let seen = sqlx::query("SELECT last_ms FROM denial_marks WHERE subject = $1 AND mark = $2")
            .bind(&subject)
            .bind(&mark)
            .fetch_optional(&mut *tx)
            .await?
            .is_some();
        let n = written.entry(subject.clone()).or_default();
        if seen || *n >= DENIAL_EVENTS_PER_PAGE {
            *suppressed.entry((project, subject)).or_default() += 1;
            continue;
        }
        *n += 1;
        sqlx::query("INSERT INTO denial_marks (subject, mark, last_ms) VALUES ($1, $2, $3)")
            .bind(&subject)
            .bind(&mark)
            .bind(now)
            .execute(&mut *tx)
            .await?;
        emit(
            &mut tx,
            project.as_deref(),
            kind,
            &subject,
            data,
            &Actor::default(),
        )
        .await?;
    }
    for ((project, subject), count) in suppressed {
        emit(
            &mut tx,
            project.as_deref(),
            EventKind::EgressDenialsSuppressed,
            &subject,
            json!({"count": count, "store": page.store}),
            &Actor::default(),
        )
        .await?;
    }
    tx.commit().await?;
    db.events.notify_waiters();
    Ok(())
}
