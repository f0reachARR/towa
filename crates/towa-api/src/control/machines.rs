//! Machines: the node's reports kept, and the declarations sent.

use serde_json::{Value, json};
use sqlx::Row;
use sqlx::any::AnyRow;
use tonic::transport::Channel;
use towa_node_proto::v1::node_client::NodeClient;
use towa_node_proto::v1::{
    EgressMode, ErrorDetail, ForgetMachineRequest, MachineSpec, MachineStatus, NetworkSpec, Phase,
    PutMachineRequest, Resources, Restore,
};

use super::{View, Woke, error_json, permanent};
use crate::db::{Db, Tx, now_ms};
use crate::egress::Network;
use crate::events::{Actor, EventKind, Pending, emit, emit_all};
use crate::states;
use towa_node_proto::capability::MACHINE_EXECS;

/// A machine of this node, as read for one step.
struct Machine<'a> {
    row: &'a AnyRow,
    id: String,
    project: String,
    generation: i64,
}

impl<'a> Machine<'a> {
    fn of(row: &'a AnyRow) -> Machine<'a> {
        Machine {
            row,
            id: row.get("id"),
            project: row.get("project"),
            generation: row.get("generation"),
        }
    }
}

pub(super) async fn sync(
    db: &Db,
    node: &str,
    client: &mut NodeClient<Channel>,
    view: &View,
    woke: &mut Woke,
) -> anyhow::Result<()> {
    let rows = sqlx::query("SELECT * FROM machines WHERE node = $1 AND forgotten = 0 ORDER BY id")
        .bind(node)
        .fetch_all(&db.pool)
        .await?;
    let machines: Vec<Machine<'_>> = rows.iter().map(Machine::of).collect();
    // What the node reported, kept for every machine in one transaction; then the node is
    // told what it is to do, machine by machine.
    // Running execs count only from a node that reports them (an older one leaves them 0).
    let execs = super::node_reports(db, node.to_owned(), MACHINE_EXECS).await?;
    let kept = observe_all(db, view, &machines, execs, woke).await?;
    for (m, kept) in machines.iter().zip(kept) {
        if !kept {
            continue;
        }
        let desired = states::Desired::parse(&m.row.get::<String, _>("desired"))
            .ok_or_else(|| anyhow::anyhow!("machine {}: an unknown desired state", m.id))?;
        let status = view.machines.get(&m.id);

        // Deleted on the node: forget it there, then here.
        if desired == states::Desired::Deleted
            && status.is_some_and(|s| s.phase() == Phase::Deleted)
        {
            forget(db, client, m, woke).await?;
            continue;
        }

        // The declaration, unless the node has it or refused this one.
        let accepted = status.map_or(0, |s| s.generation as i64);
        if accepted >= m.generation || m.row.get::<i64, _>("rejected_generation") == m.generation {
            continue;
        }
        declare(db, client, m, desired, woke).await?;
    }
    Ok(())
}

/// The node's reports of the machines kept as a cache, its last restores told once, and the
/// error of an earlier declaration cleared once the node has it (accepted, perhaps by a towa-api
/// that died before clearing it): in one transaction, the events last. False for a machine
/// another loop wrote first: nothing more is done with it in this step. The running execs
/// (`execs`: whether the node reports them) are kept too, without an event.
async fn observe_all(
    db: &Db,
    view: &View,
    machines: &[Machine<'_>],
    execs: bool,
    woke: &mut Woke,
) -> anyhow::Result<Vec<bool>> {
    let mut kept = vec![true; machines.len()];
    let mut events = vec![];
    let mut tx: Option<Tx<'static>> = None;
    for (i, m) in machines.iter().enumerate() {
        let Some(st) = view.machines.get(&m.id) else {
            continue;
        };
        let changed = observed(m, st);
        let seen = st
            .last_restore
            .as_ref()
            .map(|r| restore_json(r).to_string());
        let restore_changed = seen.is_some()
            && seen.as_deref() != m.row.get::<Option<String>, _>("last_restore").as_deref();
        let clear = st.generation as i64 >= m.generation
            && m.row
                .get::<Option<String>, _>("declaration_error")
                .is_some();
        let running_execs = if execs {
            i64::from(st.running_execs)
        } else {
            0
        };
        let execs_changed = running_execs != m.row.get::<i64, _>("running_execs");
        if changed.is_none() && !restore_changed && !clear && !execs_changed {
            continue;
        }
        if tx.is_none() {
            tx = Some(db.begin().await?);
        }
        let tx = tx.as_mut().expect("begun");
        if let Some(c) = changed
            && !observe(tx, m, st, c, &mut events).await?
        {
            kept[i] = false;
            continue;
        }
        if let (true, Some(r), Some(seen)) = (restore_changed, &st.last_restore, seen) {
            restored(tx, m, r, &seen, &mut events).await?;
        }
        if clear {
            clear_declaration_error(&mut **tx, m).await?;
        }
        if execs_changed {
            keep_execs(&mut **tx, m, running_execs).await?;
        }
    }
    if let Some(mut tx) = tx {
        woke.events |= !events.is_empty();
        emit_all(&mut tx, events).await?;
        tx.commit().await?;
    }
    Ok(kept)
}

/// What the node reports of the machine, when it differs from the row: phase, observed
/// generation, error.
struct Observed {
    phase: &'static str,
    generation: i64,
    error: Option<String>,
}

fn observed(m: &Machine<'_>, st: &MachineStatus) -> Option<Observed> {
    let o = Observed {
        phase: states::Phase::from(st.phase()).as_str(),
        generation: st.observed_generation as i64,
        error: st.error.as_ref().map(|e| error_json(e).to_string()),
    };
    let same = m.row.get::<String, _>("phase") == o.phase
        && m.row.get::<i64, _>("observed_generation") == o.generation
        && m.row.get::<Option<String>, _>("error") == o.error;
    (!same).then_some(o)
}

/// Keeps the node's report of the machine. False when another loop wrote it first.
async fn observe(
    tx: &mut Tx<'_>,
    m: &Machine<'_>,
    st: &MachineStatus,
    o: Observed,
    events: &mut Vec<Pending>,
) -> anyhow::Result<bool> {
    let old_error: Option<String> = m.row.get("error");
    // Only from what was read: of two loops on one machine (two towa-api), one writes and
    // tells.
    // One that comes to run is active from then on: it may have waited for room longer than its
    // idle time.
    let n = sqlx::query(
        "UPDATE machines SET phase = $1, observed_generation = $2, error = $3, updated_ms = $4, \
         active_ms = CASE WHEN $1 = $9 AND phase <> $9 AND active_ms < $4 THEN $4 ELSE active_ms END \
         WHERE id = $5 AND phase = $6 AND observed_generation = $7 AND COALESCE(error, '') = $8",
    )
    .bind(o.phase)
    .bind(o.generation)
    .bind(o.error.as_deref())
    .bind(now_ms())
    .bind(&m.id)
    .bind(m.row.get::<String, _>("phase"))
    .bind(m.row.get::<i64, _>("observed_generation"))
    .bind(old_error.as_deref().unwrap_or(""))
    .bind(states::Phase::Running.as_str())
    .execute(&mut **tx)
    .await?
    .rows_affected();
    if n == 0 {
        return Ok(false);
    }
    events.push(Pending::new(
        Some(&m.project),
        EventKind::MachineObserved,
        &m.id,
        json!({"phase": o.phase, "observed_generation": o.generation,
               "error": st.error.as_ref().map(error_json)}),
    ));
    Ok(true)
}

fn restore_json(r: &Restore) -> Value {
    json!({
        "generation": r.generation,
        "cold_boot": r.cold_boot,
        "reason": r.reason,
        "at_ms": r.at.as_ref().map(|t| t.seconds * 1000 + t.nanos as i64 / 1_000_000),
    })
}

/// The machine's running execs, an implicit Lease that holds off idle suspend (ADR 3). Their
/// end counts as activity: the machine is idle from then on. Only from what was read.
async fn keep_execs<'e, E>(db: E, m: &Machine<'_>, running_execs: i64) -> anyhow::Result<()>
where
    E: sqlx::Executor<'e, Database = sqlx::Any>,
{
    sqlx::query(
        "UPDATE machines SET running_execs = $1, \
         active_ms = CASE WHEN $1 = 0 AND active_ms < $2 THEN $2 ELSE active_ms END \
         WHERE id = $3 AND running_execs = $4",
    )
    .bind(running_execs)
    .bind(now_ms())
    .bind(&m.id)
    .bind(m.row.get::<i64, _>("running_execs"))
    .execute(db)
    .await?;
    Ok(())
}

/// The node's last restore of the machine, told once.
async fn restored(
    tx: &mut Tx<'_>,
    m: &Machine<'_>,
    r: &Restore,
    seen: &str,
    events: &mut Vec<Pending>,
) -> anyhow::Result<()> {
    let old: Option<String> = m.row.get("last_restore");
    let n = sqlx::query(
        "UPDATE machines SET last_restore = $1 WHERE id = $2 AND COALESCE(last_restore, '') = $3",
    )
    .bind(seen)
    .bind(&m.id)
    .bind(old.as_deref().unwrap_or(""))
    .execute(&mut **tx)
    .await?
    .rows_affected();
    if n == 1 {
        let kind = if r.cold_boot {
            EventKind::MachineColdBooted
        } else {
            EventKind::MachineRestored
        };
        events.push(Pending::new(Some(&m.project), kind, &m.id, restore_json(r)));
    }
    Ok(())
}

/// A machine deleted on the node: forgotten there, then here.
async fn forget(
    db: &Db,
    client: &mut NodeClient<Channel>,
    m: &Machine<'_>,
    woke: &mut Woke,
) -> anyhow::Result<()> {
    client
        .forget_machine(ForgetMachineRequest { id: m.id.clone() })
        .await?;
    let mut tx = db.begin().await?;
    // Out of the nodes' egress configuration from now on (its Credentials with it).
    let egress = m.row.get::<String, _>("network") == Network::Egress.as_str();
    if egress {
        crate::egress::bump(&mut tx).await?;
    }
    let n = sqlx::query(
        "UPDATE machines SET forgotten = 1, name = NULL, phase = $3, updated_ms = $1 WHERE id = $2 AND forgotten = 0",
    )
    .bind(now_ms())
    .bind(&m.id)
    .bind(states::Phase::Deleted.as_str())
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if n == 0 {
        return Ok(());
    }
    emit(
        &mut tx,
        Some(&m.project),
        EventKind::MachineDeleted,
        &m.id,
        json!({}),
        &Actor::default(),
    )
    .await?;
    tx.commit().await?;
    woke.events = true;
    // Every node's configuration changed.
    woke.nodes |= egress;
    Ok(())
}

fn has_declaration_error(m: &Machine<'_>) -> bool {
    m.row
        .get::<Option<String>, _>("declaration_error")
        .is_some()
}

async fn clear_declaration_error<'e, E>(db: E, m: &Machine<'_>) -> anyhow::Result<()>
where
    E: sqlx::Executor<'e, Database = sqlx::Any>,
{
    sqlx::query(
        "UPDATE machines SET declaration_error = NULL, updated_ms = $1 WHERE id = $2 AND generation = $3",
    )
    .bind(now_ms())
    .bind(&m.id)
    .bind(m.generation)
    .execute(db)
    .await?;
    Ok(())
}

