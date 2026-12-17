//! Machines whose parent went (ADR 6): deleted with it, here too, so that none outlives it when
//! the API's deletion of the children (best effort, after its commit) did not get to them.

use serde_json::json;
use sqlx::Row;

use crate::db::{Db, Tx, now_ms};
use crate::egress::Network;
use crate::events::{Actor, EventKind, emit};
use crate::states;

/// Declares deleted every machine not deleted yet one of whose ancestors is deleted (or
/// forgotten), each in its own transaction, as the API deletes one: its generation as read,
/// not while an image is committed from it (tried again at the next sweep), its own token and
/// what the token reached ended. The number declared.
pub async fn delete_orphans(db: &Db) -> anyhow::Result<usize> {
    // Up from the children still wanted, so that the sweep reads the live machines only.
    let rows = sqlx::query(
        "WITH RECURSIVE up(id, anc) AS ( \
             SELECT id, parent FROM machines WHERE parent IS NOT NULL AND forgotten = 0 AND desired <> $1 \
             UNION ALL \
             SELECT up.id, m.parent FROM up JOIN machines m ON m.id = up.anc WHERE m.parent IS NOT NULL \
         ) \
         SELECT up.id, MIN(up.anc) FROM up JOIN machines a ON a.id = up.anc \
         WHERE a.desired = $1 OR a.forgotten = 1 GROUP BY up.id",
    )
    .bind(states::Desired::Deleted.as_str())
    .fetch_all(&db.pool)
    .await?;
    let mut done = 0;
    for r in rows {
        let (id, ancestor): (String, String) = (r.get(0), r.get(1));
        if delete_one(db, &id, &ancestor).await? {
            done += 1;
        }
    }
    Ok(done)
}

async fn delete_one(db: &Db, id: &str, ancestor: &str) -> anyhow::Result<bool> {
    let Some(m) = sqlx::query(
        "SELECT project, generation, network, restore_policy FROM machines \
         WHERE id = $1 AND forgotten = 0 AND desired <> $2",
    )
    .bind(id)
    .bind(states::Desired::Deleted.as_str())
    .fetch_optional(&db.pool)
    .await?
    else {
        return Ok(false);
    };
    let (project, generation, network, policy): (String, i64, String, String) =
        (m.get(0), m.get(1), m.get(2), m.get(3));
    let mut tx = db.begin().await?;
    // Its token's Credentials leave the nodes' egress configuration: the version first.
    if network == Network::Egress.as_str() {
        crate::egress::bump(&mut tx).await?;
    }
    let n = sqlx::query(
        "UPDATE machines SET desired = $1, generation = generation + 1, updated_ms = $2 \
         WHERE id = $3 AND generation = $4 AND committing = 0 AND forgotten = 0",
    )
    .bind(states::Desired::Deleted.as_str())
    .bind(now_ms())
    .bind(id)
    .bind(generation)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if n == 0 {
        // Changed meanwhile, or an image is being committed from it: the next sweep.
        return Ok(false);
    }
    end_own_token(&mut tx, id).await?;
    emit(
        &mut tx,
        Some(&project),
        EventKind::MachineDesired,
        id,
        json!({"desired_state": states::Desired::Deleted, "restore_policy": policy,
               "generation": generation + 1, "with_ancestor": ancestor}),
        &Actor::default(),
    )
    .await?;
    tx.commit().await?;
    tracing::info!(machine = id, ancestor, "deleted with its ancestor");
    Ok(true)
}

/// Its own token goes with it, and with the token what it could reach (ADR 6), as the API's
/// deletion does.
async fn end_own_token(tx: &mut Tx<'_>, id: &str) -> anyhow::Result<()> {
    crate::auth::end_machine_principal(tx, id, false).await?;
    sqlx::query(
        "DELETE FROM credential_values WHERE credential IN (SELECT id FROM credentials WHERE machine = $1)",
    )
    .bind(id)
    .execute(&mut **tx)
    .await?;
    sqlx::query("UPDATE credentials SET revoked = 1 WHERE machine = $1")
        .bind(id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}
