//! The line of machines that machines make (ADR 6) as SQL: a machine's descendants, its
//! ancestors and its tree's root, each one query (a recursive CTE both databases take).

use sqlx::Row;

use crate::api::machines::MAX_DEPTH;

/// The machine the placeholder `p` (`$1`, say) names and every machine below it, as a subquery
/// (`... WHERE id IN (<this>)`).
pub fn self_and_below(p: &str) -> String {
    format!(
        "WITH RECURSIVE d(id) AS (SELECT CAST({p} AS TEXT) \
         UNION SELECT m.id FROM machines m JOIN d ON m.parent = d.id) SELECT id FROM d"
    )
}

/// Every machine below the one the placeholder `p` names, not itself, as a subquery.
pub fn below(p: &str) -> String {
    format!(
        "WITH RECURSIVE d(id) AS (SELECT id FROM machines WHERE parent = {p} \
         UNION SELECT m.id FROM machines m JOIN d ON m.parent = d.id) SELECT id FROM d"
    )
}

/// Every machine still wanted (not deleted, not forgotten) one of whose ancestors is deleted
/// (the placeholder `deleted` names `Desired::Deleted`) or forgotten, with that ancestor (the
/// least ID among them), as a query of two columns. Up from the children still wanted, so that
/// it reads the live machines only.
pub fn orphans(deleted: &str) -> String {
    format!(
        "WITH RECURSIVE up(id, anc) AS ( \
             SELECT id, parent FROM machines WHERE parent IS NOT NULL AND forgotten = 0 AND desired <> {deleted} \
             UNION ALL \
             SELECT up.id, m.parent FROM up JOIN machines m ON m.id = up.anc WHERE m.parent IS NOT NULL \
         ) \
         SELECT up.id, MIN(up.anc) FROM up JOIN machines a ON a.id = up.anc \
         WHERE a.desired = {deleted} OR a.forgotten = 1 GROUP BY up.id"
    )
}

/// Whether `id` was made by `ancestor`, or by a machine it made, and so on (at most
/// `MAX_DEPTH` lines up).
pub async fn descends<'c, E>(conn: E, ancestor: &str, id: &str) -> Result<bool, sqlx::Error>
where
    E: sqlx::Executor<'c, Database = sqlx::Any>,
{
    let found = sqlx::query(
        "WITH RECURSIVE a(id, depth) AS (SELECT parent, CAST(1 AS BIGINT) FROM machines WHERE id = $1 \
         UNION ALL SELECT m.parent, a.depth + 1 FROM machines m JOIN a ON m.id = a.id WHERE a.depth <= $3) \
         SELECT 1 FROM a WHERE id = $2",
    )
    .bind(id)
    .bind(ancestor)
    .bind(MAX_DEPTH)
    .fetch_optional(conn)
    .await?;
    Ok(found.is_some())
}

/// The root of `id`'s tree: its ancestor without a parent (itself if it has none). None: no
/// such machine (`Ok(None)`), or a line deeper than `MAX_DEPTH` (`Ok(Some(None))`).
pub async fn root<'c, E>(conn: E, id: &str) -> Result<Option<Option<String>>, sqlx::Error>
where
    E: sqlx::Executor<'c, Database = sqlx::Any>,
{
    let rows = sqlx::query(
        "WITH RECURSIVE a(id, parent, depth) AS (SELECT id, parent, CAST(0 AS BIGINT) FROM machines WHERE id = $1 \
         UNION ALL SELECT m.id, m.parent, a.depth + 1 FROM machines m JOIN a ON m.id = a.parent WHERE a.depth < $2) \
         SELECT id, parent FROM a ORDER BY depth",
    )
    .bind(id)
    .bind(MAX_DEPTH)
    .fetch_all(conn)
    .await?;
    // No such machine, or an ancestor not there before the depth runs out: as no machine.
    let ended_early = rows.len() as i64 <= MAX_DEPTH
        && rows
            .last()
            .is_some_and(|r| r.get::<Option<String>, _>(1).is_some());
    if rows.is_empty() || ended_early {
        return Ok(None);
    }
    Ok(Some(
        rows.iter()
            .find(|r| r.get::<Option<String>, _>(1).is_none())
            .map(|r| r.get(0)),
    ))
}
