//! Databases for the tests: every test runs on SQLite and on PostgreSQL
//! (scripts/pg.sh up; TOWA_TEST_PG overrides the server's URL).
#![allow(dead_code)]

use towa_api::db::Db;

pub fn pg_server() -> String {
    std::env::var("TOWA_TEST_PG").unwrap_or_else(|_| "postgres://towa:towa@127.0.0.1:55432".into())
}

/// A fresh empty database of each kind. Keep the TempDir alive.
pub async fn dbs() -> Vec<(&'static str, Db, tempfile::TempDir)> {
    let dir = tempfile::tempdir().unwrap();
    let sqlite = Db::connect(&format!(
        "sqlite://{}/towa.db?mode=rwc",
        dir.path().display()
    ))
    .await
    .unwrap();
    vec![
        ("sqlite", sqlite, dir),
        ("postgres", fresh_pg().await, tempfile::tempdir().unwrap()),
    ]
}

pub async fn fresh_pg() -> Db {
    Db::connect(&empty_pg().await).await.unwrap()
}

/// The URL of a new PostgreSQL database without any schema (for the tests of a migration).
pub async fn empty_pg() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    sqlx::any::install_default_drivers();
    let server = pg_server();
    let admin = sqlx::AnyPool::connect(&format!("{server}/towa"))
        .await
        .unwrap_or_else(|e| panic!("PostgreSQL at {server}: {e} (start it with scripts/pg.sh up)"));
    let name = format!(
        "t_{}_{}_{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
            % 1_000_000
    );
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
        .execute(&admin)
        .await
        .unwrap();
    format!("{server}/{name}")
}
pub mod stack;
