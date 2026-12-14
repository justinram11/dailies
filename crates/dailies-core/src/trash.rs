//! "Recently deleted" (D78): removing clips from the library without touching a file.
//!
//! A soft delete sets `clips.deleted_at` / `deleted_state = 'trash'`: every file and every
//! derived row stays, the clip is only hidden from the grid, search, days, people and MCP
//! (every reader filters on [`LIVE`]) and its queued jobs are dropped (the reconciler skips
//! deleted clips). [`restore`] brings it back as it was. Both are one audit row
//! (`clip.delete`, `clip.restore`), undoable once through the shared dispatcher.
//!
//! Deleting a clip's footage from this computer (`purged`) lives in
//! `dailies_backup::purge`: it needs the backup re-check and the file staging. It is
//! recorded as `clip.purge`, which can't be undone (the files are gone; "Restore from
//! backup" downloads them again).

use std::collections::BTreeSet;

use serde::Serialize;
use serde_json::{Value, json};
use sqlx::SqliteConnection;

use crate::Db;
use crate::audit::{self, Actor};
use crate::db::now_ms;

/// Audit actions [`undo`] reverses.
pub const ACTIONS: &[&str] = &["clip.delete", "clip.restore"];
/// A hard delete: audited, never undoable.
pub const PURGE_ACTION: &str = "clip.purge";

/// SQL condition for "in the library" on `clips` (unaliased).
pub const LIVE: &str = "deleted_at IS NULL";
/// The same on a `clips` table aliased `c`.
pub const LIVE_C: &str = "c.deleted_at IS NULL";
/// `<col> IN (live clip ids)`-style filter for tables that only carry a clip id.
pub fn live_clip(col: &str) -> String {
    format!("{col} IN (SELECT id FROM clips WHERE deleted_at IS NULL)")
}

/// Most clips one call may change.
pub const MAX_CLIPS: usize = 2000;

/// Where a clip is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ClipState {
    Live,
    /// In Recently deleted, files kept.
    Trash,
    /// Footage deleted from this computer; a tombstone row stays.
    Purged,
}

