//! What towa-api asks an OAuth App's endpoints (RFC 8628's device flow and RFC 6749's refresh),
//! as GitHub answers them: JSON on `Accept: application/json`, and errors as an `error` field,
//! with HTTP 200 as often as with 4xx.
//!
//! Neither a body nor a token ever goes into an error message: only an OAuth error code,
//! cleaned, or the HTTP status.

use std::time::Duration;

use serde_json::Value;
use sqlx::Row;

use super::Settings;

/// GitHub's device authorization endpoint, an OAuth App's default.
pub const DEFAULT_DEVICE_AUTHORIZATION_URL: &str = "https://github.com/login/device/code";
/// GitHub's token endpoint, an OAuth App's default.
pub const DEFAULT_TOKEN_URL: &str = "https://github.com/login/oauth/access_token";
/// The device flow's grant (RFC 8628).
pub const DEVICE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";
/// The refresh grant (RFC 6749).
pub const REFRESH_GRANT: &str = "refresh_token";
/// The polling interval when the server gives none (RFC 8628).
pub const DEFAULT_INTERVAL_SECS: i64 = 5;
/// The longest polling interval taken from a server (a larger one is cut to it).
pub const MAX_INTERVAL_SECS: i64 = 300;
/// The longest a device code is taken to last.
pub const MAX_DEVICE_EXPIRES_IN_SECS: i64 = 3600;
/// The longest an access token is taken to last (a year): times stay far from overflow.
pub const MAX_EXPIRES_IN_SECS: i64 = 366 * 24 * 3600;

crate::str_enum! {
    /// The OAuth error codes towa-api acts on; any other is a refusal.
    pub enum OAuthError {
        /// Not approved yet: ask again after the interval.
        AuthorizationPending = "authorization_pending",
        /// Asked too often: the interval grows by `slow_down_secs`.
        SlowDown = "slow_down",
        /// The user said no.
        AccessDenied = "access_denied",
        /// The device code expired.
        ExpiredToken = "expired_token",
        /// The server cannot answer now (RFC 6749): tried again, as no answer is.
        TemporarilyUnavailable = "temporarily_unavailable",
    }
}

/// An OAuth App, as the operator registered it (`/v1/oauth-apps/{name}`).
#[derive(Clone, Debug)]
pub struct App {
    pub name: String,
    pub client_id: String,
    pub device_authorization_url: String,
    pub token_url: String,
    /// `<ruleset>.<slot>` the access token goes into.
    pub slot: String,
    /// The slot's field, for a slot with fields.
    pub field: Option<String>,
}

impl App {
    pub fn from_row(r: &sqlx::any::AnyRow) -> App {
        App {
            name: r.get("name"),
            client_id: r.get("client_id"),
            device_authorization_url: r.get("device_authorization_url"),
            token_url: r.get("token_url"),
            slot: r.get("slot"),
            field: r.get("field"),
        }
    }

    pub async fn load<'e, E>(db: E, name: &str) -> Result<Option<App>, sqlx::Error>
    where
        E: sqlx::Executor<'e, Database = sqlx::Any>,
    {
        Ok(sqlx::query("SELECT * FROM oauth_apps WHERE name = $1")
            .bind(name)
            .fetch_optional(db)
            .await?
            .as_ref()
            .map(App::from_row))
    }

    /// The field of the Credential's value that holds the access token.
    pub fn value_field(&self) -> &str {
        self.field.as_deref().unwrap_or(crate::broker::VALUE_FIELD)
    }
}

/// An endpoint as an operator may register it: https (http only when the operator's
/// `allow_http` lets it, for tests), a host, no user or password, no fragment.
pub fn check_endpoint(settings: &Settings, url: &str) -> Result<String, String> {
    let u = reqwest::Url::parse(url).map_err(|e| format!("not a URL: {e}"))?;
    match u.scheme() {
        "https" => {}
        "http" if settings.allow_http => {}
        "http" => return Err("https only (the operator's [logins] allow_http is off)".into()),
        _ => return Err("https only".into()),
    }
    if u.host().is_none() {
        return Err("no host".into());
    }
    if !u.username().is_empty() || u.password().is_some() {
        return Err("no user or password in the URL".into());
    }
    if u.fragment().is_some() {
        return Err("no fragment".into());
    }
    Ok(u.to_string())
}

