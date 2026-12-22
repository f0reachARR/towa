//! The database: SQLite or PostgreSQL through sqlx's Any driver, with one
//! set of queries (docs/design/api.md, "DB").
//!
//! What both accept, and therefore all that is used here:
//!
//! - types: BIGINT, TEXT (booleans are 0 and 1: Any cannot read SQLite's
//!   BOOLEAN; times are UNIX milliseconds; structured values are JSON text);
//! - `$1` placeholders;
//! - conflicts decided by `UPDATE ... WHERE <the value read>`, never
//!   `SELECT ... FOR UPDATE`.
//!
//! SQLite gets one connection: a read-then-write transaction on a second
//! one fails with "database is locked" (tests/dialect.rs). So, inside a
//! transaction, every query goes through it, never through the pool: the
//! pool would wait for the connection the transaction holds.

use std::sync::Arc;
use std::time::Duration;

use sqlx::any::{AnyPoolOptions, install_default_drivers};
use sqlx::{AnyPool, Row};

crate::str_enum! {
    /// The rows of `counters`: each a number that only grows, its row also what the writers
    /// that bump it queue on.
    pub enum Counter {
        /// The last event number given out (`crate::events::emit`).
        Events = "events",
        /// The egress version (`crate::egress::bump`).
        Egress = "egress",
        /// The generations of the source API's registrations.
        SourceClients = "source_clients",
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    Sqlite,
    Postgres,
}

#[derive(Clone)]
pub struct Db {
    pub pool: AnyPool,
    pub backend: Backend,
    /// Woken after a transaction commits: what waits for events, and the node loops.
    pub events: Arc<Wake>,
    /// The egress World last read, by its version (`crate::egress::World::current`): shared by
    /// the node loops, the source API and validation, read again once the version moved (in
    /// this process or another on the database).
    world: Arc<std::sync::Mutex<Option<crate::egress::Cached>>>,
}

impl Db {
    /// The World kept, if it is the one at `version`.
    pub fn world(&self, version: i64) -> Option<Arc<crate::egress::World>> {
        self.world
            .lock()
            .expect("not poisoned")
            .as_ref()
            .and_then(|c| c.at(version))
    }

    /// Keeps a World read, unless one of a newer version is kept.
    pub fn keep_world(&self, c: crate::egress::Cached) {
        let mut kept = self.world.lock().expect("not poisoned");
        if kept.as_ref().is_none_or(|k| k.version() <= c.version()) {
            *kept = Some(c);
        }
    }
}

/// What a commit wakes, in this process (another towa-api on the database finds it at its next
/// look: every waiter also looks again after a while). Two sets of waiters: what reads events
/// (event streams, webhooks, logins), and the node loops, which have work only when what a node
/// is to be told may have changed.
#[derive(Default)]
pub struct Wake {
    events: tokio::sync::Notify,
    nodes: tokio::sync::Notify,
}

impl Wake {
    /// After a commit that may change what a node is to be told (a desired state, an image to
    /// import or delete, the egress configuration), and may have written events: wakes both.
    /// The API's writes call this.
    pub fn notify_waiters(&self) {
        self.events.notify_waiters();
        self.nodes.notify_waiters();
    }

    /// After a commit that wrote events and nothing a node is to be told (what a node reported,
    /// a delivery's end): wakes only what reads events.
    pub fn appended(&self) {
        self.events.notify_waiters();
    }

    /// Resolves at the next commit that wrote events (`notify_waiters` or `appended`).
    pub fn notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.events.notified()
    }

    /// Resolves at the next commit that may change what a node is to be told.
    pub fn node_work(&self) -> tokio::sync::futures::Notified<'_> {
        self.nodes.notified()
    }
}

pub type Tx<'a> = sqlx::Transaction<'a, sqlx::Any>;

