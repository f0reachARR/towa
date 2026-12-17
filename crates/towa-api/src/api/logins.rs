//! Logins outside the machine (stage 2g, docs/design/logins.md): `POST /v1/logins` starts an
//! OAuth App's device flow and answers the code the user enters; towa-api's background task
//! (crate::logins) finishes it. Never from a machine's token (not in `MACHINE_ROUTES`).

use axum::Router;
use axum::extract::{OriginalUri, Path, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::routing::{get, post};
use serde_json::{Value, json};
use sqlx::Row;

use super::{AppState, Begun, Reply, field, idempotent, opt_field};
use crate::auth::{Caller, Scope};
use crate::broker::Broker;
use crate::db::now_ms;
use crate::error::{ApiError, ApiResult, Kind};
use crate::events::{EventKind, emit};
use crate::ids::new_id;
use crate::logins::oauth::{self, Answer, App, DeviceCode};
use crate::logins::{LoginState, device_code_aad};

const MAX_DESCRIPTION: usize = 500;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/v1/logins", post(start))
        .route("/v1/logins/{id}", get(show))
}

/// A login as its starter reads it: the code to enter only while it is pending; never the
/// device code.
fn login_json(r: &sqlx::any::AnyRow) -> Value {
    let state: String = r.get("state");
    let pending = state == LoginState::Pending.as_str();
    json!({
        "id": r.get::<String, _>("id"),
        "app": r.get::<String, _>("app"),
        "state": state,
        "owner": r.get::<String, _>("authority"),
        "project": r.get::<Option<String>, _>("project"),
        "credential": r.get::<Option<String>, _>("credential"),
        "description": r.get::<String, _>("description"),
        "user_code": pending.then(|| r.get::<String, _>("user_code")),
        "verification_uri": pending.then(|| r.get::<String, _>("verification_uri")),
        "expires_ms": r.get::<i64, _>("expires_ms"),
        "error": r.get::<Option<String>, _>("error"),
        "created_ms": r.get::<i64, _>("created_ms"),
        "finished_ms": r.get::<Option<i64>, _>("finished_ms"),
    })
}

/// Whose Credential a login makes: the project it is shared with, and the Credential a login
/// again replaces the value of.
struct Target {
    project: Option<String>,
    credential: Option<String>,
}

/// Sharing with a project takes its admin: `403` to one who sees the project (a member), `404`
/// to one who does not.
async fn project(s: &AppState, caller: &Caller, project: &str) -> ApiResult<String> {
    let id: String = sqlx::query("SELECT id FROM projects WHERE id = $1 OR name = $1")
        .bind(project)
        .fetch_optional(&s.db.pool)
        .await?
        .ok_or_else(|| ApiError::not_found("project"))?
        .get(0);
    if caller
        .require(&s.db, &id, Scope::ProjectsAdmin)
        .await
        .is_err()
    {
        if caller
            .require(&s.db, &id, Scope::MachinesRead)
            .await
            .is_ok()
        {
            return Err(ApiError::denied(
                "a login shared with the project takes its admin (projects:admin)",
            ));
        }
        return Err(ApiError::not_found("project"));
    }
    Ok(id)
}

/// A login again: only by who may revoke the Credential (its owner, an operator), and for one
/// shared with a project, by its admin too; not revoked, a login of the same app before. The
/// Credential keeps its project.
async fn again(
    s: &AppState,
    caller: &Caller,
    broker: &Broker,
    app: &App,
    id: &str,
) -> ApiResult<Target> {
    let r = sqlx::query(
        "SELECT c.owner, c.project, c.source, c.slot, c.revoked, l.app FROM credentials c \
         LEFT JOIN credential_logins l ON l.credential = c.id WHERE c.id = $1",
    )
    .bind(id)
    .fetch_optional(&s.db.pool)
    .await?
    .ok_or_else(|| ApiError::not_found("credential"))?;
    if !caller.is_operator() && r.get::<String, _>(0) != caller.authority {
        return Err(ApiError::not_found("credential"));
    }
    if r.get::<i64, _>(4) != 0 {
        return Err(ApiError::precondition("the Credential is revoked"));
    }
    let same_app = r.get::<Option<String>, _>(5).as_deref() == Some(app.name.as_str());
    if r.get::<String, _>(2) != broker.source || !same_app {
        return Err(ApiError::invalid(
            "credential",
            "not a Credential a login of this OAuth App made",
        ));
    }
    if r.get::<String, _>(3) != app.slot {
        return Err(ApiError::precondition(
            "the Credential is for another slot than the OAuth App's",
        ));
    }
    // A shared Credential's login again takes its project's admin too, as its first login did.
    let shared: Option<String> = r.get(1);
    if let Some(p) = &shared {
        project(s, caller, p).await?;
    }
    Ok(Target {
        project: shared,
        credential: Some(id.to_owned()),
    })
}

