//! A machine's creation: the request read, the parent's policy for a machine's token, and the
//! steps in the transaction (the parent locked, the egress field, the placement on the node,
//! the row, the machine's own token).

use crate::api::Idem;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::Row;
use sqlx::any::AnyRow;

use super::spawn::{Parent, Spawn, check_policy, check_within, lock_parent, read_parent};
use super::{desired, idle_suspend, machine_json, restore_policy};
use crate::api::images::{claim_image, resources};
use crate::api::{AppState, Begun, Reply, check_name, field, opt_field, project};
use crate::auth::{Caller, Scope};
use crate::broker::Broker;
use crate::db::{Tx, now_ms};
use crate::egress::fields::{check_fields, check_machine_tokens, fields_from};
use crate::egress::{Fields, Network};
use crate::error::{ApiError, ApiResult, Kind};
use crate::events::{EventKind, emit};
use crate::hello::Hello;
use crate::ids::new_id;
use crate::states::{Desired, ImageState, Phase, RestorePolicy};

/// A machine's vCPUs, memory and disk bytes.
type Size = (i64, i64, i64);

/// A creation's body, read and checked: nothing looked up yet.
struct Request {
    template: String,
    name: Option<String>,
    want: Desired,
    policy: RestorePolicy,
    idle: Option<i64>,
    overrides: Option<Size>,
    egress: Option<Value>,
    spawn: Option<Spawn>,
    /// Asked for (crate::sharing): a root's only.
    shared_with: Option<Vec<String>>,
}

impl Request {
    fn read(body: &Value) -> ApiResult<Request> {
        let template = field(body, "template")?.to_owned();
        let name = opt_field(body, "name")?.map(str::to_owned);
        if let Some(n) = &name {
            check_name("name", n)?;
        }
        let want = match opt_field(body, "desired_state")? {
            None => Desired::Running,
            Some(d) => match desired(d)? {
                Desired::Deleted | Desired::Suspended => {
                    return Err(ApiError::invalid("desired_state", "running or stopped"));
                }
                d => d,
            },
        };
        let policy = restore_policy(body)?.unwrap_or(RestorePolicy::Require);
        let idle = idle_suspend(body)?.flatten();
        let overrides = body
            .get("resources")
            .map(|r| resources(Some(r), "resources"))
            .transpose()?;
        let egress = body.get("egress").filter(|v| !v.is_null()).cloned();
        let spawn = body
            .get("spawn")
            .filter(|v| !v.is_null())
            .map(Spawn::parse)
            .transpose()?;
        let shared_with = crate::sharing::asked(body)?;
        Ok(Request {
            template,
            name,
            want,
            policy,
            idle,
            overrides,
            egress,
            spawn,
            shared_with,
        })
    }
}

