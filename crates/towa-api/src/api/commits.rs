//! Commits and tags (stage 1g, ADR 4): an image from a stopped machine's disk, and names in a
//! project that can be moved from one image to another.

use axum::Router;
use axum::extract::{OriginalUri, Path, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::routing::{get, post, put};
use serde_json::{Value, json};
use sqlx::Row;

use super::access::{Table, hold_operated, owned};
use super::images::{claim_image, image_json, new_operation, operation_json};
use super::{AppState, Begun, Reply, check_name, field, idempotent, opt_field, project};
use crate::auth::{Caller, Scope};
use crate::db::{Tx, now_ms};
use crate::error::{ApiError, ApiResult, Kind};
use crate::events::{EventKind, emit};
use crate::ids::new_id;
use crate::states::{Desired, ImageState, OperationKind, Phase};
use towa_node_proto::capability;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/v1/machines/{id}/commit", post(commit))
        .route("/v1/projects/{project}/image-tags", get(list_tags))
        .route(
            "/v1/projects/{project}/image-tags/{tag}",
            put(set_tag).get(show_tag).delete(delete_tag),
        )
}

/// What `images.reference` says of a committed image.
pub(crate) fn commit_reference(machine: &str) -> String {
    format!("machine:{machine}")
}

/// Whether the node's runtime class reports `cap`.
pub(crate) fn class_has(hello: &Value, class: &str, cap: &str) -> bool {
    hello["runtime_classes"].as_array().is_some_and(|a| {
        a.iter().any(|c| {
            c["name"] == class
                && c["capabilities"]
                    .as_array()
                    .is_some_and(|caps| caps.iter().any(|x| x == cap))
        })
    })
}

/// A class whose disks the host's kernel mounts takes no image a guest wrote (the node refuses
/// it too; this says so before a template or machine is made).
pub(crate) fn check_guest_written(
    hello: &Value,
    class: &str,
    guest_written: bool,
    field: &str,
) -> ApiResult<()> {
    if guest_written && !class_has(hello, class, capability::CLASS_GUEST_BLOCKS) {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            Kind::Unsupported,
            format!(
                "the image was committed from a machine that wrote its disk's blocks itself; {class} mounts disks on the host and does not take it"
            ),
        )
        .with("field", field));
    }
    Ok(())
}

/// `POST /v1/machines/{id}/commit`: `{"name"?, "tag"?, "user"?}`. The machine must be stopped,
/// declared and observed; it then neither starts nor goes until the image is ready or failed.
/// `user` is the image's default user, in place of the parent's.
async fn commit(
    State(s): State<AppState>,
    caller: Caller,
    headers: HeaderMap,
    method: Method,
    OriginalUri(uri): OriginalUri,
    Path(id): Path<String>,
    axum::Json(body): axum::Json<Value>,
) -> ApiResult<Reply> {
    // The disk is read into an image: as much as exec in the machine, and an image made.
    owned(&s, &caller, Table::Machines, &id, Scope::MachinesExec).await?;
    let m = owned(&s, &caller, Table::Machines, &id, Scope::ImagesWrite).await?;
    let project: String = m.get("project");
    let name = opt_field(&body, "name")?.map(str::to_owned);
    if let Some(n) = &name {
        check_name("name", n)?;
    }
    let tag = opt_field(&body, "tag")?.map(str::to_owned);
    if let Some(t) = &tag {
        check_name("tag", t)?;
    }
    let user = super::images::user_field(&body)?;
    let mut p = match idempotent(&s.db, &caller, &headers, &method, uri.path(), &body).await? {
        Begun::Replay(r) => return Ok(r),
        Begun::Fresh(p) => p,
    };
    let tx = &mut p.tx;
    let result: ApiResult<Reply> = async move {
        hold_machine(tx, &id).await?;
        // The list again, with the row held: it may have changed since `owned`.
        hold_operated(tx, &caller, &id, false).await?;
        let m = source(tx, &id).await?;
        super::images::user_supported(&m.hello, user.as_deref())?;
        let image = new_id("img");
        let tag_was = tag_now(tx, &project, tag.as_deref()).await?;
        let op = new_operation(
            tx,
            &project,
            OperationKind::CommitImage,
            &image,
            &json!({"machine": id, "generation": m.generation, "tag": tag, "tag_was": tag_was, "user": user}),
        )
        .await?;
        let r = sqlx::query(
            "INSERT INTO images (id, project, name, reference, node, state, digest, size_bytes, user_name, error, \
             import_op, delete_op, created_ms, parent, source_machine, source_generation, created_by, guest_written, \
             user_override) \
             VALUES ($1, $2, $3, $4, $5, $6, '', 0, $7, NULL, $8, NULL, $9, $10, $11, $12, $13, $14, $15)",
        )
        .bind(&image)
        .bind(&project)
        .bind(name.as_deref())
        .bind(commit_reference(&id))
        .bind(&m.node)
        .bind(ImageState::Importing.as_str())
        .bind(user.as_ref().unwrap_or(&m.user_name))
        .bind(&op)
        .bind(now_ms())
        .bind(&m.parent)
        .bind(&id)
        .bind(m.generation)
        .bind(&caller.authority)
        .bind(m.guest_written as i64)
        .bind(user.as_deref())
        .execute(&mut **tx)
        .await;
        if let Err(e) = r {
            if crate::db::is_unique_violation(&e) {
                return Err(ApiError::conflict(
                    Kind::AlreadyExists,
                    "an image in this project has this name",
                ));
            }
            return Err(e.into());
        }
        emit(
            tx,
            Some(&project),
            EventKind::ImageCommitting,
            &image,
            json!({"machine": id, "generation": m.generation, "parent": m.parent, "operation": op, "tag": tag}),
            &caller.actor(),
        )
        .await?;
        let img = sqlx::query("SELECT * FROM images WHERE id = $1")
            .bind(&image)
            .fetch_one(&mut **tx)
            .await?;
        let operation = sqlx::query("SELECT * FROM operations WHERE id = $1")
            .bind(&op)
            .fetch_one(&mut **tx)
            .await?;
        Ok(Reply(
            StatusCode::ACCEPTED,
            json!({"image": image_json(&img), "operation": operation_json(&operation)}),
        ))
    }
    .await;
    p.finish(result).await
}

