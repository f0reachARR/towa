//! Images, templates and operations.

use axum::Router;
use axum::extract::{OriginalUri, Path, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::routing::{get, post};
use serde_json::{Value, json};
use sqlx::Row;

use super::{AppState, Begun, Reply, check_name, field, idempotent, opt_field, project};
use crate::auth::{Caller, Scope};
use crate::db::{Tx, now_ms};
use crate::egress::Network;
use crate::error::{ApiError, ApiResult, Kind};
use crate::events::{EventKind, emit};
use crate::ids::new_id;
use crate::states::{ImageState, OperationKind, OperationState};
use towa_node_proto::capability;

const MIB: i64 = 1024 * 1024;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/v1/projects/{project}/images",
            post(import).get(list_images),
        )
        .route("/v1/images/{id}", get(show_image).delete(delete_image))
        .route(
            "/v1/projects/{project}/templates",
            post(create_template).get(list_templates),
        )
        .route(
            "/v1/templates/{id}",
            get(show_template).delete(delete_template),
        )
        .route("/v1/projects/{project}/operations", get(list_operations))
        .route("/v1/operations/{id}", get(show_operation))
}

pub(crate) fn image_json(r: &sqlx::any::AnyRow) -> Value {
    json!({
        "id": r.get::<String, _>("id"),
        "project": r.get::<String, _>("project"),
        "name": r.get::<Option<String>, _>("name"),
        "reference": r.get::<String, _>("reference"),
        "state": r.get::<String, _>("state"),
        "digest": r.get::<String, _>("digest"),
        "size_bytes": r.get::<i64, _>("size_bytes"),
        // The default user of exec: the one the import or the commit named (user_override),
        // else the image config's or the parent's. Empty: root.
        "user": r.get::<String, _>("user_name"),
        "user_override": r.get::<Option<String>, _>("user_override"),
        "error": r.get::<Option<String>, _>("error").and_then(|e| serde_json::from_str::<Value>(&e).ok()),
        "node": r.get::<String, _>("node"),
        "created_ms": r.get::<i64, _>("created_ms"),
        // Where it came from (ADR 4): the image and machine a commit was made from, and who.
        "parent": r.get::<Option<String>, _>("parent"),
        "source_machine": r.get::<Option<String>, _>("source_machine"),
        "created_by": r.get::<String, _>("created_by"),
        // A guest wrote its disk's blocks: only classes that report disk.guest_blocks take it.
        "guest_written": r.get::<i64, _>("guest_written") != 0,
    })
}

pub(crate) fn template_json(r: &sqlx::any::AnyRow) -> Value {
    json!({
        "id": r.get::<String, _>("id"),
        "project": r.get::<String, _>("project"),
        "name": r.get::<String, _>("name"),
        "image": r.get::<String, _>("image"),
        // Followed: each machine made from the template takes the image the tag names then.
        "image_tag": r.get::<Option<String>, _>("image_tag"),
        "runtime_class": r.get::<String, _>("runtime_class"),
        "network": r.get::<String, _>("network"),
        "resources": {
            "vcpus": r.get::<i64, _>("vcpus"),
            "memory_bytes": r.get::<i64, _>("memory_bytes"),
            "disk_bytes": r.get::<i64, _>("disk_bytes"),
        },
        "created_ms": r.get::<i64, _>("created_ms"),
    })
}

pub(crate) fn operation_json(r: &sqlx::any::AnyRow) -> Value {
    json!({
        "id": r.get::<String, _>("id"),
        "project": r.get::<String, _>("project"),
        "kind": r.get::<String, _>("kind"),
        "subject": r.get::<String, _>("subject"),
        "args": serde_json::from_str::<Value>(&r.get::<String, _>("args")).unwrap_or(Value::Null),
        "state": r.get::<String, _>("state"),
        "error": r.get::<Option<String>, _>("error").and_then(|e| serde_json::from_str::<Value>(&e).ok()),
        "created_ms": r.get::<i64, _>("created_ms"),
        "finished_ms": r.get::<Option<i64>, _>("finished_ms"),
    })
}

