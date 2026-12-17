//! The HTTP API (docs/design/api.md). Handlers write only the database;
//! the control loop alone talks to nodes.

mod access;
mod commits;
pub(crate) use commits::put_tag;
pub use egress::MAX_CREDENTIALS_PER_OWNER;
pub use webhooks::MAX_WEBHOOKS_PER_PROJECT;
mod egress;
mod events;
mod images;
mod logins;
pub(crate) mod machines;
mod nodes;
mod oauth_apps;
mod principals;
mod projects;
mod sessions;
mod source_clients;
mod webhooks;

use axum::Router;
use axum::extract::{FromRequestParts, OriginalUri};
use axum::http::request::Parts;
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::Value;
use sqlx::Row;

use crate::auth::{Caller, Scope, authenticate};
use crate::db::{Db, Tx, now_ms};
use crate::error::{ApiError, ApiResult, Kind};
use crate::ids::sha256_hex;

#[derive(Clone)]
pub struct AppState {
    pub db: Db,
    /// Event streams open now.
    pub streams: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    /// Signs data plane tokens; without it, no machine can be connected to.
    pub signing_key: Option<std::sync::Arc<ed25519_dalek::SigningKey>>,
    /// What egress validation needs of the nodes' kanata.
    pub egress: std::sync::Arc<crate::egress::Settings>,
    /// Where Credentials with a value keep it; without it, none can be made.
    pub broker: Option<std::sync::Arc<crate::broker::Broker>>,
    /// The operator's webhook settings (where they may go).
    pub webhooks: std::sync::Arc<crate::webhooks::Settings>,
    /// The operator's login settings (whether OAuth Apps' endpoints may be http).
    pub logins: std::sync::Arc<crate::logins::Settings>,
    /// The longest a grant may last, in seconds (the operator's); None: no bound, and a grant
    /// may have no expiry.
    pub max_grant_secs: Option<u64>,
}

impl AppState {
    pub fn new(db: Db) -> Self {
        AppState {
            db,
            streams: Default::default(),
            signing_key: None,
            egress: Default::default(),
            broker: None,
            webhooks: Default::default(),
            logins: Default::default(),
            max_grant_secs: None,
        }
    }

    pub fn with_max_grant_secs(mut self, max: Option<u64>) -> Self {
        self.max_grant_secs = max;
        self
    }

    pub fn with_logins(mut self, settings: crate::logins::Settings) -> Self {
        self.logins = std::sync::Arc::new(settings.bounded());
        self
    }

    pub fn with_broker(mut self, broker: crate::broker::Broker) -> Self {
        self.broker = Some(std::sync::Arc::new(broker));
        self
    }

    pub fn with_webhooks(mut self, settings: crate::webhooks::Settings) -> Self {
        self.webhooks = std::sync::Arc::new(settings);
        self
    }

    pub fn with_egress(mut self, settings: crate::egress::Settings) -> Self {
        self.egress = std::sync::Arc::new(settings);
        self
    }

    pub fn with_signing_key(mut self, key: ed25519_dalek::SigningKey) -> Self {
        self.signing_key = Some(std::sync::Arc::new(key));
        self
    }
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .merge(principals::routes())
        .merge(projects::routes())
        .merge(nodes::routes())
        .merge(images::routes())
        .merge(commits::routes())
        .merge(machines::routes())
        .merge(events::routes())
        .merge(sessions::routes())
        .merge(egress::routes())
        .merge(webhooks::routes())
        .merge(oauth_apps::routes())
        .merge(logins::routes())
        .merge(source_clients::routes())
        .fallback(|| async { ApiError::not_found("route") })
        .with_state(state)
}

