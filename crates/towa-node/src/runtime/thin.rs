//! Disks on a dm-thin pool (ADR 1).
//!
//! An image is a thin volume, written once and never activated again except
//! to be read through snapshots. A machine's disk is a thin snapshot of its
//! image. The pool is made outside towa-node (it is the node's storage); this
//! module only sends it messages and activates volumes.
//!
//! Rules from the PoC (item 5):
//! - Pool messages run one at a time (activating and removing volumes need not).
//! - A thin id is recorded (allocations, kind "thin") before the volume is
//!   made, and released only once the volume is confirmed gone.
//! - A snapshot is taken only of an inactive origin.
//!
//! One pool belongs to one towa-node state store: thin ids are unique in the
//! pool, so a fresh store pointed at a used pool would hand out ids that are
//! taken. The pool's transaction id is stamped with the node's and checked
//! at open.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use towa_node_proto::v1::ErrorKind;

use super::disk::{internal, run, store_failure};
use super::{Failure, Result};
use crate::store::{Content, Store};

/// 64 KiB blocks, as in the PoC.
pub const BLOCK_SECTORS: u64 = 128;
const MAX_THIN_ID: u64 = (1 << 24) - 1;

/// What a volume is for, as recorded in the store.
pub fn image_owner(image_id: &str) -> String {
    format!("image:{image_id}")
}

pub fn machine_owner(machine_id: &str) -> String {
    format!("machine:{machine_id}")
}

pub struct ThinPool {
    /// The pool's device-mapper name.
    pool: String,
    /// Names of the volumes this node activates start with this.
    prefix: String,
    store: Mutex<Store>,
    ops: tokio::sync::Mutex<()>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct PoolStatus {
    pub transaction_id: u64,
    pub used_data_blocks: u64,
    pub total_data_blocks: u64,
    pub used_metadata_blocks: u64,
    pub total_metadata_blocks: u64,
    /// "rw", or "ro" / "out_of_data_space" / "Fail" when the pool cannot
    /// take new work.
    pub mode: String,
}

/// The mode of a pool that takes new work.
pub const MODE_RW: &str = "rw";

fn parse_status(line: &str) -> Option<PoolStatus> {
    // <start> <len> thin-pool <transaction id> <meta used>/<total>
    //   <data used>/<total> <held root> <mode> ...
    let f: Vec<&str> = line.split_whitespace().collect();
    if f.get(2) != Some(&"thin-pool") {
        return None;
    }
    if f.get(3) == Some(&"Fail") {
        return Some(PoolStatus {
            transaction_id: 0,
            used_data_blocks: 0,
            total_data_blocks: 0,
            used_metadata_blocks: 0,
            total_metadata_blocks: 0,
            mode: "Fail".into(),
        });
    }
    let of = |i: usize| -> Option<(u64, u64)> {
        let (used, total) = f.get(i)?.split_once('/')?;
        Some((used.parse().ok()?, total.parse().ok()?))
    };
    let (metadata, data) = (of(4)?, of(5)?);
    Some(PoolStatus {
        transaction_id: f.get(3)?.parse().ok()?,
        used_data_blocks: data.0,
        total_data_blocks: data.1,
        used_metadata_blocks: metadata.0,
        total_metadata_blocks: metadata.1,
        mode: f.get(7)?.to_string(),
    })
}

/// A transaction id derived from the node id, never 0.
fn stamp(node_id: &str) -> u64 {
    // FNV-1a: stable across builds, unlike the std hasher.
    let mut h: u64 = 0xcbf29ce484222325;
    for b in node_id.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    (h >> 1).max(1)
}

impl ThinPool {
    /// Opens the pool for the node whose store is at `db`. Refuses a pool
    /// that another store has used.
    pub async fn open(pool: &str, prefix: &str, db: &Path) -> Result<Self> {
        let store = Store::open(db).map_err(store_failure)?;
        let node_id = store.node_id().map_err(store_failure)?;
        let p = ThinPool {
            pool: pool.into(),
            prefix: prefix.into(),
            store: Mutex::new(store),
            ops: tokio::sync::Mutex::new(()),
        };
        let status = p.status().await?;
        let want = stamp(&node_id);
        if status.transaction_id == 0 {
            if status.used_data_blocks != 0 {
                return Err(Failure::permanent(
                    ErrorKind::NodeUnhealthy,
                    format!("thin pool {pool} holds data but was never stamped by a towa-node"),
                ));
            }
            p.message(&format!("set_transaction_id 0 {want}")).await?;
        } else if status.transaction_id != want {
            return Err(Failure::permanent(
                ErrorKind::NodeUnhealthy,
                format!("thin pool {pool} belongs to another towa-node state store"),
            ));
        }
        Ok(p)
    }

