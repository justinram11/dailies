//! Upload worker (P9-T2): every card file (`clip_files` roles original, lrf, aac, thm, scr,
//! other, with or without a clip) is copied to `<remote>/<clip_files.path>` and then
//! verified on its own by asking the remote for its MD5 again.
//!
//! The queue is **derived**, like the job reconciler (P1-T4): a file needs uploading when
//! it is present locally and has no verified `backups` row for the current remote. Retry
//! state lives in `backup_attempts` (file-keyed, D30), so loose files need no clip and a
//! restart or network drop loses nothing: the next cycle simply finds the same files.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use dailies_core::db::now_ms;
use dailies_core::{Db, Library};
use serde::Serialize;
use sqlx::Row;
use tokio::sync::broadcast;

use crate::remote::{ErrorKind, Remote, RemoteEntry, RemoteError};
use crate::state;
use crate::verify::{self, CARD_ROLES_SQL, Verdict};

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum BackupEvent {
    #[serde(rename_all = "camelCase")]
    CycleStarted {
        pending_files: usize,
        pending_bytes: u64,
    },
    #[serde(rename_all = "camelCase")]
    FileProgress {
        file_id: i64,
        path: String,
        bytes: u64,
        total: u64,
        speed: f64,
    },
    #[serde(rename_all = "camelCase")]
    FileVerified {
        file_id: i64,
        path: String,
        adopted: bool,
    },
    #[serde(rename_all = "camelCase")]
    FileFailed {
        file_id: i64,
        path: String,
        error: String,
    },
    #[serde(rename_all = "camelCase")]
    AuditMismatch { path: String, verdict: String },
    #[serde(rename_all = "camelCase")]
    Alert { kind: String, message: String },
    #[serde(rename_all = "camelCase")]
    CycleFinished { report: CycleReport },
    #[serde(rename_all = "camelCase")]
    LibraryBackedUp { snapshot: String },
    /// P9-T4: a clip's original + sidecars were removed locally after a fresh remote check.
    #[serde(rename_all = "camelCase")]
    ClipEvicted { clip_id: i64, bytes: u64 },
    /// P9-T4: a clip was not evicted because its remote copy failed the re-check; the
    /// failing files go back in the upload queue.
    #[serde(rename_all = "camelCase")]
    EvictionRefused { clip_id: i64, reason: String },
    /// P9-T5: download progress of an evicted file.
    #[serde(rename_all = "camelCase")]
    RehydrateProgress {
        clip_id: i64,
        file_id: i64,
        path: String,
        bytes: u64,
        total: u64,
    },
    #[serde(rename_all = "camelCase")]
    ClipRehydrated { clip_id: i64, bytes: u64 },
    #[serde(rename_all = "camelCase")]
    RehydrateFailed { clip_id: i64, error: String },
}

pub struct Ctx<'a> {
    pub db: &'a Db,
    pub library: &'a Library,
    pub remote: &'a dyn Remote,
    pub events: Option<&'a broadcast::Sender<BackupEvent>>,
}

