//! What a machine may make with its own token (ADR 6): its spawn policy, and the line of
//! machines it heads.

use serde_json::Value;
use sqlx::Row;

use crate::error::{ApiError, ApiResult};

/// What a machine may make with its own token (ADR 6), set when it is made.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Spawn {
    /// The runtime classes of the machines it may make.
    pub classes: Vec<String>,
    /// The templates (IDs or names) it may make them from; empty: any of the project's.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub templates: Vec<String>,
    /// How many machines it may have at once.
    pub max_children: i64,
    /// 1: its machines make none; 2: they may, with a policy within this one; and so on.
    #[serde(default = "one")]
    pub depth: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_vcpus: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_memory_bytes: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_disk_bytes: Option<i64>,
}

fn one() -> i64 {
    1
}

/// The deepest a line of machines may go, and the most machines one may have.
const MAX_DEPTH: i64 = 4;
const MAX_CHILDREN: i64 = 64;

impl Spawn {
    pub(super) fn parse(v: &Value) -> ApiResult<Spawn> {
        let s: Spawn = serde_json::from_value(v.clone())
            .map_err(|e| ApiError::invalid("spawn", e.to_string()))?;
        if s.classes.is_empty() {
            return Err(ApiError::invalid(
                "spawn.classes",
                "at least one runtime class",
            ));
        }
        if !(1..=MAX_DEPTH).contains(&s.depth) {
            return Err(ApiError::invalid(
                "spawn.depth",
                format!("1 to {MAX_DEPTH}"),
            ));
        }
        if !(1..=MAX_CHILDREN).contains(&s.max_children) {
            return Err(ApiError::invalid(
                "spawn.max_children",
                format!("1 to {MAX_CHILDREN}"),
            ));
        }
        Ok(s)
    }

    /// Whether a child's policy asks for nothing this one does not give its children.
    pub(super) fn within(&self, parent: &Spawn) -> bool {
        let le = |c: Option<i64>, p: Option<i64>| p.is_none_or(|p| c.is_some_and(|c| c <= p));
        self.depth < parent.depth
            && self.classes.iter().all(|c| parent.classes.contains(c))
            && (parent.templates.is_empty()
                || (!self.templates.is_empty()
                    && self.templates.iter().all(|t| parent.templates.contains(t))))
            && self.max_children <= parent.max_children
            && le(self.max_vcpus, parent.max_vcpus)
            && le(self.max_memory_bytes, parent.max_memory_bytes)
            && le(self.max_disk_bytes, parent.max_disk_bytes)
    }
}

/// Whether `id` was made by `ancestor`, or by a machine it made, and so on.
pub(crate) async fn descends(db: &crate::db::Db, ancestor: &str, id: &str) -> ApiResult<bool> {
    let mut cur = id.to_owned();
    for _ in 0..=MAX_DEPTH {
        let parent: Option<String> = sqlx::query("SELECT parent FROM machines WHERE id = $1")
            .bind(&cur)
            .fetch_optional(&db.pool)
            .await?
            .and_then(|r| r.get(0));
        match parent {
            Some(p) if p == ancestor => return Ok(true),
            Some(p) => cur = p,
            None => return Ok(false),
        }
    }
    Ok(false)
}

pub(super) fn denied_spawn(msg: impl Into<String>) -> ApiError {
    ApiError::denied(format!(
        "a machine makes no machine beyond its own (ADR 6): {}",
        msg.into()
    ))
}
