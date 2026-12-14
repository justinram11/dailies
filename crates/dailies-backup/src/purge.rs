//! Deleting a clip's footage from this computer (D78): the "Also delete the footage from
//! this computer" box of the delete dialog, `dailiesd clips delete --purge`.
//!
//! What goes: every local file of the clip (original, LRF, AAC, camera thumbnails, the
//! proxy, the thumbnail sprite, the kept audio, `frames/<clip>/` with its keyframes and
//! face crops) and its derived rows (scenes, transcripts, speakers, faces, vectors,
//! events, tags, collection and sequence items, stage outputs, jobs, editing signals).
//! What stays: the `clips` row, its card-file rows (name, size, mtime, xxh3, MD5, path)
//! with their `backups` rows and the raw metadata, as a **tombstone**: re-importing the
//! same card skips the clip, and "Restore from backup" can download it again.
//! **Nothing remote is touched** (safety rule 2): the backup copy is always kept.
//!
//! Safety:
//! - The caller re-checks the backup **now** ([`check_backups`], the same per-file
//!   `verify::recheck` eviction uses) and refuses clips that aren't verified unless the
//!   user typed the confirmation for deleting the only copy.
//! - A card file becomes `evicted` (only possible with a verified backup re-checked in the
//!   last 120 s: the 0010 trigger) or `missing` (no verified copy anywhere).
//! - Order: the clip is already in Recently deleted (hidden, no queued jobs; a running job
//!   makes [`purge_clip`] skip it) → the files are moved into
//!   `<library>/.deleting/<clip>/` with a `manifest.json` (all or none) → one transaction
//!   commits `purged` with the derived rows deleted and a `storage_log` row per file →
//!   the staging folder is deleted. [`recover`] at start-up finishes a committed delete
//!   and puts everything back otherwise (the clip stays in Recently deleted).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use dailies_core::db::now_ms;
use dailies_core::{Db, Library};
use serde::{Deserialize, Serialize};

use crate::remote::{ErrorKind, Remote};
use crate::verify::{self, CARD_ROLES_SQL};

/// Where a clip's files wait between the move and the delete (not `tmp/`, which is wiped
/// at start-up: a crash must leave them recoverable).
pub const STAGING_DIR: &str = ".deleting";
const MANIFEST: &str = "manifest.json";

/// Tables holding a clip's derived rows, deleted on purge (children first; the rest
/// cascade from these).
const DERIVED_TABLES: &[&str] = &[
    "face_voice_evidence",
    "face_tracks",
    "speaker_turns",
    "transcript_words",
    "transcript_lines",
    "speaker_tracks",
    "transcript_chunks",
    "segments",
    "transcripts",
    "audio_tracks",
    "telemetry",
    "proxies",
    "thumbs",
    "event_clips",
    "clip_tags",
    "collection_items",
    "sequence_items",
    "edit_signals",
    "stage_outputs",
    "jobs",
];

/// Test hooks: simulate a crash or a locked file at a given point of [`purge_clip`].
#[derive(Debug, Default)]
pub struct PurgeFaults {
    /// Stop (as if the process died) right after the files were moved to `.deleting/`.
    pub crash_after_stage: AtomicBool,
    /// Stop right after the transaction committed, before the staging folder is deleted.
    pub crash_after_commit: AtomicBool,
    /// Moving a file whose library-relative path ends with this fails (file in use).
    pub fail_move_suffix: std::sync::Mutex<Option<String>>,
}

/// The backup state of each clip, judged against the remote **now**.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct BackupCheck {
    /// Clip → every card file has a verified backup that passed the re-check just now.
    pub backed_up: HashMap<i64, bool>,
    /// Whether the remote was asked at all (a backup is connected and reachable).
    pub checked_remote: bool,
    /// The remote couldn't be asked (network, auth): affected clips count as not backed up.
    pub remote_error: Option<String>,
}

