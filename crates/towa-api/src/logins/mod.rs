//! Logins outside the machine (stage 2g, docs/design/logins.md): towa-api runs an OAuth App's
//! device flow, keeps the access token as a Credential's value and the refresh token beside
//! it, both sealed with towa-broker's keys, and refreshes the access token before it expires.
//!
//! A background task, as webhooks' is: each pending login and each due refresh is held for one
//! run by a lease (`lease_until_ms`, `lease_owner`), so that of several towa-api one only asks.
//! No transaction is open while an endpoint is asked; what it answered is written in one,
//! fenced by the lease.

pub mod device;
pub mod oauth;
pub mod refresh;

use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use sqlx::Row;

use crate::broker::Broker;
use crate::db::{Db, now_ms};

/// What the operator decides about logins (`[logins]` in towa-api's configuration).
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// Lets an OAuth App's endpoints be http: for tests and a fake GitHub only.
    #[serde(default)]
    pub allow_http: bool,
    /// How long before an access token's expiry it is refreshed (never more than half its life).
    #[serde(default = "default_refresh_before")]
    pub refresh_before_secs: u64,
    /// What a `slow_down` adds to a login's polling interval (RFC 8628: 5 seconds).
    #[serde(default = "default_slow_down")]
    pub slow_down_secs: u64,
    /// One request's time.
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,
    /// The longest wait between two tries of a refresh that failed for want of an answer.
    #[serde(default = "default_max_backoff")]
    pub max_backoff_secs: u64,
}

fn default_refresh_before() -> u64 {
    600
}
fn default_slow_down() -> u64 {
    5
}
fn default_timeout() -> u64 {
    10
}
fn default_max_backoff() -> u64 {
    300
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            allow_http: false,
            refresh_before_secs: default_refresh_before(),
            slow_down_secs: default_slow_down(),
            timeout_secs: default_timeout(),
            max_backoff_secs: default_max_backoff(),
        }
    }
}

/// The longest request: one run (one request) stays within its lease.
const MAX_TIMEOUT_SECS: u64 = 25;

impl Settings {
    pub fn bounded(mut self) -> Self {
        self.refresh_before_secs = self.refresh_before_secs.clamp(1, 24 * 3600);
        self.slow_down_secs = self.slow_down_secs.clamp(1, 60);
        self.timeout_secs = self.timeout_secs.clamp(1, MAX_TIMEOUT_SECS);
        self.max_backoff_secs = self.max_backoff_secs.clamp(1, 24 * 3600);
        self
    }
}

crate::str_enum! {
    /// Where a login (`/v1/logins/{id}`) is.
    pub enum LoginState {
        /// Waiting for the user to enter the code.
        Pending = "pending",
        /// The Credential has the token.
        Completed = "completed",
        Denied = "denied",
        /// The code expired before it was entered.
        Expired = "expired",
        /// Refused otherwise, or the Credential could not take the token.
        Failed = "failed",
    }
}

crate::str_enum! {
    /// Whether a Credential's login still refreshes (`credential_logins.state`).
    pub enum TokenState {
        Active = "active",
        /// The refresh token was refused (or there is none and the access token expired):
        /// a new login brings it back.
        Expired = "expired",
    }
}

/// How long one towa-api holds a login or a refresh (docs/design/logins.md).
const LEASE_MS: i64 = 60_000;
/// How often the task looks for what is due when nothing wakes it.
const TICK: Duration = Duration::from_millis(500);

/// The associated data a `device_code` is sealed with: its login's row, and not a value's.
pub fn device_code_aad(login: &str) -> String {
    format!("{login}/device_code")
}

/// The associated data a refresh token is sealed with: its Credential's row, and not its value's
/// (a value is sealed for the Credential's ID alone).
pub fn refresh_token_aad(credential: &str) -> String {
    format!("{credential}/refresh_token")
}

/// The least time between two refreshes of a login (a token that expires within it is
/// refreshed at its expiry).
const MIN_REFRESH_GAP_MS: i64 = 2_000;

