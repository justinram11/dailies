//! Small persistent backup state: key/value (`backup_state`) and alerts (`backup_alerts`).
//! Alerts survive restarts until the condition clears (P9-T1 token health, P9-T6 UI).

use dailies_core::Db;
use dailies_core::db::now_ms;
use serde::Serialize;

pub async fn get(db: &Db, key: &str) -> anyhow::Result<Option<String>> {
    Ok(
        sqlx::query_scalar("SELECT value FROM backup_state WHERE key = ?1")
            .bind(key)
            .fetch_optional(db.pool())
            .await?,
    )
}

pub async fn set(db: &Db, key: &str, value: &str) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO backup_state (key, value) VALUES (?1, ?2)
         ON CONFLICT (key) DO UPDATE SET value = excluded.value",
    )
    .bind(key)
    .bind(value)
    .execute(db.pool())
    .await?;
    Ok(())
}

#[derive(Debug, Clone, Serialize, PartialEq, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct Alert {
    pub kind: String,
    pub message: String,
    pub first_at: i64,
    pub last_at: i64,
}

pub async fn set_alert(db: &Db, kind: &str, message: &str) -> anyhow::Result<()> {
    let now = now_ms();
    sqlx::query(
        "INSERT INTO backup_alerts (kind, message, first_at, last_at) VALUES (?1, ?2, ?3, ?3)
         ON CONFLICT (kind) DO UPDATE SET message = excluded.message, last_at = excluded.last_at",
    )
    .bind(kind)
    .bind(message)
    .bind(now)
    .execute(db.pool())
    .await?;
    Ok(())
}

pub async fn clear_alert(db: &Db, kind: &str) -> anyhow::Result<()> {
    sqlx::query("DELETE FROM backup_alerts WHERE kind = ?1")
        .bind(kind)
        .execute(db.pool())
        .await?;
    Ok(())
}

pub async fn alerts(db: &Db) -> anyhow::Result<Vec<Alert>> {
    Ok(sqlx::query_as(
        "SELECT kind, message, first_at, last_at FROM backup_alerts ORDER BY first_at",
    )
    .fetch_all(db.pool())
    .await?)
}