/// The client for the OAuth Apps' endpoints: no redirects (an endpoint is where the operator
/// said), no proxy, a bounded time.
pub fn client(settings: &Settings) -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .timeout(Duration::from_secs(settings.timeout_secs))
        .user_agent("towa-logins")
        .build()
        .expect("an HTTP client")
}

/// What an endpoint answered.
#[derive(Debug, PartialEq)]
pub enum Answer<T> {
    Ok(T),
    /// An OAuth error code (cleaned): the server's decision.
    Refused(String),
    /// No answer, 429, 5xx, or a body that is no answer: ask again later.
    Transient(String),
}

/// What the device authorization endpoint gives.
#[derive(Debug, PartialEq)]
pub struct DeviceCode {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub expires_in: i64,
    pub interval: i64,
}

/// What the token endpoint gives.
#[derive(Debug, PartialEq)]
pub struct Tokens {
    pub access_token: String,
    /// None: the access token does not expire (an OAuth App's): never refreshed.
    pub expires_in: Option<i64>,
    pub refresh_token: Option<String>,
}

/// An error code as the server spelled it, kept to what a code is made of: it reaches events.
fn clean(code: &str) -> String {
    code.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-' || *c == '.')
        .take(64)
        .collect()
}

/// A JSON number, or a number in a string (as some servers send).
fn number(v: &Value) -> Option<i64> {
    v.as_i64()
        .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
}

fn text(v: &Value) -> Option<String> {
    v.as_str().filter(|s| !s.is_empty()).map(str::to_owned)
}

/// An answer's status and body, sorted: an OAuth error wherever it comes (GitHub sends 200),
/// a JSON object on success, anything else to be tried again.
pub fn classify(status: u16, body: &[u8]) -> Answer<Value> {
    let json = serde_json::from_slice::<Value>(body)
        .ok()
        .filter(Value::is_object);
    if status == 429 || status >= 500 {
        return Answer::Transient(format!("answered {status}"));
    }
    match json {
        Some(v) if v.get("error").is_some() => {
            let code = v["error"].as_str().map(clean).unwrap_or_default();
            if code.is_empty() {
                Answer::Transient(format!("answered {status}, an error without a code"))
            } else {
                Answer::Refused(code)
            }
        }
        Some(v) if (200..300).contains(&status) => Answer::Ok(v),
        _ => Answer::Transient(format!("answered {status}, not an OAuth answer")),
    }
}

/// POSTs a form, asking for JSON.
async fn post(http: &reqwest::Client, url: &str, form: &[(&str, &str)]) -> Answer<Value> {
    let body = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(form)
        .finish();
    let r = match http
        .post(url)
        .header("content-type", "application/x-www-form-urlencoded")
        .header("accept", "application/json")
        .body(body)
        .send()
        .await
    {
        Ok(r) => r,
        // Without the URL: the form is not in it, but nothing of a request goes to events.
        Err(e) => return Answer::Transient(format!("{:#}", e.without_url())),
    };
    let status = r.status().as_u16();
    match r.bytes().await {
        Ok(b) => classify(status, &b),
        Err(e) => Answer::Transient(format!("{:#}", e.without_url())),
    }
}

fn tokens(v: &Value) -> Answer<Tokens> {
    let Some(access_token) = text(&v["access_token"]) else {
        return Answer::Transient("an answer without access_token".into());
    };
    Answer::Ok(Tokens {
        access_token,
        expires_in: number(&v["expires_in"])
            .filter(|s| *s > 0)
            .map(|s| s.min(MAX_EXPIRES_IN_SECS)),
        refresh_token: text(&v["refresh_token"]),
    })
}

/// Starts a device flow.
pub async fn device_code(http: &reqwest::Client, app: &App) -> Answer<DeviceCode> {
    let v = match post(
        http,
        &app.device_authorization_url,
        &[("client_id", &app.client_id)],
    )
    .await
    {
        Answer::Ok(v) => v,
        Answer::Refused(e) => return Answer::Refused(e),
        Answer::Transient(e) => return Answer::Transient(e),
    };
    let (Some(device_code), Some(user_code), Some(verification_uri), Some(expires_in)) = (
        text(&v["device_code"]),
        text(&v["user_code"]),
        text(&v["verification_uri"]),
        number(&v["expires_in"]).filter(|s| *s > 0),
    ) else {
        return Answer::Transient("an answer without a device code".into());
    };
    Answer::Ok(DeviceCode {
        device_code,
        user_code,
        verification_uri,
        expires_in: expires_in.min(MAX_DEVICE_EXPIRES_IN_SECS),
        interval: number(&v["interval"])
            .filter(|s| *s > 0)
            .unwrap_or(DEFAULT_INTERVAL_SECS)
            .min(MAX_INTERVAL_SECS),
    })
}