/// When to refresh an access token that expires `expires_in` seconds from `now`:
/// `refresh_before_secs` before, but never in its first half, nor sooner than
/// `MIN_REFRESH_GAP_MS` (a short-lived token is not refreshed on every tick).
pub fn refresh_at(settings: &Settings, now: i64, expires_in: i64) -> i64 {
    let life = expires_in
        .clamp(0, oauth::MAX_EXPIRES_IN_SECS)
        .saturating_mul(1000);
    let before = (settings.refresh_before_secs as i64 * 1000).min(life / 2);
    now + (life - before).max(MIN_REFRESH_GAP_MS.min(life))
}

/// At most this many runs at once (each holds a pool connection at its start and its end):
/// the rest wait for a later tick, their leases untaken.
const MAX_RUNNING: usize = 8;

/// The background task: `stop` lets the runs under way end (a refresh cut between the
/// server's answer and its write loses the login), `abort` does not.
pub struct Task {
    handle: tokio::task::JoinHandle<()>,
    stop: tokio::sync::watch::Sender<bool>,
}

impl Task {
    pub fn abort(&self) {
        self.handle.abort();
    }

    /// Takes nothing more and waits for the runs under way (each bounded by its request's
    /// time), then ends.
    pub async fn stop(self) {
        let _ = self.stop.send(true);
        let _ = self.handle.await;
    }
}

/// Polls the pending logins and refreshes the access tokens due, in the background, until
/// aborted. Without towa-broker's keys there are no logins, and it ends at once.
pub fn spawn(db: Db, settings: Settings, broker: Option<Arc<Broker>>) -> Task {
    let settings = Arc::new(settings.bounded());
    let (stop, mut stopped) = tokio::sync::watch::channel(false);
    let handle = tokio::spawn(async move {
        let Some(broker) = broker else { return };
        let http = oauth::client(&settings);
        let mut running = tokio::task::JoinSet::new();
        loop {
            let woken = db.events.notified();
            let owner = crate::ids::new_id("lease");
            while running.try_join_next().is_some() {}
            for kind in [Due::Login, Due::Refresh] {
                let room = MAX_RUNNING.saturating_sub(running.len());
                if room == 0 {
                    break;
                }
                let ids = match take(&db, kind, &owner, room).await {
                    Ok(ids) => ids,
                    Err(e) => {
                        tracing::warn!(error = %e, "logins due");
                        continue;
                    }
                };
                for id in ids {
                    let run = Run {
                        db: db.clone(),
                        http: http.clone(),
                        settings: settings.clone(),
                        broker: broker.clone(),
                        owner: owner.clone(),
                    };
                    running.spawn(async move {
                        let r = match kind {
                            Due::Login => device::poll(&run, &id).await,
                            Due::Refresh => refresh::run(&run, &id).await,
                        };
                        if let Err(e) = r {
                            tracing::warn!(id = %id, error = %e, "a login");
                        }
                        let _ = release(&run.db, kind, &id, &run.owner).await;
                    });
                }
            }
            tokio::select! {
                _ = woken => {}
                _ = tokio::time::sleep(TICK) => {}
                // Only `stop`: a Task dropped (its sender gone) keeps running, as a
                // JoinHandle dropped does.
                Ok(()) = stopped.changed() => break,
            }
        }
        // Stopping: the runs under way end within their request's time and a write.
        let grace = Duration::from_secs(settings.timeout_secs + 10);
        let _ = tokio::time::timeout(grace, async {
            while running.join_next().await.is_some() {}
        })
        .await;
    });
    Task { handle, stop }
}

/// What one run needs.
pub struct Run {
    pub db: Db,
    pub http: reqwest::Client,
    pub settings: Arc<Settings>,
    pub broker: Arc<Broker>,
    /// The lease this run holds.
    pub owner: String,
}