impl FromRequestParts<AppState> for Caller {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        let header = parts
            .headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| ApiError::unauthenticated("no Authorization header"))?;
        let token = header
            .strip_prefix("Bearer ")
            .ok_or_else(|| ApiError::unauthenticated("the Authorization header is not Bearer"))?;
        let caller = authenticate(&state.db, token.trim()).await?;
        if caller.machine.is_some() {
            let route = parts
                .extensions
                .get::<axum::extract::MatchedPath>()
                .map(|p| p.as_str().to_owned())
                .unwrap_or_default();
            if !MACHINE_ROUTES
                .iter()
                .any(|(m, r)| *m == parts.method && *r == route)
            {
                return Err(ApiError::denied(
                    "a machine's token reaches only the machines it made (ADR 6)",
                ));
            }
        }
        Ok(caller)
    }
}

/// What a machine's token may call (ADR 6): reading the project's templates and images,
/// making, reading, changing and entering machines, and reading their events. Which machines is checked where each
/// machine is looked up (`images::owned`): its own descendants, and itself to read.
const MACHINE_ROUTES: &[(Method, &str)] = &[
    (Method::GET, "/v1/whoami"),
    (Method::GET, "/v1/projects"),
    (Method::GET, "/v1/projects/{project}"),
    (Method::GET, "/v1/projects/{project}/templates"),
    (Method::GET, "/v1/projects/{project}/images"),
    (Method::GET, "/v1/projects/{project}/image-tags"),
    (Method::GET, "/v1/images/{id}"),
    (Method::GET, "/v1/projects/{project}/machines"),
    (Method::POST, "/v1/projects/{project}/machines"),
    (Method::GET, "/v1/machines/{id}"),
    (Method::PATCH, "/v1/machines/{id}"),
    (Method::DELETE, "/v1/machines/{id}"),
    (Method::POST, "/v1/machines/{id}/connect"),
    (Method::GET, "/v1/machines/{id}/egress"),
    (Method::GET, "/v1/events"),
    (Method::GET, "/v1/events/stream"),
];

/// JSON with a status.
pub struct Reply(pub StatusCode, pub Value);

impl IntoResponse for Reply {
    fn into_response(self) -> Response {
        (self.0, axum::Json(self.1)).into_response()
    }
}

/// How long an idempotency key is remembered.
const IDEMPOTENCY_TTL_MS: i64 = 24 * 3600 * 1000;

/// The start of a request run once per `Idempotency-Key` of the caller's
/// token: either the first answer again, or a transaction to do the
/// work in. The key's record and what the work writes commit together
/// (`Pending::finish`). The same key with another request (method, path,
/// body) is refused.
pub enum Begun {
    Replay(Reply),
    Fresh(Pending),
}

pub struct Pending {
    pub tx: Tx<'static>,
    db: Db,
    authority: String,
    key: String,
    hash: String,
}

/// What an idempotent request is known by besides its body: its `Idempotency-Key` header (checked
/// when the work begins, after the request's own checks), method and path.
pub struct Idem {
    key: Option<String>,
    method: Method,
    path: String,
}

impl<S: Send + Sync> FromRequestParts<S> for Idem {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let OriginalUri(uri) = OriginalUri::from_request_parts(parts, state).await?;
        Ok(Idem {
            key: parts
                .headers
                .get("idempotency-key")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned),
            method: parts.method.clone(),
            path: uri.path().to_owned(),
        })
    }
}

impl Idem {
    /// `idempotent` for this request.
    pub async fn begin(&self, db: &Db, caller: &Caller, body: &Value) -> ApiResult<Begun> {
        begin(
            db,
            caller,
            self.key.as_deref(),
            &self.method,
            &self.path,
            body,
        )
        .await
    }
}

pub async fn idempotent(
    db: &Db,
    caller: &Caller,
    headers: &HeaderMap,
    method: &Method,
    path: &str,
    body: &Value,
) -> ApiResult<Begun> {
    let key = headers.get("idempotency-key").and_then(|v| v.to_str().ok());
    begin(db, caller, key, method, path, body).await
}