/// The machine held for the commit: stopped, declared and observed.
async fn hold_machine(tx: &mut Tx<'_>, id: &str) -> ApiResult<()> {
    // The machine's row, in one statement with what it must be: a change of its declared
    // state at the same time waits for this or sees `committing` (see machines::apply).
    let taken = sqlx::query(
        "UPDATE machines SET committing = committing + 1, updated_ms = $1 \
         WHERE id = $2 AND forgotten = 0 AND desired = $3 AND phase = $4 \
         AND observed_generation = generation",
    )
    .bind(now_ms())
    .bind(id)
    .bind(Desired::Stopped.as_str())
    .bind(Phase::Stopped.as_str())
    .execute(&mut **tx)
    .await?
    .rows_affected();
    if taken == 0 {
        return Err(ApiError::precondition(
            "only a stopped machine is committed: set desired_state to stopped and wait for it",
        ));
    }
    Ok(())
}

/// What the image is made from: the machine's disk, on its node.
struct Source {
    generation: i64,
    /// The machine's image.
    parent: String,
    node: String,
    user_name: String,
    guest_written: bool,
    /// The node's Hello.
    hello: Value,
}

/// The held machine's image and node, which must commit images.
async fn source(tx: &mut Tx<'_>, id: &str) -> ApiResult<Source> {
    let m = sqlx::query(
        "SELECT m.generation, m.image, m.runtime_class, m.node, n.hello, i.user_name, i.guest_written \
         FROM machines m JOIN nodes n ON n.id = m.node JOIN images i ON i.id = m.image WHERE m.id = $1",
    )
    .bind(id)
    .fetch_one(&mut **tx)
    .await?;
    let generation: i64 = m.get("generation");
    let parent: String = m.get("image");
    let class: String = m.get("runtime_class");
    let node: String = m.get("node");
    let hello: Value = m
        .get::<Option<String>, _>("hello")
        .and_then(|h| serde_json::from_str(&h).ok())
        .unwrap_or(Value::Null);
    if !hello["capabilities"]
        .as_array()
        .is_some_and(|a| a.iter().any(|c| c == capability::IMAGE_COMMIT))
    {
        return Err(ApiError::conflict(
            Kind::Unsupported,
            "the machine's node cannot commit images",
        ));
    }
    // What the node will say too, known here for a template made before it is ready.
    let guest_written = m.get::<i64, _>("guest_written") != 0
        || class_has(&hello, &class, capability::CLASS_GUEST_BLOCKS);
    Ok(Source {
        generation,
        parent,
        node,
        user_name: m.get("user_name"),
        guest_written,
        hello,
    })
}

/// What a tag names now, if a tag is asked for.
async fn tag_now(tx: &mut Tx<'_>, project: &str, tag: Option<&str>) -> ApiResult<Option<String>> {
    // What the tag names now: it moves once the image is ready only if it still does (a
    // tag moved meanwhile, by hand or by another commit, is not taken back).
    Ok(match tag {
        None => None,
        Some(t) => sqlx::query("SELECT image FROM image_tags WHERE project = $1 AND tag = $2")
            .bind(project)
            .bind(t)
            .fetch_optional(&mut **tx)
            .await?
            .map(|r| r.get(0)),
    })
}

/// Points `tag` at `image` in `project`, in the transaction; the image it named before.
pub(crate) async fn put_tag(
    tx: &mut Tx<'_>,
    project: &str,
    tag: &str,
    image: &str,
) -> ApiResult<Option<String>> {
    let before: Option<String> =
        sqlx::query("SELECT image FROM image_tags WHERE project = $1 AND tag = $2")
            .bind(project)
            .bind(tag)
            .fetch_optional(&mut **tx)
            .await?
            .map(|r| r.get(0));
    sqlx::query(
        "INSERT INTO image_tags (project, tag, image, updated_ms) VALUES ($1, $2, $3, $4) \
         ON CONFLICT (project, tag) DO UPDATE SET image = excluded.image, updated_ms = excluded.updated_ms",
    )
    .bind(project)
    .bind(tag)
    .bind(image)
    .bind(now_ms())
    .execute(&mut **tx)
    .await?;
    Ok(before)
}