/// The registry host an OCI reference names, read by the parser towa-node
/// fetches with (`towa_node_proto::reference`), so that what is checked is
/// what is fetched. Hosts compare without case; Docker Hub is `docker.io`.
/// None: towa-node would refuse the reference too.
pub fn registry_of(reference: &str) -> Option<String> {
    let r = towa_node_proto::reference::Reference::parse(reference)?;
    let host = r.registry.to_ascii_lowercase();
    Some(if host == "registry-1.docker.io" {
        "docker.io".into()
    } else {
        host
    })
}

/// The `user` of an import or a commit: the image's default user in place of the config's or
/// the parent's, checked as the node checks it. None when not given.
pub(crate) fn user_field(body: &Value) -> ApiResult<Option<String>> {
    let Some(u) = opt_field(body, "user")? else {
        return Ok(None);
    };
    if !towa_node_proto::user_spec_ok(u) {
        return Err(ApiError::invalid(
            "user",
            format!(
                "name, uid, name:group or uid:gid, of letters, digits, _, . and -, not starting with -, at most {} characters",
                towa_node_proto::USER_SPEC_MAX
            ),
        ));
    }
    Ok(Some(u.to_owned()))
}

/// Refuses a user for an image on a node that would ignore it (its images would run as the
/// config's or the parent's user instead).
pub(crate) fn user_supported(hello: &Value, user: Option<&str>) -> ApiResult<()> {
    let has = hello["capabilities"]
        .as_array()
        .is_some_and(|a| a.iter().any(|c| c == capability::IMAGE_USER));
    if user.is_none() || has {
        return Ok(());
    }
    Err(ApiError::conflict(
        Kind::Unsupported,
        "the node cannot give an image a user: import or commit without one, or upgrade towa-node",
    )
    .with("field", "user"))
}

/// The node new things go to. Stage 1c has one node; placement is stage 4.
pub(crate) async fn pick_node(tx: &mut Tx<'_>) -> ApiResult<(String, Value)> {
    let r = sqlx::query(
        "SELECT id, hello FROM nodes WHERE hello IS NOT NULL ORDER BY created_ms LIMIT 1",
    )
    .fetch_optional(&mut **tx)
    .await?
    .ok_or_else(|| ApiError::precondition("no node has reported yet"))?;
    let hello = serde_json::from_str(&r.get::<String, _>("hello")).unwrap_or(Value::Null);
    Ok((r.get("id"), hello))
}

pub(crate) async fn new_operation(
    tx: &mut Tx<'_>,
    project: &str,
    kind: OperationKind,
    subject: &str,
    args: &Value,
) -> ApiResult<String> {
    let id = new_id("op");
    sqlx::query(
        "INSERT INTO operations (id, project, kind, subject, args, state, error, created_ms, finished_ms) \
         VALUES ($1, $2, $3, $4, $5, $7, NULL, $6, NULL)",
    )
    .bind(&id)
    .bind(project)
    .bind(kind.as_str())
    .bind(subject)
    .bind(args.to_string())
    .bind(now_ms())
    .bind(OperationState::Pending.as_str())
    .execute(&mut **tx)
    .await?;
    Ok(id)
}