    pub fn pool_device(&self) -> PathBuf {
        PathBuf::from("/dev/mapper").join(&self.pool)
    }

    pub async fn status(&self) -> Result<PoolStatus> {
        let out = run("dmsetup", &["status", &self.pool]).await?;
        parse_status(out.trim())
            .ok_or_else(|| internal(format!("cannot read the status of {}", self.pool)))
    }

    /// Fails with NODE_UNHEALTHY when the pool cannot take new work.
    pub async fn check_health(&self) -> Result<()> {
        let s = self.status().await?;
        if s.mode != MODE_RW {
            return Err(Failure::retry(
                ErrorKind::NodeUnhealthy,
                format!("thin pool {} is {}", self.pool, s.mode),
            ));
        }
        Ok(())
    }

    async fn message(&self, msg: &str) -> Result<()> {
        run("dmsetup", &["message", &self.pool, "0", msg])
            .await
            .map(|_| ())
    }

    fn device_name(&self, thin_id: u64) -> String {
        format!("{}-t{thin_id}", self.prefix)
    }

    /// The device of an active volume (whether or not it is active).
    fn device(&self, thin_id: u64) -> PathBuf {
        PathBuf::from("/dev/mapper").join(self.device_name(thin_id))
    }

    /// The complete volume of `owner`: (thin id, sectors).
    pub fn volume(&self, owner: &str) -> Result<Option<(u64, u64)>> {
        self.store
            .lock()
            .unwrap()
            .volume(owner)
            .map_err(store_failure)
    }

    /// The thin id recorded for `owner`, complete or not.
    fn allocated(&self, owner: &str) -> Result<Option<u64>> {
        self.store
            .lock()
            .unwrap()
            .allocation_of("thin", owner)
            .map_err(store_failure)
    }

    fn allocate(&self, owner: &str) -> Result<u64> {
        if let Some(id) = self.allocated(owner)? {
            return Ok(id);
        }
        self.store
            .lock()
            .unwrap()
            .write(|tx| tx.allocate("thin", owner, 1, MAX_THIN_ID))
            .map_err(store_failure)?
            .ok_or_else(|| Failure::retry(ErrorKind::NoCapacity, "no free thin id"))
    }

    /// Makes `owner`'s volume, empty or as a snapshot of `origin`, replacing
    /// a half-made one. Not yet complete: call [`ThinPool::complete`] once
    /// it holds what it should.
    pub async fn make(&self, owner: &str, origin: Option<u64>) -> Result<u64> {
        let id = self.allocate(owner)?;
        // A half-made volume from an earlier try.
        self.deactivate(id).await?;
        let _g = self.ops.lock().await;
        let _ = self.delete(id).await;
        match origin {
            None => self.message(&format!("create_thin {id}")).await?,
            Some(o) => self.message(&format!("create_snap {id} {o}")).await?,
        }
        Ok(id)
    }

    pub fn complete(&self, owner: &str, thin_id: u64, sectors: u64) -> Result<()> {
        self.store
            .lock()
            .unwrap()
            .write(|tx| tx.put_volume(owner, thin_id, sectors))
            .map_err(store_failure)
    }

    /// Like [`ThinPool::complete`], recording in the same write what the volume holds, for
    /// [`ThinPool::volume_with`] to find.
    pub fn complete_holding(
        &self,
        owner: &str,
        thin_id: u64,
        sectors: u64,
        content: &Content,
    ) -> Result<()> {
        self.store
            .lock()
            .unwrap()
            .write(|tx| {
                tx.put_content(owner, content)?;
                tx.put_volume(owner, thin_id, sectors)
            })
            .map_err(store_failure)
    }

    /// What `owner`'s volume was recorded to hold.
    pub fn content(&self, owner: &str) -> Result<Option<Content>> {
        self.store
            .lock()
            .unwrap()
            .content(owner)
            .map_err(store_failure)
    }

    /// A complete volume holding `key`: (owner, thin id, sectors, content).
    pub fn volume_with(&self, key: &str) -> Result<Option<(String, u64, u64, Content)>> {
        self.store
            .lock()
            .unwrap()
            .volume_with(key)
            .map_err(store_failure)
    }

