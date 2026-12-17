//! The registry: manifests and blobs, with the anonymous token a public registry asks for.

use std::path::Path;
use std::time::Duration;

use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::{ACCEPT, MAX_IMAGE_BYTES, RETRY_PAUSE, Reference, TRIES, internal, unavailable};
use crate::runtime::{Failure, Result};

/// The most bytes read of a manifest, and of a token answer.
const MAX_MANIFEST_BYTES: usize = 4 << 20;
const MAX_TOKEN_BYTES: usize = 1 << 20;
/// Redirects followed for one request (a blob goes to a CDN, once or twice).
const MAX_REDIRECTS: usize = 5;

fn is_local(host: &str) -> bool {
    host == "localhost" || host == "127.0.0.1"
}

/// Plain HTTP only to this machine, as Docker treats a local registry.
fn base(r: &Reference) -> String {
    let host = r.registry.split(':').next().unwrap_or("");
    format!(
        "{}://{}/v2/{}",
        if is_local(host) { "http" } else { "https" },
        r.registry,
        r.repository
    )
}

/// Whether the node may go to `url` for a registry: over https, or plain HTTP to this machine
/// only for a local registry (`local`, itself over plain HTTP). A registry's token realm and
/// its redirects are where it says, not where the reference names: a public one must not send
/// the node, root, to a plain-HTTP service of its own host or network.
fn may_go(url: &reqwest::Url, local: bool) -> bool {
    match url.scheme() {
        "https" => true,
        "http" => local && url.host_str().is_some_and(is_local),
        _ => false,
    }
}

