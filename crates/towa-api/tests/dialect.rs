//! What towa-api relies on from sqlx's Any driver, on SQLite and PostgreSQL
//! alike: types round-trip, concurrent read-then-write transactions, an
//! event sequence readers never skip, unique violations told apart.
#![allow(clippy::too_many_lines, clippy::cognitive_complexity)] // a test reads as one scenario

use std::sync::Arc;

use sqlx::any::{AnyPoolOptions, install_default_drivers};
use sqlx::{AnyPool, Row};

const PG: &str = "postgres://towa:towa@127.0.0.1:55432/towa";

async fn pools() -> Vec<(&'static str, AnyPool, tempfile::TempDir)> {
    install_default_drivers();
    let dir = tempfile::tempdir().unwrap();
    // One connection: a read-then-write transaction on a second one fails
    // with "database is locked" (SQLite cannot upgrade a read lock while
    // another writer waits). towa-api's store does the same.
    let sqlite = AnyPoolOptions::new()
        .max_connections(1)
        .connect(&format!("sqlite://{}/t.db?mode=rwc", dir.path().display()))
        .await
        .unwrap();
    let admin = AnyPoolOptions::new()
        .max_connections(1)
        .connect(PG)
        .await
        .unwrap();
    let db = format!("t{}", std::process::id() as u64 * 1000 + rand_suffix());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {db}")))
        .execute(&admin)
        .await
        .unwrap();
    let pg = AnyPoolOptions::new()
        .max_connections(8)
        .connect(&format!("postgres://towa:towa@127.0.0.1:55432/{db}"))
        .await
        .unwrap();
    vec![
        ("sqlite", sqlite, dir),
        ("postgres", pg, tempfile::tempdir().unwrap()),
    ]
}

fn rand_suffix() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    N.fetch_add(1, Ordering::SeqCst)
}

#[tokio::test]
async fn types_round_trip() {
    for (name, pool, _d) in pools().await {
        sqlx::query(sqlx::AssertSqlSafe(
            "CREATE TABLE t (i BIGINT, s TEXT, b BIGINT, y BYTEA_OR_BLOB, n TEXT)".replace(
                "BYTEA_OR_BLOB",
                if name == "sqlite" { "BLOB" } else { "BYTEA" },
            ),
        ))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO t VALUES ($1, $2, $3, $4, $5)")
            .bind(i64::MAX)
            .bind("héllo")
            .bind(1i64)
            .bind(vec![0u8, 1, 255])
            .bind(None::<String>)
            .execute(&pool)
            .await
            .unwrap();
        let r = sqlx::query("SELECT i, s, b, y, n FROM t")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(r.get::<i64, _>(0), i64::MAX, "{name}");
        assert_eq!(r.get::<String, _>(1), "héllo", "{name}");
        // Booleans are integers: Any cannot read SQLite's BOOLEAN.
        assert_eq!(r.get::<i64, _>(2), 1, "{name}");
        assert_eq!(r.get::<Vec<u8>, _>(3), vec![0u8, 1, 255], "{name}");
        assert_eq!(r.get::<Option<String>, _>(4), None, "{name}");
    }
}

#[tokio::test]
async fn read_then_write_transactions_from_many_tasks() {
    for (name, pool, _d) in pools().await {
        sqlx::query("CREATE TABLE c (id TEXT PRIMARY KEY, n BIGINT NOT NULL)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO c VALUES ('x', 0)")
            .execute(&pool)
            .await
            .unwrap();
        let pool = Arc::new(pool);
        let mut tasks = vec![];
        for _ in 0..8 {
            let pool = pool.clone();
            tasks.push(tokio::spawn(async move {
                let mut errors = vec![];
                let mut done = 0;
                while done < 100 {
                    let r: Result<bool, sqlx::Error> = async {
                        let mut tx = pool.begin().await?;
                        let n: i64 = sqlx::query("SELECT n FROM c WHERE id = 'x'")
                            .fetch_one(&mut *tx)
                            .await?
                            .get(0);
                        let changed = sqlx::query("UPDATE c SET n = $1 WHERE id = 'x' AND n = $2")
                            .bind(n + 1)
                            .bind(n)
                            .execute(&mut *tx)
                            .await?
                            .rows_affected();
                        tx.commit().await?;
                        Ok(changed == 1)
                    }
                    .await;
                    match r {
                        Ok(true) => done += 1,
                        Ok(false) => {}
                        Err(e) => errors.push(e.to_string()),
                    }
                }
                errors
            }));
        }
        let mut errors = vec![];
        for t in tasks {
            errors.extend(t.await.unwrap());
        }
        let n: i64 = sqlx::query("SELECT n FROM c")
            .fetch_one(&*pool)
            .await
            .unwrap()
            .get(0);
        eprintln!(
            "{name}: n={n}, {} errors, e.g. {:?}",
            errors.len(),
            errors.first()
        );
        assert_eq!(n, 800, "{name}");
        assert!(errors.is_empty(), "{name}: {errors:?}");
    }
}

