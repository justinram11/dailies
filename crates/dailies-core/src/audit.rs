//! The audit log (`audit_log`, overview section 5): one row per user-visible change, by
//! the UI, an MCP agent or the system, with what it was before and after, so every change
//! can be undone once (`undone_at` / `undone_by`, migration 0007). Shared by the People
//! actions (P4-T4/P6), the curation actions (tags, ratings, collections) and the colour
//! profile override (P8-T3).

use serde::Serialize;
use serde_json::{Value, json};
use sqlx::SqliteConnection;

use crate::db::now_ms;

/// Who did an audited action (`audit_log.actor`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Actor {
    Ui,
    Mcp,
    System,
}

impl Actor {
    pub fn as_str(self) -> &'static str {
        match self {
            Actor::Ui => "ui",
            Actor::Mcp => "mcp",
            Actor::System => "system",
        }
    }
}

/// Insert an audit row; returns its id.
pub async fn record(
    tx: &mut SqliteConnection,
    actor: Actor,
    action: &str,
    before: &Value,
    after: &Value,
) -> anyhow::Result<i64> {
    Ok(sqlx::query_scalar(
        "INSERT INTO audit_log (at, actor, action, before_json, after_json) VALUES (?1, ?2, ?3, ?4, ?5) RETURNING id",
    )
    .bind(now_ms())
    .bind(actor.as_str())
    .bind(action)
    .bind(before.to_string())
    .bind(after.to_string())
    .fetch_one(&mut *tx)
    .await?)
}

/// Replace an audit row's `after_json` (actions that learn their result while running).
pub async fn set_after(tx: &mut SqliteConnection, id: i64, after: &Value) -> anyhow::Result<()> {
    sqlx::query("UPDATE audit_log SET after_json = ?1 WHERE id = ?2")
        .bind(after.to_string())
        .bind(id)
        .execute(&mut *tx)
        .await?;
    Ok(())
}

type RawRow = (String, Option<String>, Option<String>, Option<i64>);

/// `(action, before, after)` of an audit row that is not undone yet.
pub async fn row(tx: &mut SqliteConnection, id: i64) -> anyhow::Result<(String, Value, Value)> {
    let row: Option<RawRow> = sqlx::query_as(
        "SELECT action, before_json, after_json, undone_at FROM audit_log WHERE id = ?1",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((action, before, after, undone)) = row else {
        anyhow::bail!("no audit entry {id}");
    };
    anyhow::ensure!(undone.is_none(), "audit entry {id} is already undone");
    let parse = |s: Option<String>| -> anyhow::Result<Value> {
        Ok(s.as_deref()
            .map(serde_json::from_str)
            .transpose()?
            .unwrap_or(Value::Null))
    };
    Ok((action, parse(before)?, parse(after)?))
}

/// Record an `undo` row for `audit_id` and mark it undone; returns the undo row's id.
pub async fn mark_undone(
    tx: &mut SqliteConnection,
    actor: Actor,
    audit_id: i64,
    action: &str,
    refs_removed: usize,
    changed: usize,
) -> anyhow::Result<i64> {
    let now = now_ms();
    let undo_id: i64 = sqlx::query_scalar(
        "INSERT INTO audit_log (at, actor, action, before_json, after_json) VALUES (?1, ?2, 'undo', ?3, ?4) RETURNING id",
    )
    .bind(now)
    .bind(actor.as_str())
    .bind(json!({"audit_id": audit_id, "action": action}).to_string())
    .bind(json!({"refs_removed": refs_removed, "tracks_changed": changed}).to_string())
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query("UPDATE audit_log SET undone_at = ?1, undone_by = ?2 WHERE id = ?3")
        .bind(now)
        .bind(undo_id)
        .bind(audit_id)
        .execute(&mut *tx)
        .await?;
    Ok(undo_id)
}