/// Reads the body, at most `max` bytes: a larger one is refused while it is read, not once
/// it is all in memory.
async fn read_bounded(
    mut res: reqwest::Response,
    max: usize,
    what: &str,
) -> std::result::Result<Vec<u8>, Why> {
    if res.content_length().is_some_and(|n| n > max as u64) {
        return Err(Why::Answer(format!("{what} is too large")));
    }
    let mut out = Vec::new();
    while let Some(chunk) = res.chunk().await.map_err(|e| Why::Dropped(e.to_string()))? {
        if out.len() + chunk.len() > max {
            return Err(Why::Answer(format!("{what} is too large")));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

// ---- the registry ----------------------------------------------------------

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Manifest {
    #[serde(default)]
    manifests: Vec<Listed>,
    #[serde(default)]
    pub(super) config: Option<Blob>,
    #[serde(default)]
    pub(super) layers: Vec<Blob>,
}

#[derive(Deserialize)]
struct Listed {
    digest: String,
    #[serde(default)]
    platform: Option<Platform>,
}

#[derive(Deserialize)]
struct Platform {
    architecture: String,
    os: String,
    #[serde(default)]
    variant: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Blob {
    pub(super) digest: String,
    #[serde(default)]
    pub(super) size: u64,
    #[serde(default)]
    pub(super) media_type: String,
}

#[derive(Default, Deserialize)]
pub(super) struct ConfigFile {
    #[serde(default)]
    pub(super) config: Config,
    #[serde(default)]
    pub(super) architecture: String,
    #[serde(default)]
    pub(super) os: String,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(super) struct Config {
    #[serde(default)]
    pub(super) user: Option<String>,
}

/// The value of `key="value"` in a `WWW-Authenticate` header.
fn challenge(header: &str, key: &str) -> Option<String> {
    let at = header.find(&format!("{key}=\""))? + key.len() + 2;
    Some(header[at..].split('"').next()?.to_string())
}

/// What a failed request means: the registry answering (4xx: permanent) or
/// the way there failing (retry).
enum Why {
    Answer(String),
    Dropped(String),
}

impl Why {
    fn into_failure(self) -> Failure {
        match self {
            Why::Answer(m) => unavailable(true, m),
            Why::Dropped(m) => unavailable(false, m),
        }
    }
}

/// Registries kept between requests (a resolve and the fetch after it), by their base: their
/// connections, and the token they were given.
static KEPT: std::sync::Mutex<Vec<Registry>> = std::sync::Mutex::new(Vec::new());
const KEPT_MAX: usize = 4;

pub(super) struct Registry {
    http: reqwest::Client,
    base: String,
    /// A local registry, over plain HTTP.
    local: bool,
    bearer: Option<String>,
}

impl Registry {
    pub(super) fn new(r: &Reference) -> Result<Self> {
        let base = base(r);
        let local = base.starts_with("http://");
        // Redirects (a blob to a CDN) only where the node may go; reqwest drops the token on
        // the way to another host.
        let redirects = reqwest::redirect::Policy::custom(move |a| {
            // previous() holds the first URL too.
            if a.previous().len() > MAX_REDIRECTS {
                a.error("too many redirects")
            } else if !may_go(a.url(), local) {
                a.error("a redirect to where the node does not go")
            } else {
                a.follow()
            }
        });
        Ok(Self {
            http: reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(15))
                .redirect(redirects)
                .build()
                .map_err(internal)?,
            base,
            local,
            bearer: None,
        })
    }

    /// One kept for `r`'s registry and repository, else a new one.
    pub(super) fn reuse(r: &Reference) -> Result<Self> {
        let want = base(r);
        let mut kept = KEPT.lock().unwrap();
        match kept.iter().position(|k| k.base == want) {
            Some(i) => Ok(kept.remove(i)),
            None => Self::new(r),
        }
    }

    /// Keeps it for the next request to the same registry and repository.
    pub(super) fn keep(self) {
        let mut kept = KEPT.lock().unwrap();
        kept.retain(|k| k.base != self.base);
        kept.push(self);
        if kept.len() > KEPT_MAX {
            kept.remove(0);
        }
    }

    /// A GET that takes the anonymous token a public registry asks for.
    async fn get(&mut self, path: &str) -> std::result::Result<reqwest::Response, Why> {
        let url = format!("{}/{path}", self.base);
        let dropped = |e: reqwest::Error| Why::Dropped(format!("{url}: {e}"));
        let send = |bearer: Option<&str>| {
            let mut rb = self.http.get(&url).header("accept", ACCEPT);
            if let Some(t) = bearer {
                rb = rb.bearer_auth(t);
            }
            rb.send()
        };
        let mut res = send(self.bearer.as_deref()).await.map_err(dropped)?;
        if res.status() == reqwest::StatusCode::UNAUTHORIZED {
            let header = res
                .headers()
                .get("www-authenticate")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_string();
            let Some(realm) = challenge(&header, "realm") else {
                return Err(Why::Answer(format!(
                    "{url} needs a login, and private registries are not supported"
                )));
            };
            let realm = reqwest::Url::parse(&realm)
                .ok()
                .filter(|r| may_go(r, self.local))
                .ok_or_else(|| {
                    Why::Answer(format!(
                        "{url}: the token realm {realm:?} is not over https"
                    ))
                })?;
            let mut q = Vec::new();
            for key in ["service", "scope"] {
                if let Some(v) = challenge(&header, key) {
                    q.push((key, v));
                }
            }
            #[derive(Deserialize)]
            struct Token {
                #[serde(default)]
                token: String,
                #[serde(default)]
                access_token: String,
            }
            let got = self
                .http
                .get(realm)
                .query(&q)
                .send()
                .await
                .map_err(dropped)?;
            if !got.status().is_success() {
                return Err(Why::Answer(format!(
                    "the registry refused an anonymous token: {}",
                    got.status()
                )));
            }
            let body = read_bounded(got, MAX_TOKEN_BYTES, "the token answer").await?;
            let t: Token = serde_json::from_slice(&body)
                .map_err(|e| Why::Answer(format!("reading the token answer: {e}")))?;
            let token = if t.token.is_empty() {
                t.access_token
            } else {
                t.token
            };
            res = send(Some(&token)).await.map_err(dropped)?;
            self.bearer = Some(token);
        }
        let status = res.status();
        if status.is_server_error() || status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            return Err(Why::Dropped(format!("{url}: {status}")));
        }
        if !status.is_success() {
            return Err(Why::Answer(format!("{url}: {status}")));
        }
        Ok(res)
    }

    /// Retries what dropped; an answer from the registry is not asked again.
    async fn manifest_retrying(&mut self, reference: &str) -> Result<(Vec<u8>, String)> {
        let mut pause = RETRY_PAUSE;
        for attempt in 1..=TRIES {
            match self.manifest_bytes(reference).await {
                Err(Why::Dropped(m)) if attempt < TRIES => {
                    tracing::debug!(error = %m, "retrying a registry request");
                    tokio::time::sleep(pause).await;
                    pause *= 2;
                }
                out => return out.map_err(Why::into_failure),
            }
        }
        unreachable!("the last attempt returns")
    }

    /// The manifest for `platform` (`os/arch[/variant]`), and its digest.
    pub(super) async fn manifest(
        &mut self,
        reference: &str,
        platform: &str,
    ) -> Result<(Manifest, String)> {
        let (top, digest) = self.manifest_retrying(reference).await?;
        let top: Manifest = serde_json::from_slice(&top)
            .map_err(|e| unavailable(true, format!("reading the manifest: {e}")))?;
        if top.manifests.is_empty() {
            return Ok((top, digest));
        }
        let mut want = platform.split('/');
        let (os, arch, variant) = (want.next(), want.next(), want.next());
        let one = top
            .manifests
            .iter()
            .find(|l| {
                l.platform.as_ref().is_some_and(|p| {
                    Some(p.os.as_str()) == os
                        && Some(p.architecture.as_str()) == arch
                        && (variant.is_none() || p.variant.as_deref() == variant)
                })
            })
            .ok_or_else(|| unavailable(true, format!("the image has no {platform} variant")))?
            .digest
            .clone();
        let (bytes, digest) = self.manifest_retrying(&one).await?;
        let m: Manifest = serde_json::from_slice(&bytes)
            .map_err(|e| unavailable(true, format!("reading the manifest: {e}")))?;
        Ok((m, digest))
    }

    async fn manifest_bytes(
        &mut self,
        reference: &str,
    ) -> std::result::Result<(Vec<u8>, String), Why> {
        let res = self.get(&format!("manifests/{reference}")).await?;
        let bytes = read_bounded(res, MAX_MANIFEST_BYTES, "the manifest").await?;
        let digest = format!("sha256:{}", hex::encode(Sha256::digest(&bytes)));
        Ok((bytes, digest))
    }

    /// Into `to`, refused unless it hashes to its digest: a blob is named by
    /// its content, and a mirror or a proxy on the way must not change that.
    pub(super) async fn blob(
        &mut self,
        digest: &str,
        to: &Path,
        seen: &mut (dyn FnMut(u64) + Send),
    ) -> Result<()> {
        let mut pause = RETRY_PAUSE;
        for attempt in 1..=TRIES {
            match self.blob_once(digest, to, seen).await {
                Err(Why::Dropped(m)) if attempt < TRIES => {
                    tracing::debug!(%digest, error = %m, "retrying a download");
                    tokio::time::sleep(pause).await;
                    pause *= 2;
                }
                out => return out.map_err(Why::into_failure),
            }
        }
        unreachable!("the last attempt returns")
    }

    async fn blob_once(
        &mut self,
        digest: &str,
        to: &Path,
        seen: &mut (dyn FnMut(u64) + Send),
    ) -> std::result::Result<(), Why> {
        use tokio::io::AsyncWriteExt;
        let Some(want) = digest.strip_prefix("sha256:") else {
            return Err(Why::Answer(format!("unsupported digest {digest}")));
        };
        let mut res = self.get(&format!("blobs/{digest}")).await?;
        let io = |e: std::io::Error| Why::Dropped(format!("writing {}: {e}", to.display()));
        // Written through tokio's blocking pool, not on this async thread.
        let file = tokio::fs::File::create(to).await.map_err(io)?;
        let mut file = tokio::io::BufWriter::with_capacity(1 << 20, file);
        let mut sha = Sha256::new();
        let mut size = 0u64;
        while let Some(chunk) = res.chunk().await.map_err(|e| Why::Dropped(e.to_string()))? {
            size += chunk.len() as u64;
            if size > MAX_IMAGE_BYTES {
                return Err(Why::Answer(format!(
                    "{digest} is larger than the {} GiB limit",
                    MAX_IMAGE_BYTES >> 30
                )));
            }
            sha.update(&chunk);
            file.write_all(&chunk).await.map_err(io)?;
            seen(chunk.len() as u64);
        }
        file.flush().await.map_err(io)?;
        if hex::encode(sha.finalize()) != want {
            // A proxy on the way may have broken it: worth another try.
            return Err(Why::Dropped(format!(
                "{digest} did not match what was downloaded"
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn references_are_read_as_docker_reads_them() {
        let r = Reference::parse("ubuntu:24.04").unwrap();
        assert_eq!(
            (
                r.registry.as_str(),
                r.repository.as_str(),
                r.reference.as_str()
            ),
            ("registry-1.docker.io", "library/ubuntu", "24.04")
        );
        let r = Reference::parse("ghcr.io/o/i@sha256:abc").unwrap();
        assert_eq!(
            (r.registry.as_str(), r.repository.as_str()),
            ("ghcr.io", "o/i")
        );
        assert_eq!(r.reference, "sha256:abc");
        let r = Reference::parse("localhost:5000/x").unwrap();
        assert_eq!(r.reference, "latest");
        assert!(base(&r).starts_with("http://"));
        assert!(Reference::parse("a/../b").is_none());
        assert!(Reference::parse("").is_none());
    }

    #[test]
    fn realms_and_redirects_go_over_https_or_to_a_local_registry() {
        let u = |s: &str| reqwest::Url::parse(s).unwrap();
        assert!(may_go(&u("https://auth.docker.io/token"), false));
        assert!(!may_go(&u("http://auth.docker.io/token"), false));
        assert!(!may_go(&u("http://127.0.0.1:9000/token"), false));
        assert!(!may_go(&u("file:///etc/passwd"), false));
        assert!(may_go(&u("http://127.0.0.1:5001/token"), true));
        assert!(!may_go(&u("http://10.0.0.1/token"), true));
    }

    /// Serves one answer to each connection: `status`, the headers and the body.
    async fn serve(answers: Vec<(u16, String, Vec<u8>)>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = l.local_addr().unwrap();
        tokio::spawn(async move {
            for (status, headers, body) in answers {
                let (mut s, _) = l.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let _ = s.read(&mut buf).await;
                let head = format!(
                    "HTTP/1.1 {status} X\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = s.write_all(head.as_bytes()).await;
                let _ = s.write_all(&body).await;
            }
        });
        format!("{at}")
    }

    #[tokio::test]
    async fn an_overlong_manifest_is_refused() {
        let at = serve(vec![(
            200,
            String::new(),
            vec![b' '; MAX_MANIFEST_BYTES + 1],
        )])
        .await;
        let mut reg = Registry::new(&Reference::parse(&format!("{at}/x")).unwrap()).unwrap();
        let Err(Why::Answer(m)) = reg.manifest_bytes("latest").await else {
            panic!("an overlong manifest was taken");
        };
        assert!(m.contains("too large"), "{m}");
    }

    #[tokio::test]
    async fn a_realm_that_is_not_https_is_not_asked() {
        // A local registry may name a local realm, never one elsewhere over plain HTTP.
        let at = serve(vec![(
            401,
            "WWW-Authenticate: Bearer realm=\"http://10.0.0.1/token\"\r\n".into(),
            vec![],
        )])
        .await;
        let mut reg = Registry::new(&Reference::parse(&format!("{at}/x")).unwrap()).unwrap();
        let Err(Why::Answer(m)) = reg.manifest_bytes("latest").await else {
            panic!("the realm was asked");
        };
        assert!(m.contains("not over https"), "{m}");
    }
}
