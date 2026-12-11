//! A pending login, polled: the token endpoint asked once per run, no sooner than the
//! interval; the Credential made (or its value replaced) once the user approved.

use std::collections::BTreeMap;

use serde_json::json;
use sqlx::Row;

use super::oauth::{self, Answer, App, OAuthError, Tokens};
use super::{Due, LoginState, Run, TokenState, device_code_aad, refresh_at, refresh_token_aad};
use crate::auth::Role;
use crate::db::{Tx, now_ms};
use crate::events::{Actor, EventKind, emit};

/// A login's row, as polling needs it.
struct Login {
    id: String,
    app: String,
    actor: Actor,
    project: Option<String>,
    /// The Credential a login again replaces the value of.
    credential: Option<String>,
    description: String,
    device_code: Option<String>,
    interval_ms: i64,
    expires_ms: i64,
}

impl Login {
    fn from_row(r: &sqlx::any::AnyRow) -> Login {
        Login {
            id: r.get("id"),
            app: r.get("app"),
            actor: Actor {
                authority: Some(r.get("authority")),
                holder: Some(r.get("holder")),
                token: Some(r.get("token")),
            },
            project: r.get("project"),
            credential: r.get("credential"),
            description: r.get("description"),
            device_code: r.get("device_code"),
            interval_ms: r.get("interval_ms"),
            expires_ms: r.get("expires_ms"),
        }
    }

    fn authority(&self) -> &str {
        self.actor.authority.as_deref().unwrap_or_default()
    }
}

/// Asks the token endpoint about one pending login this run holds.
pub async fn poll(run: &Run, id: &str) -> anyhow::Result<()> {
    let Some(r) =
        sqlx::query("SELECT * FROM logins WHERE id = $1 AND state = $2 AND lease_owner = $3")
            .bind(id)
            .bind(LoginState::Pending.as_str())
            .bind(&run.owner)
            .fetch_optional(&run.db.pool)
            .await?
    else {
        return Ok(());
    };
    let l = Login::from_row(&r);
    if now_ms() >= l.expires_ms {
        return finish(run, &l, LoginState::Expired, None).await;
    }
    let Some(app) = App::load(&run.db.pool, &l.app).await? else {
        return finish(run, &l, LoginState::Failed, Some("the OAuth App is gone")).await;
    };
    let Some(device_code) = l
        .device_code
        .as_deref()
        .and_then(|s| run.broker.vault.open(&device_code_aad(&l.id), s).ok())
        .and_then(|b| String::from_utf8(b).ok())
    else {
        return finish(
            run,
            &l,
            LoginState::Failed,
            Some("the device code does not open"),
        )
        .await;
    };
    let Some(lease_until) = run.renew(Due::Login, &l.id).await? else {
        return Ok(());
    };
    match oauth::poll(&run.http, &app, &device_code).await {
        // The device code works once: the write is tried again while the tokens are here.
        Answer::Ok(tokens) => run.write(lease_until, || complete(run, &l, &tokens)).await,
        Answer::Refused(code) => match OAuthError::parse(&code) {
            Some(OAuthError::AuthorizationPending) => again(run, &l, l.interval_ms, None).await,
            Some(OAuthError::SlowDown) => {
                let longer = l.interval_ms + run.settings.slow_down_secs as i64 * 1000;
                again(run, &l, longer, None).await
            }
            Some(OAuthError::AccessDenied) => finish(run, &l, LoginState::Denied, None).await,
            Some(OAuthError::ExpiredToken) => finish(run, &l, LoginState::Expired, None).await,
            Some(OAuthError::TemporarilyUnavailable) => {
                again(run, &l, l.interval_ms, Some(&code)).await
            }
            None => finish(run, &l, LoginState::Failed, Some(&code)).await,
        },
        // Asked again after the interval, until the code expires.
        Answer::Transient(e) => again(run, &l, l.interval_ms, Some(&e)).await,
    }
}

/// The next poll, after `interval_ms` (which a `slow_down` lengthened), and no later than the
/// code's expiry (to say it expired).
async fn again(run: &Run, l: &Login, interval_ms: i64, error: Option<&str>) -> anyhow::Result<()> {
    let interval_ms = interval_ms.min(oauth::MAX_INTERVAL_SECS * 1000);
    sqlx::query(
        "UPDATE logins SET next_ms = $1, interval_ms = $2, error = $3 \
         WHERE id = $4 AND state = $5 AND lease_owner = $6",
    )
    .bind((now_ms() + interval_ms).min(l.expires_ms))
    .bind(interval_ms)
    .bind(error)
    .bind(&l.id)
    .bind(LoginState::Pending.as_str())
    .bind(&run.owner)
    .execute(&run.db.pool)
    .await?;
    Ok(())
}