async fn target(
    s: &AppState,
    caller: &Caller,
    broker: &Broker,
    app: &App,
    body: &Value,
) -> ApiResult<Target> {
    match (opt_field(body, "project")?, opt_field(body, "credential")?) {
        (Some(_), Some(_)) => Err(ApiError::invalid(
            "project",
            "a login again keeps the Credential's project: give credential alone",
        )),
        (Some(p), None) => Ok(Target {
            project: Some(project(s, caller, p).await?),
            credential: None,
        }),
        (None, Some(c)) => again(s, caller, broker, app, c).await,
        (None, None) => Ok(Target {
            project: None,
            credential: None,
        }),
    }
}

/// The device authorization endpoint's answer; its failure as `502`.
async fn device_code(s: &AppState, app: &App) -> ApiResult<DeviceCode> {
    let failed = |m: String| ApiError::new(StatusCode::BAD_GATEWAY, Kind::UpstreamFailed, m);
    match oauth::device_code(&oauth::client(&s.logins), app).await {
        Answer::Ok(c) => Ok(c),
        Answer::Refused(code) => Err(failed(format!(
            "the OAuth App's device authorization endpoint refused: {code}"
        ))
        .with("error", code)),
        Answer::Transient(e) => Err(failed(format!(
            "the OAuth App's device authorization endpoint: {e}"
        ))),
    }
}

/// At most this many logins pending for one authority (`409` past it): each is polled until
/// its code expires.
pub const MAX_PENDING_LOGINS: i64 = 5;

/// `409` if the authority has `MAX_PENDING_LOGINS` pending already (an expired code not yet
/// swept does not count). Asked before the OAuth App is, and again in the transaction that
/// writes the login, with the authority's row held (`hold_authority`): two requests at once are
/// counted one after the other.
async fn under_cap<'c, E>(db: E, authority: &str) -> ApiResult<()>
where
    E: sqlx::Executor<'c, Database = sqlx::Any>,
{
    let n: i64 = sqlx::query(
        "SELECT COUNT(*) FROM logins WHERE authority = $1 AND state = $2 AND expires_ms > $3",
    )
    .bind(authority)
    .bind(LoginState::Pending.as_str())
    .bind(now_ms())
    .fetch_one(db)
    .await?
    .get(0);
    if n >= MAX_PENDING_LOGINS {
        return Err(ApiError::precondition(format!(
            "at most {MAX_PENDING_LOGINS} logins pending at once: finish or let one expire first"
        ))
        .with("pending", n));
    }
    Ok(())
}

/// Starts a login: the OAuth App asked for a device code, which is sealed and kept; the user
/// code and where to enter it answered.
async fn start(
    State(s): State<AppState>,
    caller: Caller,
    headers: HeaderMap,
    method: Method,
    OriginalUri(uri): OriginalUri,
    axum::Json(body): axum::Json<Value>,
) -> ApiResult<Reply> {
    let Some(broker) = s.broker.clone() else {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            Kind::Unsupported,
            "towa-broker is not configured: no Credential can hold a token",
        ));
    };
    caller.require_scope(Scope::CredentialsWrite)?;
    let description = opt_field(&body, "description")?.unwrap_or_default();
    if description.len() > MAX_DESCRIPTION {
        return Err(ApiError::invalid(
            "description",
            format!("at most {MAX_DESCRIPTION} characters"),
        ));
    }
    let app = App::load(&s.db.pool, field(&body, "app")?)
        .await?
        .ok_or_else(|| ApiError::invalid("app", "no such OAuth App"))?;
    let t = target(&s, &caller, &broker, &app, &body).await?;
    // A request sent again answers as the first did, without asking the OAuth App (even at the
    // cap); and no transaction is open while it is asked.
    if let Begun::Replay(r) =
        idempotent(&s.db, &caller, &headers, &method, uri.path(), &body).await?
    {
        return Ok(r);
    }
    under_cap(&s.db.pool, &caller.authority).await?;
    let code = device_code(&s, &app).await?;
    let mut p = match idempotent(&s.db, &caller, &headers, &method, uri.path(), &body).await? {
        Begun::Replay(r) => return Ok(r),
        Begun::Fresh(p) => p,
    };
    let result = async {
        hold_authority(&mut p.tx, &caller.authority).await?;
        under_cap(&mut *p.tx, &caller.authority).await?;
        let new = New {
            app: &app,
            target: &t,
            description,
            code: &code,
        };
        insert(&mut p.tx, &caller, &broker, &new).await
    }
    .await;
    p.finish(result).await
}