/// The schema, version by version. Only types and syntax both databases
/// take: one script serves both.
const MIGRATIONS: &[&str] = &[
    r#"
CREATE TABLE principals (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL UNIQUE,
    kind TEXT NOT NULL,
    operator BIGINT NOT NULL,
    disabled BIGINT NOT NULL,
    created_ms BIGINT NOT NULL
);
CREATE TABLE tokens (
    id TEXT PRIMARY KEY,
    secret_hash TEXT NOT NULL,
    authority TEXT NOT NULL,
    holder TEXT NOT NULL,
    parent TEXT,
    scopes TEXT NOT NULL,
    projects TEXT,
    expires_ms BIGINT,
    revoked BIGINT NOT NULL,
    description TEXT NOT NULL,
    created_ms BIGINT NOT NULL
);
CREATE INDEX tokens_parent ON tokens (parent);
CREATE TABLE projects (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL UNIQUE,
    created_ms BIGINT NOT NULL
);
CREATE TABLE members (
    project TEXT NOT NULL,
    principal TEXT NOT NULL,
    role TEXT NOT NULL,
    PRIMARY KEY (project, principal)
);
CREATE TABLE nodes (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL UNIQUE,
    endpoint TEXT NOT NULL,
    node_id TEXT,
    hello TEXT,
    created_ms BIGINT NOT NULL
);
CREATE TABLE registries (
    host TEXT PRIMARY KEY,
    created_ms BIGINT NOT NULL
);
CREATE TABLE images (
    id TEXT PRIMARY KEY,
    project TEXT NOT NULL,
    name TEXT,
    reference TEXT NOT NULL,
    node TEXT NOT NULL,
    state TEXT NOT NULL,
    digest TEXT NOT NULL,
    size_bytes BIGINT NOT NULL,
    user_name TEXT NOT NULL,
    error TEXT,
    import_op TEXT NOT NULL,
    delete_op TEXT,
    created_ms BIGINT NOT NULL,
    UNIQUE (project, name)
);
CREATE TABLE templates (
    id TEXT PRIMARY KEY,
    project TEXT NOT NULL,
    name TEXT NOT NULL,
    image TEXT NOT NULL,
    runtime_class TEXT NOT NULL,
    vcpus BIGINT NOT NULL,
    memory_bytes BIGINT NOT NULL,
    disk_bytes BIGINT NOT NULL,
    created_ms BIGINT NOT NULL,
    UNIQUE (project, name)
);
CREATE TABLE machines (
    id TEXT PRIMARY KEY,
    project TEXT NOT NULL,
    name TEXT,
    template TEXT NOT NULL,
    image TEXT NOT NULL,
    runtime_class TEXT NOT NULL,
    vcpus BIGINT NOT NULL,
    memory_bytes BIGINT NOT NULL,
    disk_bytes BIGINT NOT NULL,
    node TEXT NOT NULL,
    desired TEXT NOT NULL,
    generation BIGINT NOT NULL,
    egress_principal TEXT NOT NULL,
    phase TEXT NOT NULL,
    observed_generation BIGINT NOT NULL,
    error TEXT,
    declaration_error TEXT,
    rejected_generation BIGINT NOT NULL,
    forgotten BIGINT NOT NULL,
    created_ms BIGINT NOT NULL,
    updated_ms BIGINT NOT NULL,
    UNIQUE (project, name)
);
CREATE INDEX machines_node ON machines (node, forgotten);
CREATE TABLE operations (
    id TEXT PRIMARY KEY,
    project TEXT NOT NULL,
    kind TEXT NOT NULL,
    subject TEXT NOT NULL,
    args TEXT NOT NULL,
    state TEXT NOT NULL,
    error TEXT,
    created_ms BIGINT NOT NULL,
    finished_ms BIGINT
);
CREATE TABLE idempotency (
    authority TEXT NOT NULL,
    key TEXT NOT NULL,
    request_hash TEXT NOT NULL,
    status BIGINT NOT NULL,
    response TEXT NOT NULL,
    created_ms BIGINT NOT NULL,
    PRIMARY KEY (authority, key)
);
CREATE TABLE counters (
    id TEXT PRIMARY KEY,
    n BIGINT NOT NULL
);
INSERT INTO counters (id, n) VALUES ('events', 0);
CREATE TABLE events (
    seq BIGINT PRIMARY KEY,
    time_ms BIGINT NOT NULL,
    project TEXT,
    kind TEXT NOT NULL,
    subject TEXT NOT NULL,
    data TEXT NOT NULL,
    authority TEXT,
    holder TEXT,
    token TEXT
);
CREATE INDEX events_project ON events (project, seq);
"#,
    r#"
CREATE TABLE leases (
    id TEXT PRIMARY KEY,
    machine TEXT NOT NULL,
    project TEXT NOT NULL,
    holder TEXT NOT NULL,
    note TEXT NOT NULL,
    expires_ms BIGINT NOT NULL,
    created_ms BIGINT NOT NULL
);
CREATE INDEX leases_machine ON leases (machine, expires_ms);
"#,
    // Stage 1e: egress (docs/design/egress.md).
    r#"
ALTER TABLE templates ADD COLUMN network TEXT NOT NULL DEFAULT 'none';
ALTER TABLE machines ADD COLUMN network TEXT NOT NULL DEFAULT 'none';
ALTER TABLE machines ADD COLUMN egress TEXT;
ALTER TABLE projects ADD COLUMN default_profile TEXT;
ALTER TABLE nodes ADD COLUMN denials_store TEXT NOT NULL DEFAULT '';
ALTER TABLE nodes ADD COLUMN denials_after BIGINT NOT NULL DEFAULT 0;
ALTER TABLE nodes ADD COLUMN egress_status TEXT;
CREATE TABLE egress_resources (
    kind TEXT NOT NULL,
    name TEXT NOT NULL,
    body TEXT NOT NULL,
    created_ms BIGINT NOT NULL,
    updated_ms BIGINT NOT NULL,
    PRIMARY KEY (kind, name)
);
CREATE TABLE credentials (
    id TEXT PRIMARY KEY,
    owner TEXT NOT NULL,
    project TEXT,
    description TEXT NOT NULL,
    source TEXT NOT NULL,
    ref TEXT NOT NULL,
    slot TEXT NOT NULL,
    revoked BIGINT NOT NULL,
    created_ms BIGINT NOT NULL
);
CREATE TABLE grants (
    id TEXT PRIMARY KEY,
    machine TEXT NOT NULL,
    project TEXT NOT NULL,
    allow TEXT NOT NULL,
    expires_ms BIGINT,
    revoked BIGINT NOT NULL,
    created_ms BIGINT NOT NULL
);
CREATE INDEX grants_machine ON grants (machine);
INSERT INTO counters (id, n) VALUES ('egress', 0);
"#,
    // Stage 1f: suspend (docs/design/api.md).
    r#"
ALTER TABLE machines ADD COLUMN restore_policy TEXT NOT NULL DEFAULT 'require';
ALTER TABLE machines ADD COLUMN idle_suspend_ms BIGINT;
ALTER TABLE machines ADD COLUMN active_ms BIGINT NOT NULL DEFAULT 0;
ALTER TABLE machines ADD COLUMN last_restore TEXT;
"#,
    // Stage 1g: commits and tags (docs/design/api.md).
    r#"
ALTER TABLE images ADD COLUMN parent TEXT;
ALTER TABLE images ADD COLUMN source_machine TEXT;
ALTER TABLE images ADD COLUMN source_generation BIGINT NOT NULL DEFAULT 0;
ALTER TABLE images ADD COLUMN created_by TEXT NOT NULL DEFAULT '';
ALTER TABLE images ADD COLUMN guest_written BIGINT NOT NULL DEFAULT 0;
ALTER TABLE templates ADD COLUMN image_tag TEXT;
ALTER TABLE machines ADD COLUMN committing BIGINT NOT NULL DEFAULT 0;
CREATE TABLE image_tags (
    project TEXT NOT NULL,
    tag TEXT NOT NULL,
    image TEXT NOT NULL,
    updated_ms BIGINT NOT NULL,
    PRIMARY KEY (project, tag)
);
CREATE INDEX image_tags_image ON image_tags (image);
"#,
    // Stage 2a: values towa-broker holds, sealed (docs/adr/0006-machine-authority-and-broker.md).
    r#"
CREATE TABLE credential_values (
    credential TEXT PRIMARY KEY,
    sealed TEXT NOT NULL,
    created_ms BIGINT NOT NULL
);
"#,
    // Stage 2c: machines that make machines (docs/adr/0006-machine-authority-and-broker.md).
    r#"
ALTER TABLE principals ADD COLUMN machine TEXT;
CREATE INDEX principals_machine ON principals (machine);
ALTER TABLE credentials ADD COLUMN machine TEXT;
ALTER TABLE machines ADD COLUMN parent TEXT;
ALTER TABLE machines ADD COLUMN spawn TEXT;
CREATE INDEX machines_parent ON machines (parent);
"#,
    // Stage 2d: the approval flow's signals (docs/design/egress.md). A grant from before has no
    // version and counts as applied and ended (no event is written for it).
    r#"
ALTER TABLE grants ADD COLUMN version BIGINT;
ALTER TABLE grants ADD COLUMN applied BIGINT NOT NULL DEFAULT 1;
ALTER TABLE grants ADD COLUMN ended BIGINT NOT NULL DEFAULT 1;
CREATE TABLE denial_marks (
    subject TEXT NOT NULL,
    mark TEXT NOT NULL,
    last_ms BIGINT NOT NULL,
    PRIMARY KEY (subject, mark)
);
CREATE INDEX events_subject ON events (subject, seq);
"#,
    // Stage 2e: webhooks (docs/design/webhooks.md).
    r#"
CREATE TABLE webhooks (
    id TEXT PRIMARY KEY,
    project TEXT NOT NULL,
    url TEXT NOT NULL,
    kinds TEXT NOT NULL,
    description TEXT NOT NULL,
    secret TEXT NOT NULL,
    enabled BIGINT NOT NULL,
    cursor BIGINT NOT NULL,
    attempts BIGINT NOT NULL,
    failing_since_ms BIGINT,
    last_error TEXT,
    next_ms BIGINT NOT NULL,
    lease_until_ms BIGINT NOT NULL,
    lease_owner TEXT,
    created_ms BIGINT NOT NULL
);
CREATE INDEX webhooks_project ON webhooks (project);
"#,
    // Stage 2f: who may operate a machine (docs/design/sharing.md). Each row holds its tree's
    // list (crate::sharing). A tree where a machine not yet forgotten binds a personal
    // Credential (one of no project, and no machine's token) stays personal (`[]`); the others
    // are shared with the project, operated as before.
    r#"
ALTER TABLE machines ADD COLUMN shared_with TEXT NOT NULL DEFAULT '[]';
UPDATE machines SET shared_with = '["project"]' WHERE id NOT IN (
    WITH RECURSIVE tree(id, root) AS (
        SELECT id, id FROM machines WHERE parent IS NULL
        UNION ALL
        SELECT m.id, tree.root FROM machines m JOIN tree ON m.parent = tree.id
    )
    SELECT t.id FROM tree t WHERE t.root IN (
        SELECT b.root FROM tree b
        JOIN machines m ON m.id = b.id
        JOIN credentials c ON c.project IS NULL AND c.machine IS NULL
        WHERE m.forgotten = 0 AND m.egress LIKE '%"' || c.id || '"%'
    )
);
"#,
    // Stage 2g: logins outside the machine (docs/design/logins.md). `logins` holds a device
    // flow under way (its device_code sealed); `credential_logins`, one row per Credential a
    // login made, the refresh token (sealed) and when to refresh.
    r#"
CREATE TABLE oauth_apps (
    name TEXT PRIMARY KEY,
    client_id TEXT NOT NULL,
    device_authorization_url TEXT NOT NULL,
    token_url TEXT NOT NULL,
    slot TEXT NOT NULL,
    field TEXT,
    created_ms BIGINT NOT NULL,
    updated_ms BIGINT NOT NULL
);
CREATE TABLE logins (
    id TEXT PRIMARY KEY,
    app TEXT NOT NULL,
    authority TEXT NOT NULL,
    holder TEXT NOT NULL,
    token TEXT NOT NULL,
    project TEXT,
    credential TEXT,
    description TEXT NOT NULL,
    state TEXT NOT NULL,
    device_code TEXT,
    user_code TEXT NOT NULL,
    verification_uri TEXT NOT NULL,
    interval_ms BIGINT NOT NULL,
    expires_ms BIGINT NOT NULL,
    next_ms BIGINT NOT NULL,
    error TEXT,
    lease_until_ms BIGINT NOT NULL,
    lease_owner TEXT,
    created_ms BIGINT NOT NULL,
    finished_ms BIGINT
);
CREATE INDEX logins_state ON logins (state, next_ms);
CREATE TABLE credential_logins (
    credential TEXT PRIMARY KEY,
    app TEXT NOT NULL,
    refresh_token TEXT,
    access_expires_ms BIGINT,
    refresh_ms BIGINT,
    state TEXT NOT NULL,
    attempts BIGINT NOT NULL,
    last_error TEXT,
    lease_until_ms BIGINT NOT NULL,
    lease_owner TEXT,
    updated_ms BIGINT NOT NULL
);
CREATE INDEX credential_logins_due ON credential_logins (state, refresh_ms);
"#,
    // Stage 2g: refreshes failing past the access token's expiry end no login; `failing_ms`
    // is when `credential.login_refresh_failing` was emitted (none: not since the last
    // refresh), so that it is emitted once across restarts and towa-api.
    r#"
ALTER TABLE credential_logins ADD COLUMN failing_ms BIGINT;
"#,
    // Stage 2h: which outside brokers may name a secret source on the source API
    // (docs/design/broker-api.md). `generation` is taken from its counter at every write of
    // the row: a Watch opened under one generation closes once the row has another (or none).
    r#"
CREATE TABLE source_clients (
    source TEXT PRIMARY KEY,
    names TEXT NOT NULL,
    unix BIGINT NOT NULL,
    generation BIGINT NOT NULL,
    created_ms BIGINT NOT NULL,
    updated_ms BIGINT NOT NULL
);
INSERT INTO counters (id, n) VALUES ('source_clients', 0);
"#,
    // The default user an import or a commit named for its image, in place of the config's or
    // the parent's (sent to the node as ImportImage.user, CommitImage.user). None: not named.
    r#"
ALTER TABLE images ADD COLUMN user_override TEXT;
"#,
    // The machine's hostname, decided once at creation and sent to the node as
    // MachineSpec.hostname ever after. None: not sent (machines made before, or on a node
    // without capability machine.hostname), and the node makes one from the id.
    r#"
ALTER TABLE machines ADD COLUMN hostname TEXT;
"#,
    // One node, one row (docs/design/api.md, "ノード"): two rows on one node would each send it
    // the egress configuration of their machines only. A database that has two already keeps
    // the older row's node ID; the newer row learns it again at its next hello, and is refused.
    r#"
UPDATE nodes SET node_id = NULL WHERE node_id IS NOT NULL AND EXISTS (
    SELECT 1 FROM nodes o WHERE o.node_id = nodes.node_id
    AND (o.created_ms < nodes.created_ms OR (o.created_ms = nodes.created_ms AND o.id < nodes.id))
);
CREATE UNIQUE INDEX nodes_node_id ON nodes (node_id);
"#,
    // Indexes for what the control loop, the workers and towa-broker look up often. A partial
    // index only where the queries write its condition as it is (a literal flag, IS NOT NULL):
    // SQLite uses one only then, and not for a bound value.
    r#"
CREATE INDEX images_node ON images (node, state);
CREATE INDEX grants_unapplied ON grants (machine) WHERE applied = 0;
CREATE INDEX grants_ending ON grants (expires_ms) WHERE ended = 0;
CREATE INDEX credentials_ref ON credentials (source, ref);
CREATE INDEX credentials_machine ON credentials (machine);
CREATE INDEX members_principal ON members (principal);
CREATE INDEX tokens_holder ON tokens (holder);
CREATE INDEX operations_project ON operations (project, created_ms);
CREATE INDEX machines_idle ON machines (desired, phase) WHERE idle_suspend_ms IS NOT NULL;
CREATE INDEX machines_network ON machines (network, forgotten);
"#,
    // The running execs (PTY sessions included) the node reports of the machine
    // (MachineStatus.running_execs, capability machine.execs): an implicit Lease, no idle suspend
    // while not 0 (ADR 3). Always 0 from a node without the capability.
    r#"
ALTER TABLE machines ADD COLUMN running_execs BIGINT NOT NULL DEFAULT 0;
"#,
    // Retention (crate::retention): when a grant was revoked (none for those revoked before:
    // the first pruning stamps them), events found by age, and the highest event number deleted.
    r#"
ALTER TABLE grants ADD COLUMN revoked_ms BIGINT;
CREATE INDEX events_time ON events (time_ms);
INSERT INTO counters (id, n) VALUES ('events_pruned', 0);
"#,
    // The egress profiles and rulesets a project's members may choose without egress:grant
    // (docs/design/egress.md): `kind` is the resource's (`profiles`, `rulesets`). The project's
    // default profile is allowed besides. None at first: projects made before allow only it.
    r#"
CREATE TABLE project_egress_allowed (
    project TEXT NOT NULL,
    kind TEXT NOT NULL,
    name TEXT NOT NULL,
    PRIMARY KEY (project, kind, name)
);
CREATE INDEX project_egress_allowed_name ON project_egress_allowed (kind, name);
"#,
    // Retention by project (crate::retention): the highest event number deleted of each project
    // (`''` for the events of no project; no project's ID is empty), in place of one for all.
    // What that one held is carried over to every project and to `''`, as readers were told.
    // And the grants that retention deletes, found by when they were revoked or expired (beside
    // `grants_ending`, which has those not ended).
    r#"
CREATE TABLE event_prune_marks (
    project TEXT PRIMARY KEY,
    last BIGINT NOT NULL
);
INSERT INTO event_prune_marks (project, last)
    SELECT p.id, c.n FROM projects p, counters c WHERE c.id = 'events_pruned' AND c.n > 0;
INSERT INTO event_prune_marks (project, last)
    SELECT '', n FROM counters WHERE id = 'events_pruned' AND n > 0;
DELETE FROM counters WHERE id = 'events_pruned';
CREATE INDEX grants_revoked ON grants (revoked_ms);
CREATE INDEX grants_ended ON grants (expires_ms) WHERE ended = 1;
"#,
    // What the node last said of its storage (NodeStatus.storage; crate::control::storage). None
    // from a node that says nothing of it.
    r#"
ALTER TABLE nodes ADD COLUMN storage TEXT;
"#,
];

