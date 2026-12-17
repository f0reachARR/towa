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

use super::{View, Woke, error_json, permanent};
use crate::db::{Db, Tx, now_ms};
use crate::events::{EventKind, Pending, emit_all};
use crate::states;

/// An image of this node being imported (or committed) or deleted, as read for one step.
struct Img<'a> {
    row: &'a AnyRow,
    id: String,
    project: String,
    importing: bool,
}

impl<'a> Img<'a> {
    fn of(row: &'a AnyRow) -> Img<'a> {
        Img {
            row,
            id: row.get("id"),
            project: row.get("project"),
            importing: row.get::<String, _>("state") == states::ImageState::Importing.as_str(),
        }
    }

    fn import_op(&self) -> String {
        self.row.get("import_op")
    }

    fn delete_op(&self) -> String {
        self.row
            .get::<Option<String>, _>("delete_op")
            .unwrap_or_default()
    }
}

/// How an import or a deletion ended, as the node tells it.
enum End {
    Ready(Image),
    Failed(ErrorDetail),
    Deleted,
    DeleteFailed(ErrorDetail),
}

pub(super) async fn sync(
    db: &Db,
    node: &str,
    client: &mut NodeClient<Channel>,
    view: &mut View,
    woke: &mut Woke,
) -> anyhow::Result<()> {
    let rows =
        sqlx::query("SELECT * FROM images WHERE node = $1 AND state IN ($2, $3) ORDER BY id")
            .bind(node)
            .bind(states::ImageState::Importing.as_str())
            .bind(states::ImageState::Deleting.as_str())
            .fetch_all(&db.pool)
            .await?;
    let imgs: Vec<Img<'_>> = rows.iter().map(Img::of).collect();
    // What the view tells already, kept in one transaction; then the node is asked for the
    // rest, image by image.
    let mut ask = vec![];
    let mut ends = vec![];
    for img in &imgs {
        match seen(view, img) {
            Some(Some(end)) => ends.push((img, end)),
            Some(None) => {}
            None => ask.push(img),
        }
    }
    write(db, ends, woke).await?;
    for img in ask {
        let end = if img.importing {
            start_import(db, client, img).await?
        } else {
            start_delete(client, img).await?
        };
        if let Some(end) = end {
            write(db, vec![(img, end)], woke).await?;
        }
    }
    // Finished operations no image waits on any more are forgotten here (the node keeps them
    // for a while): the view does not grow with every import and deletion of a long session.
    let waited: HashSet<String> = imgs
        .iter()
        .flat_map(|i| [i.import_op(), i.delete_op()])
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

/// What the view tells of the image: how it ended (`Some(Some)`), that its operation is under
/// way (`Some(None)`), or nothing (`None`: the node is to be asked).
fn seen(view: &View, img: &Img<'_>) -> Option<Option<End>> {
    if img.importing {
        if let Some(ready) = view
            .images
            .get(&img.id)
            .filter(|i| i.state() == ImageState::Ready)
        {
            return Some(Some(End::Ready(ready.clone())));
        }
        return view.operations.get(&img.import_op()).map(import_end);
    }
    if !view.images.contains_key(&img.id) {
        return Some(Some(End::Deleted));
    }
    // The node failed to delete it: the operation fails, the image goes back to failed (still
    // on the node, unusable for new machines), and a new deletion may be asked for.
    view.operations.get(&img.delete_op()).map(delete_end)
}

fn import_end(op: &Operation) -> Option<End> {
    match op.state() {
        OperationState::Failed => {
            Some(End::Failed(op.error.clone().unwrap_or_else(|| {
                ErrorDetail::new(ErrorKind::Unspecified, "failed")
            })))
        }
        OperationState::Succeeded => match &op.result {
            Some(towa_node_proto::v1::operation::Result::Image(img)) => {
                Some(End::Ready(img.clone()))
            }
            _ => None,
        },
        _ => None,
    }
}

fn delete_end(op: &Operation) -> Option<End> {
    match op.state() {
        OperationState::Failed => Some(End::DeleteFailed(op.error.clone().unwrap_or_default())),
        OperationState::Succeeded => Some(End::Deleted),
        _ => None,
    }
}

/// The ends kept, in one transaction, the events last.
async fn write(db: &Db, ends: Vec<(&Img<'_>, End)>, woke: &mut Woke) -> anyhow::Result<()> {
    if ends.is_empty() {
        return Ok(());
    }
    let mut tx = db.begin().await?;
    let mut events = vec![];
    for (img, end) in ends {
        match end {
            End::Ready(i) => image_ready(&mut tx, img, &i, &mut events).await?,
            End::Failed(e) => image_failed(&mut tx, img, &e, &mut events).await?,
            End::Deleted => image_deleted(&mut tx, img, &mut events).await?,
            End::DeleteFailed(e) => delete_failed(&mut tx, img, &e, &mut events).await?,
        }
    }
    woke.events |= !events.is_empty();
    emit_all(&mut tx, events).await?;
    tx.commit().await?;
    Ok(())
}

/// Starts the import or the commit on the node (the same ID again does not import twice), and
/// how it ended if it did: failed when the node refused it for good.
async fn start_import(
    db: &Db,
    client: &mut NodeClient<Channel>,
    img: &Img<'_>,
) -> anyhow::Result<Option<End>> {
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
        return Ok(Some(End::Failed(ErrorDetail::new(
            ErrorKind::Unsupported,
            "the node no longer gives images a user (capability image.user)",
        ))));
    }
    let commit = r.get::<Option<String>, _>("source_machine");
    let kind = match &commit {
        Some(machine) => operation_spec::Kind::CommitImage(CommitImage {
            image_id: img.id.clone(),
            machine_id: machine.clone(),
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
    match client
        .start_operation(StartOperationRequest {
            id: img.import_op(),
            spec: Some(OperationSpec { kind: Some(kind) }),
        })
        .await
    {
        Ok(op) => Ok(import_end(&op.into_inner())),
        Err(status) => match ErrorDetail::from_status(&status) {
            // A commit the node refuses for its machine (not stopped, or gone)
            // fails too: the machine must not stay held for ever.
            Some(e)
                if permanent(e.kind())
                    || (commit.is_some()
                        && matches!(
                            e.kind(),
                            ErrorKind::MachineNotStopped | ErrorKind::MachineNotFound
                        )) =>
            {
                Ok(Some(End::Failed(e)))
            }
            _ => Err(status.into()),
        },
    }
}

/// Starts the deletion on the node. The same ID again does not delete twice: the node answers
/// with the operation as it has it, and one that ended already (its event long past, or past
/// the node's retention and run again) ends the deletion here too.
async fn start_delete(
    client: &mut NodeClient<Channel>,
    img: &Img<'_>,
) -> anyhow::Result<Option<End>> {
    let spec = OperationSpec {
        kind: Some(operation_spec::Kind::DeleteImage(DeleteImage {
            image_id: img.id.clone(),
        })),
    };
    match client
        .start_operation(StartOperationRequest {
            id: img.delete_op(),
            spec: Some(spec),
        })
        .await
    {
        Ok(op) => Ok(delete_end(&op.into_inner())),
        Err(status) => match ErrorDetail::from_status(&status) {
            // Refused for good: a failed deletion, so that the image does not stay deleting.
            Some(e) if permanent(e.kind()) => Ok(Some(End::DeleteFailed(e))),
            _ => Err(status.into()),
        },
    }
}

async fn image_deleted(
    tx: &mut Tx<'_>,
    img: &Img<'_>,
    events: &mut Vec<Pending>,
) -> anyhow::Result<()> {
    let op = img.delete_op();
    // Only from deleting: of two towa-api, one writes and tells.
    let n = sqlx::query("UPDATE images SET state = $2, name = NULL WHERE id = $1 AND state = $3")
        .bind(&img.id)
        .bind(states::ImageState::Deleted.as_str())
        .bind(states::ImageState::Deleting.as_str())
        .execute(&mut **tx)
        .await?
        .rows_affected();
    if n > 0 {
        finish_op(tx, &op, None).await?;
        events.push(Pending::new(
            Some(&img.project),
            EventKind::ImageDeleted,
            &img.id,
            json!({"operation": op}),
        ));
    }
    Ok(())
}

async fn delete_failed(
    tx: &mut Tx<'_>,
    img: &Img<'_>,
    e: &ErrorDetail,
    events: &mut Vec<Pending>,
) -> anyhow::Result<()> {
    let op = img.delete_op();
    let n = sqlx::query(
        "UPDATE images SET state = $4, error = $1, delete_op = NULL WHERE id = $2 AND state = $5 AND delete_op = $3",
    )
    .bind(error_json(e).to_string())
    .bind(&img.id)
    .bind(&op)
    .bind(states::ImageState::Failed.as_str())
    .bind(states::ImageState::Deleting.as_str())
    .execute(&mut **tx)
    .await?
    .rows_affected();
    if n == 1 {
        finish_op(tx, &op, Some(e)).await?;
        events.push(Pending::new(
            Some(&img.project),
            EventKind::ImageDeleteFailed,
            &img.id,
            json!({"operation": op, "error": error_json(e)}),
        ));
    }
    Ok(())
}

async fn finish_op(tx: &mut Tx<'_>, op: &str, error: Option<&ErrorDetail>) -> anyhow::Result<()> {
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
    tx: &mut Tx<'_>,
    img: &Img<'_>,
    ready: &Image,
    events: &mut Vec<Pending>,
) -> anyhow::Result<()> {
    let (project, id, op) = (&img.project, &img.id, img.import_op());
    let n = sqlx::query(
        // The mark only ever goes up: what the commit knew stays, whatever the node says.
        "UPDATE images SET state = $5, digest = $1, size_bytes = $2, user_name = $3, \
         guest_written = CASE WHEN guest_written <> 0 OR $7 <> 0 THEN 1 ELSE 0 END \
         WHERE id = $4 AND state = $6",
    )
    .bind(&ready.digest)
    .bind(ready.size_bytes as i64)
    .bind(&ready.user)
    .bind(id)
    .bind(states::ImageState::Ready.as_str())
    .bind(states::ImageState::Importing.as_str())
    .bind(ready.guest_written as i64)
    .execute(&mut **tx)
    .await?
    .rows_affected();
    if n > 0 {
        finish_op(tx, &op, None).await?;
        if let Some((tag, was)) = commit_done(tx, id, &op).await? {
            move_tag(tx, project, id, &tag, was, events).await?;
        }
        events.push(Pending::new(
            Some(project),
            EventKind::ImageReady,
            id,
            json!({"digest": ready.digest, "operation": op}),
        ));
    }
    Ok(())
}

/// The tag a commit asked for, moved to its image if it still names the image it named then.
async fn move_tag(
    tx: &mut Tx<'_>,
    project: &str,
    id: &str,
    tag: &str,
    was: Option<String>,
    events: &mut Vec<Pending>,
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
    events.push(Pending::new(
        Some(project),
        EventKind::ImageTagged,
        id,
        json!({"tag": tag, "previous": before}),
    ));
    Ok(())
}

/// A commit's image is ready or failed: its machine may change again. The tag the commit asked
/// for, if any, and the image it named then (moved only to a ready image, and only if it still
/// names that one).
async fn commit_done(
    tx: &mut Tx<'_>,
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
    tx: &mut Tx<'_>,
    img: &Img<'_>,
    e: &ErrorDetail,
    events: &mut Vec<Pending>,
) -> anyhow::Result<()> {
    let (id, op) = (&img.id, img.import_op());
    let n = sqlx::query("UPDATE images SET state = $3, error = $1 WHERE id = $2 AND state = $4")
        .bind(error_json(e).to_string())
        .bind(id)
        .bind(states::ImageState::Failed.as_str())
        .bind(states::ImageState::Importing.as_str())
        .execute(&mut **tx)
        .await?
        .rows_affected();
    if n > 0 {
        finish_op(tx, &op, Some(e)).await?;
        commit_done(tx, id, &op).await?;
        events.push(Pending::new(
            Some(&img.project),
            EventKind::ImageFailed,
            id,
            json!({"error": error_json(e), "operation": op}),
        ));
    }
    Ok(())
}