/// Ends a login without a token: `credential.login_failed`, with the reason.
async fn finish(
    run: &Run,
    l: &Login,
    state: LoginState,
    error: Option<&str>,
) -> anyhow::Result<()> {
    let mut tx = run.db.begin().await?;
    if end(&mut tx, run, l, state, error).await? {
        emit(
            &mut tx,
            l.project.as_deref(),
            EventKind::CredentialLoginFailed,
            &l.id,
            json!({"app": l.app, "reason": state, "error": error, "credential": l.credential}),
            &l.actor,
        )
        .await?;
    }
    tx.commit().await?;
    run.db.events.notify_waiters();
    Ok(())
}

/// The login's end, if this run still holds it pending: the device code goes, and the code
/// the user entered and where (kept as `''`: the columns are `NOT NULL`).
async fn end(
    tx: &mut Tx<'_>,
    run: &Run,
    l: &Login,
    state: LoginState,
    error: Option<&str>,
) -> Result<bool, sqlx::Error> {
    Ok(sqlx::query(
        "UPDATE logins SET state = $1, error = $2, device_code = NULL, user_code = '', verification_uri = '', \
         finished_ms = $3, lease_until_ms = 0 \
         WHERE id = $4 AND state = $5 AND lease_owner = $6",
    )
    .bind(state.as_str())
    .bind(error)
    .bind(now_ms())
    .bind(&l.id)
    .bind(LoginState::Pending.as_str())
    .bind(&run.owner)
    .execute(&mut **tx)
    .await?
    .rows_affected()
        > 0)
}

/// The tokens as the Credential keeps them: its value (the access token in the slot's field,
/// sealed for the Credential) and its login's row (the refresh token, sealed for that row).
pub(super) struct Kept {
    pub value: String,
    pub refresh_token: Option<String>,
    pub access_expires_ms: Option<i64>,
    pub refresh_ms: Option<i64>,
}

impl Kept {
    pub(super) fn new(run: &Run, credential: &str, app: &App, t: &Tokens) -> Kept {
        let now = now_ms();
        let value = BTreeMap::from([(app.value_field().to_owned(), t.access_token.clone())]);
        let plain = serde_json::to_vec(&value).expect("JSON");
        let access_expires_ms = t.expires_in.map(|s| now + s * 1000);
        Kept {
            value: run.broker.vault.seal(credential, &plain),
            refresh_token: t.refresh_token.as_ref().map(|r| {
                run.broker
                    .vault
                    .seal(&refresh_token_aad(credential), r.as_bytes())
            }),
            access_expires_ms,
            // Without a refresh token, at its expiry: to say the login expired.
            refresh_ms: t.expires_in.map(|s| match t.refresh_token {
                Some(_) => refresh_at(&run.settings, now, s),
                None => now + s * 1000,
            }),
        }
    }
}

/// Approved: the Credential made, or its value and tokens replaced (bindings untouched), with
/// the login's end, in one transaction.
async fn complete(run: &Run, l: &Login, tokens: &Tokens) -> anyhow::Result<()> {
    let mut tx = run.db.begin().await?;
    // The app's row first: a change of its slot or field (or its deletion) checks whether a
    // login uses it holding this row, so it sees this login's Credential, or this sees the
    // change. The slot and field are read here, not before the request.
    let Some(app) =
        sqlx::query("UPDATE oauth_apps SET updated_ms = updated_ms WHERE name = $1 RETURNING *")
            .bind(&l.app)
            .fetch_optional(&mut *tx)
            .await?
            .as_ref()
            .map(App::from_row)
    else {
        drop(tx);
        return finish(run, l, LoginState::Failed, Some("the OAuth App is gone")).await;
    };
    let app = &app;
    if let Some(why) = standing(&mut tx, l).await? {
        drop(tx);
        return finish(run, l, LoginState::Failed, Some(why)).await;
    }
    // A new Credential queues behind the writers that delete what it names, as one made with
    // its value does (api::egress::credentials).
    if l.credential.is_none() {
        crate::egress::bump(&mut tx).await?;
    }
    if !end(&mut tx, run, l, LoginState::Completed, None).await? {
        return Ok(());
    }
    let made = match &l.credential {
        Some(c) => replace(&mut tx, run, c, app, tokens)
            .await?
            .then(|| c.clone()),
        None => create(&mut tx, run, l, app, tokens).await?,
    };
    let Some(credential) = made else {
        // The Credential cannot take it (revoked, or its slot is gone): the login fails.
        drop(tx);
        let why = match &l.credential {
            Some(_) => "the Credential was revoked or is another slot's",
            None => "the OAuth App's slot or field is not in the egress rulesets",
        };
        return finish(run, l, LoginState::Failed, Some(why)).await;
    };
    sqlx::query("UPDATE logins SET credential = $1 WHERE id = $2")
        .bind(&credential)
        .bind(&l.id)
        .execute(&mut *tx)
        .await?;
    if l.credential.is_none() {
        emit(
            &mut tx,
            l.project.as_deref(),
            EventKind::CredentialCreated,
            &credential,
            json!({"owner": l.authority(), "slot": app.slot, "shared": l.project.is_some(),
                   "held": true, "login": l.id}),
            &l.actor,
        )
        .await?;
    }
    emit(
        &mut tx,
        l.project.as_deref(),
        EventKind::CredentialLoginCompleted,
        &l.id,
        json!({"app": l.app, "credential": credential, "replaced": l.credential.is_some(),
               "expires_ms": tokens.expires_in.map(|s| now_ms() + s * 1000)}),
        &l.actor,
    )
    .await?;
    tx.commit().await?;
    run.db.events.notify_waiters();
    Ok(())
}

