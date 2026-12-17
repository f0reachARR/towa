//! Webhooks (stage 2e, docs/design/webhooks.md): a project's events, POSTed one by one in order
//! to a URL its admin registered, signed as Standard Webhooks sign them, again until answered.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::Row;

use crate::db::{Db, now_ms};
use crate::events::{Actor, Event, EventKind, emit, from_row};
use crate::lease::{LEASE_MS, Leased};
use crate::vault::Vault;

/// What the operator decides about webhooks (`[webhooks]` in towa-api's configuration).
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// Lets webhooks go to loopback, private, link-local and other internal addresses. Off:
    /// a project admin could otherwise make towa-api send to what only it reaches.
    #[serde(default)]
    pub allow_private: bool,
    /// A webhook failing this long is turned off (`webhook.disabled`).
    #[serde(default = "default_disable_after")]
    pub disable_after_secs: u64,
    /// One delivery's time.
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,
    /// The longest wait between two tries.
    #[serde(default = "default_max_backoff")]
    pub max_backoff_secs: u64,
}

fn default_disable_after() -> u64 {
    3 * 24 * 3600
}
fn default_timeout() -> u64 {
    10
}
fn default_max_backoff() -> u64 {
    300
}

impl Settings {
    /// The settings within what delivery keeps to: a run and one try more stay within a lease.
    pub fn bounded(mut self) -> Self {
        self.timeout_secs = self.timeout_secs.clamp(1, MAX_TIMEOUT_SECS);
        self.max_backoff_secs = self.max_backoff_secs.clamp(1, 24 * 3600);
        self.disable_after_secs = self.disable_after_secs.clamp(1, 365 * 24 * 3600);
        self
    }
}

/// The longest try: `RUN_MS` and one try more are within `LEASE_MS`.
const MAX_TIMEOUT_SECS: u64 = 25;

impl Default for Settings {
    fn default() -> Self {
        Settings {
            allow_private: false,
            disable_after_secs: default_disable_after(),
            timeout_secs: default_timeout(),
            max_backoff_secs: default_max_backoff(),
        }
    }
}

/// The prefix of a signing secret (Standard Webhooks).
pub const SECRET_PREFIX: &str = "whsec_";
const SECRET_BYTES: usize = 32;
/// The signature scheme's identifier: HMAC-SHA256 (Standard Webhooks' `v1`).
const SIGNATURE_SCHEME: &str = "v1";
/// A kind pattern ending in this matches the kinds starting with what is before it.
pub const KIND_WILDCARD: char = '*';
/// One run of a webhook stops after this long, so that it keeps its lease (`LEASE_MS`: another
/// towa-api takes it over after).
const RUN_MS: i64 = 30_000;
const PAGE: i64 = 100;
/// At most this many webhooks delivered at once (each holds a connection to its receiver and,
/// at its start and its end, one to the database): the rest wait for a later look, their
/// leases untaken.
const MAX_RUNNING: usize = 16;

/// Webhooks due: enabled, their wait after a failure over, and an event of their project after
/// their cursor. The longest waiting first.
const LEASED: Leased = Leased {
    table: "webhooks",
    key: "id",
    due: "enabled = 1 AND next_ms <= $1 \
          AND EXISTS (SELECT 1 FROM events e WHERE e.project = webhooks.project AND e.seq > webhooks.cursor)",
    state: None,
    order: "next_ms",
};

/// A new signing secret, as given to the webhook's owner once.
pub fn new_secret() -> String {
    let mut key = [0u8; SECRET_BYTES];
    getrandom::fill(&mut key).expect("random");
    format!("{SECRET_PREFIX}{}", B64.encode(key))
}

/// The secret as it is kept: sealed when towa-api has the broker's keys, as it is otherwise
/// (docs/design/webhooks.md).
pub fn keep_secret(vault: Option<&Vault>, webhook: &str, secret: &str) -> String {
    match vault {
        Some(v) => v.seal(webhook, secret.as_bytes()),
        None => secret.to_owned(),
    }
}

