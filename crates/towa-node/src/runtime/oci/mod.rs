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
//! `cp --preserve=xattr` into the mounted filesystem (see `ext4`).
//!
//! Adapted from sandstorm `crates/sandstorm-core/src/node/images.rs`
//! (commit f9b5a4f, Apache-2.0; see NOTICE): `Reference`, the registry
//! client, `inside`, `apply_layer`, `unpack` and the ext4 sizing.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use towa_node_proto::v1::{ErrorKind, OciSource};

use super::thin_images::{Fetch, Fetched, Resolved};
use super::{Failure, Result};

mod ext4;
mod registry;
mod unpack;

use ext4::make_ext4;
use registry::{Blob, ConfigFile, Registry};
pub use unpack::Budget;
use unpack::unpack;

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
/// How an ext4 file is made of a manifest's layers, in the key two imports share by
/// ([`Resolved::key`]). Raise it when the same layers would make a different file (how they
/// are unpacked, `EXT4_ROOM`, how `make_ext4` runs): an image made the old way is then not
/// shared with new imports.
/// 2: checked by e2fsck once made (disks of it grow without a check).
const BUILD: u32 = 2;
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

pub use towa_node_proto::reference::Reference;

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

fn parse(source: &OciSource) -> Result<(Reference, String)> {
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
    Ok((r, platform))
}

#[async_trait]
impl Fetch for Oci {
    /// The manifest for the platform, by the digest of its bytes as downloaded: what the
    /// registry serves to whoever asks with this reference, now. The key names the repository
    /// too: serving the same manifest bytes from another repository proves nothing about
    /// access to this one's layers.
    async fn resolve(&self, source: &OciSource) -> Result<Option<Resolved>> {
        let (r, platform) = parse(source)?;
        let mut reg = Registry::new(&r)?;
        let (_, digest) = reg.manifest(&r.reference, &platform).await?;
        Ok(Some(Resolved {
            key: format!(
                "oci/{BUILD}/{platform}/{}/{}@{digest}",
                r.registry, r.repository
            ),
            digest,
        }))
    }

    async fn fetch(
        &self,
        source: &OciSource,
        pinned: Option<&str>,
        work: &Path,
        progress: &(dyn Fn(u64, u64) + Send + Sync),
    ) -> Result<Fetched> {
        let (r, platform) = parse(source)?;
        let mut reg = Registry::new(&r)?;
        let (manifest, digest) = reg
            .manifest(pinned.unwrap_or(&r.reference), &platform)
            .await?;
        if let Some(want) = pinned
            && want != digest
        {
            return Err(unavailable(
                true,
                format!("the registry served {digest} for {want}"),
            ));
        }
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
            let user = read_config(&mut reg, &config, &dir, &platform).await?;
            pull_layers(&mut reg, &manifest.layers, &dir, &rootfs, total, progress).await?;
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

/// The image's config, into `dir`: the platform it is for checked, and its default user.
async fn read_config(
    reg: &mut Registry,
    config: &Blob,
    dir: &Path,
    platform: &str,
) -> Result<String> {
    let at = dir.join("config");
    reg.blob(&config.digest, &at, &mut |_| {}).await?;
    let file: ConfigFile = serde_json::from_slice(&std::fs::read(&at).map_err(internal)?)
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
    Ok(file.config.user.unwrap_or_default())
}

/// Downloads the layers one by one into `dir` and lays each over `rootfs`, reporting the bytes
/// downloaded of `total`.
async fn pull_layers(
    reg: &mut Registry,
    layers: &[Blob],
    dir: &Path,
    rootfs: &Path,
    total: u64,
    progress: &(dyn Fn(u64, u64) + Send + Sync),
) -> Result<()> {
    let mut done = 0u64;
    let mut last = Instant::now();
    let mut budget = Budget::default();
    progress(0, total);
    for layer in layers {
        let at = dir.join("layer");
        reg.blob(&layer.digest, &at, &mut |n| {
            done += n;
            if last.elapsed() >= PROGRESS_EVERY {
                last = Instant::now();
                progress(done, total);
            }
        })
        .await?;
        let (blob, kind, root) = (at.clone(), layer.media_type.clone(), rootfs.to_owned());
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
    Ok(())
}
