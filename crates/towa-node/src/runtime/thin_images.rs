//! Images as thin volumes (ADR 4): an ext4 file, however it was made, is
//! written once into a new thin volume, which machines' disks snapshot.
//!
//! Making the ext4 file is a [`Fetch`]: from an OCI image ([`super::oci::Oci`]), or a
//! local file for tests ([`LocalFiles`]).
//!
//! **Images of the same content share their blocks.** A source the fetch can name by its
//! content ([`Resolved`]) is recorded with the volume made from it. An import of the same
//! content, by any image id (of any project), makes its volume as a snapshot of that one
//! instead of fetching again: the pool keeps the blocks while any volume uses them, so each
//! image keeps a volume of its own and is deleted alone. Imports and deletes of one content
//! run one at a time, so a snapshot's origin is not removed under it.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use towa_node_proto::v1::{ErrorKind, Image, OciSource};

use super::thin::{self, ThinPool};
use super::{Failure, ImageBackend, Imported, Result};
use crate::store::Content;

/// An image made into an ext4 file.
pub struct Fetched {
    pub ext4: PathBuf,
    pub digest: String,
    /// The default user of exec; empty for root.
    pub user: String,
    /// Remove `ext4` once it is written into the pool.
    pub temporary: bool,
}

/// What a source names now, by its content, before anything is downloaded.
pub struct Resolved {
    /// Equal for two sources exactly when fetching them makes the same image (the content,
    /// and how the ext4 is made of it).
    pub key: String,
    /// The content's digest, to fetch exactly it ([`Fetch::fetch`]'s `pinned`).
    pub digest: String,
}

#[async_trait]
pub trait Fetch: Send + Sync + 'static {
    /// The content `source` names now; `None` when it cannot be named by its content (a
    /// file that can change under its name), and its image is never shared. Asks the source
    /// every time: a tag moves, and only the source can say whether the caller may have it.
    async fn resolve(&self, _source: &OciSource) -> Result<Option<Resolved>> {
        Ok(None)
    }

    /// Makes the image as an ext4 file, in `work` if it needs room. With `pinned` (a digest
    /// from [`Fetch::resolve`]), exactly that content, whatever the source names by now.
    async fn fetch(
        &self,
        source: &OciSource,
        pinned: Option<&str>,
        work: &Path,
        progress: &(dyn Fn(u64, u64) + Send + Sync),
    ) -> Result<Fetched>;
}

/// For tests only (feature `fake`): a reference `file:///path/to/image.ext4`
/// names an ext4 file on the node, used as it is. Never in a real node: it
/// would let the node protocol read any file of the host.
#[cfg(feature = "fake")]
pub struct LocalFiles;

#[cfg(feature = "fake")]
#[async_trait]
impl Fetch for LocalFiles {
    async fn fetch(
        &self,
        source: &OciSource,
        _pinned: Option<&str>,
        _work: &Path,
        _progress: &(dyn Fn(u64, u64) + Send + Sync),
    ) -> Result<Fetched> {
        let Some(path) = source.reference.strip_prefix("file://") else {
            return Err(Failure::permanent(
                ErrorKind::SourceUnavailable,
                format!("{} is not a file:// reference", source.reference),
            ));
        };
        if !Path::new(path).is_file() {
            return Err(Failure::permanent(
                ErrorKind::SourceUnavailable,
                format!("{path} does not exist"),
            ));
        }
        Ok(Fetched {
            ext4: path.into(),
            digest: format!("file:{path}"),
            user: String::new(),
            temporary: false,
        })
    }
}

pub struct ThinImages {
    pool: Arc<ThinPool>,
    fetch: Arc<dyn Fetch>,
    work: PathBuf,
    locks: Locks,
}

/// A lock for each content key ([`Resolved::key`]), held while a volume holding it is made or
/// removed.
#[derive(Default)]
struct Locks(std::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>);

impl Locks {
    async fn lock(&self, key: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let m = {
            let mut map = self.0.lock().unwrap();
            // Held or waited for only while a guard or a waiter has it.
            map.retain(|_, m| Arc::strong_count(m) > 1);
            map.entry(key.to_owned()).or_default().clone()
        };
        m.lock_owned().await
    }
}