async fn import(
    State(s): State<AppState>,
    caller: Caller,
    headers: HeaderMap,
    method: Method,
    OriginalUri(uri): OriginalUri,
    Path(p): Path<String>,
    axum::Json(body): axum::Json<Value>,
) -> ApiResult<Reply> {
    let project = project(&s.db, &caller, &p, Scope::ImagesWrite).await?;
    let reference = field(&body, "reference")?.trim().to_owned();
    if reference.is_empty() || reference.len() > 500 || reference.chars().any(char::is_whitespace) {
        return Err(ApiError::invalid(
            "reference",
            "an OCI reference, such as docker.io/library/ubuntu:24.04",
        ));
    }
    let name = opt_field(&body, "name")?.map(str::to_owned);
    if let Some(n) = &name {
        check_name("name", n)?;
    }
    let user = user_field(&body)?;
    let mut p = match idempotent(&s.db, &caller, &headers, &method, uri.path(), &body).await? {
        Begun::Replay(r) => return Ok(r),
        Begun::Fresh(p) => p,
    };
    let tx = &mut p.tx;
    let result: ApiResult<Reply> = async move {
        // The node fetches from where the reference says: only from
        // registries an operator allowed (docs/design/api.md).
        let host = registry_of(&reference)
            .ok_or_else(|| ApiError::invalid("reference", "not an image reference"))?;
        let allowed = sqlx::query("SELECT host FROM registries WHERE host = $1")
            .bind(&host)
            .fetch_optional(&mut **tx)
            .await?
            .is_some();
        if !allowed {
            return Err(ApiError::denied(format!("images may not come from {host}: the registry is not allowed"))
                .with("registry", host));
        }
        let (node, hello) = pick_node(tx).await?;
        user_supported(&hello, user.as_deref())?;
        let id = new_id("img");
        let op = new_operation(tx, &project, OperationKind::ImportImage, &id, &json!({"reference": reference, "user": user})).await?;
        let r = sqlx::query(
            "INSERT INTO images (id, project, name, reference, node, state, digest, size_bytes, user_name, error, \
             import_op, delete_op, created_ms, user_override) \
             VALUES ($1, $2, $3, $4, $5, $8, '', 0, $9, NULL, $6, NULL, $7, $10)",
        )
        .bind(&id)
        .bind(&project)
        .bind(name.as_deref())
        .bind(&reference)
        .bind(&node)
        .bind(&op)
        .bind(now_ms())
        .bind(ImageState::Importing.as_str())
        .bind(user.clone().unwrap_or_default())
        .bind(user.as_deref())
        .execute(&mut **tx)
        .await;
        if let Err(e) = r {
            if crate::db::is_unique_violation(&e) {
                return Err(ApiError::conflict(Kind::AlreadyExists, "an image in this project has this name"));
            }
            return Err(e.into());
        }
        emit(tx, Some(&project), EventKind::ImageImporting, &id, json!({"reference": reference, "operation": op}), &caller.actor()).await?;
        let image = sqlx::query("SELECT * FROM images WHERE id = $1").bind(&id).fetch_one(&mut **tx).await?;
        let operation = sqlx::query("SELECT * FROM operations WHERE id = $1").bind(&op).fetch_one(&mut **tx).await?;
        Ok(Reply(StatusCode::ACCEPTED, json!({"image": image_json(&image), "operation": operation_json(&operation)})))
    }
    .await;
    p.finish(result).await
}

async fn list_images(
    State(s): State<AppState>,
    caller: Caller,
    Path(p): Path<String>,
) -> ApiResult<axum::Json<Value>> {
    let project = project(&s.db, &caller, &p, Scope::MachinesRead).await?;
    let rows = sqlx::query("SELECT * FROM images WHERE project = $1 ORDER BY created_ms")
        .bind(&project)
        .fetch_all(&s.db.pool)
        .await?;
    Ok(axum::Json(
        json!({"images": rows.iter().map(image_json).collect::<Vec<_>>()}),
    ))
}

/// A row of a project-owned table by ID, if the caller may use it with
/// `scope`; NOT_FOUND otherwise.
/// The tables of resources that belong to a project.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Table {
    Images,
    Templates,
    Machines,
    Operations,
}

impl Table {
    fn select(self) -> &'static str {
        match self {
            Table::Images => "SELECT * FROM images WHERE id = $1",
            Table::Templates => "SELECT * FROM templates WHERE id = $1",
            Table::Machines => "SELECT * FROM machines WHERE id = $1",
            Table::Operations => "SELECT * FROM operations WHERE id = $1",
        }
    }

    fn noun(self) -> &'static str {
        match self {
            Table::Images => "image",
            Table::Templates => "template",
            Table::Machines => "machine",
            Table::Operations => "operation",
        }
    }
}

/// A row of a project's resource, NOT_FOUND unless the caller may use its project with
/// `scope`. A machine, to operate (any scope but reading and grants), also NOT_FOUND unless
/// its list lets the caller in (docs/design/sharing.md).
pub(crate) async fn owned(
    s: &AppState,
    caller: &Caller,
    table: Table,
    id: &str,
    scope: Scope,
) -> ApiResult<sqlx::any::AnyRow> {
    let r = reach(s, caller, table, id, scope).await?;
    let unlisted = matches!(table, Table::Machines)
        && !matches!(scope, Scope::MachinesRead | Scope::EgressGrant)
        && !crate::sharing::operates_row(caller, &r);
    if unlisted {
        return Err(not_listed(s, caller, &r).await);
    }
    Ok(r)
}

