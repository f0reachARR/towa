//! The registry: manifests and blobs, with the anonymous token a public registry asks for.

use std::path::Path;
use std::time::Duration;

use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::{ACCEPT, MAX_IMAGE_BYTES, RETRY_PAUSE, Reference, TRIES, internal, unavailable};
use crate::runtime::{Failure, Result};

/// Plain HTTP only to this machine, as Docker treats a local registry.
fn base(r: &Reference) -> String {
    let host = r.registry.split(':').next().unwrap_or("");
    let local = host == "localhost" || host == "127.0.0.1";
    format!(
        "{}://{}/v2/{}",
        if local { "http" } else { "https" },
        r.registry,
        r.repository
    )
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

pub(super) struct Registry {
    http: reqwest::Client,
    base: String,
    bearer: Option<String>,
}

impl Registry {
    pub(super) fn new(r: &Reference) -> Result<Self> {
        Ok(Self {
            http: reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(15))
                .build()
                .map_err(internal)?,
            base: base(r),
            bearer: None,
        })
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
                .get(&realm)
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
            let t: Token = got.json().await.map_err(dropped)?;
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
        let bytes = res.bytes().await.map_err(|e| Why::Dropped(e.to_string()))?;
        if bytes.len() > 4 << 20 {
            return Err(Why::Answer("the manifest is too large".into()));
        }
        let digest = format!("sha256:{}", hex::encode(Sha256::digest(&bytes)));
        Ok((bytes.to_vec(), digest))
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
        use std::io::Write;
        let Some(want) = digest.strip_prefix("sha256:") else {
            return Err(Why::Answer(format!("unsupported digest {digest}")));
        };
        let mut res = self.get(&format!("blobs/{digest}")).await?;
        let io = |e: std::io::Error| Why::Dropped(format!("writing {}: {e}", to.display()));
        let mut file = std::io::BufWriter::new(std::fs::File::create(to).map_err(io)?);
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
            file.write_all(&chunk).map_err(io)?;
            seen(chunk.len() as u64);
        }
        file.flush().map_err(io)?;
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
}
