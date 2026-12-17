//! Rows that a background worker runs one at a time across towa-api processes (webhooks,
//! logins, refreshes): each run holds its row by a lease (`lease_until_ms`, `lease_owner`), so
//! that of several towa-api one only runs it, and another takes it over once the lease ran out.

use sqlx::Row;

use crate::db::{Db, now_ms};

/// How long one run holds its row.
pub const LEASE_MS: i64 = 60_000;

/// A table whose rows are leased.
pub struct Leased {
    pub table: &'static str,
    pub key: &'static str,
    /// When a row is due, with `$1` now and, when `state` is given, `$2` it.
    pub due: &'static str,
    pub state: Option<&'static str>,
    /// The order rows due are taken in: the longest waiting first, so that rows slow to run do
    /// not keep the others waiting.
    pub order: &'static str,
}

impl Leased {
    /// The first free placeholder after the condition's.
    fn next(&self) -> usize {
        if self.state.is_some() { 3 } else { 2 }
    }

    /// At most `room` rows due now, each held for one run. The lease is taken only if the row is
    /// still due and free: another towa-api may have run it (and set its next time) since.
    pub async fn take(&self, db: &Db, owner: &str, room: usize) -> anyhow::Result<Vec<String>> {
        if room == 0 {
            return Ok(vec![]);
        }
        let Leased {
            table,
            key,
            due,
            order,
            ..
        } = self;
        let now = now_ms();
        let mut q = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {key} FROM {table} WHERE {due} AND lease_until_ms <= $1 ORDER BY {order} LIMIT {room}"
        )))
        .bind(now);
        if let Some(s) = self.state {
            q = q.bind(s);
        }
        let rows = q.fetch_all(&db.pool).await?;
        let n = self.next();
        let (until, holder, id) = (n, n + 1, n + 2);
        let mut out = vec![];
        for r in rows {
            let row: String = r.get(0);
            let mut q = sqlx::query(sqlx::AssertSqlSafe(format!(
                "UPDATE {table} SET lease_until_ms = ${until}, lease_owner = ${holder} \
                 WHERE {key} = ${id} AND {due} AND lease_until_ms <= $1"
            )))
            .bind(now);
            if let Some(s) = self.state {
                q = q.bind(s);
            }
            let taken = q
                .bind(now + LEASE_MS)
                .bind(owner)
                .bind(&row)
                .execute(&db.pool)
                .await?
                .rows_affected();
            if taken > 0 {
                out.push(row);
            }
        }
        Ok(out)
    }

    /// The lease renewed, if `owner` still holds it: its new end.
    pub async fn renew(&self, db: &Db, id: &str, owner: &str) -> anyhow::Result<Option<i64>> {
        let (table, key) = (self.table, self.key);
        let now = now_ms();
        let until = now + LEASE_MS;
        let n = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE {table} SET lease_until_ms = $1 \
             WHERE {key} = $2 AND lease_owner = $3 AND lease_until_ms > $4"
        )))
        .bind(until)
        .bind(id)
        .bind(owner)
        .bind(now)
        .execute(&db.pool)
        .await?
        .rows_affected();
        Ok((n > 0).then_some(until))
    }

    /// The row free again for any towa-api, if `owner` still holds it.
    pub async fn release(&self, db: &Db, id: &str, owner: &str) -> anyhow::Result<()> {
        let (table, key) = (self.table, self.key);
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE {table} SET lease_until_ms = 0 WHERE {key} = $1 AND lease_owner = $2"
        )))
        .bind(id)
        .bind(owner)
        .execute(&db.pool)
        .await?;
        Ok(())
    }
}

/// The wait before try `attempts` + 1 of something that failed: a second, doubling with each
/// try, at most `max_ms`.
pub fn backoff_ms(attempts: i64, max_ms: i64) -> i64 {
    (1000i64 << attempts.clamp(0, 20) as u32).min(max_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_up_to_its_bound() {
        assert_eq!(backoff_ms(0, 300_000), 1000);
        assert_eq!(backoff_ms(1, 300_000), 2000);
        assert_eq!(backoff_ms(5, 300_000), 32_000);
        assert_eq!(backoff_ms(60, 300_000), 300_000);
        assert_eq!(backoff_ms(-1, 300_000), 1000);
    }
}
