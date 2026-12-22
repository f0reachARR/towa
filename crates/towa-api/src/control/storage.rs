//! What a node says of its storage: kept with the node, and told when the node stops taking
//! new machines, images and suspends for it, and when it takes them again.

use serde_json::{Value, json};
use sqlx::Row;
use towa_node_proto::capability::NODE_STORAGE;
use towa_node_proto::v1::StorageStatus;

use super::{View, Woke};
use crate::db::Db;
use crate::events::{Actor, EventKind, emit};
use crate::hello::Hello;

fn storage_json(s: &StorageStatus) -> Value {
    json!({
        "data_used_percent": s.data_used_percent,
        "metadata_used_percent": s.metadata_used_percent,
        "writable": s.writable,
        "accepting": s.accepting,
    })
}

/// Whether a node takes new work, by its hello and `nodes.storage`. One that says nothing of its
/// storage does; and what is kept of one that no longer tells (it went back to a version
/// without the capability) is not trusted.
pub(crate) fn accepting(hello: &Hello, storage: Option<&str>) -> bool {
    !hello.has_cap(NODE_STORAGE) || kept_accepting(storage)
}

fn kept_accepting(storage: Option<&str>) -> bool {
    storage
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .is_none_or(|v| v["accepting"] != false)
}

pub(super) async fn sync(db: &Db, node: &str, view: &View, woke: &mut Woke) -> anyhow::Result<()> {
    // None: it has not read it yet since it started, or cannot. What it said last holds: a pool
    // that cannot be read has not recovered.
    let Some(reported) = view.node.as_ref().and_then(|n| n.storage.as_ref()) else {
        return Ok(());
    };
    let data = storage_json(reported);
    let now = data.to_string();
    let was: Option<String> = sqlx::query("SELECT storage FROM nodes WHERE id = $1")
        .bind(node)
        .fetch_one(&db.pool)
        .await?
        .get(0);
    if was.as_ref() == Some(&now) {
        return Ok(());
    }
    let mut tx = db.begin().await?;
    // Only from what was read: another writer's change is not overwritten unseen.
    let n =
        sqlx::query("UPDATE nodes SET storage = $1 WHERE id = $2 AND COALESCE(storage, '') = $3")
            .bind(&now)
            .bind(node)
            .bind(was.as_deref().unwrap_or(""))
            .execute(&mut *tx)
            .await?
            .rows_affected();
    let (before, after) = (kept_accepting(was.as_deref()), reported.accepting);
    let told = n == 1 && before != after;
    if told {
        let kind = if after {
            EventKind::NodeStorageRecovered
        } else {
            EventKind::NodeStorageLow
        };
        emit(&mut tx, None, kind, node, data, &Actor::default()).await?;
    }
    tx.commit().await?;
    woke.events |= told;
    Ok(())
}
