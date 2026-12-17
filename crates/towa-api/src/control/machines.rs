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

use super::{View, error_json, permanent};
use crate::db::{Db, Tx, now_ms};
use crate::egress::Network;
use crate::events::{Actor, EventKind, emit};
use crate::states;

/// A machine of this node, as read for one step.
struct Machine<'a> {
    row: &'a AnyRow,
    id: String,
    project: String,
    generation: i64,
}

pub(super) async fn sync(
    db: &Db,
    node: &str,
    client: &mut NodeClient<Channel>,
    view: &View,
) -> anyhow::Result<()> {
    let rows = sqlx::query("SELECT * FROM machines WHERE node = $1 AND forgotten = 0")
        .bind(node)
        .fetch_all(&db.pool)
        .await?;
    for row in &rows {
        let m = Machine {
            row,
            id: row.get("id"),
            project: row.get("project"),
            generation: row.get("generation"),
        };
        let desired = states::Desired::parse(&row.get::<String, _>("desired"))
            .ok_or_else(|| anyhow::anyhow!("machine {}: an unknown desired state", m.id))?;
        let status = view.machines.get(&m.id);

        // The report, kept as a cache.
        if let Some(st) = status
            && !observe(db, &m, st).await?
        {
            continue;
        }

        // The node's last restore, told once.
        if let Some(r) = status.and_then(|s| s.last_restore.as_ref()) {
            restored(db, &m, r).await?;
        }

        // Deleted on the node: forget it there, then here.
        if desired == states::Desired::Deleted
            && status.is_some_and(|s| s.phase() == Phase::Deleted)
        {
            forget(db, client, &m).await?;
            continue;
        }

        // The declaration, unless the node has it or refused this one.
        let accepted = status.map_or(0, |s| s.generation as i64);
        if accepted >= m.generation || row.get::<i64, _>("rejected_generation") == m.generation {
            // Accepted, perhaps by a towa-api that died before clearing the
            // error of an earlier try.
            if accepted >= m.generation && has_declaration_error(&m) {
                clear_declaration_error(db, &m).await?;
            }
            continue;
        }
        declare(db, client, &m, desired).await?;
    }
    Ok(())
}

/// Keeps the node's report of the machine. False when another loop wrote it first: nothing
/// more is done with the machine in this step.
async fn observe(db: &Db, m: &Machine<'_>, st: &MachineStatus) -> anyhow::Result<bool> {
    let phase = states::Phase::from(st.phase()).as_str();
    let observed = st.observed_generation as i64;
    let error = st.error.as_ref().map(|e| error_json(e).to_string());
    let (old_phase, old_observed, old_error) = (
        m.row.get::<String, _>("phase"),
        m.row.get::<i64, _>("observed_generation"),
        m.row.get::<Option<String>, _>("error"),
    );
    if old_phase == phase && old_observed == observed && old_error == error {
        return Ok(true);
    }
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
    .bind(&m.id)
    .bind(&old_phase)
    .bind(old_observed)
    .bind(old_error.as_deref().unwrap_or(""))
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if n == 0 {
        return Ok(false);
    }
    emit(
        &mut tx,
        Some(&m.project),
        EventKind::MachineObserved,
        &m.id,
        json!({"phase": phase, "observed_generation": observed,
               "error": st.error.as_ref().map(error_json)}),
        &Actor::default(),
    )
    .await?;
    tx.commit().await?;
    db.events.notify_waiters();
    Ok(true)
}

/// The node's last restore of the machine, told once.
async fn restored(db: &Db, m: &Machine<'_>, r: &Restore) -> anyhow::Result<()> {
    let seen = json!({
        "generation": r.generation,
        "cold_boot": r.cold_boot,
        "reason": r.reason,
        "at_ms": r.at.as_ref().map(|t| t.seconds * 1000 + t.nanos as i64 / 1_000_000),
    })
    .to_string();
    let old: Option<String> = m.row.get("last_restore");
    if old.as_deref() == Some(seen.as_str()) {
        return Ok(());
    }
    let mut tx = db.begin().await?;
    let n = sqlx::query(
        "UPDATE machines SET last_restore = $1 WHERE id = $2 AND COALESCE(last_restore, '') = $3",
    )
    .bind(&seen)
    .bind(&m.id)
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
        emit(
            &mut tx,
            Some(&m.project),
            kind,
            &m.id,
            data,
            &Actor::default(),
        )
        .await?;
        tx.commit().await?;
        db.events.notify_waiters();
    }
    Ok(())
}

/// A machine deleted on the node: forgotten there, then here.
async fn forget(db: &Db, client: &mut NodeClient<Channel>, m: &Machine<'_>) -> anyhow::Result<()> {
    client
        .forget_machine(ForgetMachineRequest { id: m.id.clone() })
        .await?;
    let mut tx = db.begin().await?;
    // Out of the nodes' egress configuration from now on (its Credentials with it).
    if m.row.get::<String, _>("network") == Network::Egress.as_str() {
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
    db.events.notify_waiters();
    Ok(())
}

fn has_declaration_error(m: &Machine<'_>) -> bool {
    m.row
        .get::<Option<String>, _>("declaration_error")
        .is_some()
}

async fn clear_declaration_error(db: &Db, m: &Machine<'_>) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE machines SET declaration_error = NULL, updated_ms = $1 WHERE id = $2 AND generation = $3",
    )
    .bind(now_ms())
    .bind(&m.id)
    .bind(m.generation)
    .execute(&db.pool)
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
        db.events.notify_waiters();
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
                clear_declaration_error(db, m).await?;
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
    db.events.notify_waiters();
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