pub(super) async fn create(
    State(s): State<AppState>,
    caller: Caller,
    idem: Idem,
    Path(p): Path<String>,
    axum::Json(body): axum::Json<Value>,
) -> ApiResult<Reply> {
    let project = project(&s.db, &caller, &p, Scope::MachinesWrite).await?;
    let mut req = Request::read(&body)?;
    let settings = s.egress.clone();
    if req.spawn.is_some() {
        // Whoever gives a machine a policy can do all of it themself.
        caller.require(&s.db, &project, Scope::MachinesExec).await?;
    }
    let broker = s.broker.clone();
    // A machine's token: the machine that makes this one, and what it may make.
    let parent = match &caller.machine {
        None => None,
        Some(me) => Some(read_parent(&s.db, &project, me, &body, &mut req.egress).await?),
    };
    if parent.is_some() && req.shared_with.is_some() {
        return Err(ApiError::invalid(
            crate::sharing::FIELD,
            "a machine made by a machine follows its root's list: change it there",
        ));
    }
    let mut p = match idem.begin(&s.db, &caller, &body).await? {
        Begun::Replay(r) => return Ok(r),
        Begun::Fresh(p) => p,
    };
    let tx = &mut p.tx;
    let result: ApiResult<Reply> = async move {
        let mut m = prepare(tx, &caller, &project, &mut req, &body, parent).await?;
        let id = new_id("mch");
        let now = now_ms();
        // A policy comes with the machine's own token, carried by kanata (ADR 6).
        if req.spawn.is_some() {
            machine_token(
                tx,
                &caller,
                broker.as_deref(),
                &project,
                &id,
                now,
                &mut m.fields,
            )
            .await?;
        }
        if let Some(fields) = &m.fields {
            let em = crate::egress::Machine {
                node: m.node.clone(),
                project: project.clone(),
                // The egress principal (ADR 5).
                principal: caller.authority.clone(),
                shared: !m.shared_with.is_empty(),
                shared_with: crate::sharing::canonical_list(&m.shared_with),
                fields: fields.clone(),
            };
            check_egress(tx, &settings, &id, em).await?;
        }
        let row = NewMachine {
            id: &id,
            parent: m.parent.as_ref().map(|p| p.id.as_str()),
            project: &project,
            template: m.template.get("id"),
            image: &m.image,
            class: &m.class,
            size: m.size,
            node: &m.node,
            hostname: hostname(&m.hello, &id, req.name.as_deref()),
            network: m.network,
            fields: m.fields.as_ref(),
            version: m.version,
            shared_with: &m.shared_with,
            now,
        };
        insert_machine(tx, &caller, &req, &row).await?;
        let r = sqlx::query("SELECT * FROM machines WHERE id = $1")
            .bind(&id)
            .fetch_one(&mut **tx)
            .await?;
        Ok(Reply(StatusCode::CREATED, machine_json(&r)))
    }
    .await;
    p.finish(result).await
}

/// What the machine will be, all checked: its template and image, class and network, the
/// parent (locked) and its policy, the egress version and field, its size, and its node.
struct Prepared {
    template: AnyRow,
    image: String,
    class: String,
    network: Network,
    parent: Option<Parent>,
    version: Option<i64>,
    fields: Option<Fields>,
    size: Size,
    node: String,
    /// The node's Hello, read with its row locked.
    hello: Hello,
    /// Its tree's list: the parent's, or as asked for.
    shared_with: Vec<String>,
}

/// The steps in the transaction up to the machine's placement.
async fn prepare(
    tx: &mut Tx<'_>,
    caller: &Caller,
    project: &str,
    req: &mut Request,
    body: &Value,
    parent: Option<Parent>,
) -> ApiResult<Prepared> {
    let (t, image_id) = template(tx, project, &req.template).await?;
    let class: String = t.get("runtime_class");
    let network = Network::parse(&t.get::<String, _>("network"))
        .ok_or_else(|| ApiError::internal("a template with an unknown network"))?;
    let egress = network == Network::Egress;
    if !egress {
        no_egress(
            &mut req.egress,
            parent.is_some() && body.get("egress").is_none(),
        )?;
    }
    let parent = match parent {
        None => None,
        Some(before) => Some(lock_parent(tx, caller, before).await?),
    };
    let shared_with = match (&parent, &req.shared_with) {
        (Some(p), _) => p.shared_with.clone(),
        (None, None) => vec![],
        (None, Some(asked)) => {
            crate::sharing::resolve(tx, project, &caller.authority, asked).await?
        }
    };
    if let Some(parent) = &parent {
        check_policy(tx, parent, &t, &class, egress, req.spawn.as_ref()).await?;
    }
    let (version, fields) = if egress {
        let (version, fields) = egress_fields(tx, project, req.egress.as_ref()).await?;
        // A child is bound by its parent's field instead (check_within): never wider.
        if parent.is_none() {
            crate::egress::allowed::check_choice(tx, caller, project, &fields, None).await?;
        }
        (Some(version), Some(fields))
    } else {
        (None, None)
    };
    let size =
        req.overrides
            .unwrap_or((t.get("vcpus"), t.get("memory_bytes"), t.get("disk_bytes")));
    if let Some(parent) = &parent {
        check_within(tx, parent, size, fields.as_ref()).await?;
    }
    let (node, hello) = place(
        tx,
        &image_id,
        &class,
        egress,
        req.idle.is_some(),
        size,
        req.want == Desired::Running,
    )
    .await?;
    Ok(Prepared {
        template: t,
        image: image_id,
        class,
        network,
        parent,
        version,
        fields,
        size,
        node,
        hello,
        shared_with,
    })
}

