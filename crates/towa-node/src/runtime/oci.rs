//! Images from OCI registries (ADR 4): pull the manifest and the layers,
//! unpack them into a directory, and make an ext4 file of it.
//!
//! **An image is not trusted.** Layers are unpacked by root, so `tar` is not
//! used: it guards an archive against itself, not against the layer before.
//! One layer with `x -> /etc` and a later one with `x/passwd` would write the
//! host's. Every path goes through `inside`, which reads the rootfs the way a
//! process chrooted into it would. Device nodes and pipes are not made. The
//! work directory is root's alone (0700).
//!
//! Extended attributes in the layers (PAX `SCHILY.xattr.*`, which is how file
//! capabilities travel) are set on the files and carried into the ext4 by
//! `mkfs.ext4 -d`.
//!
//! Adapted from sandstorm `crates/sandstorm-core/src/node/images.rs`
//! (commit f9b5a4f, Apache-2.0; see NOTICE): `Reference`, the registry
//! client, `inside`, `apply_layer`, `unpack` and the ext4 sizing.

use std::collections::HashSet;
use std::io::Read;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::{Command as Exec, Stdio};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use towa_node_proto::v1::{ErrorKind, OciSource};

use super::thin_images::{Fetch, Fetched};
use super::{Failure, Result};

/// Far beyond any image meant for a machine: this stops a typo from filling
/// the node's disk.
const MAX_IMAGE_BYTES: u64 = 32 << 30;
/// Attempts at one thing from a registry, and the first wait between them.
const TRIES: u32 = 5;
const RETRY_PAUSE: Duration = Duration::from_secs(1);
/// Symbolic links followed resolving one path, as the kernel limits them.
const MAX_LINKS: u32 = 40;
/// Free room in the image's filesystem beyond its files. Machines' disks are
/// grown to their size anyway.
const EXT4_ROOM: u64 = 256 << 20;
/// What all layers together may unpack to: bytes and entries. Compressed
/// sizes say little (a layer of zeros compresses to almost nothing).
const MAX_UNPACKED_BYTES: u64 = 64 << 30;
const MAX_ENTRIES: u64 = 5_000_000;
/// Progress is reported at most this often.
const PROGRESS_EVERY: Duration = Duration::from_secs(1);

const ACCEPT: &str = "application/vnd.oci.image.index.v1+json, \
    application/vnd.oci.image.manifest.v1+json, \
    application/vnd.docker.distribution.manifest.list.v2+json, \
    application/vnd.docker.distribution.manifest.v2+json";

fn unavailable(permanent: bool, what: impl std::fmt::Display) -> Failure {
    let f = if permanent {
        Failure::permanent
    } else {
        Failure::retry
    };
    f(ErrorKind::SourceUnavailable, what.to_string())
}

fn internal(what: impl std::fmt::Display) -> Failure {
    Failure::retry(ErrorKind::Internal, what.to_string())
}

// ---- naming an image -------------------------------------------------------

/// Where an image lives. What `docker pull` would make of the same string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reference {
    pub registry: String,
    pub repository: String,
    /// A tag or a digest.
    pub reference: String,
}

impl Reference {
    pub fn parse(image: &str) -> Option<Self> {
        let image = image.trim();
        if image.is_empty()
            || image.len() > 512
            || image.contains(|c: char| c.is_whitespace() || c.is_control())
            || image.contains("..")
        {
            return None;
        }
        let (first, rest) = image.split_once('/').unwrap_or(("", image));
        let names_a_registry = first.contains('.') || first.contains(':') || first == "localhost";
        let (registry, path) = if names_a_registry {
            (first.to_string(), rest.to_string())
        } else {
            ("registry-1.docker.io".to_string(), image.to_string())
        };
        let registry = if registry == "docker.io" {
            "registry-1.docker.io".to_string()
        } else {
            registry
        };
        // A colon after the last slash is a tag; before it, a port.
        let (repository, reference) = if let Some((r, d)) = path.split_once('@') {
            (r.split(':').next().unwrap_or(r).to_string(), d.to_string())
        } else {
            match path.rsplit_once(':') {
                Some((r, t)) if !t.contains('/') => (r.to_string(), t.to_string()),
                _ => (path.clone(), "latest".to_string()),
            }
        };
        if repository.is_empty() || reference.is_empty() {
            return None;
        }
        let repository = if registry == "registry-1.docker.io" && !repository.contains('/') {
            format!("library/{repository}")
        } else {
            repository
        };
        Some(Self {
            registry,
            repository,
            reference,
        })
    }