fn tag_json(r: &sqlx::any::AnyRow) -> Value {
    json!({
        "project": r.get::<String, _>("project"),
        "tag": r.get::<String, _>("tag"),
        "image": r.get::<String, _>("image"),
        "updated_ms": r.get::<i64, _>("updated_ms"),
    })
}

/// `PUT /v1/projects/{project}/image-tags/{tag}`: `{"image"}` (an id or a name), READY.
async fn set_tag(
    State(s): State<AppState>,
    caller: Caller,
    headers: HeaderMap,
    method: Method,
    OriginalUri(uri): OriginalUri,
    Path((p, tag)): Path<(String, String)>,
    axum::Json(body): axum::Json<Value>,
) -> ApiResult<Reply> {
    let project = project(&s.db, &caller, &p, Scope::ImagesWrite).await?;
    check_name("tag", &tag)?;
    let image_ref = field(&body, "image")?.to_owned();
    let mut p = match idempotent(&s.db, &caller, &headers, &method, uri.path(), &body).await? {
        Begun::Replay(r) => return Ok(r),
        Begun::Fresh(p) => p,
    };
    let tx = &mut p.tx;
    let result: ApiResult<Reply> = async move {
        let image: String =
            sqlx::query("SELECT id FROM images WHERE project = $1 AND (id = $2 OR name = $2)")
                .bind(&project)
                .bind(&image_ref)
                .fetch_optional(&mut **tx)
                .await?
                .ok_or_else(|| ApiError::invalid("image", "no such image in this project"))?
                .get(0);
        // Against a deletion at the same time (see claim_image).
        if !claim_image(tx, &image, &[ImageState::Ready]).await? {
            return Err(ApiError::conflict(
                Kind::ImageNotFound,
                "only a ready image is tagged",
            ));
        }
        let before = put_tag(tx, &project, &tag, &image).await?;
        emit(
            tx,
            Some(&project),
            EventKind::ImageTagged,
            &image,
            json!({"tag": tag, "previous": before}),
            &caller.actor(),
        )
        .await?;
        let r = sqlx::query("SELECT * FROM image_tags WHERE project = $1 AND tag = $2")
            .bind(&project)
            .bind(&tag)
            .fetch_one(&mut **tx)
            .await?;
        Ok(Reply(StatusCode::OK, tag_json(&r)))
    }
    .await;
    p.finish(result).await
}

async fn show_tag(
    State(s): State<AppState>,
    caller: Caller,
    Path((p, tag)): Path<(String, String)>,
) -> ApiResult<axum::Json<Value>> {
    let project = project(&s.db, &caller, &p, Scope::MachinesRead).await?;
    let r = sqlx::query("SELECT * FROM image_tags WHERE project = $1 AND tag = $2")
        .bind(&project)
        .bind(&tag)
        .fetch_optional(&s.db.pool)
        .await?
        .ok_or_else(|| ApiError::not_found("tag"))?;
    Ok(axum::Json(tag_json(&r)))
}

async fn list_tags(
    State(s): State<AppState>,
    caller: Caller,
    Path(p): Path<String>,
) -> ApiResult<axum::Json<Value>> {
    let project = project(&s.db, &caller, &p, Scope::MachinesRead).await?;
    let rows = sqlx::query("SELECT * FROM image_tags WHERE project = $1 ORDER BY tag")
        .bind(&project)
        .fetch_all(&s.db.pool)
        .await?;
    Ok(axum::Json(
        json!({"tags": rows.iter().map(tag_json).collect::<Vec<_>>()}),
    ))
}

async fn delete_tag(
    State(s): State<AppState>,
    caller: Caller,
    Path((p, tag)): Path<(String, String)>,
) -> ApiResult<Reply> {
    let project = project(&s.db, &caller, &p, Scope::ImagesWrite).await?;
    let mut tx = s.db.begin().await?;
    let image: String = sqlx::query("SELECT image FROM image_tags WHERE project = $1 AND tag = $2")
        .bind(&project)
        .bind(&tag)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| ApiError::not_found("tag"))?
        .get(0);
    sqlx::query("DELETE FROM image_tags WHERE project = $1 AND tag = $2")
        .bind(&project)
        .bind(&tag)
        .execute(&mut *tx)
        .await?;
    emit(
        &mut tx,
        Some(&project),
        EventKind::ImageUntagged,
        &image,
        json!({"tag": tag}),
        &caller.actor(),
    )
    .await?;
    tx.commit().await?;
    s.db.events.notify_waiters();
    Ok(Reply(StatusCode::OK, json!({"tag": tag, "image": image})))
}