/// A template without network: the child's egress was only the parent's profile filled in
/// (`from_parent`), which it needs none of; asked for, it is refused.
fn no_egress(asked: &mut Option<Value>, from_parent: bool) -> ApiResult<()> {
    if asked.is_some() {
        if from_parent {
            // Only the parent's profile filled in: a child without network needs none.
            *asked = None;
        } else {
            return Err(ApiError::invalid(
                "egress",
                "the template's network is none",
            ));
        }
    }
    Ok(())
}

/// The egress version, and the machine's egress field as asked for.
async fn egress_fields(
    tx: &mut Tx<'_>,
    project: &str,
    asked: Option<&Value>,
) -> ApiResult<(i64, Fields)> {
    // The egress version before the node's row (crate::egress): the order every writer takes.
    let version = crate::egress::bump(tx).await?;
    Ok((version, fields_from(tx, project, asked).await?))
}

/// The template, and the image the machine is made from.
async fn template(
    tx: &mut Tx<'_>,
    project: &str,
    template_ref: &str,
) -> ApiResult<(AnyRow, String)> {
    let t = sqlx::query("SELECT * FROM templates WHERE project = $1 AND (id = $2 OR name = $2)")
        .bind(project)
        .bind(template_ref)
        .fetch_optional(&mut **tx)
        .await?
        .ok_or_else(|| ApiError::invalid("template", "no such template in this project"))?;
    // A template that follows a tag takes the image the tag names now; the machine keeps it
    // whatever the tag names later (ADR 4).
    let image_id: String = match t.get::<Option<String>, _>("image_tag") {
        None => t.get("image"),
        Some(tag) => sqlx::query("SELECT image FROM image_tags WHERE project = $1 AND tag = $2")
            .bind(project)
            .bind(&tag)
            .fetch_optional(&mut **tx)
            .await?
            .ok_or_else(|| {
                ApiError::new(
                    StatusCode::CONFLICT,
                    Kind::ImageNotFound,
                    format!("the template's tag {tag} names no image"),
                )
            })?
            .get(0),
    };
    Ok((t, image_id))
}

/// The image claimed and the machine placed on its node: the node's row locked, and the node
/// still offering the class (its egress, suspension) and room for the machine. The node's ID
/// and Hello.
async fn place(
    tx: &mut Tx<'_>,
    image_id: &str,
    class: &str,
    egress: bool,
    idle: bool,
    size: Size,
    runs: bool,
) -> ApiResult<(String, Hello)> {
    let image =
        sqlx::query("SELECT state, node, size_bytes, guest_written FROM images WHERE id = $1")
            .bind(image_id)
            .fetch_one(&mut **tx)
            .await?;
    if !claim_image(tx, image_id, &[ImageState::Ready]).await? {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            Kind::ImageNotFound,
            "the template's image is not ready",
        ));
    }
    if size.2 < image.get::<i64, _>("size_bytes") {
        return Err(ApiError::invalid(
            "resources.disk_bytes",
            "smaller than the image",
        ));
    }
    let node: String = image.get("node");
    // The node's row first: two machines made at once on one node wait
    // for each other here, and the second counts the first.
    sqlx::query("UPDATE nodes SET hello = hello WHERE id = $1")
        .bind(&node)
        .execute(&mut **tx)
        .await?;
    let row = sqlx::query("SELECT hello, storage FROM nodes WHERE id = $1")
        .bind(&node)
        .fetch_one(&mut **tx)
        .await?;
    let hello = Hello::parse(row.get::<Option<String>, _>(0).as_deref());
    if !crate::control::storage_accepting(&hello, row.get::<Option<String>, _>(1).as_deref()) {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            Kind::NoCapacity,
            "the node's storage is almost full",
        ));
    }
    if !hello.has_class(class) {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            Kind::Unsupported,
            format!("the node no longer offers {class}"),
        ));
    }
    if egress && !hello.has_egress(class) {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            Kind::Unsupported,
            format!("the node no longer has egress for {class}"),
        ));
    }
    crate::api::commits::check_guest_written(
        &hello,
        class,
        image.get::<i64, _>("guest_written") != 0,
        "template",
    )?;
    if idle && !hello.suspends(class) {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            Kind::Unsupported,
            format!("{class} cannot suspend"),
        )
        .with("field", "idle_suspend_secs"));
    }
    room(tx, &node, &hello, size, runs).await?;
    Ok((node, hello))
}

