//! Durable state of towa-node.
//!
//! What is kept: the declarations (the latest spec of every machine, with
//! tombstones for deleted ones), images, operations, allocations, the node id
//! and the revision counter. What is not kept: phase and conditions. Those are
//! rebuilt at every start by looking at what actually exists.
//!
//! Every change and the revision it is reported under are written in one
//! transaction, so the revision never goes backwards across a restart.
//!
//! The revision kept (meta `revision`) is a ceiling: revisions up to it may have been handed
//! out. It is raised [`REVISION_BLOCK`] at a time, so that a revision that only reports
//! something (a machine's phase) needs no write of its own. After a restart, revisions go on
//! from the ceiling: they skip, never repeat. Only one [`Store`] of a node takes revisions.

use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

use prost::Message;
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use towa_node_proto::v1::{Image, MachineSpec, Operation};

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("database: {0}")]
    Db(#[from] rusqlite::Error),
    #[error("decode: {0}")]
    Decode(#[from] prost::DecodeError),
    #[error("unsupported schema version {0}")]
    Schema(i64),
}

pub type Result<T> = std::result::Result<T, StoreError>;

const SCHEMA_VERSION: i64 = 1;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS meta (
  key   TEXT PRIMARY KEY,
  value TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS machines (
  id         TEXT PRIMARY KEY,
  generation INTEGER NOT NULL,
  spec       BLOB NOT NULL,
  deleted    INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS images (
  id     TEXT PRIMARY KEY,
  image  BLOB NOT NULL
);
-- finished: 0 while the operation runs, else when it finished (unix seconds, at least 2). A
-- towa-node before 2026-12-17 wrote 1 for every finished one: such rows are given their time
-- when the store is opened (`Store::init`). Both read 0 as unfinished, anything else as
-- finished.
CREATE TABLE IF NOT EXISTS operations (
  id        TEXT PRIMARY KEY,
  operation BLOB NOT NULL,
  finished  INTEGER NOT NULL DEFAULT 0
);
-- Thin volumes that are complete: an image fully written, a machine's disk
-- created and grown. The thin id is allocated (kind 'thin') before the
-- volume is made; a volume without a row here is half-made.
CREATE TABLE IF NOT EXISTS volumes (
  owner   TEXT PRIMARY KEY,
  thin_id INTEGER NOT NULL,
  sectors INTEGER NOT NULL
);
-- Values kept whole (the egress configuration from towa-api).
CREATE TABLE IF NOT EXISTS blobs (
  key   TEXT PRIMARY KEY,
  value BLOB NOT NULL
);
-- What an image volume holds, for an import of the same content to snapshot it instead of
-- fetching it again: only images made from content-addressed sources (an OCI manifest by its
-- digest), never a commit. A row counts only while its owner's volume is complete; it is
-- removed with the volume. Added in schema version 1: an older towa-node ignores it, and
-- neither removes nor rewrites its rows, so going back to one in the middle of an import can
-- leave a row naming what a volume no longer holds.
CREATE TABLE IF NOT EXISTS image_contents (
  owner      TEXT PRIMARY KEY,
  key        TEXT NOT NULL,
  digest     TEXT NOT NULL,
  size_bytes INTEGER NOT NULL,
  user       TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS image_contents_key ON image_contents (key);
CREATE TABLE IF NOT EXISTS allocations (
  kind  TEXT NOT NULL,
  value INTEGER NOT NULL,
  owner TEXT NOT NULL,
  PRIMARY KEY (kind, value)
);
"#;

/// What an image volume holds (table `image_contents`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Content {
    /// Equal for two sources exactly when importing them makes the same image.
    pub key: String,
    pub digest: String,
    pub size_bytes: u64,
    /// The default user of exec; empty for root.
    pub user: String,
}

fn content_of(r: &rusqlite::Row<'_>, at: usize) -> rusqlite::Result<Content> {
    Ok(Content {
        key: r.get(at)?,
        digest: r.get(at + 1)?,
        size_bytes: r.get::<_, i64>(at + 2)? as u64,
        user: r.get(at + 3)?,
    })
}

/// A machine as the store keeps it.
#[derive(Clone, Debug, PartialEq)]
pub struct MachineRecord {
    pub spec: MachineSpec,
    /// Deletion has been carried out: only the id and the generation matter.
    pub deleted: bool,
}

impl MachineRecord {
    pub fn id(&self) -> &str {
        &self.spec.id
    }
    pub fn generation(&self) -> u64 {
        self.spec.generation
    }
}

pub struct Store {
    conn: Connection,
    /// The last revision handed out.
    revision: u64,
    /// The revision kept in the store: revisions up to it may be handed out without a write.
    ceiling: u64,
}

/// How many revisions the ceiling is raised by at once.
pub const REVISION_BLOCK: u64 = 1024;

/// One connection to the node's state store, shared by its parts (the node and its egress). A
/// runtime may hold its own connection for allocations; it takes no revisions.
#[derive(Clone)]
pub struct SharedStore(Arc<Mutex<Store>>);

impl SharedStore {
    pub fn new(store: Store) -> Self {
        SharedStore(Arc::new(Mutex::new(store)))
    }

    /// The store, for one short use: never held across an await, and taken after any other
    /// lock its holder needs.
    pub fn lock(&self) -> MutexGuard<'_, Store> {
        self.0.lock().unwrap()
    }
}

impl From<Store> for SharedStore {
    fn from(store: Store) -> Self {
        SharedStore::new(store)
    }
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path)?;
        Self::init(conn)
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "FULL")?;
        // A runtime may hold its own connection for allocations.
        conn.busy_timeout(std::time::Duration::from_secs(10))?;
        conn.execute_batch(SCHEMA)?;
        let mut store = Store {
            conn,
            revision: 0,
            ceiling: 0,
        };
        match store.meta("schema_version")? {
            None => store.set_meta("schema_version", &SCHEMA_VERSION.to_string())?,
            Some(v) => {
                let v: i64 = v.parse().unwrap_or(-1);
                if v != SCHEMA_VERSION {
                    return Err(StoreError::Schema(v));
                }
            }
        }
        store.date_finished_operations()?;
        store.ceiling = store
            .meta("revision")?
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        store.revision = store.ceiling;
        Ok(store)
    }

    /// Gives finished operations that an older towa-node marked with 1 the time they finished,
    /// so that they are kept and pruned by it.
    fn date_finished_operations(&self) -> Result<()> {
        let rows: Vec<(String, Vec<u8>)> = {
            let mut stmt = self
                .conn
                .prepare("SELECT id, operation FROM operations WHERE finished = 1")?;
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?
        };
        for (id, b) in rows {
            let op = Operation::decode(b.as_slice())?;
            self.conn.execute(
                "UPDATE operations SET finished = ?2 WHERE id = ?1 AND finished = 1",
                params![id, finished_value(&op)],
            )?;
        }
        Ok(())
    }

    fn meta(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
            .optional()?)
    }

    fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn blob(&self, key: &str) -> Result<Option<Vec<u8>>> {
        Ok(self
            .conn
            .query_row("SELECT value FROM blobs WHERE key = ?1", [key], |r| {
                r.get(0)
            })
            .optional()?)
    }

    pub fn put_blob(&self, key: &str, value: &[u8]) -> Result<()> {
        self.conn.execute(
            "INSERT INTO blobs (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    /// The node id, made at the first start and kept from then on.
    pub fn node_id(&self) -> Result<String> {
        if let Some(id) = self.meta("node_id")? {
            return Ok(id);
        }
        // Another connection may be making it at the same time: the first wins.
        self.conn.execute(
            "INSERT INTO meta (key, value) VALUES ('node_id', ?1) ON CONFLICT(key) DO NOTHING",
            [uuid::Uuid::new_v4().to_string()],
        )?;
        Ok(self.meta("node_id")?.expect("just written"))
    }

    /// The last revision handed out.
    pub fn revision(&self) -> Result<u64> {
        Ok(self.revision)
    }

    /// Takes the next revision, for a change kept nowhere but in what is reported: written to
    /// the store only when the ceiling is reached.
    pub fn bump(&mut self) -> Result<u64> {
        let next = self.revision + 1;
        if next > self.ceiling {
            let ceiling = next + REVISION_BLOCK;
            self.set_meta("revision", &ceiling.to_string())?;
            self.ceiling = ceiling;
        }
        self.revision = next;
        Ok(next)
    }

    /// Runs `f` in one transaction. Revisions taken with [`Tx::bump`] are
    /// stored with the changes (the ceiling raised in it when they reach it).
    pub fn write<T>(&mut self, f: impl FnOnce(&mut Tx<'_>) -> Result<T>) -> Result<T> {
        let start = self.revision;
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut w = Tx {
            tx,
            revision: start,
        };
        let out = f(&mut w)?;
        let Tx { tx, revision } = w;
        let mut ceiling = self.ceiling;
        if revision > ceiling {
            ceiling = revision + REVISION_BLOCK;
            tx.execute(
                "INSERT INTO meta (key, value) VALUES ('revision', ?1)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                [ceiling.to_string()],
            )?;
        }
        tx.commit()?;
        self.revision = revision;
        self.ceiling = ceiling;
        Ok(out)
    }

    pub fn machine(&self, id: &str) -> Result<Option<MachineRecord>> {
        self.conn
            .query_row(
                "SELECT spec, deleted FROM machines WHERE id = ?1",
                [id],
                |r| Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, bool>(1)?)),
            )
            .optional()?
            .map(|(spec, deleted)| {
                Ok(MachineRecord {
                    spec: MachineSpec::decode(spec.as_slice())?,
                    deleted,
                })
            })
            .transpose()
    }

    pub fn machines(&self) -> Result<Vec<MachineRecord>> {
        let mut stmt = self
            .conn
            .prepare("SELECT spec, deleted FROM machines ORDER BY id")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, bool>(1)?)))?;
        rows.map(|row| {
            let (spec, deleted) = row?;
            Ok(MachineRecord {
                spec: MachineSpec::decode(spec.as_slice())?,
                deleted,
            })
        })
        .collect()
    }

    pub fn image(&self, id: &str) -> Result<Option<Image>> {
        self.conn
            .query_row("SELECT image FROM images WHERE id = ?1", [id], |r| {
                r.get::<_, Vec<u8>>(0)
            })
            .optional()?
            .map(|b| Ok(Image::decode(b.as_slice())?))
            .transpose()
    }

    pub fn images(&self) -> Result<Vec<Image>> {
        let mut stmt = self.conn.prepare("SELECT image FROM images ORDER BY id")?;
        let rows = stmt.query_map([], |r| r.get::<_, Vec<u8>>(0))?;
        rows.map(|b| Ok(Image::decode(b?.as_slice())?)).collect()
    }

    pub fn operation(&self, id: &str) -> Result<Option<Operation>> {
        self.conn
            .query_row(
                "SELECT operation FROM operations WHERE id = ?1",
                [id],
                |r| r.get::<_, Vec<u8>>(0),
            )
            .optional()?
            .map(|b| Ok(Operation::decode(b.as_slice())?))
            .transpose()
    }

    /// Operations that have not finished.
    pub fn unfinished_operations(&self) -> Result<Vec<Operation>> {
        let mut stmt = self
            .conn
            .prepare("SELECT operation FROM operations WHERE finished = 0 ORDER BY id")?;
        let rows = stmt.query_map([], |r| r.get::<_, Vec<u8>>(0))?;
        rows.map(|b| Ok(Operation::decode(b?.as_slice())?))
            .collect()
    }

    /// Operations that finished at or after `since_unix` (seconds).
    pub fn finished_operations_since(&self, since_unix: i64) -> Result<Vec<Operation>> {
        let mut stmt = self.conn.prepare(
            "SELECT operation FROM operations WHERE finished != 0 AND finished >= ?1 ORDER BY id",
        )?;
        let rows = stmt.query_map([since_unix.max(FINISHED_MIN)], |r| r.get::<_, Vec<u8>>(0))?;
        rows.map(|b| Ok(Operation::decode(b?.as_slice())?))
            .collect()
    }

    /// Removes the operations that finished before `before_unix` (seconds). Returns how many.
    pub fn prune_operations(&self, before_unix: i64) -> Result<usize> {
        Ok(self.conn.execute(
            "DELETE FROM operations WHERE finished != 0 AND finished < ?1",
            [before_unix],
        )?)
    }

    /// A complete volume: (thin id, sectors).
    pub fn volume(&self, owner: &str) -> Result<Option<(u64, u64)>> {
        Ok(self
            .conn
            .query_row(
                "SELECT thin_id, sectors FROM volumes WHERE owner = ?1",
                [owner],
                |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64)),
            )
            .optional()?)
    }

    /// The content recorded for `owner`'s volume, complete or not.
    pub fn content(&self, owner: &str) -> Result<Option<Content>> {
        Ok(self
            .conn
            .query_row(
                "SELECT key, digest, size_bytes, user FROM image_contents WHERE owner = ?1",
                [owner],
                |r| content_of(r, 0),
            )
            .optional()?)
    }

    /// A complete volume holding `key`: (owner, thin id, sectors, content).
    pub fn volume_with(&self, key: &str) -> Result<Option<(String, u64, u64, Content)>> {
        Ok(self
            .conn
            .query_row(
                "SELECT c.owner, v.thin_id, v.sectors, c.key, c.digest, c.size_bytes, c.user
                 FROM image_contents c JOIN volumes v ON v.owner = c.owner
                 WHERE c.key = ?1 ORDER BY c.owner LIMIT 1",
                [key],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get::<_, i64>(1)? as u64,
                        r.get::<_, i64>(2)? as u64,
                        content_of(r, 3)?,
                    ))
                },
            )
            .optional()?)
    }

    /// The value of `kind` owned by `owner`, if any.
    pub fn allocation_of(&self, kind: &str, owner: &str) -> Result<Option<u64>> {
        Ok(self
            .conn
            .query_row(
                "SELECT value FROM allocations WHERE kind = ?1 AND owner = ?2",
                [kind, owner],
                |r| r.get::<_, i64>(0),
            )
            .optional()?
            .map(|v| v as u64))
    }

    /// The values of `kind` already allocated, with their owners.
    pub fn allocations(&self, kind: &str) -> Result<Vec<(u64, String)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT value, owner FROM allocations WHERE kind = ?1 ORDER BY value")?;
        let rows = stmt.query_map([kind], |r| Ok((r.get::<_, i64>(0)? as u64, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

/// The least `finished` value of a finished operation (1 is an older towa-node's mark).
const FINISHED_MIN: i64 = 2;

/// The `finished` column of an operation: 0 while it runs, else when it finished.
fn finished_value(op: &Operation) -> i64 {
    match &op.finished_at {
        None => 0,
        Some(t) => t.seconds.max(FINISHED_MIN),
    }
}

/// A write transaction.
pub struct Tx<'a> {
    tx: Transaction<'a>,
    revision: u64,
}

impl Tx<'_> {
    /// Takes the next revision.
    pub fn bump(&mut self) -> u64 {
        self.revision += 1;
        self.revision
    }

    pub fn put_machine(&mut self, record: &MachineRecord) -> Result<()> {
        self.tx.execute(
            "INSERT INTO machines (id, generation, spec, deleted) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(id) DO UPDATE SET generation = excluded.generation,
               spec = excluded.spec, deleted = excluded.deleted",
            params![
                record.id(),
                record.generation() as i64,
                record.spec.encode_to_vec(),
                record.deleted
            ],
        )?;
        Ok(())
    }

    pub fn remove_machine(&mut self, id: &str) -> Result<()> {
        self.tx
            .execute("DELETE FROM machines WHERE id = ?1", [id])?;
        Ok(())
    }

    pub fn put_image(&mut self, image: &Image) -> Result<()> {
        self.tx.execute(
            "INSERT INTO images (id, image) VALUES (?1, ?2)
             ON CONFLICT(id) DO UPDATE SET image = excluded.image",
            params![image.id, image.encode_to_vec()],
        )?;
        Ok(())
    }

    pub fn remove_image(&mut self, id: &str) -> Result<()> {
        self.tx.execute("DELETE FROM images WHERE id = ?1", [id])?;
        Ok(())
    }

    pub fn put_operation(&mut self, op: &Operation) -> Result<()> {
        let finished = finished_value(op);
        self.tx.execute(
            "INSERT INTO operations (id, operation, finished) VALUES (?1, ?2, ?3)
             ON CONFLICT(id) DO UPDATE SET operation = excluded.operation,
               finished = excluded.finished",
            params![op.id, op.encode_to_vec(), finished],
        )?;
        Ok(())
    }

    /// Records the lowest free value of `kind` in `[min, max]` as owned by
    /// `owner`. Record first, act second: a value is never handed out twice.
    pub fn allocate(&mut self, kind: &str, owner: &str, min: u64, max: u64) -> Result<Option<u64>> {
        let used: Vec<i64> = {
            let mut stmt = self
                .tx
                .prepare("SELECT value FROM allocations WHERE kind = ?1 ORDER BY value")?;
            stmt.query_map([kind], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?
        };
        let mut candidate = min;
        for v in used.into_iter().map(|v| v as u64) {
            if v < candidate {
                continue;
            }
            if v > candidate {
                break;
            }
            candidate += 1;
        }
        if candidate > max {
            return Ok(None);
        }
        self.tx.execute(
            "INSERT INTO allocations (kind, value, owner) VALUES (?1, ?2, ?3)",
            params![kind, candidate as i64, owner],
        )?;
        Ok(Some(candidate))
    }

    pub fn put_volume(&mut self, owner: &str, thin_id: u64, sectors: u64) -> Result<()> {
        self.tx.execute(
            "INSERT INTO volumes (owner, thin_id, sectors) VALUES (?1, ?2, ?3)
             ON CONFLICT(owner) DO UPDATE SET thin_id = excluded.thin_id,
               sectors = excluded.sectors",
            params![owner, thin_id as i64, sectors as i64],
        )?;
        Ok(())
    }

    /// Removes the volume's row, and what it was recorded to hold.
    pub fn remove_volume(&mut self, owner: &str) -> Result<()> {
        self.tx
            .execute("DELETE FROM volumes WHERE owner = ?1", [owner])?;
        self.tx
            .execute("DELETE FROM image_contents WHERE owner = ?1", [owner])?;
        Ok(())
    }

    pub fn put_content(&mut self, owner: &str, c: &Content) -> Result<()> {
        self.tx.execute(
            "INSERT INTO image_contents (owner, key, digest, size_bytes, user)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(owner) DO UPDATE SET key = excluded.key, digest = excluded.digest,
               size_bytes = excluded.size_bytes, user = excluded.user",
            params![owner, c.key, c.digest, c.size_bytes as i64, c.user],
        )?;
        Ok(())
    }

    /// Frees a value. Call only after what it named is confirmed gone.
    pub fn release(&mut self, kind: &str, value: u64) -> Result<()> {
        self.tx.execute(
            "DELETE FROM allocations WHERE kind = ?1 AND value = ?2",
            params![kind, value as i64],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(id: &str, generation: u64) -> MachineSpec {
        MachineSpec {
            id: id.into(),
            generation,
            ..Default::default()
        }
    }

    #[test]
    fn revision_and_records_survive_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let node_id;
        {
            let mut s = Store::open(&path).unwrap();
            node_id = s.node_id().unwrap();
            s.write(|tx| {
                tx.bump();
                tx.put_machine(&MachineRecord {
                    spec: spec("m1", 1),
                    deleted: false,
                })?;
                tx.bump();
                Ok(())
            })
            .unwrap();
        }
        let s = Store::open(&path).unwrap();
        // Up to the ceiling: never back.
        assert!(s.revision().unwrap() >= 2);
        assert_eq!(s.node_id().unwrap(), node_id);
        assert_eq!(s.machine("m1").unwrap().unwrap().generation(), 1);
    }

    #[test]
    fn failed_write_keeps_nothing() {
        let mut s = Store::open_in_memory().unwrap();
        let r: Result<()> = s.write(|tx| {
            tx.bump();
            tx.put_machine(&MachineRecord {
                spec: spec("m1", 1),
                deleted: false,
            })?;
            Err(StoreError::Schema(0))
        });
        assert!(r.is_err());
        assert_eq!(s.revision().unwrap(), 0);
        assert!(s.machine("m1").unwrap().is_none());
    }

    #[test]
    fn allocate_takes_lowest_free_and_reuses_released() {
        let mut s = Store::open_in_memory().unwrap();
        let a = s.write(|tx| tx.allocate("slot", "a", 1, 3)).unwrap();
        let b = s.write(|tx| tx.allocate("slot", "b", 1, 3)).unwrap();
        let c = s.write(|tx| tx.allocate("slot", "c", 1, 3)).unwrap();
        let d = s.write(|tx| tx.allocate("slot", "d", 1, 3)).unwrap();
        assert_eq!((a, b, c, d), (Some(1), Some(2), Some(3), None));
        s.write(|tx| tx.release("slot", 2)).unwrap();
        assert_eq!(
            s.write(|tx| tx.allocate("slot", "e", 1, 3)).unwrap(),
            Some(2)
        );
        assert_eq!(
            s.allocations("slot").unwrap(),
            vec![(1, "a".into()), (2, "e".into()), (3, "c".into())]
        );
    }

    #[test]
    fn revisions_that_only_report_are_written_once_a_block() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let ceiling = |path: &Path| {
            let c = Connection::open(path).unwrap();
            c.query_row("SELECT value FROM meta WHERE key = 'revision'", [], |r| {
                r.get::<_, String>(0)
            })
            .unwrap()
            .parse::<u64>()
            .unwrap()
        };
        let last;
        {
            let mut s = Store::open(&path).unwrap();
            assert_eq!(s.bump().unwrap(), 1);
            let first = ceiling(&path);
            assert!(first >= 1);
            for _ in 0..REVISION_BLOCK / 2 {
                s.bump().unwrap();
            }
            // Within the block: nothing written.
            assert_eq!(ceiling(&path), first);
            // A write in the same sequence.
            let r = s
                .write(|tx| {
                    tx.put_machine(&MachineRecord {
                        spec: spec("m1", 1),
                        deleted: false,
                    })?;
                    Ok(tx.bump())
                })
                .unwrap();
            assert_eq!(r, REVISION_BLOCK / 2 + 2);
            for _ in 0..REVISION_BLOCK {
                s.bump().unwrap();
            }
            last = s.revision().unwrap();
            assert!(ceiling(&path) >= last);
        }
        // An older towa-node reading the store goes on from the ceiling too.
        let s = Store::open(&path).unwrap();
        assert!(s.revision().unwrap() >= last);
        assert_eq!(s.revision().unwrap(), ceiling(&path));
    }

    #[test]
    fn a_store_written_before_revision_blocks_opens() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        {
            let s = Store::open(&path).unwrap();
            // As an older towa-node left it: the exact last revision.
            s.set_meta("revision", "41").unwrap();
        }
        let mut s = Store::open(&path).unwrap();
        assert_eq!(s.revision().unwrap(), 41);
        assert_eq!(s.bump().unwrap(), 42);
    }

    fn finished_op(id: &str, at: Option<i64>) -> Operation {
        Operation {
            id: id.into(),
            finished_at: at.map(|seconds| prost_types::Timestamp { seconds, nanos: 0 }),
            ..Default::default()
        }
    }

    #[test]
    fn finished_operations_are_kept_by_when_and_pruned() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        {
            let s = Store::open(&path).unwrap();
            // As a towa-node before the finish time was kept would have written them.
            for (op, finished) in [
                (finished_op("old", Some(1_000)), 1),
                (finished_op("recent", Some(5_000)), 1),
                (finished_op("running", None), 0),
            ] {
                s.conn
                    .execute(
                        "INSERT INTO operations (id, operation, finished) VALUES (?1, ?2, ?3)",
                        params![op.id, op.encode_to_vec(), finished],
                    )
                    .unwrap();
            }
        }
        let mut s = Store::open(&path).unwrap();
        s.write(|tx| tx.put_operation(&finished_op("new", Some(6_000))))
            .unwrap();
        let ids = |ops: Vec<Operation>| ops.into_iter().map(|o| o.id).collect::<Vec<_>>();
        assert_eq!(
            ids(s.finished_operations_since(4_000).unwrap()),
            ["new", "recent"]
        );
        assert_eq!(
            ids(s.finished_operations_since(0).unwrap()),
            ["new", "old", "recent"]
        );
        assert_eq!(s.prune_operations(4_000).unwrap(), 1);
        assert!(s.operation("old").unwrap().is_none());
        assert_eq!(ids(s.unfinished_operations().unwrap()), ["running"]);
        assert_eq!(
            ids(s.finished_operations_since(0).unwrap()),
            ["new", "recent"]
        );
    }

    fn content(key: &str) -> Content {
        Content {
            key: key.into(),
            digest: "sha256:aa".into(),
            size_bytes: 1000,
            user: "nobody".into(),
        }
    }

    #[test]
    fn contents_count_only_with_a_complete_volume_and_go_with_it() {
        let mut s = Store::open_in_memory().unwrap();
        s.write(|tx| tx.put_content("image:a", &content("k")))
            .unwrap();
        // Half-made: recorded, but no volume to snapshot.
        assert_eq!(s.content("image:a").unwrap(), Some(content("k")));
        assert!(s.volume_with("k").unwrap().is_none());
        s.write(|tx| tx.put_volume("image:a", 7, 128)).unwrap();
        assert_eq!(
            s.volume_with("k").unwrap(),
            Some(("image:a".into(), 7, 128, content("k")))
        );
        assert!(s.volume_with("other").unwrap().is_none());
        s.write(|tx| tx.remove_volume("image:a")).unwrap();
        assert!(s.volume_with("k").unwrap().is_none());
        assert!(s.content("image:a").unwrap().is_none());
    }
}
