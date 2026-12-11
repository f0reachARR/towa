//! Machines: the node's reports kept, and the declarations sent.

use serde_json::{Value, json};
use sqlx::Row;
use tonic::transport::Channel;
use towa_node_proto::v1::node_client::NodeClient;
use towa_node_proto::v1::{
    EgressMode, ErrorDetail, ForgetMachineRequest, MachineSpec, NetworkSpec, Phase,
    PutMachineRequest, Resources,
};

use super::{View, error_json, permanent};
use crate::db::{Db, now_ms};
use crate::egress::Network;
use crate::events::{Actor, EventKind, emit};
use crate::states;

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