/// Fails unless the node has room for a machine of `size`, made to run or not (`runs`), beside
/// those it has. vCPUs and memory count for the machines that run or are to: a stopped or
/// suspended one holds none, and waits on the node for room to run again
/// (docs/design/capacity.md). Disks and machine slots count for every machine not yet forgotten.
async fn room(
    tx: &mut Tx<'_>,
    node: &str,
    hello: &Hello,
    (vcpus, memory, disk): Size,
    runs: bool,
) -> ApiResult<()> {
    let used = sqlx::query(
        // CAST: PostgreSQL's SUM is NUMERIC, which Any cannot read.
        "SELECT COUNT(*), \
         CAST(COALESCE(SUM(CASE WHEN desired = $2 OR phase = $3 THEN vcpus ELSE 0 END), 0) AS BIGINT), \
         CAST(COALESCE(SUM(CASE WHEN desired = $2 OR phase = $3 THEN memory_bytes ELSE 0 END), 0) AS BIGINT), \
         CAST(COALESCE(SUM(disk_bytes), 0) AS BIGINT) FROM machines WHERE node = $1 AND forgotten = 0",
    )
    .bind(node)
    .bind(Desired::Running.as_str())
    .bind(Phase::Running.as_str())
    .fetch_one(&mut **tx)
    .await?;
    let cap = &hello.value()["capacity"];
    let over = |used: i64, add: i64, key: &str| {
        used.checked_add(add)
            .is_none_or(|n| n > cap[key].as_i64().unwrap_or(0))
    };
    // One made stopped must fit the node by itself: it could never run otherwise.
    let running = |i: usize| if runs { used.get::<i64, _>(i) } else { 0 };
    if over(used.get(0), 1, "machines")
        || over(running(1), vcpus, "vcpus")
        || over(running(2), memory, "memory_bytes")
        || over(used.get(3), disk, "disk_bytes")
    {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            Kind::NoCapacity,
            "the node has no room for this machine",
        ));
    }
    Ok(())
}

/// The machine's own token, made now and held by towa-broker as a Credential bound to the
/// slot kanata puts it in (ADR 6).
async fn machine_token(
    tx: &mut Tx<'_>,
    caller: &Caller,
    broker: Option<&Broker>,
    project: &str,
    id: &str,
    now: i64,
    fields: &mut Option<Fields>,
) -> ApiResult<()> {
    let (Some(b), Some(f)) = (broker, fields.as_mut()) else {
        return Err(ApiError::invalid(
            "spawn",
            "a machine that makes machines needs egress (its token goes through kanata)",
        ));
    };
    let Some(slot) = &b.machine_token_slot else {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            Kind::Unsupported,
            "towa-broker has no machine_token_slot: no machine gets a token",
        ));
    };
    let token = crate::auth::issue_machine_token(tx, caller, project, id).await?;
    let cid = new_id("crd");
    sqlx::query(
        "INSERT INTO credentials (id, owner, project, description, source, ref, slot, revoked, created_ms, machine) \
         VALUES ($1, $2, NULL, $3, $4, $1, $5, 0, $6, $7)",
    )
    .bind(&cid)
    .bind(&caller.authority)
    .bind(format!("the token of machine {id}"))
    .bind(&b.source)
    .bind(slot)
    .bind(now)
    .bind(id)
    .execute(&mut **tx)
    .await?;
    let plain = serde_json::to_vec(&std::collections::BTreeMap::from([(
        crate::broker::VALUE_FIELD,
        &token.token,
    )]))
    .map_err(ApiError::internal)?;
    sqlx::query(
        "INSERT INTO credential_values (credential, sealed, created_ms) VALUES ($1, $2, $3)",
    )
    .bind(&cid)
    .bind(b.vault.seal(&cid, &plain))
    .bind(now)
    .execute(&mut **tx)
    .await?;
    if f.credentials.insert(slot.clone(), cid).is_some() {
        return Err(ApiError::invalid(
            "egress.credentials",
            format!("{slot} carries the machine's own token"),
        ));
    }
    Ok(())
}