/// Asks whether the device code was approved.
pub async fn poll(http: &reqwest::Client, app: &App, device_code: &str) -> Answer<Tokens> {
    match post(
        http,
        &app.token_url,
        &[
            ("client_id", &app.client_id),
            ("device_code", device_code),
            ("grant_type", DEVICE_GRANT),
        ],
    )
    .await
    {
        Answer::Ok(v) => tokens(&v),
        Answer::Refused(e) => Answer::Refused(e),
        Answer::Transient(e) => Answer::Transient(e),
    }
}

/// New tokens for a refresh token (no client secret: the device flow's tokens need none).
pub async fn refresh(http: &reqwest::Client, app: &App, refresh_token: &str) -> Answer<Tokens> {
    match post(
        http,
        &app.token_url,
        &[
            ("client_id", &app.client_id),
            ("grant_type", REFRESH_GRANT),
            ("refresh_token", refresh_token),
        ],
    )
    .await
    {
        Answer::Ok(v) => tokens(&v),
        Answer::Refused(e) => Answer::Refused(e),
        Answer::Transient(e) => Answer::Transient(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_are_sorted_as_github_sends_them() {
        let ok = br#"{"access_token": "gho_x", "expires_in": 28800, "refresh_token": "ghr_y"}"#;
        assert!(matches!(classify(200, ok), Answer::Ok(_)));
        // GitHub: an error with 200.
        assert_eq!(
            classify(
                200,
                br#"{"error": "authorization_pending", "error_description": "x"}"#
            ),
            Answer::Refused("authorization_pending".into())
        );
        // RFC 6749: an error with 400.
        assert_eq!(
            classify(400, br#"{"error": "invalid_grant"}"#),
            Answer::Refused("invalid_grant".into())
        );
        assert_eq!(
            classify(200, br#"{"error": "bad refresh<token>"}"#),
            Answer::Refused("badrefreshtoken".into())
        );
        for (status, body) in [
            (502, &br#"{"error": "x"}"#[..]),
            (429, b"slow"),
            (200, b"<html>"),
            (404, b"{}"),
            (200, br#"{"error": 3}"#),
        ] {
            assert!(
                matches!(classify(status, body), Answer::Transient(_)),
                "{status} {}",
                String::from_utf8_lossy(body)
            );
        }
        let Answer::Ok(v) = classify(200, ok) else {
            unreachable!()
        };
        assert_eq!(
            tokens(&v),
            Answer::Ok(Tokens {
                access_token: "gho_x".into(),
                expires_in: Some(28800),
                refresh_token: Some("ghr_y".into()),
            })
        );
        // An OAuth App's token: no expiry, no refresh token.
        assert_eq!(
            tokens(&serde_json::json!({"access_token": "gho_z", "token_type": "bearer"})),
            Answer::Ok(Tokens {
                access_token: "gho_z".into(),
                expires_in: None,
                refresh_token: None,
            })
        );
        assert!(matches!(
            tokens(&serde_json::json!({"expires_in": "5"})),
            Answer::Transient(_)
        ));
        let Answer::Ok(t) =
            tokens(&serde_json::json!({"access_token": "a", "expires_in": i64::MAX}))
        else {
            unreachable!()
        };
        assert_eq!(t.expires_in, Some(MAX_EXPIRES_IN_SECS));
    }

    #[test]
    fn endpoints() {
        let s = Settings::default();
        assert!(check_endpoint(&s, "https://github.com/login/device/code").is_ok());
        assert!(check_endpoint(&s, "http://127.0.0.1:9/login/device/code").is_err());
        assert!(check_endpoint(&s, "https://u:p@github.com/").is_err());
        assert!(check_endpoint(&s, "https://github.com/#x").is_err());
        assert!(check_endpoint(&s, "ftp://github.com/").is_err());
        let open = Settings {
            allow_http: true,
            ..Settings::default()
        };
        assert!(check_endpoint(&open, "http://127.0.0.1:9/login/device/code").is_ok());
        assert!(check_endpoint(&open, "file:///etc/passwd").is_err());
    }
}