/// The refusal of a caller a machine's list leaves out: 403 to one who may read the machine
/// (they know it is there), 404 to anyone else (docs/design/sharing.md).
async fn not_listed(s: &AppState, caller: &Caller, r: &sqlx::any::AnyRow) -> ApiError {
    let project: String = r.get("project");
    if caller
        .require(&s.db, &project, Scope::MachinesRead)
        .await
        .is_ok()
    {
        ApiError::denied("the machine is not shared with the caller (shared_with)")
    } else {
        ApiError::not_found(Table::Machines.noun())
    }
}

/// A machine to delete: as to operate, or by an admin of its project whether its list lets
/// them in or not (to clean up: deleting it reaches no Credential).
pub(crate) async fn deletable(
    s: &AppState,
    caller: &Caller,
    id: &str,
) -> ApiResult<sqlx::any::AnyRow> {
    let r = reach(s, caller, Table::Machines, id, Scope::MachinesWrite).await?;
    let admin = || caller.require(&s.db, r.get::<&str, _>("project"), Scope::ProjectsAdmin);
    if !crate::sharing::operates_row(caller, &r) && admin().await.is_err() {
        return Err(not_listed(s, caller, &r).await);
    }
    Ok(r)
}

/// `owned` without the machine's list.
async fn reach(
    s: &AppState,
    caller: &Caller,
    table: Table,
    id: &str,
    scope: Scope,
) -> ApiResult<sqlx::any::AnyRow> {
    let what = table.noun();
    let r = sqlx::query(table.select())
        .bind(id)
        .fetch_optional(&s.db.pool)
        .await?
        .ok_or_else(|| ApiError::not_found(what))?;
    let project: String = r.get("project");
    caller.require(&s.db, &project, scope).await.map_err(|e| {
        if e.kind == Kind::NotFound {
            ApiError::not_found(what)
        } else {
            e
        }
    })?;
    // A machine's token: the machines it made and theirs, and itself to read (ADR 6). Any
    // other machine is answered as one that is not there.
    if let Some(me) = &caller.machine {
        let reaches = match table {
            Table::Machines => {
                (id == me && scope == Scope::MachinesRead)
                    || super::machines::descends(&s.db, me, id).await?
            }
            _ => scope == Scope::MachinesRead,
        };
        if !reaches {
            return Err(ApiError::not_found(what));
        }
    }
    Ok(r)
}

async fn show_image(
    State(s): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
) -> ApiResult<axum::Json<Value>> {
    let r = owned(&s, &caller, Table::Images, &id, Scope::MachinesRead).await?;
    Ok(axum::Json(image_json(&r)))
}

async fn delete_image(
    State(s): State<AppState>,
    caller: Caller,
    headers: HeaderMap,
    method: Method,
    OriginalUri(uri): OriginalUri,
    Path(id): Path<String>,
) -> ApiResult<Reply> {
    let r = owned(&s, &caller, Table::Images, &id, Scope::ImagesWrite).await?;
    let project: String = r.get("project");
    let mut p =
        match idempotent(&s.db, &caller, &headers, &method, uri.path(), &Value::Null).await? {
            Begun::Replay(r) => return Ok(r),
            Begun::Fresh(p) => p,
        };
    let tx = &mut p.tx;
    let result: ApiResult<Reply> = async move {
        // The row first: a machine or template made at the same time takes
        // it too (see `claim_image`), so one of the two waits for the other
        // and sees what it did.
        let taken = sqlx::query("UPDATE images SET state = $2 WHERE id = $1 AND state IN ($3, $4)")
            .bind(&id)
            .bind(ImageState::Deleting.as_str())
            .bind(ImageState::Ready.as_str())
            .bind(ImageState::Failed.as_str())
            .execute(&mut **tx)
            .await?
            .rows_affected();
        if taken == 0 {
            let state: String = sqlx::query("SELECT state FROM images WHERE id = $1")
                .bind(&id)
                .fetch_one(&mut **tx)
                .await?
                .get(0);
            return Err(ApiError::precondition(format!("the image is {state}")));
        }
        let used: i64 = sqlx::query(
            "SELECT (SELECT COUNT(*) FROM templates WHERE image = $1 AND image_tag IS NULL) + \
             (SELECT COUNT(*) FROM machines WHERE image = $1 AND forgotten = 0) + \
             (SELECT COUNT(*) FROM image_tags WHERE image = $1)",
        )
        .bind(&id)
        .fetch_one(&mut **tx)
        .await?
        .get(0);
        if used > 0 {
            // Rolled back with the transaction: the image stays as it was.
            return Err(ApiError::precondition(
                "templates, machines or tags use this image",
            ));
        }
        let op = new_operation(tx, &project, OperationKind::DeleteImage, &id, &json!({})).await?;
        sqlx::query("UPDATE images SET delete_op = $1 WHERE id = $2")
            .bind(&op)
            .bind(&id)
            .execute(&mut **tx)
            .await?;
        emit(
            tx,
            Some(&project),
            EventKind::ImageDeleting,
            &id,
            json!({"operation": op}),
            &caller.actor(),
        )
        .await?;
        let operation = sqlx::query("SELECT * FROM operations WHERE id = $1")
            .bind(&op)
            .fetch_one(&mut **tx)
            .await?;
        Ok(Reply(
            StatusCode::ACCEPTED,
            json!({"operation": operation_json(&operation)}),
        ))
    }
    .await;
    p.finish(result).await
}