    /// Plain HTTP only to this machine, as Docker treats a local registry.
    fn base(&self) -> String {
        let host = self.registry.split(':').next().unwrap_or("");
        let local = host == "localhost" || host == "127.0.0.1";
        format!(
            "{}://{}/v2/{}",
            if local { "http" } else { "https" },
            self.registry,
            self.repository
        )
    }
}

// ---- the registry ----------------------------------------------------------

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Manifest {
    #[serde(default)]
    manifests: Vec<Listed>,
    #[serde(default)]
    config: Option<Blob>,
    #[serde(default)]
    layers: Vec<Blob>,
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
struct Blob {
    digest: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    media_type: String,
}

#[derive(Default, Deserialize)]
struct ConfigFile {
    #[serde(default)]
    config: Config,
    #[serde(default)]
    architecture: String,
    #[serde(default)]
    os: String,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Config {
    #[serde(default)]
    user: Option<String>,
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

struct Registry {
    http: reqwest::Client,
    base: String,
    bearer: Option<String>,
}

impl Registry {
    fn new(r: &Reference) -> Result<Self> {
        Ok(Self {
            http: reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(15))
                .build()
                .map_err(internal)?,
            base: r.base(),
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
    async fn manifest(&mut self, reference: &str, platform: &str) -> Result<(Manifest, String)> {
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
    async fn blob(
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

// ---- unpacking -------------------------------------------------------------

type IoResult<T> = std::io::Result<T>;

fn io_err(what: impl std::fmt::Display) -> std::io::Error {
    std::io::Error::other(what.to_string())
}

/// A layer that cannot be laid out: the image's fault, not the node's.
fn bad(what: impl std::fmt::Display) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, what.to_string())
}

/// What is left of the limits, across the layers of one image.
pub struct Budget {
    bytes: u64,
    entries: u64,
}

impl Default for Budget {
    fn default() -> Self {
        Budget {
            bytes: MAX_UNPACKED_BYTES,
            entries: MAX_ENTRIES,
        }
    }
}

/// `path` in `root`, as a process chrooted into `root` would find it: `..`
/// stops at the root, and a link, absolute or not, is followed inside it.
/// The last component is left alone when `follow_last` is false, which is how
/// a path that will be replaced is named. A component that is missing or not
/// a directory ends the walk: what comes after it does not exist yet.
fn inside(root: &Path, path: &Path, follow_last: bool) -> IoResult<PathBuf> {
    let mut todo: Vec<std::ffi::OsString> = Vec::new();
    let push = |todo: &mut Vec<std::ffi::OsString>, p: &Path| {
        for c in p.components().rev() {
            match c {
                Component::Normal(n) => todo.push(n.to_os_string()),
                Component::ParentDir => todo.push("..".into()),
                _ => {}
            }
        }
    };
    push(&mut todo, path);
    let mut at = PathBuf::new();
    let mut links = 0;
    while let Some(part) = todo.pop() {
        if part == ".." {
            at.pop();
            continue;
        }
        let here = root.join(&at).join(&part);
        let last = todo.is_empty();
        match here.symlink_metadata() {
            Ok(m) if m.file_type().is_symlink() && (!last || follow_last) => {
                links += 1;
                if links > MAX_LINKS {
                    return Err(io_err(format!(
                        "too many links resolving {}",
                        path.display()
                    )));
                }
                let target = std::fs::read_link(&here)?;
                if target.is_absolute() {
                    at.clear();
                }
                push(&mut todo, &target);
            }
            _ => at.push(&part),
        }
    }
    Ok(root.join(at))
}

fn remove(path: &Path) -> IoResult<()> {
    match path.symlink_metadata() {
        Ok(m) if m.is_dir() => std::fs::remove_dir_all(path)?,
        Ok(_) => std::fs::remove_file(path)?,
        Err(_) => {}
    }
    Ok(())
}

const WHITEOUT: &str = ".wh.";
const OPAQUE: &str = ".wh..wh..opq";
const XATTR: &str = "SCHILY.xattr.";

/// The extended attributes an entry carries.
fn xattrs<R: Read>(entry: &mut tar::Entry<'_, R>) -> IoResult<Vec<(String, Vec<u8>)>> {
    let mut out = Vec::new();
    if let Some(exts) = entry.pax_extensions()? {
        for ext in exts {
            let ext = ext?;
            if let Ok(key) = ext.key()
                && let Some(name) = key.strip_prefix(XATTR)
            {
                out.push((name.to_owned(), ext.value_bytes().to_vec()));
            }
        }
    }
    Ok(out)
}

/// Lay one layer over `root`.
///
/// What a layer deletes it deletes from the layers under it, in no particular
/// order among its own entries, so deletions wait for the end of the layer
/// and skip what the layer itself wrote.
fn apply_layer<R: Read>(archive: R, root: &Path, budget: &mut Budget) -> IoResult<()> {
    let mut archive = tar::Archive::new(archive);
    let mut written: HashSet<PathBuf> = HashSet::new();
    let mut gone: Vec<PathBuf> = Vec::new();
    let mut emptied: Vec<PathBuf> = Vec::new();
    for entry in archive.entries()? {
        let mut entry = entry.map_err(bad)?;
        budget.entries = budget
            .entries
            .checked_sub(1)
            .ok_or_else(|| bad(format!("the image has more than {MAX_ENTRIES} entries")))?;
        let path = entry.path().map_err(bad)?.into_owned();
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned());
        let parent = path.parent().unwrap_or(Path::new(""));
        match name.as_deref() {
            Some(OPAQUE) => {
                emptied.push(inside(root, parent, true)?);
                continue;
            }
            Some(n) if n.starts_with(WHITEOUT) => {
                let victim = &n[WHITEOUT.len()..];
                if victim.is_empty() || victim == "." || victim == ".." {
                    return Err(bad(format!("a whiteout of {victim:?}")));
                }
                let target = inside(root, parent, true)?.join(victim);
                gone.push(target);
                continue;
            }
            _ => {}
        }
        let kind = entry.header().entry_type();
        // Replaced, not followed: this names the entry itself.
        let dest = inside(root, &path, kind.is_dir())?;
        if dest == root {
            continue;
        }
        if let Some(p) = dest.parent() {
            std::fs::create_dir_all(p)?;
        }
        let (uid, gid) = (entry.header().uid()? as u32, entry.header().gid()? as u32);
        let mode = entry.header().mode()? & 0o7777;
        let attrs = xattrs(&mut entry)?;
        let set_attrs = |dest: &Path| -> IoResult<()> {
            for (name, value) in &attrs {
                xattr::set(dest, name, value)
                    .map_err(|e| io_err(format!("xattr {name} on {}: {e}", path.display())))?;
            }
            Ok(())
        };
        match kind {
            k if k.is_dir() => {
                if !dest.symlink_metadata().is_ok_and(|m| m.is_dir()) {
                    remove(&dest)?;
                    std::fs::create_dir(&dest)?;
                }
                std::os::unix::fs::chown(&dest, Some(uid), Some(gid)).ok();
                std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(mode))?;
                set_attrs(&dest)?;
            }
            k if k.is_symlink() => {
                let Some(target) = entry.link_name()? else {
                    return Err(io_err(format!("a link with no target: {}", path.display())));
                };
                remove(&dest)?;
                std::os::unix::fs::symlink(target.as_ref(), &dest)?;
                std::os::unix::fs::lchown(&dest, Some(uid), Some(gid)).ok();
            }
            k if k.is_hard_link() => {
                let Some(target) = entry.link_name()? else {
                    return Err(io_err(format!("a link with no target: {}", path.display())));
                };
                let from = inside(root, target.as_ref(), false)?;
                remove(&dest)?;
                std::fs::hard_link(&from, &dest)
                    .map_err(|e| io_err(format!("linking {}: {e}", path.display())))?;
            }
            k if k.is_file() || k.is_gnu_sparse() => {
                remove(&dest)?;
                let mut f = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&dest)?;
                // At most what is left, plus one byte to tell it went over.
                let n = std::io::copy(&mut (&mut entry).take(budget.bytes + 1), &mut f)?;
                if n > budget.bytes {
                    return Err(bad(format!(
                        "the image unpacks to more than {} GiB",
                        MAX_UNPACKED_BYTES >> 30
                    )));
                }
                budget.bytes -= n;
                std::os::unix::fs::chown(&dest, Some(uid), Some(gid)).ok();
                // After the chown, which clears setuid and capabilities.
                std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(mode))?;
                set_attrs(&dest)?;
            }
            // Devices and pipes: the machine's /dev is mounted over whatever
            // an image brings, and it has no business making any others.
            _ => continue,
        }
        written.insert(dest);
    }
    for dir in emptied {
        for child in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let p = child.path();
            if !written.iter().any(|w| w == &p || w.starts_with(&p)) {
                remove(&p)?;
            }
        }
    }
    for path in gone {
        if !written.contains(&path) {
            remove(&path)?;
        }
    }
    Ok(())
}

/// Decompress with what a node has already, `gzip` and `zstd`: the same
/// work, outside this process.
fn unpack(blob: &Path, media_type: &str, root: &Path, budget: &mut Budget) -> IoResult<()> {
    let mut magic = [0u8; 4];
    let got = std::fs::File::open(blob)?.read(&mut magic)?;
    let tool = match (&magic[..got], media_type) {
        ([0x1f, 0x8b, ..], _) => Some("gzip"),
        ([0x28, 0xb5, 0x2f, 0xfd], _) => Some("zstd"),
        _ if media_type.ends_with("gzip") => Some("gzip"),
        _ => None,
    };
    let Some(tool) = tool else {
        return apply_layer(std::fs::File::open(blob)?, root, budget);
    };
    let mut child = Exec::new(tool)
        .args(["-dc"])
        .stdin(std::fs::File::open(blob)?)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| io_err(format!("running {tool}: {e}")))?;
    let out = child.stdout.take().expect("piped");
    let applied = apply_layer(out, root, budget);
    let status = child.wait_with_output()?;
    applied?;
    if !status.status.success() {
        return Err(io_err(format!(
            "{tool}: {}",
            String::from_utf8_lossy(&status.stderr).trim()
        )));
    }
    Ok(())
}