async fn begin(
    db: &Db,
    caller: &Caller,
    key: Option<&str>,
    method: &Method,
    path: &str,
    body: &Value,
) -> ApiResult<Begun> {
    let key = key
        .filter(|k| !k.is_empty() && k.len() <= 200)
        .ok_or_else(|| {
            ApiError::invalid(
                "Idempotency-Key",
                "this request needs an Idempotency-Key header (1 to 200 characters)",
            )
        })?;
    let hash = sha256_hex(format!("{method} {path}\n{body}").as_bytes());
    let mut tx = db.begin().await?;
    // Keys are the token's own (kept in the column `authority`): a delegation or a narrowed
    // token of the same authority never gets another token's answer by sending the same key.
    // A machine's token keeps its keys as before, apart from its principal's and its other
    // machines'.
    let scope = match &caller.machine {
        Some(m) => format!("{}#{m}", caller.authority),
        None => caller.token.clone(),
    };
    if let Some(r) = stored(&mut tx, &scope, key).await? {
        return replay(r, &hash).map(Begun::Replay);
    }
    Ok(Begun::Fresh(Pending {
        tx,
        db: db.clone(),
        authority: scope,
        key: key.to_owned(),
        hash,
    }))
}

impl Pending {
    /// Records the answer with the work and commits; or, if the work failed,
    /// answers as a concurrent request with the same key did (it may have
    /// made the resource this one failed on).
    pub async fn finish(self, result: ApiResult<Reply>) -> ApiResult<Reply> {
        self.finish_waking(result, Wakes::Nodes).await
    }

    /// `finish` for work that changes nothing a node is told: wakes only what reads events.
    pub async fn finish_appended(self, result: ApiResult<Reply>) -> ApiResult<Reply> {
        self.finish_waking(result, Wakes::Events).await
    }

    async fn finish_waking(self, result: ApiResult<Reply>, wakes: Wakes) -> ApiResult<Reply> {
        let Pending {
            mut tx,
            db,
            authority,
            key,
            hash,
        } = self;
        match result {
            Ok(Reply(status, value)) => {
                let saved = sqlx::query(
                    "INSERT INTO idempotency (authority, key, request_hash, status, response, created_ms) \
                     VALUES ($1, $2, $3, $4, $5, $6)",
                )
                .bind(&authority)
                .bind(&key)
                .bind(&hash)
                .bind(status.as_u16() as i64)
                .bind(value.to_string())
                .bind(now_ms())
                .execute(&mut *tx)
                .await;
                match saved {
                    Ok(_) => {
                        tx.commit().await?;
                        wakes.wake(&db);
                        Ok(Reply(status, value))
                    }
                    // The same key, concurrently: the other one won.
                    Err(e) if crate::db::is_unique_violation(&e) => {
                        drop(tx);
                        again(&db, &authority, &key, &hash).await
                    }
                    Err(e) => Err(e.into()),
                }
            }
            Err(e) => {
                drop(tx);
                match again(&db, &authority, &key, &hash).await {
                    Ok(r) => Ok(r),
                    Err(_) => Err(e),
                }
            }
        }
    }
}

struct Stored {
    hash: String,
    status: i64,
    response: String,
}

async fn stored(tx: &mut Tx<'static>, authority: &str, key: &str) -> ApiResult<Option<Stored>> {
    let Some(r) = sqlx::query(
        "SELECT request_hash, status, response, created_ms FROM idempotency WHERE authority = $1 AND key = $2",
    )
    .bind(authority)
    .bind(key)
    .fetch_optional(&mut **tx)
    .await?
    else {
        return Ok(None);
    };
    if r.get::<i64, _>("created_ms") < now_ms() - IDEMPOTENCY_TTL_MS {
        sqlx::query("DELETE FROM idempotency WHERE authority = $1 AND key = $2")
            .bind(authority)
            .bind(key)
            .execute(&mut **tx)
            .await?;
        return Ok(None);
    }
    Ok(Some(Stored {
        hash: r.get("request_hash"),
        status: r.get("status"),
        response: r.get("response"),
    }))
}