#[tokio::test]
async fn an_event_sequence_readers_never_skip() {
    for (name, pool, _d) in pools().await {
        sqlx::query("CREATE TABLE seq (id TEXT PRIMARY KEY, n BIGINT NOT NULL)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO seq VALUES ('events', 0)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("CREATE TABLE ev (seq BIGINT PRIMARY KEY, data TEXT)")
            .execute(&pool)
            .await
            .unwrap();
        let pool = Arc::new(pool);
        let mut writers = vec![];
        for w in 0..4 {
            let pool = pool.clone();
            writers.push(tokio::spawn(async move {
                let mut written = 0;
                while written < 100 {
                    let r: Result<(), sqlx::Error> = async {
                        let mut tx = pool.begin().await?;
                        // Other work of the transaction first; the counter last.
                        tokio::time::sleep(std::time::Duration::from_micros(200)).await;
                        let n: i64 =
                            sqlx::query("UPDATE seq SET n = n + 1 WHERE id = 'events' RETURNING n")
                                .fetch_one(&mut *tx)
                                .await?
                                .get(0);
                        sqlx::query("INSERT INTO ev VALUES ($1, $2)")
                            .bind(n)
                            .bind(format!("w{w}"))
                            .execute(&mut *tx)
                            .await?;
                        tx.commit().await?;
                        Ok(())
                    }
                    .await;
                    if r.is_ok() {
                        written += 1;
                    }
                }
            }));
        }
        let reader = {
            let pool = pool.clone();
            tokio::spawn(async move {
                let mut cursor = 0i64;
                let mut seen = vec![];
                while seen.len() < 400 {
                    let rows = sqlx::query("SELECT seq FROM ev WHERE seq > $1 ORDER BY seq")
                        .bind(cursor)
                        .fetch_all(&*pool)
                        .await
                        .unwrap();
                    for r in rows {
                        let s: i64 = r.get(0);
                        seen.push(s);
                        cursor = s;
                    }
                }
                seen
            })
        };
        for w in writers {
            w.await.unwrap();
        }
        let seen = reader.await.unwrap();
        assert_eq!(
            seen,
            (1..=400).collect::<Vec<i64>>(),
            "{name}: a reader skipped or saw out of order"
        );
    }
}

#[tokio::test]
async fn unique_violations_are_told_apart() {
    for (name, pool, _d) in pools().await {
        sqlx::query("CREATE TABLE k (key TEXT PRIMARY KEY)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO k VALUES ('a')")
            .execute(&pool)
            .await
            .unwrap();
        let e = sqlx::query("INSERT INTO k VALUES ('a')")
            .execute(&pool)
            .await
            .unwrap_err();
        let db = e
            .as_database_error()
            .unwrap_or_else(|| panic!("{name}: {e}"));
        assert!(db.is_unique_violation(), "{name}: {e}");
    }
}

/// towa-api's SQLite: a write-ahead log (towa-broker reads while towa-api writes), each commit
/// still waiting for the disk.
#[tokio::test]
async fn sqlite_has_a_write_ahead_log_and_full_sync() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite://{}/t.db?mode=rwc", dir.path().display());
    let db = towa_api::db::Db::connect(&url).await.unwrap();
    let broker = towa_api::db::Db::connect_existing(&url).await.unwrap();
    for db in [&db, &broker] {
        let mode: String = sqlx::query("PRAGMA journal_mode")
            .fetch_one(&db.pool)
            .await
            .unwrap()
            .get(0);
        assert_eq!(mode, "wal");
        let sync: i64 = sqlx::query("PRAGMA synchronous")
            .fetch_one(&db.pool)
            .await
            .unwrap()
            .get(0);
        assert_eq!(sync, 2, "FULL");
    }
    // A read in the other process while a write is under way.
    let mut tx = db.begin().await.unwrap();
    sqlx::query("UPDATE counters SET n = n + 1 WHERE id = 'events'")
        .execute(&mut *tx)
        .await
        .unwrap();
    let n: i64 = sqlx::query("SELECT n FROM counters WHERE id = 'events'")
        .fetch_one(&broker.pool)
        .await
        .unwrap()
        .get(0);
    assert_eq!(n, 0);
    tx.commit().await.unwrap();
}