fn kept_secret(vault: Option<&Vault>, webhook: &str, kept: &str) -> anyhow::Result<String> {
    if kept.starts_with(SECRET_PREFIX) {
        return Ok(kept.to_owned());
    }
    let v = vault
        .ok_or_else(|| anyhow::anyhow!("the secret is sealed and towa-api has no broker keys"))?;
    let b = v
        .open(webhook, kept)
        .map_err(|e| anyhow::anyhow!("the secret cannot be opened: {e:?}"))?;
    Ok(String::from_utf8(b)?)
}

/// `v1,<base64 HMAC-SHA256 of "id.timestamp.body">` (Standard Webhooks).
pub fn sign(secret: &str, id: &str, timestamp: i64, body: &[u8]) -> anyhow::Result<String> {
    let key = B64.decode(
        secret
            .strip_prefix(SECRET_PREFIX)
            .ok_or_else(|| anyhow::anyhow!("not a signing secret"))?,
    )?;
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &key);
    let mut msg = format!("{id}.{timestamp}.").into_bytes();
    msg.extend_from_slice(body);
    let tag = ring::hmac::sign(&key, &msg);
    Ok(format!("{SIGNATURE_SCHEME},{}", B64.encode(tag.as_ref())))
}

/// Whether a kind pattern list takes `kind`: every kind when empty.
pub fn takes(kinds: &[String], kind: &str) -> bool {
    kinds.is_empty()
        || kinds.iter().any(|k| match k.strip_suffix(KIND_WILDCARD) {
            Some(prefix) => kind.starts_with(prefix),
            None => k == kind,
        })
}

/// Addresses no webhook goes to unless the operator allows: towa-api's own host and networks.
pub fn internal(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(a) => {
            let o = a.octets();
            o[0] == 0 // this network
                || a.is_loopback()
                || a.is_private()
                || a.is_link_local()
                || a.is_multicast()
                || a.is_documentation()
                || o[0] >= 240 // reserved, broadcast
                || (o[0] == 100 && (o[1] & 0xc0) == 64) // shared address space
                || (o[0] == 192 && o[1] == 0 && o[2] == 0) // IETF protocol assignments
                || (o[0] == 198 && (o[1] & 0xfe) == 18) // benchmarking
        }
        IpAddr::V6(a) => {
            let s = a.segments();
            let v4 = |hi: u16, lo: u16| {
                IpAddr::V4(std::net::Ipv4Addr::from(
                    (u32::from(hi) << 16) | u32::from(lo),
                ))
            };
            // IPv4 inside IPv6 leads there: mapped, compatible (::a.b.c.d), NAT64, 6to4.
            if let Some(m) = a.to_ipv4_mapped() {
                return internal(IpAddr::V4(m));
            }
            if s[..6] == [0; 6] || s[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
                return internal(v4(s[6], s[7]));
            }
            if s[0] == 0x2002 {
                return internal(v4(s[1], s[2]));
            }
            a.is_multicast()
                || (s[0] == 0x64 && s[1] == 0xff9b && s[2] == 1) // local-use NAT64
                || (s[0] & 0xfe00) == 0xfc00 // unique local
                || (s[0] & 0xffc0) == 0xfe80 // link local
                || (s[0] & 0xffc0) == 0xfec0 // site local
        }
    }
}

/// Checks a webhook URL as registered: http or https, a host, no credentials in it; and, unless
/// the operator allows, no internal address (by name, it is checked again at each delivery).
pub fn check_url(settings: &Settings, url: &str) -> Result<reqwest::Url, String> {
    let u = reqwest::Url::parse(url).map_err(|e| format!("not a URL: {e}"))?;
    if u.scheme() != "http" && u.scheme() != "https" {
        return Err("http or https only".into());
    }
    if !u.username().is_empty() || u.password().is_some() {
        return Err("no user or password in the URL".into());
    }
    match u.host() {
        None => return Err("no host".into()),
        Some(url::Host::Ipv4(a)) if !settings.allow_private && internal(IpAddr::V4(a)) => {
            return Err("an internal address (the operator's allow_private is off)".into());
        }
        Some(url::Host::Ipv6(a)) if !settings.allow_private && internal(IpAddr::V6(a)) => {
            return Err("an internal address (the operator's allow_private is off)".into());
        }
        _ => {}
    }
    Ok(u)
}

