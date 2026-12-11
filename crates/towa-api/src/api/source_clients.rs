//! Which outside brokers may name a secret source on the source API (stage 2h,
//! docs/design/broker-api.md, "待ち受けと認証"): an operator's. Each write takes a new
//! generation, which closes the source's open `Watch` streams.

use axum::Router;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::get;
use serde_json::{Value, json};
use sqlx::Row;

use super::AppState;
use crate::auth::Caller;
use crate::db::{Tx, flag, now_ms};
use crate::egress::ResourceKind;
use crate::error::{ApiError, ApiResult};
use crate::events::{EventKind, emit};

/// The most names one source may have.
const MAX_NAMES: usize = 32;
/// A DNS name's longest.
const MAX_NAME: usize = 253;

pub fn routes() -> Router<AppState> {
    Router::new().route(
        "/v1/source-clients/{source}",
        get(show).put(put).delete(remove),
    )
}

fn client_json(r: &sqlx::any::AnyRow) -> Value {
    json!({
        "source": r.get::<String, _>("source"),
        "names": serde_json::from_str::<Value>(&r.get::<String, _>("names")).unwrap_or(json!([])),
        "unix": r.get::<i64, _>("unix") != 0,
        "created_ms": r.get::<i64, _>("created_ms"),
        "updated_ms": r.get::<i64, _>("updated_ms"),
    })
}

async fn show(
    State(s): State<AppState>,
    caller: Caller,
    Path(source): Path<String>,
) -> ApiResult<axum::Json<Value>> {
    caller.require_operator()?;
    let r = sqlx::query("SELECT * FROM source_clients WHERE source = $1")
        .bind(&source)
        .fetch_optional(&s.db.pool)
        .await?
        .ok_or_else(|| ApiError::not_found("source client registration"))?;
    Ok(axum::Json(client_json(&r)))
}

/// The names asked for: DNS names of client certificates, in lower case, each once.
fn names(body: &Value) -> ApiResult<Vec<String>> {
    let bad = || {
        ApiError::invalid(
            "names",
            format!(
                "a list of at most {MAX_NAMES} DNS names (a-z, 0-9, - and ., matched as written: no wildcards; at most {MAX_NAME} characters each)"
            ),
        )
    };
    let list = match body.get("names") {
        None | Some(Value::Null) => return Ok(vec![]),
        Some(Value::Array(a)) if a.len() <= MAX_NAMES => a,
        Some(_) => return Err(bad()),
    };
    let mut out: Vec<String> = vec![];
    for n in list {
        let n = n.as_str().ok_or_else(bad)?.to_ascii_lowercase();
        let ok = !n.is_empty()
            && n.len() <= MAX_NAME
            && n.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.'));
        if !ok {
            return Err(bad());
        }
        if !out.contains(&n) {
            out.push(n);
        }
    }
    Ok(out)
}

/// The source as it must be to register: an egress secret source of kanata's `grpc` type, not
/// towa-broker's (whose values towa-broker answers for itself).
async fn check_source(tx: &mut Tx<'_>, s: &AppState, source: &str) -> ApiResult<()> {
    if s.broker.as_ref().is_some_and(|b| b.source == source) {
        return Err(ApiError::invalid(
            "source",
            "towa-broker's source: towa-broker answers for it, not an outside broker",
        ));
    }
    let body: Option<Value> =
        sqlx::query("SELECT body FROM egress_resources WHERE kind = $1 AND name = $2")
            .bind(ResourceKind::SecretSources.as_str())
            .bind(source)
            .fetch_optional(&mut **tx)
            .await?
            .and_then(|r| serde_json::from_str(&r.get::<String, _>(0)).ok());
    match body {
        Some(b) if b["type"] == crate::broker::SOURCE_TYPE => Ok(()),
        Some(_) => Err(ApiError::invalid(
            "source",
            format!(
                "not a secret source of type {}: no broker answers for it",
                crate::broker::SOURCE_TYPE
            ),
        )),
        None => Err(ApiError::not_found("egress secret source")),
    }
}

/// A new generation for a registration: from its counter, so that one deleted and made again
/// still differs.
async fn generation(tx: &mut Tx<'_>) -> Result<i64, sqlx::Error> {
    Ok(
        sqlx::query("UPDATE counters SET n = n + 1 WHERE id = $1 RETURNING n")
            .bind(crate::source_api::service::CLIENTS)
            .fetch_one(&mut **tx)
            .await?
            .get(0),
    )
}

/// Writes the registration of a source whole: `{"names": [...], "unix": false}`.
async fn put(
    State(s): State<AppState>,
    caller: Caller,
    Path(source): Path<String>,
    axum::Json(body): axum::Json<Value>,
) -> ApiResult<axum::Json<Value>> {
    caller.require_operator()?;
    let names = names(&body)?;
    let unix = match body.get("unix") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err(ApiError::invalid("unix", "unix must be a boolean")),
    };
    if names.is_empty() && !unix {
        return Err(ApiError::invalid(
            "names",
            "names, or unix: a registration no broker may use",
        ));
    }
    let mut tx = s.db.begin().await?;
    // The counter first: writers of registrations queue on its row.
    let generation = generation(&mut tx).await?;
    check_source(&mut tx, &s, &source).await?;
    let now = now_ms();
    let created = sqlx::query("SELECT 1 FROM source_clients WHERE source = $1")
        .bind(&source)
        .fetch_optional(&mut *tx)
        .await?
        .is_none();
    sqlx::query(
        "INSERT INTO source_clients (source, names, unix, generation, created_ms, updated_ms) \
         VALUES ($1, $2, $3, $4, $5, $5) \
         ON CONFLICT (source) DO UPDATE SET names = excluded.names, unix = excluded.unix, \
         generation = excluded.generation, updated_ms = excluded.updated_ms",
    )
    .bind(&source)
    .bind(serde_json::to_string(&names).expect("JSON"))
    .bind(flag(unix))
    .bind(generation)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    emit(
        &mut tx,
        None,
        EventKind::SourceClientChanged,
        &source,
        json!({"source": source, "names": names, "unix": unix, "created": created}),
        &caller.actor(),
    )
    .await?;
    let r = sqlx::query("SELECT * FROM source_clients WHERE source = $1")
        .bind(&source)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    s.db.events.notify_waiters();
    Ok(axum::Json(client_json(&r)))
}

/// No broker may name the source any more; its open `Watch` streams close.
async fn remove(
    State(s): State<AppState>,
    caller: Caller,
    Path(source): Path<String>,
) -> ApiResult<StatusCode> {
    caller.require_operator()?;
    let mut tx = s.db.begin().await?;
    generation(&mut tx).await?;
    let n = sqlx::query("DELETE FROM source_clients WHERE source = $1")
        .bind(&source)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    if n == 0 {
        return Err(ApiError::not_found("source client registration"));
    }
    emit(
        &mut tx,
        None,
        EventKind::SourceClientDeleted,
        &source,
        json!({"source": source}),
        &caller.actor(),
    )
    .await?;
    tx.commit().await?;
    s.db.events.notify_waiters();
    Ok(StatusCode::NO_CONTENT)
}