/// Whether the login's starter may still have what it started, read again at its completion:
/// its principal (and its token's holder) still enabled; for a Credential shared with a
/// project, the project still there and the starter still its admin (an operator has every
/// role); for a login again, the starter still the Credential's owner or an operator. Why not,
/// if not.
async fn standing(tx: &mut Tx<'_>, l: &Login) -> anyhow::Result<Option<&'static str>> {
    let holder = l.actor.holder.as_deref().unwrap_or_default();
    let rows =
        sqlx::query("SELECT id, operator, disabled FROM principals WHERE id = $1 OR id = $2")
            .bind(l.authority())
            .bind(holder)
            .fetch_all(&mut **tx)
            .await?;
    let operator = rows
        .iter()
        .find(|r| r.get::<String, _>(0) == l.authority())
        .map(|r| r.get::<i64, _>(1) != 0);
    let Some(operator) = operator else {
        return Ok(Some("the login's starter is gone"));
    };
    let enabled = |id: &str| {
        rows.iter()
            .any(|r| r.get::<String, _>(0) == id && r.get::<i64, _>(2) == 0)
    };
    if !enabled(l.authority()) || !enabled(holder) {
        return Ok(Some("the login's starter is disabled"));
    }
    // A login again: the Credential's own project (a revoked or missing one fails later).
    let project = match &l.credential {
        Some(c) => {
            let Some(r) = sqlx::query("SELECT owner, project FROM credentials WHERE id = $1")
                .bind(c)
                .fetch_optional(&mut **tx)
                .await?
            else {
                return Ok(None);
            };
            if !operator && r.get::<String, _>(0) != l.authority() {
                return Ok(Some(
                    "the login's starter may no longer replace the Credential",
                ));
            }
            r.get::<Option<String>, _>(1)
        }
        None => l.project.clone(),
    };
    let Some(project) = project else {
        return Ok(None);
    };
    if sqlx::query("SELECT id FROM projects WHERE id = $1")
        .bind(&project)
        .fetch_optional(&mut **tx)
        .await?
        .is_none()
    {
        return Ok(Some("the project is gone"));
    }
    let admin = sqlx::query("SELECT role FROM members WHERE project = $1 AND principal = $2")
        .bind(&project)
        .bind(l.authority())
        .fetch_optional(&mut **tx)
        .await?
        .is_some_and(|r| Role::parse(&r.get::<String, _>(0)) == Some(Role::Admin));
    if !operator && !admin {
        return Ok(Some("the login's starter is no longer the project's admin"));
    }
    Ok(None)
}

/// A login again: the value and the tokens of a Credential not revoked, of the app's slot.
/// Its row first, as revoking takes it (then its login's, then its value's).
async fn replace(
    tx: &mut Tx<'_>,
    run: &Run,
    credential: &str,
    app: &App,
    tokens: &Tokens,
) -> anyhow::Result<bool> {
    let held = sqlx::query(
        "UPDATE credentials SET revoked = revoked WHERE id = $1 AND revoked = 0 AND slot = $2 AND source = $3",
    )
    .bind(credential)
    .bind(&app.slot)
    .bind(&run.broker.source)
    .execute(&mut **tx)
    .await?
    .rows_affected();
    if held == 0 {
        return Ok(false);
    }
    let k = Kept::new(run, credential, app, tokens);
    // The lease goes too: a refresh under way cannot write the tokens this replaced.
    let n = sqlx::query(
        "UPDATE credential_logins SET app = $1, refresh_token = $2, access_expires_ms = $3, refresh_ms = $4, \
         state = $5, attempts = 0, last_error = NULL, lease_until_ms = 0, lease_owner = NULL, updated_ms = $6 \
         WHERE credential = $7",
    )
    .bind(&app.name)
    .bind(k.refresh_token.as_deref())
    .bind(k.access_expires_ms)
    .bind(k.refresh_ms)
    .bind(TokenState::Active.as_str())
    .bind(now_ms())
    .bind(credential)
    .execute(&mut **tx)
    .await?
    .rows_affected();
    if n == 0 {
        insert_login(tx, credential, app, &k).await?;
    }
    let n = sqlx::query("UPDATE credential_values SET sealed = $1 WHERE credential = $2")
        .bind(&k.value)
        .bind(credential)
        .execute(&mut **tx)
        .await?
        .rows_affected();
    if n == 0 {
        insert_value(tx, credential, &k).await?;
    }
    Ok(true)
}

async fn insert_login(
    tx: &mut Tx<'_>,
    credential: &str,
    app: &App,
    k: &Kept,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO credential_logins (credential, app, refresh_token, access_expires_ms, refresh_ms, state, \
         attempts, last_error, lease_until_ms, lease_owner, updated_ms) \
         VALUES ($1, $2, $3, $4, $5, $6, 0, NULL, 0, NULL, $7)",
    )
    .bind(credential)
    .bind(&app.name)
    .bind(k.refresh_token.as_deref())
    .bind(k.access_expires_ms)
    .bind(k.refresh_ms)
    .bind(TokenState::Active.as_str())
    .bind(now_ms())
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn insert_value(tx: &mut Tx<'_>, credential: &str, k: &Kept) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO credential_values (credential, sealed, created_ms) VALUES ($1, $2, $3)",
    )
    .bind(credential)
    .bind(&k.value)
    .bind(now_ms())
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Whether the app's `<ruleset>.<slot>` is in the egress rulesets now, its field still one of
/// the slot's `fields` (and none for a slot without), as when the app was registered.
async fn slot_exists(tx: &mut Tx<'_>, app: &App) -> Result<bool, sqlx::Error> {
    let Some((ruleset, name)) = app.slot.split_once('.') else {
        return Ok(false);
    };
    let body = sqlx::query("SELECT body FROM egress_resources WHERE kind = $1 AND name = $2")
        .bind(crate::egress::ResourceKind::Rulesets.as_str())
        .bind(ruleset)
        .fetch_optional(&mut **tx)
        .await?;
    let Some(slot) = body
        .and_then(|b| serde_json::from_str::<serde_json::Value>(&b.get::<String, _>(0)).ok())
        .and_then(|b| b["slots"].get(name).cloned())
    else {
        return Ok(false);
    };
    Ok(
        match (slot.get("fields").and_then(|f| f.as_object()), &app.field) {
            (None, None) => true,
            (Some(f), Some(field)) => f.contains_key(field),
            _ => false,
        },
    )
}

/// The new Credential: the login's starter's, personal or shared with the login's project, its
/// value held by towa-broker. Its ID, or none if the app's slot is gone.
async fn create(
    tx: &mut Tx<'_>,
    run: &Run,
    l: &Login,
    app: &App,
    tokens: &Tokens,
) -> anyhow::Result<Option<String>> {
    if !slot_exists(tx, app).await? {
        return Ok(None);
    }
    let id = crate::ids::new_id("crd");
    sqlx::query(
        "INSERT INTO credentials (id, owner, project, description, source, ref, slot, revoked, created_ms) \
         VALUES ($1, $2, $3, $4, $5, $1, $6, 0, $7)",
    )
    .bind(&id)
    .bind(l.authority())
    .bind(l.project.as_deref())
    .bind(&l.description)
    .bind(&run.broker.source)
    .bind(&app.slot)
    .bind(now_ms())
    .execute(&mut **tx)
    .await?;
    let k = Kept::new(run, &id, app, tokens);
    insert_login(tx, &id, app, &k).await?;
    insert_value(tx, &id, &k).await?;
    Ok(Some(id))
}