/// Names resolved without the internal addresses (unless allowed), so that a name does not
/// lead a delivery inside after it was registered.
struct Resolver {
    allow_private: bool,
}

impl reqwest::dns::Resolve for Resolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let allow = self.allow_private;
        Box::pin(async move {
            let addrs: Vec<SocketAddr> = tokio::net::lookup_host((name.as_str(), 0))
                .await?
                .filter(|a| allow || !internal(a.ip()))
                .collect();
            if addrs.is_empty() {
                return Err(format!("{}: no address webhooks may go to", name.as_str()).into());
            }
            Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// Delivers the webhooks of every project, in the background, until aborted. The broker's keys
/// open the secrets sealed with them.
pub fn spawn(
    db: Db,
    settings: Settings,
    broker: Option<Arc<crate::broker::Broker>>,
) -> tokio::task::JoinHandle<()> {
    let settings = settings.bounded();
    tokio::spawn(async move {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .timeout(Duration::from_secs(settings.timeout_secs))
            .dns_resolver(Arc::new(Resolver {
                allow_private: settings.allow_private,
            }))
            .user_agent("towa-webhooks")
            .build()
            .expect("an HTTP client");
        // Each run's lease is its own: a run outliving its lease cannot release or move another.
        let mut running = tokio::task::JoinSet::new();
        loop {
            let woken = db.events.notified();
            let owner = crate::ids::new_id("lease");
            while running.try_join_next().is_some() {}
            let room = MAX_RUNNING.saturating_sub(running.len());
            let ids = match LEASED.take(&db, &owner, room).await {
                Ok(ids) => ids,
                Err(e) => {
                    tracing::warn!(error = %e, "webhooks due");
                    vec![]
                }
            };
            for id in ids {
                let (db, http, settings, broker, owner) = (
                    db.clone(),
                    http.clone(),
                    settings.clone(),
                    broker.clone(),
                    owner.clone(),
                );
                running.spawn(async move {
                    let vault = broker.as_deref().map(|b| &b.vault);
                    if let Err(e) = run(&db, &http, &settings, vault, &id, &owner).await {
                        // Tried again later, as a failed delivery is: not every second.
                        tracing::warn!(webhook = %id, error = %e, "delivering a webhook");
                        let _ =
                            failed(&db, &settings, &id, &owner, &format!("towa-api: {e}")).await;
                    }
                    let _ = LEASED.release(&db, &id, &owner).await;
                });
            }
            tokio::select! {
                _ = woken => {}
                _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            }
        }
    })
}

/// Delivers a webhook's events after its cursor, in order, until one fails, none is left, the
/// run's time is up, or the webhook is no longer as read (disabled, deleted, changed, taken over).
async fn run(
    db: &Db,
    http: &reqwest::Client,
    settings: &Settings,
    vault: Option<&Vault>,
    id: &str,
    owner: &str,
) -> anyhow::Result<()> {
    let started = now_ms();
    let Some(w) =
        sqlx::query("SELECT * FROM webhooks WHERE id = $1 AND enabled = 1 AND lease_owner = $2")
            .bind(id)
            .bind(owner)
            .fetch_optional(&db.pool)
            .await?
    else {
        return Ok(());
    };
    let project: String = w.get("project");
    let url: String = w.get("url");
    let kinds_text: String = w.get("kinds");
    let kinds: Vec<String> = serde_json::from_str(&kinds_text).unwrap_or_default();
    let secret = kept_secret(vault, id, &w.get::<String, _>("secret"))?;
    if let Err(e) = check_url(settings, &url) {
        // Registered while the operator allowed what it no longer does.
        return failed(db, settings, id, owner, &format!("the URL: {e}")).await;
    }
    let mut cursor: i64 = w.get("cursor");
    loop {
        let rows = sqlx::query(
            "SELECT * FROM events WHERE project = $1 AND seq > $2 ORDER BY seq LIMIT $3",
        )
        .bind(&project)
        .bind(cursor)
        .bind(PAGE)
        .fetch_all(&db.pool)
        .await?;
        if rows.is_empty() {
            return Ok(());
        }
        // Events the webhook does not take move the cursor with the next delivery, or once at
        // the page's end: not one write each.
        let mut moved = false;
        for r in &rows {
            let e = from_row(r);
            if !takes(&kinds, &e.kind) {
                cursor = e.seq;
                moved = true;
                continue;
            }
            if let Err(err) = deliver(http, &url, &secret, &e).await {
                // The events before it, not taken, are past (the failures counted as they were),
                // while the webhook is as read: kinds changed meanwhile may take them.
                if moved {
                    sqlx::query(
                        "UPDATE webhooks SET cursor = $1 WHERE id = $2 AND cursor < $1 AND enabled = 1 \
                         AND lease_owner = $3 AND url = $4 AND kinds = $5",
                    )
                    .bind(cursor)
                    .bind(id)
                    .bind(owner)
                    .bind(&url)
                    .bind(&kinds_text)
                    .execute(&db.pool)
                    .await?;
                }
                return failed(db, settings, id, owner, &err).await;
            }
            cursor = e.seq;
            moved = false;
            if !advance(db, id, owner, &url, &kinds_text, cursor).await?
                || now_ms() - started > RUN_MS
            {
                return Ok(());
            }
        }
        if moved && !advance(db, id, owner, &url, &kinds_text, cursor).await? {
            return Ok(());
        }
        if now_ms() - started > RUN_MS {
            return Ok(());
        }
    }
}

/// The cursor at `cursor` and a success at once, the lease held longer: only while this run
/// holds it and the webhook is as read (`url`, `kinds`). False when it no longer is. Due again
/// from now (`next_ms`), not from 0: webhooks due are taken longest waiting first, and one just
/// run goes after those that wait.
async fn advance(
    db: &Db,
    id: &str,
    owner: &str,
    url: &str,
    kinds: &str,
    cursor: i64,
) -> anyhow::Result<bool> {
    let now = now_ms();
    let held = sqlx::query(
        "UPDATE webhooks SET cursor = $1, attempts = 0, failing_since_ms = NULL, last_error = NULL, next_ms = $7, \
         lease_until_ms = $2 WHERE id = $3 AND cursor < $1 AND enabled = 1 AND lease_owner = $4 AND url = $5 AND kinds = $6",
    )
    .bind(cursor)
    .bind(now + LEASE_MS)
    .bind(id)
    .bind(owner)
    .bind(url)
    .bind(kinds)
    .bind(now)
    .execute(&db.pool)
    .await?
    .rows_affected();
    Ok(held > 0)
}

/// One event, POSTed: a 2xx answer is a delivery; anything else, or none, is to be tried again.
async fn deliver(http: &reqwest::Client, url: &str, secret: &str, e: &Event) -> Result<(), String> {
    let body = serde_json::to_vec(&json!({"type": e.kind, "data": e})).expect("JSON");
    // The same for every try of this event, so that a receiver can drop one it already took.
    let msg_id = format!("evt_{}", e.seq);
    let ts = now_ms() / 1000;
    let signature = sign(secret, &msg_id, ts, &body).map_err(|e| e.to_string())?;
    let r = http
        .post(url)
        .header("content-type", "application/json")
        .header("webhook-id", &msg_id)
        .header("webhook-timestamp", ts.to_string())
        .header("webhook-signature", signature)
        .body(body)
        .send()
        .await
        // Without the URL: it may be a capability, and errors reach the project's events.
        .map_err(|e| format!("{:#}", e.without_url()))?;
    if r.status().is_success() {
        Ok(())
    } else {
        Err(format!("answered {}", r.status()))
    }
}

/// A failed try: the next after a wait that doubles (to `max_backoff_secs`); turned off when
/// failing for `disable_after_secs`. Nothing, if the run no longer holds an enabled webhook.
async fn failed(
    db: &Db,
    settings: &Settings,
    id: &str,
    owner: &str,
    error: &str,
) -> anyhow::Result<()> {
    let now = now_ms();
    let Some(r) = sqlx::query(
        "SELECT attempts, failing_since_ms, project FROM webhooks WHERE id = $1 AND enabled = 1 AND lease_owner = $2",
    )
    .bind(id)
    .bind(owner)
    .fetch_optional(&db.pool)
    .await?
    else {
        return Ok(());
    };
    let project: String = r.get(2);
    let attempts: i64 = r.get::<i64, _>(0) + 1;
    let since = r.get::<Option<i64>, _>(1).unwrap_or(now);
    let wait = crate::lease::backoff_ms(attempts, settings.max_backoff_secs as i64 * 1000);
    let error: String = error.chars().take(500).collect();
    let off = now - since >= settings.disable_after_secs as i64 * 1000;
    let mut tx = db.begin().await?;
    let n = sqlx::query(
        "UPDATE webhooks SET attempts = $1, failing_since_ms = $2, last_error = $3, next_ms = $4, enabled = $5 \
         WHERE id = $6 AND enabled = 1 AND lease_owner = $7",
    )
    .bind(attempts)
    .bind(since)
    .bind(&error)
    .bind(now + wait)
    .bind(i64::from(!off))
    .bind(id)
    .bind(owner)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if off && n > 0 {
        emit(
            &mut tx,
            Some(&project),
            EventKind::WebhookDisabled,
            id,
            json!({"failing_since_ms": since, "attempts": attempts, "error": error}),
            &Actor::default(),
        )
        .await?;
    }
    tx.commit().await?;
    if off && n > 0 {
        db.events.appended();
    }
    Ok(())
}

/// A webhook's row as the API shows it (never its secret).
pub fn json(r: &sqlx::any::AnyRow) -> Value {
    json!({
        "id": r.get::<String, _>("id"),
        "project": r.get::<String, _>("project"),
        "url": r.get::<String, _>("url"),
        "kinds": serde_json::from_str::<Value>(&r.get::<String, _>("kinds")).unwrap_or(json!([])),
        "description": r.get::<String, _>("description"),
        "enabled": r.get::<i64, _>("enabled") != 0,
        "cursor": r.get::<i64, _>("cursor"),
        "attempts": r.get::<i64, _>("attempts"),
        "failing_since_ms": r.get::<Option<i64>, _>("failing_since_ms"),
        "last_error": r.get::<Option<String>, _>("last_error"),
        "next_ms": r.get::<i64, _>("next_ms"),
        "created_ms": r.get::<i64, _>("created_ms"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The example of the Standard Webhooks specification's reference libraries.
    #[test]
    fn signs_as_standard_webhooks_does() {
        let secret = "whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw";
        let body = br#"{"test": 2432232314}"#;
        assert_eq!(
            sign(secret, "msg_p5jXN8AQM9LWM0D4loKWxJek", 1614265330, body).unwrap(),
            "v1,g0hM9SsE+OTPJTGt/tmIKtSyZlE3uFJELVlNIOLJ1OE="
        );
    }

    #[test]
    fn kinds_and_addresses() {
        let k = vec!["machine.egress_*".to_owned(), "webhook.disabled".to_owned()];
        assert!(takes(&k, "machine.egress_denied"));
        assert!(takes(&k, "webhook.disabled"));
        assert!(!takes(&k, "machine.created"));
        assert!(takes(&[], "anything"));
        for a in [
            "127.0.0.1",
            "10.1.2.3",
            "169.254.169.254",
            "100.64.0.1",
            "::1",
            "fd00::1",
            "::ffff:192.168.0.1",
            "0.0.0.0",
        ] {
            assert!(internal(a.parse().unwrap()), "{a}");
        }
        for a in [
            "8.8.8.8",
            "2001:4860:4860::8888",
            "64:ff9b::808:808",
            "2002:808:808::",
        ] {
            assert!(!internal(a.parse().unwrap()), "{a}");
        }
        let s = Settings::default();
        assert!(check_url(&s, "http://127.0.0.1:8080/x").is_err());
        assert!(check_url(&s, "http://[::1]/x").is_err());
        assert!(check_url(&s, "ftp://example.com/").is_err());
        assert!(check_url(&s, "https://u:p@example.com/").is_err());
        assert!(check_url(&s, "https://hooks.example.com/towa").is_ok());
        let open = Settings {
            allow_private: true,
            ..Settings::default()
        };
        assert!(check_url(&open, "http://127.0.0.1:8080/x").is_ok());
    }
}