/// Takes the authority's row until the transaction ends: logins started at once by one
/// authority are counted one after the other.
async fn hold_authority(tx: &mut crate::db::Tx<'_>, authority: &str) -> ApiResult<()> {
    sqlx::query("UPDATE principals SET disabled = disabled WHERE id = $1")
        .bind(authority)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// A login to keep, as `start` checked it.
struct New<'a> {
    app: &'a App,
    target: &'a Target,
    description: &'a str,
    code: &'a DeviceCode,
}

/// The login's row (its device code sealed) and `credential.login_started`; its first poll after
/// the interval, and no later than the code's expiry.
async fn insert(
    tx: &mut crate::db::Tx<'_>,
    caller: &Caller,
    broker: &Broker,
    n: &New<'_>,
) -> ApiResult<Reply> {
    let (app, t, code) = (n.app, n.target, n.code);
    let id = new_id("lgn");
    let now = now_ms();
    let expires_ms = now + code.expires_in * 1000;
    sqlx::query(
        "INSERT INTO logins (id, app, authority, holder, token, project, credential, description, state, \
         device_code, user_code, verification_uri, interval_ms, expires_ms, next_ms, error, lease_until_ms, \
         lease_owner, created_ms, finished_ms) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, NULL, 0, NULL, $16, NULL)",
    )
    .bind(&id)
    .bind(&app.name)
    .bind(&caller.authority)
    .bind(&caller.holder)
    .bind(&caller.token)
    .bind(t.project.as_deref())
    .bind(t.credential.as_deref())
    .bind(n.description)
    .bind(LoginState::Pending.as_str())
    .bind(broker.vault.seal(&device_code_aad(&id), code.device_code.as_bytes()))
    .bind(&code.user_code)
    .bind(&code.verification_uri)
    .bind(code.interval * 1000)
    .bind(expires_ms)
    .bind((now + code.interval * 1000).min(expires_ms))
    .bind(now)
    .execute(&mut **tx)
    .await?;
    emit(
        tx,
        t.project.as_deref(),
        EventKind::CredentialLoginStarted,
        &id,
        json!({"app": app.name, "credential": t.credential, "expires_ms": expires_ms}),
        &caller.actor(),
    )
    .await?;
    let r = sqlx::query("SELECT * FROM logins WHERE id = $1")
        .bind(&id)
        .fetch_one(&mut **tx)
        .await?;
    Ok(Reply(StatusCode::CREATED, login_json(&r)))
}

/// A login, for its starter (the authority that started it, with a token that may start one:
/// credentials:write, and reaching the project it shares with, if any) and operators; `404`
/// to others. The scope first: a token without it learns nothing of which IDs exist.
async fn show(
    State(s): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
) -> ApiResult<axum::Json<Value>> {
    if !caller.is_operator() {
        caller.require_scope(Scope::CredentialsWrite)?;
    }
    let r = sqlx::query("SELECT * FROM logins WHERE id = $1")
        .bind(&id)
        .fetch_optional(&s.db.pool)
        .await?
        .ok_or_else(|| ApiError::not_found("login"))?;
    let starter = caller.owns(
        &r.get::<String, _>("authority"),
        r.get::<Option<String>, _>("project").as_deref(),
        Scope::CredentialsWrite,
    );
    if !caller.is_operator() && !starter {
        return Err(ApiError::not_found("login"));
    }
    Ok(axum::Json(login_json(&r)))
}