impl ThinImages {
    /// `work` is emptied: what is there is left by imports that died,
    /// including a filesystem mounted to be filled (its loop device goes
    /// with the mount).
    pub fn new(pool: Arc<ThinPool>, fetch: Arc<dyn Fetch>, work: PathBuf) -> Self {
        unmount_left(&work);
        if let Err(e) = std::fs::remove_dir_all(&work)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(work = %work.display(), error = %e, "emptying the import work area");
        }
        ThinImages {
            pool,
            fetch,
            work,
            locks: Locks::default(),
        }
    }
}

/// Unmounts what imports that died left mounted under `work`, the last mounted first.
fn unmount_left(work: &Path) {
    for target in mounts_under(work).iter().rev() {
        match std::process::Command::new("umount").arg(target).output() {
            Ok(o) if o.status.success() => {}
            Ok(o) => {
                tracing::warn!(target, error = %String::from_utf8_lossy(&o.stderr).trim(), "unmounting a left import")
            }
            Err(e) => tracing::warn!(target, error = %e, "unmounting a left import"),
        }
    }
}

const COPY_CHUNK: usize = 1024 * 1024;

/// Mount points at or under `dir`, in mount order.
fn mounts_under(dir: &Path) -> Vec<String> {
    let Ok(mounts) = std::fs::read_to_string("/proc/self/mounts") else {
        return vec![];
    };
    let dir = dir.to_string_lossy().into_owned();
    mounts
        .lines()
        .filter_map(|l| l.split(' ').nth(1))
        .filter(|t| *t == dir || t.starts_with(&format!("{dir}/")))
        .map(str::to_owned)
        .collect()
}

/// Copies `src` onto the device, skipping all-zero chunks: a new thin
/// volume reads as zeros, and unwritten blocks take no room in the pool.
fn copy_sparse(
    src: &Path,
    dev: &Path,
    progress: &(dyn Fn(u64, u64) + Send + Sync),
) -> std::io::Result<()> {
    let mut from = std::fs::File::open(src)?;
    let total = from.metadata()?.len();
    let mut to = std::fs::OpenOptions::new().write(true).open(dev)?;
    let mut buf = vec![0u8; COPY_CHUNK];
    let mut done = 0u64;
    let mut last_report = 0u64;
    loop {
        let mut n = 0;
        while n < buf.len() {
            let r = from.read(&mut buf[n..])?;
            if r == 0 {
                break;
            }
            n += r;
        }
        if n == 0 {
            break;
        }
        if buf[..n].iter().any(|&b| b != 0) {
            to.seek(SeekFrom::Start(done))?;
            to.write_all(&buf[..n])?;
        }
        done += n as u64;
        // Progress is reported at most every 64 MiB.
        if done - last_report >= 64 * COPY_CHUNK as u64 {
            last_report = done;
            progress(done, total);
        }
    }
    to.sync_all()?;
    progress(total, total);
    Ok(())
}

#[async_trait]
impl ImageBackend for ThinImages {
    async fn import(
        &self,
        image_id: &str,
        source: &OciSource,
        progress: &(dyn Fn(u64, u64) + Send + Sync),
    ) -> Result<Imported> {
        let owner = thin::image_owner(image_id);
        // An image is ready only once its operation finishes, so nothing uses a volume left by an
        // earlier try: start again.
        self.remove(&owner).await?;
        self.pool.check_health().await?;
        let resolved = self.fetch.resolve(source).await?;
        let _held = match &resolved {
            Some(r) => Some(self.locks.lock(&r.key).await),
            None => None,
        };
        if let Some(r) = &resolved {
            match self.snapshot(&owner, &r.key).await {
                Ok(Some(made)) => return Ok(made),
                Ok(None) => {}
                // An origin the store still lists but the pool lost (a delete that died
                // between the two): fetch instead of failing every import of the key.
                Err(e) => {
                    tracing::warn!(key = %r.key, error = %e.detail.message, "sharing an image volume; fetching instead")
                }
            }
        }
        std::fs::create_dir_all(&self.work)
            .map_err(|e| Failure::retry(ErrorKind::Internal, format!("work dir: {e}")))?;
        let pinned = resolved.as_ref().map(|r| r.digest.as_str());
        let fetched = self
            .fetch
            .fetch(source, pinned, &self.work, progress)
            .await?;
        // Recorded only as what was fetched: never under a key it may not hold.
        let key = resolved
            .filter(|r| r.digest == fetched.digest)
            .map(|r| r.key);
        let result = self.write(image_id, &fetched, key, progress).await;
        if fetched.temporary {
            let _ = std::fs::remove_file(&fetched.ext4);
        }
        let size = result?;
        Ok(Imported {
            digest: fetched.digest,
            size_bytes: size,
            user: fetched.user,
        })
    }