/// What the node is told of the machine.
fn spec(m: &Machine<'_>, desired: states::Desired) -> MachineSpec {
    let r = m.row;
    MachineSpec {
        id: m.id.clone(),
        generation: m.generation as u64,
        desired: desired.proto() as i32,
        runtime_class: r.get("runtime_class"),
        image_id: r.get("image"),
        resources: Some(Resources {
            vcpus: r.get::<i64, _>("vcpus") as u32,
            memory_bytes: r.get::<i64, _>("memory_bytes") as u64,
            disk_bytes: r.get::<i64, _>("disk_bytes") as u64,
        }),
        network: Some(NetworkSpec {
            mode: if r.get::<String, _>("network") == Network::Egress.as_str() {
                EgressMode::Managed
            } else {
                EgressMode::None
            } as i32,
        }),
        restore_policy: states::RestorePolicy::parse(&r.get::<String, _>("restore_policy"))
            .unwrap_or(states::RestorePolicy::Require)
            .proto() as i32,
        // As decided at creation, never another: the node keeps its declaration by generation.
        hostname: r.get::<Option<String>, _>("hostname").unwrap_or_default(),
    }
}

/// Sends the node the machine's declaration, and keeps whether it took it.
async fn declare(
    db: &Db,
    client: &mut NodeClient<Channel>,
    m: &Machine<'_>,
    desired: states::Desired,
    woke: &mut Woke,
) -> anyhow::Result<()> {
    // A node that went back to an older version would keep the declaration without the
    // hostname, and refuse it with one once upgraded again: not sent until it takes them. A
    // deletion is sent all the same: the machine goes, and its hostname with it.
    if desired != states::Desired::Deleted
        && m.row.get::<Option<String>, _>("hostname").is_some()
        && !super::node_reports(
            db,
            m.row.get("node"),
            towa_node_proto::capability::MACHINE_HOSTNAME,
        )
        .await?
    {
        let e = ErrorDetail::new(
            towa_node_proto::v1::ErrorKind::Unsupported,
            "the node no longer takes hostnames (capability machine.hostname): upgrade it",
        );
        let mut tx = db.begin().await?;
        declaration_failed(&mut tx, m, &e).await?;
        tx.commit().await?;
        woke.events = true;
        return Ok(());
    }
    let put = client
        .put_machine(PutMachineRequest {
            spec: Some(spec(m, desired)),
        })
        .await;
    let status = match put {
        Ok(_) => {
            if has_declaration_error(m) {
                clear_declaration_error(&db.pool, m).await?;
            }
            return Ok(());
        }
        Err(status) => status,
    };
    let Some(e) = ErrorDetail::from_status(&status) else {
        return Err(status.into());
    };
    let mut tx = db.begin().await?;
    if permanent(e.kind()) {
        rejected(&mut tx, m, &e).await?;
    } else {
        declaration_failed(&mut tx, m, &e).await?;
    }
    tx.commit().await?;
    woke.events = true;
    Ok(())
}

