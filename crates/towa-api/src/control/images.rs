//! Images: imports, commits and deletions as operations on the node.

use std::collections::HashSet;

use serde_json::{Value, json};
use sqlx::Row;
use sqlx::any::AnyRow;
use tonic::transport::Channel;
use towa_node_proto::v1::node_client::NodeClient;
use towa_node_proto::v1::{
    CommitImage, DeleteImage, ErrorDetail, ErrorKind, Image, ImageState, ImportImage, OciSource,
    Operation, OperationSpec, OperationState, StartOperationRequest, import_image, operation_spec,
};

use super::{View, error_json, permanent};
use crate::db::{Db, now_ms};
use crate::events::{Actor, EventKind, emit};
use crate::states;

/// An image of this node being imported (or committed) or deleted, as read for one step.
struct Pending<'a> {
    row: &'a AnyRow,
    id: String,
    project: String,
}

pub(super) async fn sync(
    db: &Db,
    node: &str,
    client: &mut NodeClient<Channel>,
    view: &mut View,
) -> anyhow::Result<()> {
    let rows = sqlx::query("SELECT * FROM images WHERE node = $1 AND state IN ($2, $3)")
        .bind(node)
        .bind(states::ImageState::Importing.as_str())
        .bind(states::ImageState::Deleting.as_str())
        .fetch_all(&db.pool)
        .await?;
    run(db, client, view, &rows).await?;
    // Finished operations no image waits on any more are forgotten here (the node keeps them
    // for a while): the view does not grow with every import and deletion of a long session.
    let waited: HashSet<String> = rows
        .iter()
        .flat_map(|r| {
            [
                Some(r.get::<String, _>("import_op")),
                r.get::<Option<String>, _>("delete_op"),
            ]
        })
        .flatten()
        .collect();
    view.operations.retain(|id, op| {
        waited.contains(id)
            || !matches!(
                op.state(),
                OperationState::Succeeded | OperationState::Failed
            )
    });
    Ok(())
}

async fn run(
    db: &Db,
    client: &mut NodeClient<Channel>,
    view: &View,
    rows: &[AnyRow],
) -> anyhow::Result<()> {
    for row in rows {
        let img = Pending {
            row,
            id: row.get("id"),
            project: row.get("project"),
        };
        let state: String = row.get("state");
        if state == states::ImageState::Importing.as_str() {
            importing(db, client, view, &img).await?;
        } else {
            deleting(db, client, view, &img).await?;
        }
    }
    Ok(())
}