/// The PostgreSQL advisory lock that migrations hold (any number of its own: "towa" in ASCII).
const MIGRATE_LOCK: i64 = 0x746f_7761;

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("after 1970")
        .as_millis() as i64
}

impl Db {
    /// Connects and brings the schema up to date. `url` is `sqlite://PATH`
    /// (add `?mode=rwc` to create the file) or `postgres://...`.
    pub async fn connect(url: &str) -> anyhow::Result<Db> {
        Db::open(url, Some(MIGRATIONS.len())).await
    }

    /// Connects without changing the schema, which must be at least this build's: for
    /// processes beside towa-api (towa-broker), which leave the schema to it.
    pub async fn connect_existing(url: &str) -> anyhow::Result<Db> {
        Db::open(url, None).await
    }

    /// Connects and brings the schema up to `version` only: for the tests of a migration,
    /// which write rows as an older build did.
    #[doc(hidden)]
    pub async fn connect_at(url: &str, version: usize) -> anyhow::Result<Db> {
        Db::open(url, Some(version.min(MIGRATIONS.len()))).await
    }

    /// `migrate`: the version to bring the schema up to; none to check that it is this
    /// build's at least.
    async fn open(url: &str, migrate: Option<usize>) -> anyhow::Result<Db> {
        install_default_drivers();
        let backend = if url.starts_with("sqlite:") {
            Backend::Sqlite
        } else if url.starts_with("postgres:") || url.starts_with("postgresql:") {
            Backend::Postgres
        } else {
            anyhow::bail!("the database URL must start with sqlite: or postgres:");
        };
        let mut opts = AnyPoolOptions::new().acquire_timeout(Duration::from_secs(30));
        opts = match backend {
            Backend::Sqlite => opts.max_connections(1).after_connect(|conn, _| {
                Box::pin(async move {
                    // Another process (towa-api bootstrap, towa-broker) may hold the file.
                    sqlx::query("PRAGMA busy_timeout = 10000")
                        .execute(&mut *conn)
                        .await?;
                    // towa-broker reads while towa-api writes: with a write-ahead log, neither
                    // waits for the other. Kept in the file; the database must be on a local
                    // filesystem (the log's index is shared memory). Each commit still waits
                    // for the disk (FULL, not WAL's usual NORMAL): a commit told is kept.
                    sqlx::query("PRAGMA journal_mode = WAL")
                        .execute(&mut *conn)
                        .await?;
                    sqlx::query("PRAGMA synchronous = FULL")
                        .execute(&mut *conn)
                        .await?;
                    Ok(())
                })
            }),
            Backend::Postgres => opts.max_connections(16),
        };
        let pool = opts.connect(url).await?;
        let db = Db {
            pool,
            backend,
            events: Arc::new(Wake::default()),
            world: Arc::default(),
        };
        if let Some(version) = migrate {
            db.migrate(version).await?;
        } else {
            let current: i64 = sqlx::query("SELECT COUNT(*) FROM schema_version")
                .fetch_one(&db.pool)
                .await
                .map_err(|e| {
                    anyhow::anyhow!("the database has no schema yet ({e}): start towa-api first")
                })?
                .get(0);
            anyhow::ensure!(
                current as usize >= MIGRATIONS.len(),
                "the database's schema is version {current}; this build needs {}: start a towa-api of the same build first",
                MIGRATIONS.len()
            );
        }
        Ok(db)
    }