impl Ctx<'_> {
    pub(crate) fn emit(&self, ev: BackupEvent) {
        if let Some(tx) = self.events {
            let _ = tx.send(ev);
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct UploadOptions {
    /// Ask the remote again for every verified file this often (corruption, trash).
    pub audit_every: Duration,
    /// Backoff after a failed upload: base, doubled per attempt, capped.
    pub backoff_base: Duration,
    pub backoff_max: Duration,
    /// Give up the cycle after this many consecutive transient errors (network down).
    pub max_consecutive_transient: u32,
}

impl Default for UploadOptions {
    fn default() -> Self {
        Self {
            audit_every: Duration::from_secs(24 * 3600),
            backoff_base: Duration::from_secs(30),
            backoff_max: Duration::from_secs(30 * 60),
            max_consecutive_transient: 3,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CycleReport {
    pub uploaded: usize,
    /// Already on the remote with the right MD5 (after a restart, or a restore).
    pub adopted: usize,
    pub failed: usize,
    pub bytes_uploaded: u64,
    pub elapsed_s: f64,
    /// Mean upload speed this cycle, bytes/s (0 if nothing was uploaded).
    pub speed_bps: f64,
    pub audit: Option<AuditReport>,
    /// Why the cycle stopped early (auth, quota, network).
    pub aborted: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AuditReport {
    pub checked: usize,
    pub ok: usize,
    /// Paths whose verified backup no longer holds (missing, different MD5): the row was
    /// cleared and the file goes back in the upload queue.
    pub cleared: Vec<String>,
    /// Of those, files with no local copy (evicted): data at risk.
    pub cleared_not_local: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct PendingFile {
    pub id: i64,
    pub path: String,
    pub size: u64,
    pub md5: Option<String>,
}

/// Files that need an upload now (present, not verified, not in backoff).
pub async fn pending_files(db: &Db, remote: &str) -> anyhow::Result<Vec<PendingFile>> {
    let rows = sqlx::query(&format!(
        "SELECT f.id, f.path, f.size, f.md5 FROM clip_files f
         WHERE f.role IN {CARD_ROLES_SQL} AND f.local_state = 'present'
           AND NOT EXISTS (SELECT 1 FROM backups b WHERE b.file_id = f.id AND b.remote = ?1
                           AND b.verified_at IS NOT NULL)
           AND NOT EXISTS (SELECT 1 FROM backup_attempts a WHERE a.file_id = f.id
                           AND a.remote = ?1 AND a.not_before > ?2)
         ORDER BY f.clip_id IS NULL, f.clip_id, f.id"
    ))
    .bind(remote)
    .bind(now_ms())
    .fetch_all(db.pool())
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| PendingFile {
            id: r.get("id"),
            path: r.get("path"),
            size: r.get::<i64, _>("size") as u64,
            md5: r.get("md5"),
        })
        .collect())
}

async fn record_failure(
    db: &Db,
    file_id: i64,
    remote: &str,
    error: &str,
    opts: &UploadOptions,
) -> anyhow::Result<()> {
    let attempts: i64 = sqlx::query_scalar(
        "SELECT attempts FROM backup_attempts WHERE file_id = ?1 AND remote = ?2",
    )
    .bind(file_id)
    .bind(remote)
    .fetch_optional(db.pool())
    .await?
    .unwrap_or(0);
    let exp = attempts.clamp(0, 20) as u32;
    let delay = opts
        .backoff_base
        .saturating_mul(1u32 << exp.min(16))
        .min(opts.backoff_max);
    let now = now_ms();
    sqlx::query(
        "INSERT INTO backup_attempts (file_id, remote, attempts, last_error, not_before, updated_at)
         VALUES (?1, ?2, 1, ?3, ?4, ?5)
         ON CONFLICT (file_id, remote) DO UPDATE SET attempts = attempts + 1,
             last_error = excluded.last_error, not_before = excluded.not_before,
             updated_at = excluded.updated_at",
    )
    .bind(file_id)
    .bind(remote)
    .bind(error)
    .bind(now + delay.as_millis() as i64)
    .bind(now)
    .execute(db.pool())
    .await?;
    Ok(())
}

/// What happened to one file.
#[derive(Debug)]
pub enum FileOutcome {
    Uploaded(u64),
    Adopted,
    /// Counted against the file; it is retried after a backoff.
    Failed(String),
    /// Not the file's fault (auth, quota, network): stop the cycle.
    Abort(RemoteError),
}

/// Back up one file: adopt it if the remote already has the right bytes, else upload,
/// then verify by asking the remote again.
pub async fn backup_file(
    ctx: &Ctx<'_>,
    f: &PendingFile,
    opts: &UploadOptions,
) -> anyhow::Result<FileOutcome> {
    let remote_id = ctx.remote.id().to_owned();
    let local: PathBuf = ctx.library.join_relative(&f.path)?;
    let meta = match std::fs::metadata(&local) {
        Ok(m) => m,
        Err(e) => {
            let msg = format!("local file unreadable: {e}");
            record_failure(ctx.db, f.id, &remote_id, &msg, opts).await?;
            return Ok(FileOutcome::Failed(msg));
        }
    };
    if meta.len() != f.size {
        let msg = format!(
            "local file is {} bytes, the catalogue says {}",
            meta.len(),
            f.size
        );
        record_failure(ctx.db, f.id, &remote_id, &msg, opts).await?;
        return Ok(FileOutcome::Failed(msg));
    }

    // Already there with the right MD5? (Restart after the upload but before the row, a
    // restore, or a file that was ingested twice.)
    match ctx.remote.stat(&f.path).await {
        Ok(existing) => {
            if existing.is_some()
                && verify::record_if_verified(ctx.db, f.id, &remote_id, existing.as_ref(), false)
                    .await?
                    .is_verified()
            {
                return Ok(FileOutcome::Adopted);
            }
        }
        Err(e)
            if matches!(
                e.kind,
                ErrorKind::Auth | ErrorKind::Quota | ErrorKind::Transient
            ) =>
        {
            return Ok(FileOutcome::Abort(e));
        }
        Err(e) => {
            record_failure(ctx.db, f.id, &remote_id, &e.message, opts).await?;
            return Ok(FileOutcome::Failed(e.message));
        }
    }

    let fid = f.id;
    let path = f.path.clone();
    let progress = |p: crate::rclone::Progress| {
        ctx.emit(BackupEvent::FileProgress {
            file_id: fid,
            path: path.clone(),
            bytes: p.bytes,
            total: if p.total_bytes > 0 {
                p.total_bytes
            } else {
                f.size
            },
            speed: p.speed,
        });
    };
    if let Err(e) = ctx.remote.upload(&local, &f.path, &progress).await {
        if matches!(
            e.kind,
            ErrorKind::Auth | ErrorKind::Quota | ErrorKind::Transient
        ) {
            record_failure(ctx.db, f.id, &remote_id, &e.message, opts).await?;
            return Ok(FileOutcome::Abort(e));
        }
        record_failure(ctx.db, f.id, &remote_id, &e.message, opts).await?;
        return Ok(FileOutcome::Failed(e.message));
    }

    // Verify: what does the remote say now? A successful upload call proves nothing.
    let observed = match ctx.remote.stat(&f.path).await {
        Ok(o) => o,
        Err(e) => {
            record_failure(ctx.db, f.id, &remote_id, &e.message, opts).await?;
            return Ok(
                if matches!(e.kind, ErrorKind::Auth | ErrorKind::Transient) {
                    FileOutcome::Abort(e)
                } else {
                    FileOutcome::Failed(e.message)
                },
            );
        }
    };
    let v = verify::record_if_verified(ctx.db, f.id, &remote_id, observed.as_ref(), true).await?;
    if v.is_verified() {
        return Ok(FileOutcome::Uploaded(f.size));
    }
    let msg = match v {
        Verdict::Missing => "uploaded, but the remote doesn't list the file".to_owned(),
        Verdict::NoRemoteHash => {
            "the remote reports no MD5 for the file, so it can't be verified".to_owned()
        }
        Verdict::NoLocalHash => "no MD5 in the catalogue for this file".to_owned(),
        Verdict::Mismatch {
            remote_md5,
            remote_size,
        } => format!(
            "remote MD5 {} / {} bytes doesn't match the card's {} / {} bytes",
            remote_md5.unwrap_or_default(),
            remote_size,
            f.md5.clone().unwrap_or_default(),
            f.size
        ),
        Verdict::WrongPath => "remote answered for another path".to_owned(),
        Verdict::Verified => unreachable!(),
    };
    record_failure(ctx.db, f.id, &remote_id, &msg, opts).await?;
    Ok(FileOutcome::Failed(msg))
}

/// Check the remote is reachable and the token works; keeps the alerts current.
/// Returns false if the cycle should not run.
pub async fn health_check(ctx: &Ctx<'_>) -> anyhow::Result<bool> {
    match ctx.remote.about().await {
        Ok(about) => {
            state::clear_alert(ctx.db, "token_invalid").await?;
            state::clear_alert(ctx.db, "remote_unreachable").await?;
            if let Some(free) = about.free {
                let pending: i64 = sqlx::query_scalar(&format!(
                    "SELECT coalesce(sum(f.size), 0) FROM clip_files f
                     WHERE f.role IN {CARD_ROLES_SQL} AND f.local_state = 'present'
                       AND NOT EXISTS (SELECT 1 FROM backups b WHERE b.file_id = f.id
                                       AND b.remote = ?1 AND b.verified_at IS NOT NULL)"
                ))
                .bind(ctx.remote.id())
                .fetch_one(ctx.db.pool())
                .await?;
                if pending as u64 > free {
                    let msg = format!(
                        "Drive is nearly full: {} to upload, {} free",
                        dailies_ingest::ingest::human_bytes(pending as u64),
                        dailies_ingest::ingest::human_bytes(free)
                    );
                    raise(ctx, "quota_full", &msg).await?;
                } else {
                    state::clear_alert(ctx.db, "quota_full").await?;
                }
            }
            Ok(true)
        }
        Err(e) => {
            match e.kind {
                ErrorKind::Auth => {
                    raise(
                        ctx,
                        "token_invalid",
                        &format!(
                            "Google Drive sign-in is no longer valid: reconnect in Settings ({})",
                            e.message
                        ),
                    )
                    .await?
                }
                ErrorKind::Quota => raise(ctx, "quota_full", &e.message).await?,
                _ => raise(ctx, "remote_unreachable", &e.message).await?,
            }
            Ok(false)
        }
    }
}

pub(crate) async fn raise(ctx: &Ctx<'_>, kind: &str, message: &str) -> anyhow::Result<()> {
    state::set_alert(ctx.db, kind, message).await?;
    ctx.emit(BackupEvent::Alert {
        kind: kind.to_owned(),
        message: message.to_owned(),
    });
    tracing::warn!(kind, "backup alert: {message}");
    Ok(())
}

/// One upload cycle: health check, every pending file, then the audit if it is due.
pub async fn run_cycle(ctx: &Ctx<'_>, opts: &UploadOptions) -> anyhow::Result<CycleReport> {
    let t0 = Instant::now();
    let mut rep = CycleReport::default();
    if !health_check(ctx).await? {
        rep.aborted = Some("remote not usable (see alerts)".into());
        rep.elapsed_s = t0.elapsed().as_secs_f64();
        ctx.emit(BackupEvent::CycleFinished {
            report: rep.clone(),
        });
        return Ok(rep);
    }
    let pending = pending_files(ctx.db, ctx.remote.id()).await?;
    ctx.emit(BackupEvent::CycleStarted {
        pending_files: pending.len(),
        pending_bytes: pending.iter().map(|f| f.size).sum(),
    });
    let mut upload_time = Duration::ZERO;
    let mut touched: std::collections::BTreeSet<i64> = Default::default();
    let mut transient = 0;
    for f in &pending {
        let t = Instant::now();
        match backup_file(ctx, f, opts).await? {
            FileOutcome::Uploaded(n) => {
                touched.insert(f.id);
                upload_time += t.elapsed();
                rep.uploaded += 1;
                rep.bytes_uploaded += n;
                transient = 0;
                ctx.emit(BackupEvent::FileVerified {
                    file_id: f.id,
                    path: f.path.clone(),
                    adopted: false,
                });
            }
            FileOutcome::Adopted => {
                touched.insert(f.id);
                rep.adopted += 1;
                transient = 0;
                ctx.emit(BackupEvent::FileVerified {
                    file_id: f.id,
                    path: f.path.clone(),
                    adopted: true,
                });
            }
            FileOutcome::Failed(error) => {
                rep.failed += 1;
                tracing::warn!(path = %f.path, "backup failed: {error}");
                ctx.emit(BackupEvent::FileFailed {
                    file_id: f.id,
                    path: f.path.clone(),
                    error,
                });
            }
            FileOutcome::Abort(e) => {
                rep.failed += 1;
                ctx.emit(BackupEvent::FileFailed {
                    file_id: f.id,
                    path: f.path.clone(),
                    error: e.message.clone(),
                });
                match e.kind {
                    ErrorKind::Auth => {
                        raise(ctx, "token_invalid", &format!("Google Drive sign-in is no longer valid: reconnect in Settings ({})", e.message)).await?;
                        rep.aborted = Some(e.message);
                        break;
                    }
                    ErrorKind::Quota => {
                        raise(ctx, "quota_full", &e.message).await?;
                        rep.aborted = Some(e.message);
                        break;
                    }
                    _ => {
                        transient += 1;
                        if transient >= opts.max_consecutive_transient {
                            raise(ctx, "remote_unreachable", &e.message).await?;
                            rep.aborted = Some(e.message);
                            break;
                        }
                    }
                }
            }
        }
    }
    // A clip whose files are now all verified gets its human-readable sidecar right away,
    // so a restore can lay out clips uploaded after the last DB snapshot (P9-T7).
    if !touched.is_empty() {
        sidecars_for_files(ctx, &touched).await;
    }
    if rep.aborted.is_none() && audit_due(ctx.db, ctx.remote.id(), opts.audit_every).await? {
        rep.audit = Some(audit(ctx).await?);
    }
    rep.elapsed_s = t0.elapsed().as_secs_f64();
    if upload_time > Duration::ZERO {
        rep.speed_bps = rep.bytes_uploaded as f64 / upload_time.as_secs_f64();
        state::set(ctx.db, "upload_speed_bps", &format!("{:.0}", rep.speed_bps)).await?;
    }
    ctx.emit(BackupEvent::CycleFinished {
        report: rep.clone(),
    });
    Ok(rep)
}

async fn sidecars_for_files(ctx: &Ctx<'_>, files: &std::collections::BTreeSet<i64>) {
    let mut clips: std::collections::BTreeSet<i64> = Default::default();
    for id in files {
        if let Ok(Some(Some(c))) =
            sqlx::query_scalar::<_, Option<i64>>("SELECT clip_id FROM clip_files WHERE id = ?1")
                .bind(id)
                .fetch_optional(ctx.db.pool())
                .await
        {
            clips.insert(c);
        }
    }
    for clip in clips {
        match verify::clip_is_backed_up(ctx.db, clip, ctx.remote.id()).await {
            Ok(true) => {
                if let Err(e) = crate::library::upload_clip_sidecar(ctx, clip).await {
                    tracing::warn!(clip, error = %e, "clip sidecar upload failed (retried by the library backup)");
                }
            }
            Ok(false) => {}
            Err(e) => tracing::warn!(clip, error = %e, "checking clip backup state"),
        }
    }
}

async fn audit_due(db: &Db, remote: &str, every: Duration) -> anyhow::Result<bool> {
    let last: Option<i64> = state::get(db, &format!("last_audit_at:{remote}"))
        .await?
        .and_then(|s| s.parse().ok());
    Ok(match last {
        None => true,
        Some(t) => now_ms() - t >= every.as_millis() as i64,
    })
}

/// Ask the remote again about every verified file (one listing). Rows that no longer hold
/// are cleared, so the file is uploaded again on the next cycle.
pub async fn audit(ctx: &Ctx<'_>) -> anyhow::Result<AuditReport> {
    let remote = ctx.remote.id().to_owned();
    let listing = ctx
        .remote
        .list("originals")
        .await
        .map_err(anyhow::Error::from)?;
    let by_path: HashMap<&str, &RemoteEntry> =
        listing.iter().map(|e| (e.path.as_str(), e)).collect();
    let rows = sqlx::query(
        "SELECT f.id, f.path, f.md5, f.size, f.local_state FROM backups b
         JOIN clip_files f ON f.id = b.file_id
         WHERE b.remote = ?1 AND b.verified_at IS NOT NULL",
    )
    .bind(&remote)
    .fetch_all(ctx.db.pool())
    .await?;
    let mut rep = AuditReport::default();
    let now = now_ms();
    for r in rows {
        rep.checked += 1;
        let id: i64 = r.get("id");
        let path: String = r.get("path");
        let md5: Option<String> = r.get("md5");
        let size: i64 = r.get("size");
        let local_state: String = r.get("local_state");
        let v = verify::judge(
            &path,
            md5.as_deref(),
            size as u64,
            by_path.get(path.as_str()).copied(),
        );
        if v.is_verified() {
            rep.ok += 1;
            sqlx::query("UPDATE backups SET checked_at = ?1 WHERE file_id = ?2 AND remote = ?3")
                .bind(now)
                .bind(id)
                .bind(&remote)
                .execute(ctx.db.pool())
                .await?;
        } else {
            verify::clear(ctx.db, id, &remote).await?;
            tracing::warn!(%path, ?v, "audit: remote copy no longer matches; re-queued");
            ctx.emit(BackupEvent::AuditMismatch {
                path: path.clone(),
                verdict: format!("{v:?}"),
            });
            if local_state != "present" {
                rep.cleared_not_local.push(path.clone());
            }
            rep.cleared.push(path);
        }
    }
    if !rep.cleared_not_local.is_empty() {
        raise(
            ctx,
            "audit_mismatch",
            &format!(
                "{} file(s) with no local copy are no longer intact in Drive",
                rep.cleared_not_local.len()
            ),
        )
        .await?;
    }
    state::set(ctx.db, &format!("last_audit_at:{remote}"), &now.to_string()).await?;
    Ok(rep)
}