/// An import or a commit: started on the node unless it has it, its end kept.
async fn importing(
    db: &Db,
    client: &mut NodeClient<Channel>,
    view: &View,
    img: &Pending<'_>,
) -> anyhow::Result<()> {
    let (project, id) = (&img.project, &img.id);
    let op_id: String = img.row.get("import_op");
    if let Some(ready) = view
        .images
        .get(id)
        .filter(|i| i.state() == ImageState::Ready)
    {
        return image_ready(db, project, id, &op_id, ready).await;
    }
    let op = match view.operations.get(&op_id) {
        Some(op) => op.clone(),
        None => match start_import(db, client, img, &op_id).await? {
            Some(op) => op,
            None => return Ok(()),
        },
    };
    match op.state() {
        OperationState::Failed => {
            let e = op
                .error
                .clone()
                .unwrap_or_else(|| ErrorDetail::new(ErrorKind::Unspecified, "failed"));
            image_failed(db, project, id, &op_id, &e).await?;
        }
        OperationState::Succeeded => {
            if let Some(towa_node_proto::v1::operation::Result::Image(img)) = &op.result {
                image_ready(db, project, id, &op_id, img).await?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Starts the import or the commit on the node. None when the node refused it for good: the
/// image failed.
async fn start_import(
    db: &Db,
    client: &mut NodeClient<Channel>,
    img: &Pending<'_>,
    op_id: &str,
) -> anyhow::Result<Option<Operation>> {
    let r = img.row;
    let reference: String = r.get("reference");
    let user = r
        .get::<Option<String>, _>("user_override")
        .unwrap_or_default();
    if !user.is_empty()
        && !super::node_reports(db, r.get("node"), towa_node_proto::capability::IMAGE_USER).await?
    {
        // Checked when asked for too; a node that went back to an older version since would
        // ignore the user, and the image would run as the config's or the parent's.
        let e = ErrorDetail::new(
            ErrorKind::Unsupported,
            "the node no longer gives images a user (capability image.user)",
        );
        image_failed(db, &img.project, &img.id, op_id, &e).await?;
        return Ok(None);
    }
    let kind = match r.get::<Option<String>, _>("source_machine") {
        Some(machine) => operation_spec::Kind::CommitImage(CommitImage {
            image_id: img.id.clone(),
            machine_id: machine,
            generation: r.get::<i64, _>("source_generation") as u64,
            user,
        }),
        None => operation_spec::Kind::ImportImage(ImportImage {
            image_id: img.id.clone(),
            source: Some(import_image::Source::Oci(OciSource {
                reference,
                platform: String::new(),
            })),
            user,
        }),
    };
    let spec = OperationSpec { kind: Some(kind) };
    // The same ID again does not import twice.
    match client
        .start_operation(StartOperationRequest {
            id: op_id.to_owned(),
            spec: Some(spec),
        })
        .await
    {
        Ok(op) => Ok(Some(op.into_inner())),
        Err(status) => match ErrorDetail::from_status(&status) {
            // A commit the node refuses for its machine (not stopped, or gone)
            // fails too: the machine must not stay held for ever.
            Some(e)
                if permanent(e.kind())
                    || (r.get::<Option<String>, _>("source_machine").is_some()
                        && matches!(
                            e.kind(),
                            ErrorKind::MachineNotStopped | ErrorKind::MachineNotFound
                        )) =>
            {
                image_failed(db, &img.project, &img.id, op_id, &e).await?;
                Ok(None)
            }
            _ => Err(status.into()),
        },
    }
}

/// A deletion: done once the node no longer has the image, failed with its operation, and
/// started on the node unless it has it.
async fn deleting(
    db: &Db,
    client: &mut NodeClient<Channel>,
    view: &View,
    img: &Pending<'_>,
) -> anyhow::Result<()> {
    let op_id: Option<String> = img.row.get("delete_op");
    let op_id = op_id.unwrap_or_default();
    if !view.images.contains_key(&img.id) {
        return image_deleted(db, img, &op_id).await;
    }
    // The node failed to delete it: the operation fails, the image
    // goes back to failed (still on the node, unusable for new
    // machines), and a new deletion may be asked for.
    if let Some(op) = view.operations.get(&op_id)
        && op.state() == OperationState::Failed
    {
        return delete_failed(db, img, &op_id, op).await;
    }
    if view.operations.contains_key(&op_id) {
        return Ok(());
    }
    let spec = OperationSpec {
        kind: Some(operation_spec::Kind::DeleteImage(DeleteImage {
            image_id: img.id.clone(),
        })),
    };
    // The same ID again does not delete twice. The node answers with the operation as it has
    // it: one that ended already (its event long past, or past the node's retention and run
    // again) ends the deletion here too.
    let op = match client
        .start_operation(StartOperationRequest {
            id: op_id.clone(),
            spec: Some(spec),
        })
        .await
    {
        Ok(op) => op.into_inner(),
        Err(status) => match ErrorDetail::from_status(&status) {
            // Refused for good: a failed deletion, so that the image does not stay deleting.
            Some(e) if permanent(e.kind()) => Operation {
                id: op_id.clone(),
                state: OperationState::Failed as i32,
                error: Some(e),
                ..Default::default()
            },
            _ => return Err(status.into()),
        },
    };
    match op.state() {
        OperationState::Failed => delete_failed(db, img, &op_id, &op).await,
        OperationState::Succeeded => image_deleted(db, img, &op_id).await,
        _ => Ok(()),
    }
}

async fn image_deleted(db: &Db, img: &Pending<'_>, op_id: &str) -> anyhow::Result<()> {
    let mut tx = db.begin().await?;
    // Only from deleting: of two towa-api, one writes and tells.
    let n = sqlx::query("UPDATE images SET state = $2, name = NULL WHERE id = $1 AND state = $3")
        .bind(&img.id)
        .bind(states::ImageState::Deleted.as_str())
        .bind(states::ImageState::Deleting.as_str())
        .execute(&mut *tx)
        .await?
        .rows_affected();
    if n == 0 {
        return Ok(());
    }
    finish_op(&mut tx, op_id, None).await?;
    emit(
        &mut tx,
        Some(&img.project),
        EventKind::ImageDeleted,
        &img.id,
        json!({"operation": op_id}),
        &Actor::default(),
    )
    .await?;
    tx.commit().await?;
    db.events.notify_waiters();
    Ok(())
}

async fn delete_failed(
    db: &Db,
    img: &Pending<'_>,
    op_id: &str,
    op: &Operation,
) -> anyhow::Result<()> {
    let e = op.error.clone().unwrap_or_default();
    let mut tx = db.begin().await?;
    let n = sqlx::query(
        "UPDATE images SET state = $4, error = $1, delete_op = NULL WHERE id = $2 AND state = $5 AND delete_op = $3",
    )
    .bind(error_json(&e).to_string())
    .bind(&img.id)
    .bind(op_id)
    .bind(states::ImageState::Failed.as_str())
    .bind(states::ImageState::Deleting.as_str())
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if n == 1 {
        finish_op(&mut tx, op_id, Some(&e)).await?;
        emit(
            &mut tx,
            Some(&img.project),
            EventKind::ImageDeleteFailed,
            &img.id,
            json!({"operation": op_id, "error": error_json(&e)}),
            &Actor::default(),
        )
        .await?;
    }
    tx.commit().await?;
    db.events.notify_waiters();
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
            move_tag(&mut tx, project, id, &tag, was).await?;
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

/// The tag a commit asked for, moved to its image if it still names the image it named then.
async fn move_tag(
    tx: &mut crate::db::Tx<'_>,
    project: &str,
    id: &str,
    tag: &str,
    was: Option<String>,
) -> anyhow::Result<()> {
    let now: Option<String> =
        sqlx::query("SELECT image FROM image_tags WHERE project = $1 AND tag = $2")
            .bind(project)
            .bind(tag)
            .fetch_optional(&mut **tx)
            .await?
            .map(|r| r.get(0));
    if now != was {
        tracing::info!(
            image = id,
            tag,
            "the tag moved since the commit was asked for; left as it is"
        );
        return Ok(());
    }
    let before = crate::api::put_tag(tx, project, tag, id)
        .await
        .map_err(|e| anyhow::anyhow!(e.message))?;
    emit(
        tx,
        Some(project),
        EventKind::ImageTagged,
        id,
        json!({"tag": tag, "previous": before}),
        &Actor::default(),
    )
    .await?;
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
