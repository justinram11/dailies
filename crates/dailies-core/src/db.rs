//! SQLite library database (P1-T3).
//!
//! `library.sqlite` holds everything except vectors; `vectors.sqlite` is attached on every
//! connection as schema `vec` and holds sqlite-vec `vec0` tables, one per (kind, model id)
//! because a table's dimension is fixed. Keeping vectors out of the main file keeps the
//! nightly DB snapshot small (P9-T3).
//!
//! Writers: ingest, the stage jobs, the UI and MCP all write through this one pool (WAL,
//! 10 s busy timeout on every connection). Every write transaction is `BEGIN IMMEDIATE`
//! (`pool().begin_with("BEGIN IMMEDIATE")`): a deferred one that reads before it writes
//! has to upgrade its lock, and SQLite fails that upgrade with SQLITE_BUSY ("database is
//! locked") at once, without the busy timeout, whenever another connection is writing.
//! Keep write transactions short and free of file or network I/O. A test guards against
//! `pool().begin()` coming back (`tests/db.rs`).

use std::path::Path;
use std::str::FromStr;
use std::sync::Once;
use std::time::Duration;

use sqlx::sqlite::{
    SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions, SqliteSynchronous,
};

use crate::layout::Library;

pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations");

/// Unix time in milliseconds (the DB's timestamp unit).
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

static VEC_INIT: Once = Once::new();

/// Register sqlite-vec as an auto-extension so every new connection has `vec0`.
fn register_sqlite_vec() {
    VEC_INIT.call_once(|| {
        type InitFn = unsafe extern "C" fn(
            *mut libsqlite3_sys::sqlite3,
            *mut *mut std::os::raw::c_char,
            *const libsqlite3_sys::sqlite3_api_routines,
        ) -> std::os::raw::c_int;
        // SAFETY: sqlite3_vec_init has the standard SQLite extension entry-point signature;
        // the crate declares it without arguments, so we cast it to the real type. sqlx and
        // sqlite-vec link the same bundled libsqlite3 (libsqlite3-sys).
        unsafe {
            let init: InitFn =
                std::mem::transmute::<*const (), InitFn>(sqlite_vec::sqlite3_vec_init as *const ());
            libsqlite3_sys::sqlite3_auto_extension(Some(init));
        }
    });
}

/// Kinds of vector tables (overview section 5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VecKind {
    SegmentText,
    SegmentImage,
    TranscriptChunk,
    FaceTrack,
    SpeakerTrack,
}

impl VecKind {
    pub fn as_str(self) -> &'static str {
        match self {
            VecKind::SegmentText => "segment_text",
            VecKind::SegmentImage => "segment_image",
            VecKind::TranscriptChunk => "transcript_chunk",
            VecKind::FaceTrack => "face_track",
            VecKind::SpeakerTrack => "speaker_track",
        }
    }
}

/// `<kind>_vec__<model>` with the model id squashed to `[a-z0-9_]`.
pub fn vec_table_name(kind: VecKind, model_id: &str) -> String {
    let model: String = model_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    format!("{}_vec__{}", kind.as_str(), model.trim_matches('_'))
}

/// Encode a vector as the little-endian f32 blob sqlite-vec expects.
pub fn f32_blob(v: &[f32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_le_bytes()).collect()
}

#[derive(Clone, Debug)]
pub struct Db {
    pool: SqlitePool,
}

impl Db {
    /// Open (creating if needed) the library DB and its attached vectors DB, then migrate.
    pub async fn open(library: &Library) -> anyhow::Result<Self> {
        Self::open_paths(&library.db_path(), &library.vectors_path()).await
    }

    pub async fn open_paths(db_path: &Path, vectors_path: &Path) -> anyhow::Result<Self> {
        register_sqlite_vec();
        let opts = SqliteConnectOptions::from_str("sqlite://")?
            .filename(db_path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .foreign_keys(true)
            .busy_timeout(Duration::from_secs(10));
        let vec_path = vectors_path.to_string_lossy().into_owned();
        let pool = SqlitePoolOptions::new()
            .max_connections(8)
            .after_connect(move |conn, _meta| {
                let vec_path = vec_path.clone();
                Box::pin(async move {
                    sqlx::query("ATTACH DATABASE ?1 AS vec")
                        .bind(vec_path)
                        .execute(&mut *conn)
                        .await?;
                    sqlx::query("PRAGMA vec.journal_mode = WAL")
                        .execute(&mut *conn)
                        .await?;
                    Ok(())
                })
            })
            .connect_with(opts)
            .await?;
        MIGRATOR.run(&pool).await?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS vec.vec_tables (
                name TEXT PRIMARY KEY, kind TEXT NOT NULL, model_id TEXT NOT NULL,
                dim INTEGER NOT NULL, created_at INTEGER NOT NULL)",
        )
        .execute(&pool)
        .await?;
        Ok(Self { pool })
    }

    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    pub async fn close(&self) {
        self.pool.close().await;
    }

    /// Create (if missing) the vec0 table for `(kind, model_id)` and return its name.
    /// Rows use the source row's id (segment id, face track id, ...) as `rowid`.
    pub async fn ensure_vec_table(
        &self,
        kind: VecKind,
        model_id: &str,
        dim: usize,
    ) -> anyhow::Result<String> {
        let name = vec_table_name(kind, model_id);
        anyhow::ensure!(dim > 0 && dim <= 8192, "bad vector dimension {dim}");
        let existing: Option<i64> =
            sqlx::query_scalar("SELECT dim FROM vec.vec_tables WHERE name = ?1")
                .bind(&name)
                .fetch_optional(&self.pool)
                .await?;
        if let Some(d) = existing {
            anyhow::ensure!(
                d as usize == dim,
                "{name} exists with dim {d}, asked for {dim}"
            );
            return Ok(name);
        }
        // `name` is built from a fixed kind and [a-z0-9_] only, so interpolation is safe.
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        sqlx::query(&format!(
            "CREATE VIRTUAL TABLE IF NOT EXISTS vec.{name} USING vec0(embedding float[{dim}] distance_metric=cosine)"
        ))
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO vec.vec_tables (name, kind, model_id, dim, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
        )
        .bind(&name)
        .bind(kind.as_str())
        .bind(model_id)
        .bind(dim as i64)
        .bind(now_ms())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vec_names_are_sanitized() {
        assert_eq!(
            vec_table_name(VecKind::SegmentImage, "SigLIP2-base/patch16-224"),
            "segment_image_vec__siglip2_base_patch16_224"
        );
    }
}
