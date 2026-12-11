//! OAuth Apps to log in to (stage 2g, docs/design/logins.md): an operator's to write, anyone's
//! who may log in to read. towa-api runs their device flow; they have no client secret.

use axum::Router;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::get;
use serde_json::{Value, json};
use sqlx::Row;

use super::{AppState, check_name, field, opt_field};
use crate::auth::{Caller, Scope};
use crate::db::{Tx, now_ms};
use crate::error::{ApiError, ApiResult};
use crate::events::{EventKind, emit};
use crate::logins::LoginState;
use crate::logins::oauth::{
    App, DEFAULT_DEVICE_AUTHORIZATION_URL, DEFAULT_TOKEN_URL, check_endpoint,
};

const MAX_CLIENT_ID: usize = 200;
const MAX_URL: usize = 2000;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/v1/oauth-apps", get(list))
        .route("/v1/oauth-apps/{name}", get(show).put(put).delete(remove))
}

fn app_json(r: &sqlx::any::AnyRow) -> Value {
    json!({
        "name": r.get::<String, _>("name"),
        "client_id": r.get::<String, _>("client_id"),
        "device_authorization_url": r.get::<String, _>("device_authorization_url"),
        "token_url": r.get::<String, _>("token_url"),
        "slot": r.get::<String, _>("slot"),
        "field": r.get::<Option<String>, _>("field"),
        "created_ms": r.get::<i64, _>("created_ms"),
        "updated_ms": r.get::<i64, _>("updated_ms"),
    })
}

/// Reading the apps: whoever may log in (`credentials:write`), and operators.
fn may_read(caller: &Caller) -> ApiResult<()> {
    if caller.is_operator() {
        return Ok(());
    }
    caller.require_scope(Scope::CredentialsWrite)
}

async fn list(State(s): State<AppState>, caller: Caller) -> ApiResult<axum::Json<Value>> {
    may_read(&caller)?;
    let rows = sqlx::query("SELECT * FROM oauth_apps ORDER BY name")
        .fetch_all(&s.db.pool)
        .await?;
    Ok(axum::Json(
        json!({"oauth_apps": rows.iter().map(app_json).collect::<Vec<_>>()}),
    ))
}

async fn show(
    State(s): State<AppState>,
    caller: Caller,
    Path(name): Path<String>,
) -> ApiResult<axum::Json<Value>> {
    may_read(&caller)?;
    let r = sqlx::query("SELECT * FROM oauth_apps WHERE name = $1")
        .bind(&name)
        .fetch_optional(&s.db.pool)
        .await?
        .ok_or_else(|| ApiError::not_found("OAuth App"))?;
    Ok(axum::Json(app_json(&r)))
}

/// An endpoint from the body, or its default.
fn endpoint(s: &AppState, body: &Value, name: &str, default: &str) -> ApiResult<String> {
    let url = opt_field(body, name)?.unwrap_or(default);
    if url.len() > MAX_URL {
        return Err(ApiError::invalid(
            name,
            format!("at most {MAX_URL} characters"),
        ));
    }
    check_endpoint(&s.logins, url).map_err(|m| ApiError::invalid(name, m))
}

/// The app as written, its slot and field checked against the egress rulesets: the field is
/// one of the slot's `fields`, and there is none for a slot without.
async fn from_body(tx: &mut Tx<'_>, s: &AppState, name: &str, body: &Value) -> ApiResult<App> {
    let client_id = field(body, "client_id")?;
    if client_id.is_empty() || client_id.len() > MAX_CLIENT_ID {
        return Err(ApiError::invalid(
            "client_id",
            format!("1 to {MAX_CLIENT_ID} characters"),
        ));
    }
    let app = App {
        name: name.to_owned(),
        client_id: client_id.to_owned(),
        device_authorization_url: endpoint(
            s,
            body,
            "device_authorization_url",
            DEFAULT_DEVICE_AUTHORIZATION_URL,
        )?,
        token_url: endpoint(s, body, "token_url", DEFAULT_TOKEN_URL)?,
        slot: field(body, "slot")?.to_owned(),
        field: opt_field(body, "field")?.map(str::to_owned),
    };
    let Some((ruleset, slot)) = app.slot.split_once('.') else {
        return Err(ApiError::invalid("slot", "<ruleset>.<slot>"));
    };
    let rules: Option<Value> =
        sqlx::query("SELECT body FROM egress_resources WHERE kind = $1 AND name = $2")
            .bind(crate::egress::ResourceKind::Rulesets.as_str())
            .bind(ruleset)
            .fetch_optional(&mut **tx)
            .await?
            .and_then(|r| serde_json::from_str(&r.get::<String, _>(0)).ok());
    let Some(slot) = rules.as_ref().and_then(|r| r["slots"].get(slot)) else {
        return Err(ApiError::invalid(
            "slot",
            "no such slot in the egress rulesets",
        ));
    };
    match (slot.get("fields").and_then(Value::as_object), &app.field) {
        (None, None) => {}
        (None, Some(_)) => {
            return Err(ApiError::invalid(
                "field",
                "this slot has one placeholder: no field",
            ));
        }
        (Some(f), Some(name)) if f.contains_key(name) => {}
        (Some(f), _) => {
            let names: Vec<&str> = f.keys().map(String::as_str).collect();
            return Err(ApiError::invalid(
                "field",
                format!("the slot's field for the token: {}", names.join(", ")),
            ));
        }
    }
    Ok(app)
}