    /// Activates a volume; idempotent. Returns its device. Whether it is active is whether
    /// its device is there (dmsetup makes and removes it, through udev or itself).
    pub async fn activate(&self, thin_id: u64, sectors: u64) -> Result<PathBuf> {
        let name = self.device_name(thin_id);
        let dev = self.device(thin_id);
        if !dev.exists() {
            let pool = self.pool_device();
            let table = format!("0 {sectors} thin {} {thin_id}", pool.display());
            let made = run("dmsetup", &["create", &name, "--table", &table]).await;
            if made.is_ok() && !dev.exists() {
                // Made, with no node (no udev): the node is made.
                run("dmsetup", &["mknodes", &name]).await?;
            } else if made.is_err() && !dev.exists() {
                // Active in the kernel with no node (udev missed it): the node is made.
                if !self.in_kernel(&name).await {
                    made?;
                }
                run("dmsetup", &["mknodes", &name]).await?;
            }
        }
        Ok(dev)
    }

    pub async fn deactivate(&self, thin_id: u64) -> Result<()> {
        let name = self.device_name(thin_id);
        // Whether it is active is whether its node is there (no process for the usual case of
        // nothing to do); one udev missed is found by `activate`, which makes its node.
        if self.device(thin_id).exists() {
            let removed = run("dmsetup", &["remove", "--retry", &name]).await;
            // Removed meanwhile is removed.
            if removed.is_err() && self.in_kernel(&name).await {
                removed?;
            }
        }
        Ok(())
    }

    /// Deletes the volume `id` from the pool. If that fails while it is still active with no
    /// node (udev missed it, so `deactivate` saw nothing to do), it is deactivated and the
    /// delete tried again: only a failed delete asks the kernel.
    async fn delete(&self, id: u64) -> Result<()> {
        let msg = format!("delete {id}");
        let first = self.message(&msg).await;
        let name = self.device_name(id);
        if first.is_err() && self.in_kernel(&name).await {
            run("dmsetup", &["remove", "--retry", &name]).await?;
            return self.message(&msg).await;
        }
        first
    }

    /// Whether the kernel has the device `name`, whatever /dev holds.
    async fn in_kernel(&self, name: &str) -> bool {
        run("dmsetup", &["info", name]).await.is_ok()
    }

    /// Whether the pool gives new blocks as zeros (it was not made with `skip_block_zeroing`):
    /// a filesystem made on a new volume may then leave its tables unwritten.
    pub async fn zeroes_new_blocks(&self) -> bool {
        match run("dmsetup", &["table", &self.pool]).await {
            Ok(t) => !t.contains("skip_block_zeroing"),
            Err(_) => false,
        }
    }

    /// Removes `owner`'s volume, complete or not, and what it was recorded to hold;
    /// idempotent. Its snapshots stay usable.
    pub async fn remove(&self, owner: &str) -> Result<()> {
        let Some(id) = self.allocated(owner)? else {
            return Ok(());
        };
        self.deactivate(id).await?;
        {
            let _g = self.ops.lock().await;
            if let Err(e) = self.delete(id).await {
                // Gone already is fine; anything else is not.
                if !e.detail.message.contains("No data available")
                    && !e.detail.message.contains("ENODATA")
                {
                    return Err(e);
                }
            }
        }
        self.store
            .lock()
            .unwrap()
            .write(|tx| {
                tx.remove_volume(owner)?;
                tx.release("thin", id)
            })
            .map_err(store_failure)
    }
}

/// Sectors for `bytes`, rounded up to whole pool blocks.
pub fn sectors_for(bytes: u64) -> u64 {
    bytes.div_ceil(512).div_ceil(BLOCK_SECTORS) * BLOCK_SECTORS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pool_status_lines_are_read() {
        let s = parse_status("0 2097152 thin-pool 7 120/4096 33/16384 - rw discard_passdown queue_if_no_space - 1024").unwrap();
        assert_eq!(
            s,
            PoolStatus {
                transaction_id: 7,
                used_data_blocks: 33,
                total_data_blocks: 16384,
                used_metadata_blocks: 120,
                total_metadata_blocks: 4096,
                mode: "rw".into()
            }
        );
        assert_eq!(
            parse_status("0 2097152 thin-pool Fail").unwrap().mode,
            "Fail"
        );
        assert!(parse_status("0 100 linear 8:0 0").is_none());
    }

    #[test]
    fn sizes_round_up_to_blocks() {
        assert_eq!(sectors_for(1), 128);
        assert_eq!(sectors_for(64 * 1024), 128);
        assert_eq!(sectors_for(64 * 1024 + 1), 256);
    }

    #[test]
    fn stamps_are_stable_and_never_zero() {
        assert_eq!(stamp("a"), stamp("a"));
        assert_ne!(stamp("a"), stamp("b"));
        assert_ne!(stamp(""), 0);
    }
}
