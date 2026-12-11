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
    /// The longest wait between two tries of a refresh that failed for want of an answer (tried
    /// for as long as it takes: at most an hour, so that a login comes back soon after).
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

/// The longest wait between two tries of a failing refresh.
const MAX_BACKOFF_SECS: u64 = 3600;

/// The longest request: one run (one request) stays within its lease.
const MAX_TIMEOUT_SECS: u64 = 25;

impl Settings {
    pub fn bounded(mut self) -> Self {
        self.refresh_before_secs = self.refresh_before_secs.clamp(1, 24 * 3600);
        self.slow_down_secs = self.slow_down_secs.clamp(1, 60);
        self.timeout_secs = self.timeout_secs.clamp(1, MAX_TIMEOUT_SECS);
        self.max_backoff_secs = self.max_backoff_secs.clamp(1, MAX_BACKOFF_SECS);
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
    /// Why towa ended a login or stopped refreshing it, as its `error` says (the server's own
    /// refusals are its OAuth error codes instead).
    pub enum Failure {
        AppGone = "the OAuth App is gone",
        DeviceCodeSealed = "the device code does not open",
        RefreshTokenSealed = "the refresh token does not open",
        NoRefreshToken = "no refresh token",
        CredentialRevoked = "the Credential was revoked or is another slot's",
        SlotGone = "the OAuth App's slot or field is not in the egress rulesets",
        /// Read again at completion: the starter's principal is no more.
        StarterGone = "the login's starter is gone",
        /// The starter's principal (or its token's holder) was disabled.
        StarterDisabled = "the login's starter is disabled",
        /// A login again whose starter is neither the Credential's owner nor an operator now.
        NotOwner = "the login's starter may no longer replace the Credential",
        ProjectGone = "the project is gone",
        /// A shared Credential's login whose starter is no longer the project's admin.
        NotAdmin = "the login's starter is no longer the project's admin",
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
/// At most this many of them polling logins: the rest of the slots stay for refreshes, which a
/// crowd of pending logins (each up to a request's time) must not hold back past an expiry.
const MAX_LOGINS_RUNNING: usize = MAX_RUNNING / 2;

/// How many refreshes and how many logins to take now, `logins` and `refreshes` running:
/// refreshes first, logins in what is left of their half.
fn rooms(logins: usize, refreshes: usize) -> (usize, usize) {
    let free = MAX_RUNNING.saturating_sub(logins + refreshes);
    let refresh_room = free;
    let login_room = MAX_LOGINS_RUNNING.saturating_sub(logins).min(free);
    (refresh_room, login_room)
}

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

/// The runs under way, logins apart from refreshes.
struct Running {
    logins: tokio::task::JoinSet<()>,
    refreshes: tokio::task::JoinSet<()>,
}

impl Running {
    fn reap(&mut self) {
        while self.logins.try_join_next().is_some() {}
        while self.refreshes.try_join_next().is_some() {}
    }

    async fn join_all(&mut self) {
        while self.logins.join_next().await.is_some() {}
        while self.refreshes.join_next().await.is_some() {}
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
        let mut running = Running {
            logins: tokio::task::JoinSet::new(),
            refreshes: tokio::task::JoinSet::new(),
        };
        loop {
            let woken = db.events.notified();
            let owner = crate::ids::new_id("lease");
            running.reap();
            let base = Run {
                db: db.clone(),
                http: http.clone(),
                settings: settings.clone(),
                broker: broker.clone(),
                owner,
            };
            tick(&base, &mut running).await;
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
        let _ = tokio::time::timeout(grace, running.join_all()).await;
    });
    Task { handle, stop }
}

/// One look for what is due: the refreshes first, then the logins in their share of the slots.
async fn tick(base: &Run, running: &mut Running) {
    for kind in [Due::Refresh, Due::Login] {
        let (refresh_room, login_room) = rooms(running.logins.len(), running.refreshes.len());
        let (room, set) = match kind {
            Due::Refresh => (refresh_room, &mut running.refreshes),
            Due::Login => (login_room, &mut running.logins),
        };
        if room == 0 {
            continue;
        }
        let ids = match take(&base.db, kind, &base.owner, room).await {
            Ok(ids) => ids,
            Err(e) => {
                tracing::warn!(error = %e, "logins due");
                continue;
            }
        };
        for id in ids {
            let run = base.clone();
            set.spawn(async move {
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
}

/// What one run needs.
#[derive(Clone)]
pub struct Run {
    pub db: Db,
    pub http: reqwest::Client,
    pub settings: Arc<Settings>,
    pub broker: Arc<Broker>,
    /// The lease this run holds.
    pub owner: String,
}

impl Run {
    /// The lease renewed just before a request, if this run still holds it: its new end. A run
    /// that waited (for a pool connection, say) past its lease does not ask with what another
    /// run may have asked with already (a refresh token used twice expires the login).
    pub(crate) async fn renew(&self, due: Due, id: &str) -> anyhow::Result<Option<i64>> {
        let (table, key, _) = due.query();
        let now = now_ms();
        let until = now + LEASE_MS;
        let n = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE {table} SET lease_until_ms = $1 \
             WHERE {key} = $2 AND lease_owner = $3 AND lease_until_ms > $4"
        )))
        .bind(until)
        .bind(id)
        .bind(&self.owner)
        .bind(now)
        .execute(&self.db.pool)
        .await?
        .rows_affected();
        Ok((n > 0).then_some(until))
    }

    /// Writes what an endpoint answered, tried again while the tokens are still here (a refresh
    /// token or device code the server has used does not work twice), but only within the
    /// lease, which ends at `lease_until` (UNIX ms).
    pub(crate) async fn write<F, Fut>(&self, lease_until: i64, f: F) -> anyhow::Result<()>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = anyhow::Result<()>>,
    {
        write_within(lease_until - WRITE_MARGIN_MS, f).await
    }
}

/// How long before the lease's end the write gives up: another towa-api may take the row then.
const WRITE_MARGIN_MS: i64 = 5_000;

/// `f` tried until it succeeds, a few times with a wait that doubles, each try (a pool
/// connection's wait included) and each wait cut at `deadline` (UNIX ms). Past it, the answer
/// is lost: the next run finds the row as it was (docs/design/logins.md, "答えを失うとき").
async fn write_within<F, Fut>(deadline: i64, mut f: F) -> anyhow::Result<()>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<()>>,
{
    let left = || Duration::from_millis(u64::try_from(deadline - now_ms()).unwrap_or(0));
    let mut wait = Duration::from_millis(200);
    for n in 1..=WRITE_TRIES {
        if left().is_zero() {
            break;
        }
        match tokio::time::timeout(left(), f()).await {
            Ok(Ok(())) => return Ok(()),
            Ok(Err(e)) if n == WRITE_TRIES => return Err(e),
            Ok(Err(e)) => tracing::warn!(error = %e, "writing a login's answer: tried again"),
            Err(_) => break,
        }
        tokio::time::sleep(wait.min(left())).await;
        wait *= 2;
    }
    anyhow::bail!("the lease ran out before the answer was written: the answer is lost")
}

/// How often `write_within` tries at most (about 6 seconds in all).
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
            max_backoff_secs: 7 * 24 * 3600,
            ..Settings::default()
        }
        .bounded();
        assert_eq!(
            (b.timeout_secs, b.slow_down_secs, b.max_backoff_secs),
            (MAX_TIMEOUT_SECS, 1, MAX_BACKOFF_SECS)
        );
        assert_ne!(device_code_aad("x"), refresh_token_aad("x"));
        assert_ne!(refresh_token_aad("crd_a"), "crd_a");
    }

    #[test]
    fn logins_never_take_the_slots_kept_for_refreshes() {
        // Nothing running: all for refreshes, half at most for logins.
        assert_eq!(rooms(0, 0), (MAX_RUNNING, MAX_LOGINS_RUNNING));
        // Logins in their half: none more, and the other half still free for refreshes.
        assert_eq!(
            rooms(MAX_LOGINS_RUNNING, 0),
            (MAX_RUNNING - MAX_LOGINS_RUNNING, 0)
        );
        // Refreshes may take every slot; logins then wait.
        assert_eq!(rooms(0, MAX_RUNNING), (0, 0));
        assert_eq!(rooms(1, MAX_RUNNING - 2), (1, 1));
        assert_eq!(rooms(MAX_RUNNING, MAX_RUNNING), (0, 0));
    }

    #[tokio::test]
    async fn the_answers_write_stays_within_the_lease() {
        use std::sync::atomic::{AtomicU32, Ordering};
        // Failing every time: tried again, given up before the deadline.
        let tries = AtomicU32::new(0);
        let start = std::time::Instant::now();
        // Uncut, the tries would wait 3 seconds in all (200 + 400 + 800 + 1600 ms).
        let r = write_within(now_ms() + 1000, || async {
            tries.fetch_add(1, Ordering::SeqCst);
            anyhow::bail!("the database is away")
        })
        .await;
        assert!(r.is_err());
        assert!(
            start.elapsed() < Duration::from_millis(2500),
            "{:?}",
            start.elapsed()
        );
        assert!((2..WRITE_TRIES).contains(&tries.load(Ordering::SeqCst)));
        // A try that never ends (a pool connection never given): cut at the deadline.
        let start = std::time::Instant::now();
        let r = write_within(now_ms() + 300, std::future::pending).await;
        assert!(r.unwrap_err().to_string().contains("lost"));
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "{:?}",
            start.elapsed()
        );
        // The deadline passed already: not tried at all.
        let tries = AtomicU32::new(0);
        let r = write_within(now_ms() - 1, || async {
            tries.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
        .await;
        assert!(r.is_err() && tries.load(Ordering::SeqCst) == 0);
        // Ending on the second try.
        let tries = AtomicU32::new(0);
        let r = write_within(now_ms() + 5000, || async {
            match tries.fetch_add(1, Ordering::SeqCst) {
                0 => anyhow::bail!("once"),
                _ => Ok(()),
            }
        })
        .await;
        assert!(r.is_ok() && tries.load(Ordering::SeqCst) == 2);
    }
}