/// Whether a login under way or a Credential's login uses the app: its slot stays then.
async fn in_use(tx: &mut Tx<'_>, name: &str) -> ApiResult<Option<String>> {
    if let Some(r) = sqlx::query("SELECT credential FROM credential_logins WHERE app = $1")
        .bind(name)
        .fetch_optional(&mut **tx)
        .await?
    {
        return Ok(Some(r.get(0)));
    }
    Ok(
        sqlx::query("SELECT id FROM logins WHERE app = $1 AND state = $2")
            .bind(name)
            .bind(LoginState::Pending.as_str())
            .fetch_optional(&mut **tx)
            .await?
            .map(|r| r.get(0)),
    )
}

/// Writes an OAuth App whole. Its slot and field stay while a login uses it (a Credential
/// keeps the slot it was made for).
async fn put(
    State(s): State<AppState>,
    caller: Caller,
    Path(name): Path<String>,
    axum::Json(body): axum::Json<Value>,
) -> ApiResult<axum::Json<Value>> {
    caller.require_operator()?;
    check_name("name", &name)?;
    let mut tx = s.db.begin().await?;
    // The row first, so that two writers of one app queue.
    let old = sqlx::query(
        "UPDATE oauth_apps SET updated_ms = updated_ms WHERE name = $1 RETURNING slot, field",
    )
    .bind(&name)
    .fetch_optional(&mut *tx)
    .await?;
    let app = from_body(&mut tx, &s, &name, &body).await?;
    if let Some(o) = &old {
        let same = o.get::<String, _>(0) == app.slot && o.get::<Option<String>, _>(1) == app.field;
        if !same && let Some(used) = in_use(&mut tx, &name).await? {
            return Err(
                ApiError::precondition("a login uses the app: its slot and field stay")
                    .with("used_by", used),
            );
        }
    }
    let now = now_ms();
    sqlx::query(
        "INSERT INTO oauth_apps (name, client_id, device_authorization_url, token_url, slot, field, created_ms, updated_ms) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $7) \
         ON CONFLICT (name) DO UPDATE SET client_id = excluded.client_id, \
         device_authorization_url = excluded.device_authorization_url, token_url = excluded.token_url, \
         slot = excluded.slot, field = excluded.field, updated_ms = excluded.updated_ms",
    )
    .bind(&name)
    .bind(&app.client_id)
    .bind(&app.device_authorization_url)
    .bind(&app.token_url)
    .bind(&app.slot)
    .bind(app.field.as_deref())
    .bind(now)
    .execute(&mut *tx)
    .await?;
    emit(
        &mut tx,
        None,
        EventKind::OauthAppChanged,
        &name,
        json!({"name": name, "slot": app.slot, "created": old.is_none()}),
        &caller.actor(),
    )
    .await?;
    let r = sqlx::query("SELECT * FROM oauth_apps WHERE name = $1")
        .bind(&name)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    s.db.events.notify_waiters();
    Ok(axum::Json(app_json(&r)))
}

/// Deletes an OAuth App no login uses (a Credential's login refreshes with it).
async fn remove(
    State(s): State<AppState>,
    caller: Caller,
    Path(name): Path<String>,
) -> ApiResult<StatusCode> {
    caller.require_operator()?;
    let mut tx = s.db.begin().await?;
    let n = sqlx::query("UPDATE oauth_apps SET updated_ms = updated_ms WHERE name = $1")
        .bind(&name)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    if n == 0 {
        return Err(ApiError::not_found("OAuth App"));
    }
    if let Some(used) = in_use(&mut tx, &name).await? {
        return Err(
            ApiError::precondition("a login uses the app (revoke its Credentials first)")
                .with("used_by", used),
        );
    }
    sqlx::query("DELETE FROM oauth_apps WHERE name = $1")
        .bind(&name)
        .execute(&mut *tx)
        .await?;
    emit(
        &mut tx,
        None,
        EventKind::OauthAppDeleted,
        &name,
        json!({"name": name}),
        &caller.actor(),
    )
    .await?;
    tx.commit().await?;
    s.db.events.notify_waiters();
    Ok(StatusCode::NO_CONTENT)
}