/// Resources from JSON, checked against what nodes take.
const MAX_MEMORY: i64 = 1 << 40;
const MAX_DISK: i64 = 64 << 40;

pub(crate) fn resources(v: Option<&Value>, field: &str) -> ApiResult<(i64, i64, i64)> {
    let v = v.ok_or_else(|| ApiError::invalid(field, format!("{field} is required")))?;
    let get = |k: &str| {
        v.get(k).and_then(Value::as_i64).ok_or_else(|| {
            ApiError::invalid(&format!("{field}.{k}"), format!("{field}.{k} is required"))
        })
    };
    let (vcpus, memory, disk) = (get("vcpus")?, get("memory_bytes")?, get("disk_bytes")?);
    if !(1..=64).contains(&vcpus) {
        return Err(ApiError::invalid(&format!("{field}.vcpus"), "1 to 64"));
    }
    // Bounded, so that sums over a node's machines stay far from overflow.
    if !(128 * MIB..=MAX_MEMORY).contains(&memory) || memory % MIB != 0 {
        return Err(ApiError::invalid(
            &format!("{field}.memory_bytes"),
            "128 MiB to 1 TiB, in whole MiB",
        ));
    }
    if !(MIB..=MAX_DISK).contains(&disk) || disk % MIB != 0 {
        return Err(ApiError::invalid(
            &format!("{field}.disk_bytes"),
            "1 MiB to 64 TiB, in whole MiB",
        ));
    }
    Ok((vcpus, memory, disk))
}

/// Takes the image's row for a new template or machine, if its state is
/// one of `states`: an image deletion at the same time takes the row first
/// or waits for this one (`delete_image`), never both passing.
pub(crate) async fn claim_image(
    tx: &mut Tx<'_>,
    id: &str,
    states: &[ImageState],
) -> ApiResult<bool> {
    let marks: Vec<String> = (0..states.len()).map(|i| format!("${}", i + 2)).collect();
    let sql = format!(
        "UPDATE images SET state = state WHERE id = $1 AND state IN ({})",
        marks.join(", ")
    );
    let mut q = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(id);
    for st in states {
        q = q.bind(st.as_str());
    }
    Ok(q.execute(&mut **tx).await?.rows_affected() == 1)
}

pub(crate) fn node_has_class(hello: &Value, class: &str) -> bool {
    hello["runtime_classes"]
        .as_array()
        .is_some_and(|a| a.iter().any(|c| c["name"] == class))
}

/// A template's network; none when not given.
pub(crate) fn network(v: Option<&str>) -> ApiResult<Network> {
    match v {
        None => Ok(Network::None),
        Some(n) => {
            Network::parse(n).ok_or_else(|| ApiError::invalid("network", Network::choices()))
        }
    }
}

/// Whether the node has kanata and the class takes machines with egress.
pub(crate) fn node_has_egress(hello: &Value, class: &str) -> bool {
    hello["capabilities"]
        .as_array()
        .is_some_and(|a| a.iter().any(|c| c == capability::EGRESS))
        && hello["runtime_classes"].as_array().is_some_and(|a| {
            a.iter().any(|c| {
                c["name"] == class
                    && c["capabilities"].as_array().is_some_and(|caps| {
                        caps.iter().any(|x| x == capability::CLASS_EGRESS_MANAGED)
                    })
            })
        })
}