    async fn commit(&self, image_id: &str, machine_id: &str) -> Result<Imported> {
        let owner = thin::image_owner(image_id);
        let made = |sectors: u64| Imported {
            digest: format!("commit:{machine_id}"),
            size_bytes: sectors * 512,
            user: String::new(),
        };
        // Done before towa-node went down: the machine may not have stayed as it was since
        // (it could not start while committing, but this is not taken again on faith).
        if let Some((_, sectors)) = self.pool.volume(&owner)? {
            return Ok(made(sectors));
        }
        let Some((disk, sectors)) = self.pool.volume(&thin::machine_owner(machine_id))? else {
            return Err(Failure::permanent(
                ErrorKind::MachineNotStopped,
                "the machine has no disk on the node",
            ));
        };
        self.pool.check_health().await?;
        // A snapshot is taken only of an inactive origin (PoC item 5).
        self.pool.deactivate(disk).await?;
        let thin_id = self.pool.make(&owner, Some(disk)).await?;
        self.pool.complete(&owner, thin_id, sectors)?;
        Ok(made(sectors))
    }

    async fn delete(&self, image: &Image) -> Result<()> {
        self.remove(&thin::image_owner(&image.id)).await
    }
}

impl ThinImages {
    /// Removes an image's volume; an import snapshotting it finishes first.
    async fn remove(&self, owner: &str) -> Result<()> {
        let _held = match self.pool.content(owner)? {
            Some(c) => Some(self.locks.lock(&c.key).await),
            None => None,
        };
        self.pool.remove(owner).await
    }

    /// Makes `owner`'s volume as a snapshot of a complete image volume holding `key`, if there
    /// is one. Call with `key`'s lock held.
    async fn snapshot(&self, owner: &str, key: &str) -> Result<Option<Imported>> {
        let Some((_, origin, sectors, content)) = self.pool.volume_with(key)? else {
            return Ok(None);
        };
        // A snapshot is taken only of an inactive origin (PoC item 5); an image's volume is
        // active only while it is written.
        self.pool.deactivate(origin).await?;
        let thin_id = self.pool.make(owner, Some(origin)).await?;
        self.pool
            .complete_holding(owner, thin_id, sectors, &content)?;
        Ok(Some(Imported {
            digest: content.digest,
            size_bytes: content.size_bytes,
            user: content.user,
        }))
    }

    /// Writes the ext4 file into a new volume, recorded as holding `key` if given; returns its
    /// size.
    async fn write(
        &self,
        image_id: &str,
        fetched: &Fetched,
        key: Option<String>,
        progress: &(dyn Fn(u64, u64) + Send + Sync),
    ) -> Result<u64> {
        let owner = thin::image_owner(image_id);
        let file = &fetched.ext4;
        let size = std::fs::metadata(file)
            .map_err(|e| Failure::retry(ErrorKind::Internal, format!("{}: {e}", file.display())))?
            .len();
        let sectors = thin::sectors_for(size);
        let thin_id = self.pool.make(&owner, None).await?;
        let dev = self.pool.activate(thin_id, sectors).await?;
        let copied = {
            let (file, dev) = (file.clone(), dev.clone());
            // The progress callback is borrowed: report from here instead.
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let task = tokio::task::spawn_blocking(move || {
                copy_sparse(&file, &dev, &move |d, t| {
                    let _ = tx.send((d, t));
                })
            });
            while let Some((d, t)) = rx.recv().await {
                progress(d, t);
            }
            task.await
                .map_err(|e| Failure::retry(ErrorKind::Internal, e.to_string()))?
        };
        self.pool.deactivate(thin_id).await?;
        copied
            .map_err(|e| Failure::retry(ErrorKind::Internal, format!("writing the image: {e}")))?;
        match key {
            Some(key) => self.pool.complete_holding(
                &owner,
                thin_id,
                sectors,
                &Content {
                    key,
                    digest: fetched.digest.clone(),
                    size_bytes: size,
                    user: fetched.user.clone(),
                },
            )?,
            None => self.pool.complete(&owner, thin_id, sectors)?,
        }
        Ok(size)
    }
}