/// Bytes the tree takes (with a block per entry for its inode and name),
/// and the number of entries.
fn tree_size(dir: &Path) -> (u64, u64) {
    let (mut bytes, mut entries) = (0, 0);
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let Ok(m) = e.path().symlink_metadata() else {
            continue;
        };
        bytes += m.blocks() * 512 + 4096;
        entries += 1;
        if m.is_dir() {
            let (b, n) = tree_size(&e.path());
            bytes += b;
            entries += n;
        }
    }
    (bytes, entries)
}

fn run_tool(cmd: &str, args: &[&std::ffi::OsStr]) -> IoResult<()> {
    let out = Exec::new(cmd)
        .args(args)
        .output()
        .map_err(|e| io_err(format!("running {cmd}: {e}")))?;
    if !out.status.success() {
        return Err(io_err(format!(
            "{cmd}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(())
}

/// Makes an empty ext4 file and copies the tree in through the kernel.
/// `mkfs.ext4 -d` would do it in one step, but takes minutes for a
/// directory of 100 000 files (5 minutes measured); the copy takes seconds.
/// The filesystem is one this function just made, so mounting it is safe.
fn make_ext4(rootfs: &Path, to: &Path) -> IoResult<()> {
    // The guest agent mounts over these.
    for d in ["proc", "dev", "sys", "tmp", "run"] {
        std::fs::create_dir_all(inside(rootfs, Path::new(d), true)?)?;
    }
    let (bytes, entries) = tree_size(rootfs);
    let size = (bytes / 4 * 5 + EXT4_ROOM).div_ceil(1 << 20) << 20;
    // mke2fs gives one inode per 16 KiB; an image of many small files
    // (node_modules) needs more.
    let inodes = (size / 16384).max(entries / 4 * 5 + 16384);
    std::fs::File::create(to)?.set_len(size)?;
    let os = |s: &str| std::ffi::OsString::from(s);
    run_tool(
        "mkfs.ext4",
        &[
            &os("-q"),
            &os("-F"),
            &os("-N"),
            &os(&inodes.to_string()),
            to.as_os_str(),
        ],
    )?;
    let mnt = to.with_extension("mnt");
    std::fs::create_dir_all(&mnt)?;
    run_tool(
        "mount",
        &[
            &os("-o"),
            &os("loop,nosuid,nodev,noexec"),
            to.as_os_str(),
            mnt.as_os_str(),
        ],
    )?;
    let mut src = rootfs.as_os_str().to_owned();
    src.push("/.");
    let copied = run_tool(
        "cp",
        &[
            &os("-dR"),
            &os("--preserve=mode,ownership,timestamps,links,xattr"),
            &src,
            mnt.as_os_str(),
        ],
    );
    // Whatever happened, the mount goes.
    let unmounted = run_tool("umount", &[mnt.as_os_str()]);
    let _ = std::fs::remove_dir(&mnt);
    copied?;
    unmounted
}

fn host_platform() -> String {
    let arch = match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => other,
    };
    format!("linux/{arch}")
}

/// Pulls images from OCI registries.
pub struct Oci;

#[async_trait]
impl Fetch for Oci {
    async fn fetch(
        &self,
        source: &OciSource,
        work: &Path,
        progress: &(dyn Fn(u64, u64) + Send + Sync),
    ) -> Result<Fetched> {
        let r = Reference::parse(&source.reference).ok_or_else(|| {
            unavailable(
                true,
                format!("{:?} is not an image reference", source.reference),
            )
        })?;
        let platform = if source.platform.is_empty() {
            host_platform()
        } else {
            source.platform.clone()
        };
        let mut reg = Registry::new(&r)?;
        let (manifest, digest) = reg.manifest(&r.reference, &platform).await?;
        let config = manifest
            .config
            .clone()
            .ok_or_else(|| unavailable(true, "the image has no config"))?;
        let total: u64 = manifest.layers.iter().map(|l| l.size).sum();
        if total > MAX_IMAGE_BYTES {
            return Err(unavailable(
                true,
                format!(
                    "the image is {} GiB, over the {} GiB limit",
                    total >> 30,
                    MAX_IMAGE_BYTES >> 30
                ),
            ));
        }

        let dir = work.join(format!("pull-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).map_err(internal)?;
        std::fs::set_permissions(work, std::fs::Permissions::from_mode(0o700)).map_err(internal)?;
        let rootfs = dir.join("rootfs");
        std::fs::create_dir(&rootfs).map_err(internal)?;
        let ext4 = work.join(format!(
            "{}.ext4",
            dir.file_name().unwrap().to_string_lossy()
        ));
        let result = async {
            let at = dir.join("config");
            reg.blob(&config.digest, &at, &mut |_| {}).await?;
            let file: ConfigFile =
                serde_json::from_slice(&std::fs::read(&at).map_err(internal)?)
                    .map_err(|e| unavailable(true, format!("reading the image's config: {e}")))?;
            // A plain manifest (not an index) says its platform only here.
            let mut want = platform.split('/');
            let (os, arch) = (want.next().unwrap_or(""), want.next().unwrap_or(""));
            if (!file.os.is_empty() && file.os != os)
                || (!file.architecture.is_empty() && file.architecture != arch)
            {
                return Err(unavailable(
                    true,
                    format!(
                        "the image is for {}/{}, not {platform}",
                        file.os, file.architecture
                    ),
                ));
            }
            let user = file.config.user.unwrap_or_default();

            let mut done = 0u64;
            let mut last = Instant::now();
            let mut budget = Budget::default();
            progress(0, total);
            for layer in &manifest.layers {
                let at = dir.join("layer");
                reg.blob(&layer.digest, &at, &mut |n| {
                    done += n;
                    if last.elapsed() >= PROGRESS_EVERY {
                        last = Instant::now();
                        progress(done, total);
                    }
                })
                .await?;
                let (blob, kind, root) = (at.clone(), layer.media_type.clone(), rootfs.clone());
                let (r, b) = tokio::task::spawn_blocking(move || {
                    let r = unpack(&blob, &kind, &root, &mut budget);
                    (r, budget)
                })
                .await
                .map_err(internal)?;
                budget = b;
                r.map_err(|e| {
                    let what = format!("unpacking {}: {e}", layer.digest);
                    if e.kind() == std::io::ErrorKind::InvalidData {
                        unavailable(true, what)
                    } else {
                        internal(what)
                    }
                })?;
                let _ = std::fs::remove_file(&at);
            }
            progress(total, total);
            let (root, to) = (rootfs.clone(), ext4.clone());
            tokio::task::spawn_blocking(move || make_ext4(&root, &to))
                .await
                .map_err(internal)?
                .map_err(internal)?;
            Ok::<_, Failure>(user)
        }
        .await;
        let _ = std::fs::remove_dir_all(&dir);
        match result {
            Ok(user) => Ok(Fetched {
                ext4,
                digest,
                user,
                temporary: true,
            }),
            Err(e) => {
                let _ = std::fs::remove_file(&ext4);
                Err(e)
            }
        }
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
        assert!(r.base().starts_with("http://"));
        assert!(Reference::parse("a/../b").is_none());
        assert!(Reference::parse("").is_none());
    }

    fn layer(build: impl FnOnce(&mut tar::Builder<Vec<u8>>)) -> Vec<u8> {
        let mut b = tar::Builder::new(Vec::new());
        build(&mut b);
        b.into_inner().unwrap()
    }

    fn file(b: &mut tar::Builder<Vec<u8>>, path: &str, data: &[u8]) {
        let mut h = tar::Header::new_gnu();
        h.set_size(data.len() as u64);
        h.set_mode(0o644);
        h.set_uid(0);
        h.set_gid(0);
        h.set_entry_type(tar::EntryType::Regular);
        b.append_data(&mut h, path, data).unwrap();
    }

    fn symlink(b: &mut tar::Builder<Vec<u8>>, path: &str, target: &str) {
        let mut h = tar::Header::new_gnu();
        h.set_size(0);
        h.set_mode(0o777);
        h.set_uid(0);
        h.set_gid(0);
        h.set_entry_type(tar::EntryType::Symlink);
        b.append_link(&mut h, path, target).unwrap();
    }

    #[test]
    fn a_link_from_an_earlier_layer_cannot_lead_out() {
        let host = tempfile::tempdir().unwrap();
        let root = host.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let outside = host.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        // Layer 1: x -> the host directory, absolute and relative.
        let l1 = layer(|b| {
            symlink(b, "x", outside.to_str().unwrap());
            symlink(b, "y", "../outside");
        });
        apply_layer(&l1[..], &root, &mut Budget::default()).unwrap();
        // Layer 2 writes through them.
        let l2 = layer(|b| {
            file(b, "x/passwd", b"owned");
            file(b, "y/shadow", b"owned");
        });
        apply_layer(&l2[..], &root, &mut Budget::default()).unwrap();
        assert_eq!(
            std::fs::read_dir(&outside).unwrap().count(),
            0,
            "wrote outside the root"
        );
        // Followed inside the root instead.
        assert!(
            root.join(outside.strip_prefix("/").unwrap())
                .join("passwd")
                .exists()
        );
    }

    #[test]
    fn whiteouts_remove_what_lower_layers_wrote() {
        let host = tempfile::tempdir().unwrap();
        let root = host.path();
        apply_layer(
            &layer(|b| {
                file(b, "a/1", b"1");
                file(b, "a/2", b"2");
                file(b, "b", b"b");
            })[..],
            root,
            &mut Budget::default(),
        )
        .unwrap();
        apply_layer(
            &layer(|b| {
                file(b, ".wh.b", b"");
                file(b, "a/.wh..wh..opq", b"");
                file(b, "a/3", b"3");
            })[..],
            root,
            &mut Budget::default(),
        )
        .unwrap();
        assert!(!root.join("b").exists());
        assert!(!root.join("a/1").exists());
        assert!(root.join("a/3").exists());
    }

    #[test]
    fn layers_that_unpack_too_far_are_refused() {
        let host = tempfile::tempdir().unwrap();
        let mut budget = Budget {
            bytes: 10,
            entries: 100,
        };
        apply_layer(
            &layer(|b| file(b, "a", b"12345"))[..],
            host.path(),
            &mut budget,
        )
        .unwrap();
        // The budget spans layers: 5 bytes are left.
        let e = apply_layer(
            &layer(|b| file(b, "b", b"123456"))[..],
            host.path(),
            &mut budget,
        )
        .unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidData);
        let mut budget = Budget {
            bytes: 100,
            entries: 1,
        };
        let e = apply_layer(
            &layer(|b| {
                file(b, "a", b"");
                file(b, "b", b"");
            })[..],
            host.path(),
            &mut budget,
        )
        .unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidData);
        let e = apply_layer(
            &layer(|b| file(b, "x/.wh...", b""))[..],
            host.path(),
            &mut Budget::default(),
        )
        .unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn extended_attributes_are_kept() {
        let host = tempfile::tempdir().unwrap();
        let root = host.path();
        let l = layer(|b| {
            b.append_pax_extensions([("SCHILY.xattr.user.towa", &b"yes"[..])])
                .unwrap();
            file(b, "f", b"x");
        });
        apply_layer(&l[..], root, &mut Budget::default()).unwrap();
        match xattr::get(root.join("f"), "user.towa") {
            Ok(v) => assert_eq!(v.as_deref(), Some(&b"yes"[..])),
            // Some filesystems under a tempdir refuse user xattrs.
            Err(e) => eprintln!("skipped: {e}"),
        }
    }
}
