//! What a node says of its storage: kept with the node, and told when the node stops taking
//! new machines, images and suspends for it, and when it takes them again.

use serde_json::{Value, json};
use sqlx::Row;
use towa_node_proto::v1::StorageStatus;

use super::{View, Woke};
use crate::db::Db;
use crate::events::{Actor, EventKind, emit};

fn storage_json(s: &StorageStatus) -> Value {
    json!({
        "data_used_percent": s.data_used_percent,
        "metadata_used_percent": s.metadata_used_percent,
        "writable": s.writable,
        "accepting": s.accepting,
    })
}

/// Whether a node with this `nodes.storage` takes new work. One that says nothing of its
/// storage (an older version, or none reported yet) does.
pub(crate) fn accepting(storage: Option<&str>) -> bool {
    storage
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .is_none_or(|v| v["accepting"] != false)
}

pub(super) async fn sync(db: &Db, node: &str, view: &View, woke: &mut Woke) -> anyhow::Result<()> {
    let Some(reported) = &view.node else {
        return Ok(());
    };
    let now = reported
        .storage
        .as_ref()
        .map(|s| storage_json(s).to_string());
    let was: Option<String> = sqlx::query("SELECT storage FROM nodes WHERE id = $1")
        .bind(node)
        .fetch_one(&db.pool)
        .await?
        .get(0);
    if now == was {
        return Ok(());
    }
    let mut tx = db.begin().await?;
    // Only from what was read: of two loops on one node, one writes and tells.
    let n =
        sqlx::query("UPDATE nodes SET storage = $1 WHERE id = $2 AND COALESCE(storage, '') = $3")
            .bind(now.as_deref())
            .bind(node)
            .bind(was.as_deref().unwrap_or(""))
            .execute(&mut *tx)
            .await?
            .rows_affected();
    let (before, after) = (accepting(was.as_deref()), accepting(now.as_deref()));
    let told = n == 1 && before != after;
    if told {
        let kind = if after {
            EventKind::NodeStorageRecovered
        } else {
            EventKind::NodeStorageLow
        };
        let data = reported.storage.as_ref().map_or(json!({}), storage_json);
        emit(&mut tx, None, kind, node, data, &Actor::default()).await?;
    }
    tx.commit().await?;
    woke.events |= told;
    Ok(())
}