async fn create_template(
    State(s): State<AppState>,
    caller: Caller,
    headers: HeaderMap,
    method: Method,
    OriginalUri(uri): OriginalUri,
    Path(p): Path<String>,
    axum::Json(body): axum::Json<Value>,
) -> ApiResult<Reply> {
    let project = project(&s.db, &caller, &p, Scope::ImagesWrite).await?;
    let name = field(&body, "name")?.to_owned();
    check_name("name", &name)?;
    let (image_ref, follow) = match (opt_field(&body, "image")?, opt_field(&body, "image_tag")?) {
        (Some(i), None) => (i.to_owned(), false),
        (None, Some(t)) => (t.to_owned(), true),
        _ => {
            return Err(ApiError::invalid(
                "image",
                "either image (an id or a name) or image_tag",
            ));
        }
    };
    let class = field(&body, "runtime_class")?.to_owned();
    let net = network(super::opt_field(&body, "network")?)?;
    let (vcpus, memory, disk) = resources(body.get("resources"), "resources")?;
    let mut p = match idempotent(&s.db, &caller, &headers, &method, uri.path(), &body).await? {
        Begun::Replay(r) => return Ok(r),
        Begun::Fresh(p) => p,
    };
    let tx = &mut p.tx;
    let result: ApiResult<Reply> = async move {
        let image = if follow {
            sqlx::query(
                "SELECT i.id, i.node, i.state, i.size_bytes, i.guest_written FROM image_tags t \
                 JOIN images i ON i.id = t.image WHERE t.project = $1 AND t.tag = $2",
            )
            .bind(&project)
            .bind(&image_ref)
            .fetch_optional(&mut **tx)
            .await?
            .ok_or_else(|| ApiError::invalid("image_tag", "no such tag in this project"))?
        } else {
            sqlx::query("SELECT id, node, state, size_bytes, guest_written FROM images WHERE project = $1 AND (id = $2 OR name = $2)")
                .bind(&project)
                .bind(&image_ref)
                .fetch_optional(&mut **tx)
                .await?
                .ok_or_else(|| ApiError::invalid("image", "no such image in this project"))?
        };
        if !claim_image(tx, &image.get::<String, _>("id"), &[ImageState::Ready, ImageState::Importing, ImageState::Failed]).await? {
            return Err(ApiError::invalid("image", "the image is being deleted or gone"));
        }
        let node: String = image.get("node");
        let hello: Option<String> = sqlx::query("SELECT hello FROM nodes WHERE id = $1")
            .bind(&node)
            .fetch_one(&mut **tx)
            .await?
            .get(0);
        let hello: Value = hello.and_then(|h| serde_json::from_str(&h).ok()).unwrap_or(Value::Null);
        if !node_has_class(&hello, &class) {
            return Err(ApiError::new(StatusCode::BAD_REQUEST, Kind::Unsupported, format!("no runtime class {class} on the image's node"))
                .with("field", "runtime_class"));
        }
        if net == Network::Egress && !node_has_egress(&hello, &class) {
            return Err(ApiError::new(StatusCode::BAD_REQUEST, Kind::Unsupported, format!("the image's node has no egress for {class}"))
                .with("field", "network"));
        }
        super::commits::check_guest_written(&hello, &class, image.get::<i64, _>("guest_written") != 0, "runtime_class")?;
        let id = new_id("tpl");
        let image_id: String = image.get("id");
        let r = sqlx::query(
            "INSERT INTO templates (id, project, name, image, runtime_class, vcpus, memory_bytes, disk_bytes, created_ms, network, image_tag) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
        )
        .bind(&id)
        .bind(&project)
        .bind(&name)
        .bind(&image_id)
        .bind(&class)
        .bind(vcpus)
        .bind(memory)
        .bind(disk)
        .bind(now_ms())
        .bind(net.as_str())
        .bind(follow.then_some(image_ref.as_str()))
        .execute(&mut **tx)
        .await;
        if let Err(e) = r {
            if crate::db::is_unique_violation(&e) {
                return Err(ApiError::conflict(Kind::AlreadyExists, "a template in this project has this name"));
            }
            return Err(e.into());
        }
        emit(tx, Some(&project), EventKind::TemplateCreated, &id, json!({"name": name}), &caller.actor()).await?;
        let t = sqlx::query("SELECT * FROM templates WHERE id = $1").bind(&id).fetch_one(&mut **tx).await?;
        Ok(Reply(StatusCode::CREATED, template_json(&t)))
    }
    .await;
    p.finish(result).await
}