impl ClipState {
    pub fn from_db(deleted_state: Option<&str>) -> Self {
        match deleted_state {
            None => ClipState::Live,
            Some("purged") => ClipState::Purged,
            Some(_) => ClipState::Trash,
        }
    }
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct TrashChange {
    pub audit_id: i64,
    /// Clips that actually changed state (already-deleted / already-live ones are not).
    pub clip_ids: Vec<i64>,
}

/// A clip's state, `None` when there is no such clip.
pub async fn state(db: &Db, clip: i64) -> anyhow::Result<Option<ClipState>> {
    let r: Option<Option<String>> =
        sqlx::query_scalar("SELECT deleted_state FROM clips WHERE id = ?1")
            .bind(clip)
            .fetch_optional(db.pool())
            .await?;
    Ok(r.map(|s| ClipState::from_db(s.as_deref())))
}

fn unique(clips: &[i64]) -> anyhow::Result<Vec<i64>> {
    let ids: Vec<i64> = clips
        .iter()
        .copied()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    anyhow::ensure!(!ids.is_empty(), "give at least one clip");
    anyhow::ensure!(ids.len() <= MAX_CLIPS, "at most {MAX_CLIPS} clips per call");
    Ok(ids)
}

async fn states(tx: &mut SqliteConnection, ids: &[i64]) -> anyhow::Result<Vec<(i64, ClipState)>> {
    let mut out = Vec::with_capacity(ids.len());
    for &c in ids {
        let r: Option<Option<String>> =
            sqlx::query_scalar("SELECT deleted_state FROM clips WHERE id = ?1")
                .bind(c)
                .fetch_optional(&mut *tx)
                .await?;
        let Some(s) = r else {
            anyhow::bail!("no clip {c}");
        };
        out.push((c, ClipState::from_db(s.as_deref())));
    }
    Ok(out)
}

async fn to_trash(tx: &mut SqliteConnection, clips: &[i64]) -> anyhow::Result<()> {
    let now = now_ms();
    for &c in clips {
        sqlx::query(
            "UPDATE clips SET deleted_at = ?1, deleted_state = 'trash' WHERE id = ?2 AND deleted_at IS NULL",
        )
        .bind(now)
        .bind(c)
        .execute(&mut *tx)
        .await?;
        // Nothing more is computed for a clip in the bin; running jobs finish.
        sqlx::query("DELETE FROM jobs WHERE clip_id = ?1 AND state IN ('queued', 'failed')")
            .bind(c)
            .execute(&mut *tx)
            .await?;
    }
    Ok(())
}

async fn to_live(tx: &mut SqliteConnection, clips: &[i64]) -> anyhow::Result<()> {
    for &c in clips {
        sqlx::query(
            "UPDATE clips SET deleted_at = NULL, deleted_state = NULL WHERE id = ?1 AND deleted_state = 'trash'",
        )
        .bind(c)
        .execute(&mut *tx)
        .await?;
    }
    Ok(())
}

/// Move clips to Recently deleted (files and derived data untouched). One audit row.
pub async fn soft_delete(db: &Db, clips: &[i64], actor: Actor) -> anyhow::Result<TrashChange> {
    let ids = unique(clips)?;
    let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
    let changed: Vec<i64> = states(&mut tx, &ids)
        .await?
        .into_iter()
        .filter(|(_, s)| *s == ClipState::Live)
        .map(|(c, _)| c)
        .collect();
    to_trash(&mut tx, &changed).await?;
    let id = audit::record(
        &mut tx,
        actor,
        "clip.delete",
        &json!({"clip_ids": ids}),
        &json!({"clip_ids": changed}),
    )
    .await?;
    tx.commit().await?;
    Ok(TrashChange {
        audit_id: id,
        clip_ids: changed,
    })
}

/// Bring clips back from Recently deleted. Clips whose footage was deleted are not
/// changed here (they come back through "Restore from backup"). One audit row.
pub async fn restore(db: &Db, clips: &[i64], actor: Actor) -> anyhow::Result<TrashChange> {
    let ids = unique(clips)?;
    let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
    let changed: Vec<i64> = states(&mut tx, &ids)
        .await?
        .into_iter()
        .filter(|(_, s)| *s == ClipState::Trash)
        .map(|(c, _)| c)
        .collect();
    to_live(&mut tx, &changed).await?;
    let id = audit::record(
        &mut tx,
        actor,
        "clip.restore",
        &json!({"clip_ids": ids}),
        &json!({"clip_ids": changed}),
    )
    .await?;
    tx.commit().await?;
    Ok(TrashChange {
        audit_id: id,
        clip_ids: changed,
    })
}

/// Undo `clip.delete` (back to the library, unless the footage was deleted since) or
/// `clip.restore` (back to Recently deleted). Returns the undo row's id.
pub async fn undo(db: &Db, audit_id: i64, actor: Actor) -> anyhow::Result<i64> {
    let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
    let (action, _before, after) = audit::row(&mut tx, audit_id).await?;
    let ids: Vec<i64> = after["clip_ids"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default();
    let mut changed = 0usize;
    match action.as_str() {
        "clip.delete" => {
            for (c, s) in states(&mut tx, &ids).await? {
                if s == ClipState::Trash {
                    to_live(&mut tx, &[c]).await?;
                    changed += 1;
                }
            }
        }
        "clip.restore" => {
            for (c, s) in states(&mut tx, &ids).await? {
                if s == ClipState::Live {
                    to_trash(&mut tx, &[c]).await?;
                    changed += 1;
                }
            }
        }
        other => anyhow::bail!("{other} is not a delete/restore action"),
    }
    let undo_id = audit::mark_undone(&mut tx, actor, audit_id, &action, 0, changed).await?;
    tx.commit().await?;
    Ok(undo_id)
}

/// The clips an audit row of [`ACTIONS`] touched (for the service's follow-up work:
/// day rebuilds, reconcile).
pub async fn audit_clips(db: &Db, audit_id: i64) -> anyhow::Result<Vec<i64>> {
    let after: Option<Option<String>> =
        sqlx::query_scalar("SELECT after_json FROM audit_log WHERE id = ?1")
            .bind(audit_id)
            .fetch_optional(db.pool())
            .await?;
    let v: Value = after
        .flatten()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(Value::Null);
    Ok(v["clip_ids"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default())
}