/// The lookups the indexes are for use them, on SQLite and PostgreSQL (a partial index only
/// where the query's condition implies the index's).
#[tokio::test]
async fn lookups_use_their_indexes() {
    let dir = tempfile::tempdir().unwrap();
    let sqlite =
        towa_api::db::Db::connect(&format!("sqlite://{}/t.db?mode=rwc", dir.path().display()))
            .await
            .unwrap();
    let pg_url = {
        let admin = AnyPoolOptions::new()
            .max_connections(1)
            .connect(PG)
            .await
            .unwrap();
        let db = format!("ti{}", std::process::id() as u64 * 1000 + rand_suffix());
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {db}")))
            .execute(&admin)
            .await
            .unwrap();
        format!("postgres://towa:towa@127.0.0.1:55432/{db}")
    };
    let pg = towa_api::db::Db::connect(&pg_url).await.unwrap();
    let lookups = [
        (
            "images_node",
            "SELECT * FROM images WHERE node = 'n' AND state IN ('a', 'b')",
        ),
        (
            "grants_unapplied",
            "SELECT * FROM grants g WHERE g.machine = 'm' AND g.applied = 0 AND g.revoked = 0",
        ),
        (
            "grants_ending",
            "SELECT * FROM grants WHERE ended = 0 AND revoked = 0 AND expires_ms <= 5",
        ),
        (
            "credentials_ref",
            "SELECT * FROM credentials WHERE source = 's' AND ref = 'r'",
        ),
        (
            "credentials_machine",
            "SELECT * FROM credentials WHERE machine = 'm'",
        ),
        (
            "members_principal",
            "SELECT * FROM members WHERE principal = 'p'",
        ),
        ("tokens_holder", "SELECT * FROM tokens WHERE holder = 'h'"),
        (
            "operations_project",
            "SELECT * FROM operations WHERE project = 'p' ORDER BY created_ms",
        ),
        (
            "machines_idle",
            "SELECT * FROM machines WHERE machines.desired = 'running' AND machines.phase = 'running' \
             AND machines.forgotten = 0 AND machines.idle_suspend_ms IS NOT NULL",
        ),
        ("events_time", "SELECT seq FROM events WHERE time_ms < 5"),
        (
            "grants_revoked",
            "SELECT id FROM grants WHERE revoked = 1 AND revoked_ms < 5 LIMIT 10",
        ),
        (
            "grants_ended",
            "SELECT id FROM grants WHERE revoked = 0 AND ended = 1 AND expires_ms < 5 LIMIT 10",
        ),
        (
            "machines_network",
            "SELECT * FROM machines WHERE network = 'egress' AND forgotten = 0",
        ),
    ];
    for (index, q) in lookups {
        let plan: Vec<String> = sqlx::query(sqlx::AssertSqlSafe(format!("EXPLAIN QUERY PLAN {q}")))
            .fetch_all(&sqlite.pool)
            .await
            .unwrap()
            .iter()
            .map(|r| r.get::<String, _>(3))
            .collect();
        assert!(
            plan.iter().any(|p| p.contains(index)),
            "sqlite {index}: {plan:?}"
        );
        let mut conn = pg.pool.acquire().await.unwrap();
        sqlx::query("SET enable_seqscan = off")
            .execute(&mut *conn)
            .await
            .unwrap();
        let plan: Vec<String> = sqlx::query(sqlx::AssertSqlSafe(format!("EXPLAIN {q}")))
            .fetch_all(&mut *conn)
            .await
            .unwrap()
            .iter()
            .map(|r| r.get::<String, _>(0))
            .collect();
        assert!(
            plan.iter().any(|p| p.contains(index)),
            "postgres {index}: {plan:?}"
        );
    }
}

/// Several towa-api starting at once on one new PostgreSQL database: one migrates, the others
/// wait for it and find the schema done (none fails on the tables made under it).
#[tokio::test]
async fn migrations_run_once_when_towa_api_starts_twice_at_once() {
    install_default_drivers();
    let admin = AnyPoolOptions::new()
        .max_connections(1)
        .connect(PG)
        .await
        .unwrap();
    let db = format!("tm{}", std::process::id() as u64 * 1000 + rand_suffix());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {db}")))
        .execute(&admin)
        .await
        .unwrap();
    let url = format!("postgres://towa:towa@127.0.0.1:55432/{db}");
    let starts: Vec<_> = (0..6)
        .map(|_| {
            let url = url.clone();
            tokio::spawn(async move { towa_api::db::Db::connect(&url).await.map(|_| ()) })
        })
        .collect();
    for s in starts {
        s.await.unwrap().unwrap();
    }
    let db = towa_api::db::Db::connect(&url).await.unwrap();
    let (rows, distinct): (i64, i64) =
        sqlx::query("SELECT COUNT(*), COUNT(DISTINCT version) FROM schema_version")
            .fetch_one(&db.pool)
            .await
            .map(|r| (r.get(0), r.get(1)))
            .unwrap();
    assert_eq!(rows, distinct);
}