/// The machine's egress field against the binding rules and kanata's validation, with the
/// machine added.
async fn check_egress(
    tx: &mut Tx<'_>,
    settings: &crate::egress::Settings,
    id: &str,
    m: crate::egress::Machine,
) -> ApiResult<()> {
    let old = crate::egress::World::load(tx).await?;
    let mut new = old.clone();
    new.machines.insert(id.to_owned(), m);
    check_fields(&new, &new.machines[id])?;
    check_machine_tokens(&new, id, &new.machines[id].fields)?;
    crate::egress::validate(&old, &new, settings, false).await?;
    Ok(())
}

/// The machine's row, as everything before found it, with its parent and policy, if any.
struct NewMachine<'a> {
    id: &'a str,
    parent: Option<&'a str>,
    project: &'a str,
    template: String,
    image: &'a str,
    class: &'a str,
    size: Size,
    node: &'a str,
    hostname: Option<String>,
    network: Network,
    fields: Option<&'a Fields>,
    /// The egress version, with egress.
    version: Option<i64>,
    shared_with: &'a [String],
    now: i64,
}

/// The machine's hostname, made from its name (else its id), if its node takes one. Never on
/// a node without capability machine.hostname: it would drop the field from the declaration it
/// keeps, and once upgraded find the same generation declared otherwise.
fn hostname(hello: &Hello, id: &str, name: Option<&str>) -> Option<String> {
    hello
        .has_cap(towa_node_proto::capability::MACHINE_HOSTNAME)
        .then(|| towa_node_proto::hostname_from(name.unwrap_or(id)))
}

/// Inserts the machine's row, records it with its parent and policy, and writes its event.
async fn insert_machine(
    tx: &mut Tx<'_>,
    caller: &Caller,
    req: &Request,
    m: &NewMachine<'_>,
) -> ApiResult<()> {
    let (vcpus, memory, disk) = m.size;
    let r = sqlx::query(
        "INSERT INTO machines (id, project, name, template, image, runtime_class, vcpus, memory_bytes, disk_bytes, \
         node, desired, generation, egress_principal, phase, observed_generation, error, declaration_error, \
         rejected_generation, forgotten, created_ms, updated_ms, network, egress, restore_policy, idle_suspend_ms, active_ms, \
         shared_with, hostname, parent, spawn) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, 1, $12, $16, 0, NULL, NULL, 0, 0, $13, $13, $14, $15, $17, $18, $13, $19, \
         $20, $21, $22)",
    )
    .bind(m.id)
    .bind(m.project)
    .bind(req.name.as_deref())
    .bind(&m.template)
    .bind(m.image)
    .bind(m.class)
    .bind(vcpus)
    .bind(memory)
    .bind(disk)
    .bind(m.node)
    .bind(req.want.as_str())
    // Recorded now, used from stage 1e (ADR 5).
    .bind(&caller.authority)
    .bind(m.now)
    .bind(m.network.as_str())
    .bind(m.fields.map(|f| serde_json::to_string(f).expect("JSON")))
    .bind(Phase::Pending.as_str())
    .bind(req.policy.as_str())
    .bind(req.idle)
    .bind(crate::sharing::to_text(m.shared_with))
    .bind(m.hostname.as_deref())
    .bind(m.parent)
    .bind(
        req.spawn
            .as_ref()
            .map(|s| serde_json::to_string(s).expect("JSON")),
    )
    .execute(&mut **tx)
    .await;
    r.map_err(|e| crate::api::unique(e, "a machine in this project has this name"))?;
    emit(
        tx,
        Some(m.project),
        EventKind::MachineCreated,
        m.id,
        json!({"desired_state": req.want, "generation": 1, "network": m.network, "egress": m.fields,
               "egress_version": m.version, "restore_policy": req.policy, "idle_suspend_ms": req.idle,
               "parent": m.parent, "spawn": req.spawn, "shared_with": m.shared_with}),
        &caller.actor(),
    )
    .await?;
    Ok(())
}