impl Run {
    /// The lease renewed just before a request, if this run still holds it: a run that waited
    /// (for a pool connection, say) past its lease does not ask with what another run may have
    /// asked with already (a refresh token used twice expires the login).
    pub(crate) async fn renew(&self, due: Due, id: &str) -> anyhow::Result<bool> {
        let (table, key, _) = due.query();
        let now = now_ms();
        Ok(sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE {table} SET lease_until_ms = $1 \
             WHERE {key} = $2 AND lease_owner = $3 AND lease_until_ms > $4"
        )))
        .bind(now + LEASE_MS)
        .bind(id)
        .bind(&self.owner)
        .bind(now)
        .execute(&self.db.pool)
        .await?
        .rows_affected()
            > 0)
    }

    /// Writes what an endpoint answered, tried again a few times while the tokens are still
    /// here: a refresh token or device code the server has used does not work twice.
    pub(crate) async fn write<F, Fut>(&self, mut f: F) -> anyhow::Result<()>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = anyhow::Result<()>>,
    {
        let mut wait = Duration::from_millis(200);
        for _ in 0..WRITE_TRIES - 1 {
            match f().await {
                Ok(()) => return Ok(()),
                Err(e) => {
                    tracing::warn!(error = %e, "writing a login's answer: tried again");
                    tokio::time::sleep(wait).await;
                    wait *= 2;
                }
            }
        }
        f().await
    }
}

/// How often `Run::write` tries (about 6 seconds in all, well within the lease).
const WRITE_TRIES: u32 = 5;

#[derive(Clone, Copy)]
pub(crate) enum Due {
    /// A pending login to poll (`logins`).
    Login,
    /// An access token to refresh (`credential_logins`).
    Refresh,
}

impl Due {
    /// The table, its key, and the condition of a row due.
    fn query(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Due::Login => ("logins", "id", "state = $2 AND next_ms <= $1"),
            Due::Refresh => (
                "credential_logins",
                "credential",
                "state = $2 AND refresh_ms IS NOT NULL AND refresh_ms <= $1",
            ),
        }
    }

    fn state(self) -> &'static str {
        match self {
            Due::Login => LoginState::Pending.as_str(),
            Due::Refresh => TokenState::Active.as_str(),
        }
    }
}

/// At most `room` rows due now, each held for one run. The lease is taken only if the row is
/// still due: another towa-api may have run it (and set its next time) since it was read.
async fn take(db: &Db, due: Due, owner: &str, room: usize) -> anyhow::Result<Vec<String>> {
    let (table, key, cond) = due.query();
    let now = now_ms();
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {key} FROM {table} WHERE {cond} AND lease_until_ms <= $1 ORDER BY {key} LIMIT {room}"
    )))
    .bind(now)
    .bind(due.state())
    .fetch_all(&db.pool)
    .await?;
    let mut out = vec![];
    for r in rows {
        let id: String = r.get(0);
        let n = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE {table} SET lease_until_ms = $3, lease_owner = $4 \
             WHERE {key} = $5 AND {cond} AND lease_until_ms <= $1"
        )))
        .bind(now)
        .bind(due.state())
        .bind(now + LEASE_MS)
        .bind(owner)
        .bind(&id)
        .execute(&db.pool)
        .await?
        .rows_affected();
        if n > 0 {
            out.push(id);
        }
    }
    Ok(out)
}

async fn release(db: &Db, due: Due, id: &str, owner: &str) -> anyhow::Result<()> {
    let (table, key, _) = due.query();
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE {table} SET lease_until_ms = 0 WHERE {key} = $1 AND lease_owner = $2"
    )))
    .bind(id)
    .bind(owner)
    .execute(&db.pool)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refreshed_before_expiry_never_in_the_first_half() {
        let s = Settings::default();
        // GitHub's 8 hours: 10 minutes before.
        assert_eq!(refresh_at(&s, 0, 8 * 3600), (8 * 3600 - 600) * 1000);
        // A token of a minute: at half its life.
        assert_eq!(refresh_at(&s, 1000, 60), 1000 + 30_000);
        // A token of a second: at its expiry, not every half second.
        assert_eq!(refresh_at(&s, 1000, 1), 1000 + 1000);
        assert_eq!(refresh_at(&s, 1000, 3), 1000 + 2000);
        assert_eq!(
            refresh_at(&s, 0, i64::MAX),
            refresh_at(&s, 0, oauth::MAX_EXPIRES_IN_SECS)
        );
        let b = Settings {
            timeout_secs: 999,
            slow_down_secs: 0,
            ..Settings::default()
        }
        .bounded();
        assert_eq!((b.timeout_secs, b.slow_down_secs), (MAX_TIMEOUT_SECS, 1));
        assert_ne!(device_code_aad("x"), refresh_token_aad("x"));
        assert_ne!(refresh_token_aad("crd_a"), "crd_a");
    }
}