/// The node refused this generation for good.
async fn rejected(tx: &mut Tx<'_>, m: &Machine<'_>, e: &ErrorDetail) -> anyhow::Result<()> {
    // Only the generation sent, once: of two towa-api, one writes and tells, and a newer
    // generation written meanwhile is not marked refused.
    let n = sqlx::query(
        "UPDATE machines SET rejected_generation = $1, declaration_error = $2, updated_ms = $3 \
         WHERE id = $4 AND generation = $1 AND rejected_generation <> $1",
    )
    .bind(m.generation)
    .bind(error_json(e).to_string())
    .bind(now_ms())
    .bind(&m.id)
    .execute(&mut **tx)
    .await?
    .rows_affected();
    if n == 0 {
        return Ok(());
    }
    emit(
        tx,
        Some(&m.project),
        EventKind::MachineRejected,
        &m.id,
        json!({"generation": m.generation, "error": error_json(e)}),
        &Actor::default(),
    )
    .await?;
    Ok(())
}

/// Tried again at the next step; told once per kind of error.
async fn declaration_failed(
    tx: &mut Tx<'_>,
    m: &Machine<'_>,
    e: &ErrorDetail,
) -> anyhow::Result<()> {
    let error = error_json(e).to_string();
    if m.row
        .get::<Option<String>, _>("declaration_error")
        .as_deref()
        == Some(error.as_str())
    {
        return Ok(());
    }
    sqlx::query("UPDATE machines SET declaration_error = $1, updated_ms = $2 WHERE id = $3")
        .bind(&error)
        .bind(now_ms())
        .bind(&m.id)
        .execute(&mut **tx)
        .await?;
    emit(
        tx,
        Some(&m.project),
        EventKind::MachineDeclarationFailed,
        &m.id,
        json!({"error": error_json(e)}),
        &Actor::default(),
    )
    .await?;
    Ok(())
}