impl BackupCheck {
    pub fn unbacked(&self, clips: &[i64]) -> Vec<i64> {
        clips
            .iter()
            .copied()
            .filter(|c| !self.backed_up.get(c).copied().unwrap_or(false))
            .collect()
    }
}

/// Re-check every card file of `clips` against `remote` (`None`: no backup connected, so
/// nothing is backed up). A file whose copy is missing, trashed or different loses its
/// backup row (it is uploaded again if it is still here), exactly as before an eviction.
pub async fn check_backups(
    db: &Db,
    remote: Option<&dyn Remote>,
    clips: &[i64],
) -> anyhow::Result<BackupCheck> {
    let mut out = BackupCheck::default();
    let Some(remote) = remote else {
        for &c in clips {
            out.backed_up.insert(c, false);
        }
        return Ok(out);
    };
    let remote_id = remote.id().to_owned();
    out.checked_remote = true;
    for &clip in clips {
        if out.remote_error.is_some() {
            out.backed_up.insert(clip, false);
            continue;
        }
        let files: Vec<(i64, String, bool)> = sqlx::query_as(&format!(
            "SELECT f.id, f.path,
                    EXISTS (SELECT 1 FROM backups b WHERE b.file_id = f.id AND b.remote = ?2
                            AND b.verified_at IS NOT NULL)
             FROM clip_files f WHERE f.clip_id = ?1 AND f.role IN {CARD_ROLES_SQL} ORDER BY f.id"
        ))
        .bind(clip)
        .bind(&remote_id)
        .fetch_all(db.pool())
        .await?;
        let mut ok = !files.is_empty();
        for (id, path, verified) in &files {
            if !verified {
                ok = false;
                break;
            }
            let observed = match remote.stat(path).await {
                Ok(o) => o,
                Err(e) if e.kind == ErrorKind::NotFound => None,
                Err(e) => {
                    out.remote_error =
                        Some(format!("checking {path} in the backup: {}", e.message));
                    ok = false;
                    break;
                }
            };
            if !verify::recheck(db, *id, &remote_id, observed.as_ref())
                .await?
                .is_verified()
            {
                ok = false;
                break;
            }
        }
        out.backed_up.insert(clip, ok);
    }
    if out.remote_error.is_some() {
        out.checked_remote = false;
    }
    Ok(out)
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum PurgeOutcome {
    Purged {
        bytes: u64,
    },
    /// Nothing deleted (the clip is busy, a file couldn't be moved, the DB refused).
    Skipped {
        reason: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Staged {
    /// Name inside the clip's staging folder.
    staged: String,
    /// Library-relative path it came from (`/`-separated).
    path: String,
    /// `clip_files` row, when catalogued.
    file_id: Option<i64>,
    size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Manifest {
    clip_id: i64,
    files: Vec<Staged>,
}

fn rel(library: &Library, p: &Path) -> String {
    p.strip_prefix(library.root())
        .unwrap_or(p)
        .components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

fn size_of(p: &Path) -> u64 {
    match std::fs::symlink_metadata(p) {
        Ok(m) if m.is_dir() => std::fs::read_dir(p)
            .map(|rd| rd.flatten().map(|e| size_of(&e.path())).sum())
            .unwrap_or(0),
        Ok(m) => m.len(),
        Err(_) => 0,
    }
}

fn clip_staging(library: &Library, clip: i64) -> PathBuf {
    library.root().join(STAGING_DIR).join(clip.to_string())
}

/// Delete one clip's footage from this computer. The clip must already be in Recently
/// deleted (`trash`); `backed_up_now` is this clip's entry from a [`check_backups`] made
/// right before (it decides `evicted` vs `missing`; the DB trigger re-checks it).
/// `remote_id` is recorded in the log. `Err` only for DB/IO failures and the crash hooks.
pub async fn purge_clip(
    db: &Db,
    library: &Library,
    remote_id: Option<&str>,
    clip_id: i64,
    faults: Option<&PurgeFaults>,
) -> anyhow::Result<PurgeOutcome> {
    let state: Option<Option<String>> =
        sqlx::query_scalar("SELECT deleted_state FROM clips WHERE id = ?1")
            .bind(clip_id)
            .fetch_optional(db.pool())
            .await?;
    match state {
        None => anyhow::bail!("no clip {clip_id}"),
        Some(Some(s)) if s == "trash" => {}
        Some(Some(s)) if s == "purged" => {
            return Ok(PurgeOutcome::Skipped {
                reason: "its footage was already deleted".into(),
            });
        }
        _ => anyhow::bail!("clip {clip_id} must be in Recently deleted first"),
    }
    let running: i64 =
        sqlx::query_scalar("SELECT count(*) FROM jobs WHERE clip_id = ?1 AND state = 'running'")
            .bind(clip_id)
            .fetch_one(db.pool())
            .await?;
    if running > 0 {
        return Ok(PurgeOutcome::Skipped {
            reason: "it is being processed right now; try again in a moment".into(),
        });
    }

    // Everything local that belongs to the clip.
    let rows: Vec<(i64, String, String, i64)> = sqlx::query_as(
        "SELECT id, role, path, size FROM clip_files WHERE clip_id = ?1 ORDER BY id",
    )
    .bind(clip_id)
    .fetch_all(db.pool())
    .await?;
    let mut targets: Vec<(PathBuf, Option<i64>)> = Vec::new();
    for (id, _role, path, _size) in &rows {
        let p = library.join_relative(path)?;
        if std::fs::symlink_metadata(&p).is_ok() {
            targets.push((p, Some(*id)));
        }
    }
    for p in [
        library.proxy_path(clip_id),
        library.audio_path(clip_id),
        library.thumb_path(clip_id),
        library.frames_dir(clip_id),
    ] {
        if std::fs::symlink_metadata(&p).is_ok() && !targets.iter().any(|(t, _)| t == &p) {
            targets.push((p, None));
        }
    }

    // Move everything into the clip's staging folder (all or none).
    let staging = clip_staging(library, clip_id);
    if staging.exists() {
        return Ok(PurgeOutcome::Skipped {
            reason: "an earlier delete of this clip is still being cleaned up (restart the app)"
                .into(),
        });
    }
    std::fs::create_dir_all(&staging)?;
    let manifest = Manifest {
        clip_id,
        files: targets
            .iter()
            .enumerate()
            .map(|(i, (p, fid))| Staged {
                staged: i.to_string(),
                path: rel(library, p),
                file_id: *fid,
                size: size_of(p),
            })
            .collect(),
    };
    dailies_core::fsutil::write_atomic(&staging.join(MANIFEST), &serde_json::to_vec(&manifest)?)?;
    let mut moved: Vec<usize> = Vec::new();
    let mut move_err: Option<String> = None;
    for (i, (p, _)) in targets.iter().enumerate() {
        let forced = faults
            .and_then(|x| x.fail_move_suffix.lock().unwrap().clone())
            .is_some_and(|s| manifest.files[i].path.ends_with(&s));
        let res = if forced {
            Err(std::io::Error::other("file in use (simulated)"))
        } else {
            std::fs::rename(p, staging.join(&manifest.files[i].staged))
        };
        match res {
            Ok(()) => moved.push(i),
            Err(e) => {
                move_err = Some(format!("{}: {e}", manifest.files[i].path));
                break;
            }
        }
    }
    if let Some(err) = move_err {
        put_back(library, &staging, &manifest);
        return Ok(PurgeOutcome::Skipped {
            reason: format!("could not move {err}; nothing deleted"),
        });
    }
    if faults.is_some_and(|f| f.crash_after_stage.load(Ordering::SeqCst)) {
        anyhow::bail!("simulated crash after moving to .deleting");
    }

    // One transaction: card files evicted/missing, derived rows gone, purged, logged.
    let committed = commit(db, remote_id, clip_id, &manifest).await;
    if let Err(e) = committed {
        tracing::warn!(clip_id, error = %e, "purge refused by the database; files put back");
        put_back(library, &staging, &manifest);
        return Ok(PurgeOutcome::Skipped {
            reason: format!("the database refused the delete: {e}"),
        });
    }
    if faults.is_some_and(|f| f.crash_after_commit.load(Ordering::SeqCst)) {
        anyhow::bail!("simulated crash after commit");
    }
    let bytes: u64 = manifest.files.iter().map(|f| f.size).sum();
    if let Err(e) = std::fs::remove_dir_all(&staging) {
        // Finished at the next start (the clip is purged; nothing to put back).
        tracing::warn!(clip_id, error = %e, "could not delete the staged files yet");
    }
    tracing::info!(clip_id, bytes, "clip footage deleted from this computer");
    Ok(PurgeOutcome::Purged { bytes })
}

async fn commit(
    db: &Db,
    remote_id: Option<&str>,
    clip_id: i64,
    manifest: &Manifest,
) -> anyhow::Result<()> {
    let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
    // The state must still be `trash` (nothing restored it meanwhile).
    let st: Option<String> = sqlx::query_scalar("SELECT deleted_state FROM clips WHERE id = ?1")
        .bind(clip_id)
        .fetch_one(&mut *tx)
        .await?;
    anyhow::ensure!(
        st.as_deref() == Some("trash"),
        "the clip was restored meanwhile"
    );
    let running: i64 =
        sqlx::query_scalar("SELECT count(*) FROM jobs WHERE clip_id = ?1 AND state = 'running'")
            .bind(clip_id)
            .fetch_one(&mut *tx)
            .await?;
    anyhow::ensure!(running == 0, "a job started on the clip meanwhile");
    // Card files: `evicted` where a verified backup was re-checked just now (the 0010
    // trigger refuses anything else), else `missing`.
    let card: Vec<(i64, String)> = sqlx::query_as(&format!(
        "SELECT id, local_state FROM clip_files WHERE clip_id = ?1 AND role IN {CARD_ROLES_SQL}"
    ))
    .bind(clip_id)
    .fetch_all(&mut *tx)
    .await?;
    for (id, state) in card {
        if state != "present" {
            continue;
        }
        let fresh: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM backups WHERE file_id = ?1 AND remote IS ?2
               AND verified_at IS NOT NULL AND checked_at >= ?3",
        )
        .bind(id)
        .bind(remote_id)
        .bind(now_ms() - 110_000)
        .fetch_one(&mut *tx)
        .await?;
        let to = if fresh > 0 { "evicted" } else { "missing" };
        sqlx::query("UPDATE clip_files SET local_state = ?1 WHERE id = ?2")
            .bind(to)
            .bind(id)
            .execute(&mut *tx)
            .await?;
    }
    // Vector rows of the clip's scenes and transcript chunks.
    let vec_tables: Vec<(String, String)> = sqlx::query_as("SELECT name, kind FROM vec.vec_tables")
        .fetch_all(&mut *tx)
        .await
        .unwrap_or_default();
    for (t, kind) in &vec_tables {
        let src = match kind.as_str() {
            "segment_text" | "segment_image" => "segments",
            "transcript_chunk" => "transcript_chunks",
            _ => continue,
        };
        sqlx::query(&format!(
            "DELETE FROM vec.{t} WHERE rowid IN (SELECT id FROM main.{src} WHERE clip_id = ?1)"
        ))
        .bind(clip_id)
        .execute(&mut *tx)
        .await?;
    }
    for t in DERIVED_TABLES {
        sqlx::query(&format!("DELETE FROM {t} WHERE clip_id = ?1"))
            .bind(clip_id)
            .execute(&mut *tx)
            .await?;
    }
    let now = now_ms();
    for f in &manifest.files {
        sqlx::query(
            "INSERT INTO storage_log (at, action, clip_id, file_id, path, size, remote, detail)
             VALUES (?1, 'delete', ?2, ?3, ?4, ?5, ?6, ?7)",
        )
        .bind(now)
        .bind(clip_id)
        .bind(f.file_id)
        .bind(&f.path)
        .bind(f.size as i64)
        .bind(remote_id)
        .bind("clip deleted from this computer")
        .execute(&mut *tx)
        .await?;
    }
    // Derived file rows (proxy, kept audio) go; card-file rows stay as the tombstone.
    sqlx::query("DELETE FROM clip_files WHERE clip_id = ?1 AND role IN ('proxy', 'audio')")
        .bind(clip_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "UPDATE clips SET deleted_state = 'purged', deleted_at = coalesce(deleted_at, ?2) WHERE id = ?1",
    )
    .bind(clip_id)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Move staged files back to where they were (best effort; [`recover`] retries).
fn put_back(library: &Library, staging: &Path, manifest: &Manifest) -> bool {
    let mut all = true;
    for f in &manifest.files {
        let from = staging.join(&f.staged);
        if std::fs::symlink_metadata(&from).is_err() {
            continue;
        }
        let Ok(dest) = library.join_relative(&f.path) else {
            all = false;
            continue;
        };
        if std::fs::symlink_metadata(&dest).is_ok() {
            tracing::warn!(path = %f.path, "can't put back from .deleting: the destination exists");
            all = false;
            continue;
        }
        if let Some(d) = dest.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        if let Err(e) = std::fs::rename(&from, &dest) {
            tracing::error!(path = %f.path, error = %e, "could not move a file back from .deleting");
            all = false;
        }
    }
    if all {
        let _ = std::fs::remove_dir_all(staging);
    }
    all
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecoverReport {
    /// Clips whose delete had committed: their staged files were deleted now.
    pub finished: Vec<i64>,
    /// Clips whose delete hadn't committed: files put back, the clip stays in Recently
    /// deleted.
    pub rolled_back: Vec<i64>,
    /// Staging folders left alone (unknown, or something couldn't be put back).
    pub left: Vec<String>,
}

/// Start-up recovery after a crash mid-delete: a committed delete is finished (the backup
/// check was done and recorded before the commit); anything else is put back.
pub async fn recover(db: &Db, library: &Library) -> anyhow::Result<RecoverReport> {
    let mut rep = RecoverReport::default();
    let root = library.root().join(STAGING_DIR);
    let Ok(entries) = std::fs::read_dir(&root) else {
        return Ok(rep);
    };
    for e in entries.flatten() {
        let dir = e.path();
        let name = e.file_name().to_string_lossy().into_owned();
        let Ok(clip) = name.parse::<i64>() else {
            rep.left.push(name);
            continue;
        };
        let state: Option<Option<String>> =
            sqlx::query_scalar("SELECT deleted_state FROM clips WHERE id = ?1")
                .bind(clip)
                .fetch_optional(db.pool())
                .await?;
        if state == Some(Some("purged".into())) {
            match std::fs::remove_dir_all(&dir) {
                Ok(()) => rep.finished.push(clip),
                Err(err) => {
                    tracing::warn!(clip, error = %err, "could not finish deleting staged files");
                    rep.left.push(name);
                }
            }
            continue;
        }
        let manifest: Option<Manifest> = std::fs::read(dir.join(MANIFEST))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok());
        let Some(m) = manifest else {
            // Crashed before the manifest was written: nothing was moved yet.
            let only_empty = std::fs::read_dir(&dir)
                .map(|mut r| r.next().is_none())
                .unwrap_or(false);
            if only_empty {
                let _ = std::fs::remove_dir(&dir);
            } else {
                rep.left.push(name);
            }
            continue;
        };
        if put_back(library, &dir, &m) {
            tracing::info!(
                clip,
                "interrupted delete: files put back (the clip stays in Recently deleted)"
            );
            rep.rolled_back.push(clip);
        } else {
            rep.left.push(name);
        }
    }
    Ok(rep)
}
