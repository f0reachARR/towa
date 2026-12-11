//! An access token refreshed before it expires: the new access token and the new refresh token
//! (GitHub replaces it at each refresh) written in one transaction.
//!
//! Which answers end a login (docs/design/logins.md): any OAuth error code but
//! `temporarily_unavailable` and `slow_down` is the server's refusal of the refresh token
//! (`bad_refresh_token`, `invalid_grant`, ...), and the login expires. No answer, 429, 5xx, a
//! body that is no answer, a refresh token that does not open now, or the OAuth App gone ends
//! no login: tried again, after a wait that doubles (to `max_backoff_secs`), for as long as it
//! takes. Past the access token's expiry towa-broker gives nothing (`login-expired`), and
//! `credential.login_refresh_failing` says so once; `credential.login_recovered`, once, when a
//! refresh succeeds again.

use serde_json::json;
use sqlx::Row;

use super::device::Kept;
use super::oauth::{self, Answer, App, OAuthError, Tokens};
use super::{Due, Failure, Run, TokenState, refresh_token_aad};
use crate::db::now_ms;
use crate::events::{Actor, EventKind, emit};

/// A Credential's login, as refreshing needs it.
struct Login {
    credential: String,
    app: String,
    refresh_token: Option<String>,
    access_expires_ms: Option<i64>,
    attempts: i64,
    /// When `credential.login_refresh_failing` was emitted, if not since the last refresh.
    failing_ms: Option<i64>,
}

/// Refreshes one Credential's access token, which this run holds.
pub async fn run(run: &Run, credential: &str) -> anyhow::Result<()> {
    let Some(r) = sqlx::query(
        "SELECT * FROM credential_logins WHERE credential = $1 AND state = $2 AND lease_owner = $3",
    )
    .bind(credential)
    .bind(TokenState::Active.as_str())
    .bind(&run.owner)
    .fetch_optional(&run.db.pool)
    .await?
    else {
        return Ok(());
    };
    let l = Login {
        credential: r.get("credential"),
        app: r.get("app"),
        refresh_token: r.get("refresh_token"),
        access_expires_ms: r.get("access_expires_ms"),
        attempts: r.get("attempts"),
        failing_ms: r.get("failing_ms"),
    };
    let Some(sealed) = &l.refresh_token else {
        // Nothing to refresh with: due at the access token's expiry, to say so.
        return expired(run, &l, Failure::NoRefreshToken.as_str()).await;
    };
    let Some(app) = App::load(&run.db.pool, &l.app).await? else {
        return failed(run, &l, Failure::AppGone.as_str()).await;
    };
    let Some(refresh_token) = run
        .broker
        .vault
        .open(&refresh_token_aad(&l.credential), sealed)
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
    else {
        // The key may come back (towa-broker's keys replaced): tried again.
        return failed(run, &l, Failure::RefreshTokenSealed.as_str()).await;
    };
    let Some(lease_until) = run.renew(Due::Refresh, &l.credential).await? else {
        return Ok(());
    };
    match oauth::refresh(&run.http, &app, &refresh_token).await {
        // The old refresh token is used up: the write is tried again while the new one is here.
        Answer::Ok(t) => {
            run.write(lease_until, || refreshed(run, &l, &app, &t))
                .await
        }
        Answer::Refused(code)
            if matches!(
                OAuthError::parse(&code),
                Some(OAuthError::TemporarilyUnavailable | OAuthError::SlowDown)
            ) =>
        {
            failed(run, &l, &code).await
        }
        Answer::Refused(code) => expired(run, &l, &code).await,
        Answer::Transient(e) => failed(run, &l, &e).await,
    }
}

/// The new tokens: the Credential's row first (not revoked), then its login's (still this
/// run's), then its value, the order revoking takes them in.
async fn refreshed(run: &Run, l: &Login, app: &App, t: &Tokens) -> anyhow::Result<()> {
    let mut k = Kept::new(run, &l.credential, app, t);
    if t.refresh_token.is_none() {
        // The old refresh token stays, and refreshes again.
        k.refresh_ms = t
            .expires_in
            .map(|s| super::refresh_at(&run.settings, now_ms(), s));
    }
    let mut tx = run.db.begin().await?;
    let Some(c) = sqlx::query(
        "UPDATE credentials SET revoked = revoked WHERE id = $1 AND revoked = 0 RETURNING project",
    )
    .bind(&l.credential)
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Ok(());
    };
    let project: Option<String> = c.get(0);
    // Read again in this transaction: a write tried again after a commit that went through
    // finds it cleared, and says nothing twice.
    let was_failing = sqlx::query(
        "SELECT failing_ms FROM credential_logins WHERE credential = $1 AND lease_owner = $2",
    )
    .bind(&l.credential)
    .bind(&run.owner)
    .fetch_optional(&mut *tx)
    .await?
    .is_some_and(|r| r.get::<Option<i64>, _>(0).is_some());
    // A refresh token not replaced stays as it was.
    let n = sqlx::query(
        "UPDATE credential_logins SET refresh_token = COALESCE($1, refresh_token), access_expires_ms = $2, \
         refresh_ms = $3, attempts = 0, last_error = NULL, failing_ms = NULL, updated_ms = $4 \
         WHERE credential = $5 AND state = $6 AND lease_owner = $7",
    )
    .bind(k.refresh_token.as_deref())
    .bind(k.access_expires_ms)
    .bind(k.refresh_ms)
    .bind(now_ms())
    .bind(&l.credential)
    .bind(TokenState::Active.as_str())
    .bind(&run.owner)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if n == 0 {
        // Replaced by a login again meanwhile, or revoked: those tokens stand.
        return Ok(());
    }
    sqlx::query("UPDATE credential_values SET sealed = $1 WHERE credential = $2")
        .bind(&k.value)
        .bind(&l.credential)
        .execute(&mut *tx)
        .await?;
    if was_failing {
        emit(
            &mut tx,
            project.as_deref(),
            EventKind::CredentialLoginRecovered,
            &l.credential,
            json!({"app": l.app, "access_expires_ms": k.access_expires_ms}),
            &Actor::default(),
        )
        .await?;
    }
    tx.commit().await?;
    if was_failing {
        run.db.events.notify_waiters();
    }
    tracing::info!(credential = %l.credential, "refreshed a login's access token");
    Ok(())
}