    async fn migrate(&self, version: usize) -> anyhow::Result<()> {
        let mut tx = self.pool.begin().await?;
        if self.backend == Backend::Postgres {
            // Of several towa-api starting at once on one database, one migrates and the others
            // wait for its commit and find nothing left to do. Taken first: even CREATE TABLE IF
            // NOT EXISTS fails when two run it at once. Released at the transaction's end.
            sqlx::query("SELECT 1 FROM pg_advisory_xact_lock($1)")
                .bind(MIGRATE_LOCK)
                .execute(&mut *tx)
                .await?;
        }
        sqlx::raw_sql("CREATE TABLE IF NOT EXISTS schema_version (version BIGINT NOT NULL)")
            .execute(&mut *tx)
            .await?;
        let current: i64 = sqlx::query("SELECT COUNT(*) FROM schema_version")
            .fetch_one(&mut *tx)
            .await?
            .get(0);
        let scripts = MIGRATIONS.iter().enumerate().take(version);
        for (i, script) in scripts.skip(current as usize) {
            sqlx::raw_sql(sqlx::AssertSqlSafe(*script))
                .execute(&mut *tx)
                .await?;
            sqlx::query("INSERT INTO schema_version (version) VALUES ($1)")
                .bind(i as i64 + 1)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    pub async fn begin(&self) -> Result<Tx<'static>, sqlx::Error> {
        self.pool.begin().await
    }
}

/// Forgets idempotency keys older than a day.
pub async fn expire_idempotency(db: &Db) -> Result<u64, sqlx::Error> {
    Ok(sqlx::query("DELETE FROM idempotency WHERE created_ms < $1")
        .bind(now_ms() - 24 * 3600 * 1000)
        .execute(&db.pool)
        .await?
        .rows_affected())
}

/// Whether the error is a unique-constraint violation (both databases).
pub fn is_unique_violation(e: &sqlx::Error) -> bool {
    e.as_database_error()
        .is_some_and(|d| d.is_unique_violation())
}

/// Booleans are stored as integers.
pub fn flag(b: bool) -> i64 {
    b as i64
}