async fn list_templates(
    State(s): State<AppState>,
    caller: Caller,
    Path(p): Path<String>,
) -> ApiResult<axum::Json<Value>> {
    let project = project(&s.db, &caller, &p, Scope::MachinesRead).await?;
    let rows = sqlx::query("SELECT * FROM templates WHERE project = $1 ORDER BY created_ms")
        .bind(&project)
        .fetch_all(&s.db.pool)
        .await?;
    Ok(axum::Json(
        json!({"templates": rows.iter().map(template_json).collect::<Vec<_>>()}),
    ))
}

async fn show_template(
    State(s): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
) -> ApiResult<axum::Json<Value>> {
    let r = owned(&s, &caller, Table::Templates, &id, Scope::MachinesRead).await?;
    Ok(axum::Json(template_json(&r)))
}

/// Machines copied what they needed at creation: a template can go while
/// they live.
async fn delete_template(
    State(s): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let r = owned(&s, &caller, Table::Templates, &id, Scope::ImagesWrite).await?;
    let project: String = r.get("project");
    let mut tx = s.db.begin().await?;
    sqlx::query("DELETE FROM templates WHERE id = $1")
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    emit(
        &mut tx,
        Some(&project),
        EventKind::TemplateDeleted,
        &id,
        json!({}),
        &caller.actor(),
    )
    .await?;
    tx.commit().await?;
    s.db.events.notify_waiters();
    Ok(StatusCode::NO_CONTENT)
}

async fn list_operations(
    State(s): State<AppState>,
    caller: Caller,
    Path(p): Path<String>,
) -> ApiResult<axum::Json<Value>> {
    let project = project(&s.db, &caller, &p, Scope::MachinesRead).await?;
    let rows = sqlx::query("SELECT * FROM operations WHERE project = $1 ORDER BY created_ms")
        .bind(&project)
        .fetch_all(&s.db.pool)
        .await?;
    Ok(axum::Json(
        json!({"operations": rows.iter().map(operation_json).collect::<Vec<_>>()}),
    ))
}

async fn show_operation(
    State(s): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
) -> ApiResult<axum::Json<Value>> {
    let r = owned(&s, &caller, Table::Operations, &id, Scope::MachinesRead).await?;
    Ok(axum::Json(operation_json(&r)))
}

#[cfg(test)]
mod tests {
    use super::registry_of;

    /// What towa-api checks and what towa-node fetches from are one host,
    /// for references meant to confuse the two.
    #[test]
    fn the_checked_registry_is_the_fetched_one() {
        let cases: &[(&str, Option<&str>)] = &[
            ("ubuntu:24.04", Some("docker.io")),
            ("library/ubuntu", Some("docker.io")),
            ("docker.io/library/ubuntu", Some("docker.io")),
            ("ghcr.io/o/r:1", Some("ghcr.io")),
            ("127.0.0.1:5077/towa/caps:test", Some("127.0.0.1:5077")),
            ("localhost/x", Some("localhost")),
            ("localhost:5000/x", Some("localhost:5000")),
            ("Registry.Example/x@sha256:00", Some("registry.example")),
            // Not a host: refused on both sides.
            ("docker://evil.example/x", None),
            ("evil.example/x@good.example/y", Some("evil.example")),
            ("good.example@evil.example/x", None),
            ("user:pw@evil.example/x", None),
            ("evil.example:/x", None),
            ("evil.example:99999999/x", None),
            ("x", Some("docker.io")),
            ("", None),
            ("a/../b", None),
            (" evil.example/x", Some("evil.example")),
            ("evil.example/x y", None),
        ];
        for (r, want) in cases {
            assert_eq!(registry_of(r).as_deref(), *want, "{r:?}");
            let fetched = towa_node_proto::reference::Reference::parse(r)
                .map(|p| p.registry.to_ascii_lowercase());
            let fetched = fetched.map(|h| {
                if h == "registry-1.docker.io" {
                    "docker.io".into()
                } else {
                    h
                }
            });
            assert_eq!(
                fetched.as_deref(),
                *want,
                "{r:?}: towa-node reads it otherwise"
            );
        }
    }
}
