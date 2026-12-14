//! Read-only catalogue queries shared by the UI (Tauri commands) and the local API.

use dailies_core::Db;
use serde::Serialize;

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct ClipRow {
    pub id: i64,
    pub original_name: String,
    pub card_id: Option<i64>,
    pub camera_model: Option<String>,
    pub start_utc: Option<i64>,
    pub tz_offset_min: Option<i64>,
    pub local_date: Option<String>,
    pub time_source: String,
    pub time_flag: Option<String>,
    pub duration_s: Option<f64>,
    pub fps: Option<f64>,
    pub capture_fps: Option<f64>,
    pub slowmo_factor: Option<f64>,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub color_profile: String,
    pub color_profile_source: String,
    pub color_profile_raw: Option<String>,
    pub iso: Option<i64>,
    pub shutter: Option<String>,
    pub wb: Option<i64>,
    pub files: i64,
    pub bytes: i64,
}

/// Clips in time order (newest first), with their file count and size.
pub async fn list_clips(db: &Db, limit: i64) -> anyhow::Result<Vec<ClipRow>> {
    Ok(sqlx::query_as(
        "SELECT c.id, c.original_name, c.card_id, c.camera_model, c.start_utc, c.tz_offset_min,
                c.local_date, c.time_source, c.time_flag, c.duration_s, c.fps, c.capture_fps,
                c.slowmo_factor, c.width, c.height, c.color_profile, c.color_profile_source,
                c.color_profile_raw, c.iso, c.shutter, c.wb,
                (SELECT count(*) FROM clip_files f WHERE f.clip_id = c.id) AS files,
                (SELECT coalesce(sum(size), 0) FROM clip_files f WHERE f.clip_id = c.id) AS bytes
         FROM clips c WHERE c.source_profile != 'demo' AND c.deleted_at IS NULL
         ORDER BY c.start_utc DESC, c.id DESC LIMIT ?1",
    )
    .bind(limit)
    .fetch_all(db.pool())
    .await?)
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct IngestRow {
    pub id: i64,
    pub source_root: String,
    pub state: String,
    pub started_at: i64,
    pub finished_at: Option<i64>,
    pub files_total: i64,
    pub files_copied: i64,
    pub files_skipped: i64,
    pub files_dup: i64,
    pub clips_new: i64,
    pub message: Option<String>,
}

pub async fn list_ingests(db: &Db, limit: i64) -> anyhow::Result<Vec<IngestRow>> {
    Ok(sqlx::query_as(
        "SELECT id, source_root, state, started_at, finished_at, files_total, files_copied,
                files_skipped, files_dup, clips_new, message
         FROM ingests ORDER BY id DESC LIMIT ?1",
    )
    .bind(limit)
    .fetch_all(db.pool())
    .await?)
}