/// No answer to act on: the next try after a wait that doubles (to `max_backoff_secs`), and,
/// before the access token's expiry, no later than it. No such failure ends the login; the
/// first past the expiry (since the last refresh) emits `credential.login_refresh_failing`.
async fn failed(run: &Run, l: &Login, error: &str) -> anyhow::Result<()> {
    let now = now_ms();
    let error: String = error.chars().take(500).collect();
    let attempts = l.attempts + 1;
    let wait =
        (1000i64 << attempts.clamp(0, 20) as u32).min(run.settings.max_backoff_secs as i64 * 1000);
    let past = l.access_expires_ms.filter(|e| now >= *e);
    let next = match l.access_expires_ms {
        Some(e) if now < e => (now + wait).min(e),
        _ => now + wait,
    };
    tracing::warn!(credential = %l.credential, error = %error, "refreshing a login's access token");
    match past {
        Some(expiry) if l.failing_ms.is_none() => {
            failing(run, l, &error, attempts, next, expiry).await
        }
        _ => {
            sqlx::query(
                "UPDATE credential_logins SET attempts = $1, last_error = $2, refresh_ms = $3, updated_ms = $4 \
                 WHERE credential = $5 AND state = $6 AND lease_owner = $7",
            )
            .bind(attempts)
            .bind(&error)
            .bind(next)
            .bind(now)
            .bind(&l.credential)
            .bind(TokenState::Active.as_str())
            .bind(&run.owner)
            .execute(&run.db.pool)
            .await?;
            Ok(())
        }
    }
}

/// The first failure past the access token's expiry: written with `failing_ms`, and
/// `credential.login_refresh_failing` emitted once (the row's `failing_ms` still empty), in the
/// order revoking takes the rows in.
async fn failing(
    run: &Run,
    l: &Login,
    error: &str,
    attempts: i64,
    next: i64,
    expiry: i64,
) -> anyhow::Result<()> {
    let now = now_ms();
    let mut tx = run.db.begin().await?;
    let Some(c) = sqlx::query(
        "UPDATE credentials SET revoked = revoked WHERE id = $1 AND revoked = 0 RETURNING project",
    )
    .bind(&l.credential)
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Ok(());
    };
    let project: Option<String> = c.get(0);
    let n = sqlx::query(
        "UPDATE credential_logins SET attempts = $1, last_error = $2, refresh_ms = $3, failing_ms = $4, \
         updated_ms = $4 WHERE credential = $5 AND state = $6 AND lease_owner = $7 AND failing_ms IS NULL",
    )
    .bind(attempts)
    .bind(error)
    .bind(next)
    .bind(now)
    .bind(&l.credential)
    .bind(TokenState::Active.as_str())
    .bind(&run.owner)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if n == 0 {
        return Ok(());
    }
    emit(
        &mut tx,
        project.as_deref(),
        EventKind::CredentialLoginRefreshFailing,
        &l.credential,
        json!({"app": l.app, "error": error, "access_expires_ms": expiry}),
        &Actor::default(),
    )
    .await?;
    tx.commit().await?;
    run.db.events.notify_waiters();
    Ok(())
}

/// The refresh token refused (or none, at the access token's expiry): no more refreshes, and
/// `credential.login_expired`, once. towa-broker gives the access token until its expiry.
async fn expired(run: &Run, l: &Login, error: &str) -> anyhow::Result<()> {
    let mut tx = run.db.begin().await?;
    let Some(c) = sqlx::query(
        "UPDATE credentials SET revoked = revoked WHERE id = $1 AND revoked = 0 RETURNING project",
    )
    .bind(&l.credential)
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Ok(());
    };
    let project: Option<String> = c.get(0);
    let n = sqlx::query(
        "UPDATE credential_logins SET state = $1, last_error = $2, refresh_ms = NULL, updated_ms = $3 \
         WHERE credential = $4 AND state = $5 AND lease_owner = $6",
    )
    .bind(TokenState::Expired.as_str())
    .bind(error)
    .bind(now_ms())
    .bind(&l.credential)
    .bind(TokenState::Active.as_str())
    .bind(&run.owner)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if n == 0 {
        return Ok(());
    }
    emit(
        &mut tx,
        project.as_deref(),
        EventKind::CredentialLoginExpired,
        &l.credential,
        json!({"app": l.app, "error": error, "access_expires_ms": l.access_expires_ms}),
        &Actor::default(),
    )
    .await?;
    tx.commit().await?;
    run.db.events.notify_waiters();
    Ok(())
}