fn replay(s: Stored, hash: &str) -> ApiResult<Reply> {
    if s.hash != hash {
        return Err(ApiError::conflict(
            Kind::IdempotencyMismatch,
            "this Idempotency-Key was used for a different request",
        ));
    }
    let status = StatusCode::from_u16(s.status as u16).unwrap_or(StatusCode::OK);
    Ok(Reply(
        status,
        serde_json::from_str(&s.response).unwrap_or(Value::Null),
    ))
}

async fn again(db: &Db, authority: &str, key: &str, hash: &str) -> ApiResult<Reply> {
    let mut tx = db.begin().await?;
    let s = stored(&mut tx, authority, key).await?;
    tx.commit().await?;
    match s {
        Some(s) => replay(s, hash),
        None => Err(ApiError::internal("the idempotency record vanished")),
    }
}

/// A project by ID or name; NOT_FOUND unless the caller may use it with
/// `scope`.
pub async fn project(db: &Db, caller: &Caller, project: &str, scope: Scope) -> ApiResult<String> {
    let id: Option<String> = sqlx::query("SELECT id FROM projects WHERE id = $1 OR name = $1")
        .bind(project)
        .fetch_optional(&db.pool)
        .await?
        .map(|r| r.get(0));
    let Some(id) = id else {
        // As for a project the caller may not see.
        caller.require_scope(scope)?;
        return Err(ApiError::not_found("project"));
    };
    caller.require(db, &id, scope).await?;
    Ok(id)
}

/// What a commit wakes (`crate::db::Wake`).
#[derive(Clone, Copy)]
enum Wakes {
    /// The event streams and the node loops.
    Nodes,
    /// The event streams only.
    Events,
}

impl Wakes {
    fn wake(self, db: &Db) {
        match self {
            Wakes::Nodes => db.events.notify_waiters(),
            Wakes::Events => db.events.appended(),
        }
    }
}

/// Commits a transaction that may change what a node is told (a desired state, an image to
/// import or delete, the egress version, a node) and may have written events: wakes the event
/// streams and the node loops. When unsure, this one.
pub async fn done(db: &Db, tx: Tx<'_>) -> ApiResult<()> {
    tx.commit().await?;
    Wakes::Nodes.wake(db);
    Ok(())
}

/// Commits a transaction that wrote events and nothing a node is told (a session, a lease, a
/// webhook, a tag, a token): wakes only the event streams, not every node loop.
pub async fn appended(db: &Db, tx: Tx<'_>) -> ApiResult<()> {
    tx.commit().await?;
    Wakes::Events.wake(db);
    Ok(())
}

/// A failed INSERT: a unique constraint broken as `409 ALREADY_EXISTS` saying `what`; anything
/// else as the database's error.
pub fn unique(e: sqlx::Error, what: &str) -> ApiError {
    if crate::db::is_unique_violation(&e) {
        ApiError::conflict(Kind::AlreadyExists, what)
    } else {
        e.into()
    }
}

/// A column of JSON text that may be null (or unreadable): its value, or null.
pub fn json_col(r: &sqlx::any::AnyRow, column: &str) -> Value {
    r.get::<Option<String>, _>(column)
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or(Value::Null)
}

/// Reads a JSON body field as a string.
pub fn field<'a>(body: &'a Value, name: &str) -> ApiResult<&'a str> {
    body.get(name)
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::invalid(name, format!("{name} is required")))
}

pub fn opt_field<'a>(body: &'a Value, name: &str) -> ApiResult<Option<&'a str>> {
    match body.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(_) => Err(ApiError::invalid(name, format!("{name} must be a string"))),
    }
}

/// A name for a resource: what people type; the ID is what code keeps.
pub fn check_name(field: &str, name: &str) -> ApiResult<()> {
    let ok = !name.is_empty()
        && name.len() <= 63
        && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !name.starts_with('-')
        // Not to be taken for an ID.
        && !name.contains('_');
    if ok {
        Ok(())
    } else {
        Err(ApiError::invalid(
            field,
            "a name is 1 to 63 of a-z, 0-9 and -, not starting with -",
        ))
    }
}
