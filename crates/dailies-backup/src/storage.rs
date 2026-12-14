//! Storage manager (P9-T4): free local disk space by removing originals that are safely in
//! the backup, and rehydrate them on demand (P9-T5).
//!
//! **Off by default (D22).** With eviction off, nothing here deletes anything: [`check`]
//! only measures free space, raises the `low_disk` alert with how much turning eviction
//! on would free, and the `unbacked_48h` alert.
//!
//! Safety (docs/plan/phase-9-backup.md rule 1, D63):
//! - The unit is the **clip**: its `original`, `lrf` and `aac` files go together, and only
//!   when every card file of the clip (thumbnails included) has a verified backup row and
//!   every file to be removed passes a **fresh** remote re-check (exists, not trashed, MD5
//!   and size equal to the ones taken from the card): [`verify::recheck`]. `verified_at`
//!   alone is never trusted. A failing file loses its backup row and is re-uploaded.
//! - The DB refuses `present → evicted` without a re-check in the last 120 s (trigger
//!   `clip_files_evict_guard`, migration 0010), and never for proxies or kept audio (D17).
//! - The `evicted` state is committed first, in one statement that also re-checks "no
//!   pending jobs, not pinned/starred/in a collection" atomically; then the files are
//!   moved into `<library>/.evicting/` (all or none) and deleted. A crash anywhere leaves
//!   either the file in place or in `.evicting/`; [`recover`] puts it back and marks it
//!   present (it never finishes a delete without a fresh check).
//! - Never: pinned, starred (rating ≥ `protect_min_rating`), in a collection, pending
//!   jobs, a stage that reads the original (telemetry, proxy, kept audio) not current,
//!   downloaded again in the last 7 days. Proxies, `audio/`, thumbnails and the DB stay.
//! - Nothing here deletes or changes a remote file.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use dailies_core::db::now_ms;
use dailies_core::{Db, Library};
use dailies_ingest::ingest::human_bytes;
use serde::Serialize;
use sqlx::Row;
use tokio::sync::broadcast;

use crate::remote::ErrorKind;
use crate::state;
use crate::upload::{BackupEvent, Ctx};
use crate::verify::{self, CARD_ROLES_SQL};

/// Roles removed together when a clip is evicted (thumbnails `thm`/`scr` are tiny and stay).
pub const EVICT_ROLES_SQL: &str = "('original','lrf','aac')";
/// Stages that read the original rather than a local derivative (D17): a clip is only
/// evicted when their output is current, so no job ever needs a rehydrate.
pub const ORIGINAL_STAGES: &[&str] = &["telemetry", "proxy", "audio"];
/// Where files wait between "evicted" in the DB and the delete (not `tmp/`, which is
/// wiped at start-up: a crash must leave the file recoverable).
pub const STAGING_DIR: &str = ".evicting";
/// A clip downloaded again is not evicted again for this long.
pub const REHYDRATE_GRACE_MS: i64 = 7 * 24 * 3600 * 1000;
/// Card files not verified this long after ingest raise `unbacked_48h`.
pub const UNBACKED_ALERT_MS: i64 = 48 * 3600 * 1000;

/// Free and total bytes of the volume holding `root` (the real disk, or a test double).
pub trait DiskProbe: Send + Sync {
    fn space(&self, root: &Path) -> std::io::Result<(u64, u64)>;
}

pub struct SystemDisk;

impl DiskProbe for SystemDisk {
    fn space(&self, root: &Path) -> std::io::Result<(u64, u64)> {
        dailies_ingest::copy::disk_space(root)
    }
}

/// One stage whose output must be current before a clip may be evicted.
#[derive(Clone)]
pub struct Required {
    pub stage: String,
    pub version: String,
    pub applies: Arc<dyn Fn(&str) -> bool + Send + Sync>,
}

/// The [`ORIGINAL_STAGES`] that exist in this build, at their effective versions.
#[derive(Clone, Default)]
pub struct RequiredOutputs(pub Vec<Required>);

impl RequiredOutputs {
    pub fn from_registry(reg: &dailies_jobs::Registry) -> Self {
        let mut v = Vec::new();
        for name in ORIGINAL_STAGES {
            if let (Some(stage), Some(ver)) = (reg.get(name), reg.effective_version(name)) {
                let s = stage.clone();
                v.push(Required {
                    stage: (*name).to_owned(),
                    version: ver,
                    applies: Arc::new(move |p| s.applies_to(p)),
                });
            }
        }
        Self(v)
    }
}

/// What may be evicted (from `[eviction]` in the config, D22/D63).
#[derive(Clone)]
pub struct Policy {
    /// Starred = rating at least this (0 = ratings don't protect).
    pub protect_min_rating: i64,
    pub protect_collections: bool,
    pub required: RequiredOutputs,
}

impl Policy {
    pub fn new(cfg: &dailies_core::config::EvictionConfig, required: RequiredOutputs) -> Self {
        Self {
            protect_min_rating: cfg.protect_min_rating,
            protect_collections: cfg.protect_collections,
            required,
        }
    }
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PlanClip {
    pub clip_id: i64,
    pub name: String,
    pub local_date: Option<String>,
    pub start_utc: Option<i64>,
    /// Bytes of the files that would be removed (original + LRF + AAC).
    pub bytes: u64,
    pub files: usize,
}

/// Why clips with a local original are not candidates (counts, for the dashboard).
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Blocked {
    pub pinned: usize,
    pub starred: usize,
    pub in_collection: usize,
    pub pending_jobs: usize,
    pub not_backed_up: usize,
    pub outputs_not_current: usize,
    pub recently_downloaded: usize,
}

/// The storage picture: free space, threshold, and what eviction would do now.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct StoragePlan {
    pub enabled: bool,
    pub free_bytes: u64,
    pub total_bytes: u64,
    pub threshold_bytes: u64,
    /// The configured threshold parts (the larger one applies).
    pub min_free_percent: f64,
    pub min_free_bytes: u64,
    pub below_threshold: bool,
    /// Every clip that could be evicted right now, and their bytes.
    pub evictable_clips: usize,
    pub evictable_bytes: u64,
    /// What a pass would evict now to get back above the threshold (empty when above).
    pub would_evict: Vec<PlanClip>,
    pub would_free_bytes: u64,
    /// The next clips in eviction order (up to 20), whether or not space is low.
    pub next: Vec<PlanClip>,
    pub blocked: Blocked,
    /// Clips whose original is in the backup only, and the bytes that freed.
    pub evicted_clips: i64,
    pub evicted_bytes: i64,
}

/// All candidates in eviction order (oldest capture first), plus why others are blocked.
pub async fn candidates(
    db: &Db,
    remote: &str,
    policy: &Policy,
) -> anyhow::Result<(Vec<PlanClip>, Blocked)> {
    let now = now_ms();
    let rows = sqlx::query(&format!(
        "SELECT c.id, c.original_name, c.local_date, c.start_utc, c.source_profile, c.pinned,
                coalesce(c.rating, 0) AS rating,
                (EXISTS (SELECT 1 FROM collection_items i WHERE i.clip_id = c.id)
                 OR EXISTS (SELECT 1 FROM sequence_items q WHERE q.clip_id = c.id)) AS in_coll,
                EXISTS (SELECT 1 FROM jobs j WHERE j.clip_id = c.id
                        AND j.state IN ('queued', 'running')) AS busy,
                EXISTS (SELECT 1 FROM storage_log l WHERE l.clip_id = c.id
                        AND l.action = 'rehydrate' AND l.at > ?2) AS recent,
                (SELECT count(*) FROM clip_files f
                  WHERE f.clip_id = c.id AND f.role IN {CARD_ROLES_SQL}) AS card_files,
                (SELECT count(*) FROM clip_files f JOIN backups b ON b.file_id = f.id
                  AND b.remote = ?1 AND b.verified_at IS NOT NULL
                  WHERE f.clip_id = c.id AND f.role IN {CARD_ROLES_SQL}) AS card_verified,
                (SELECT coalesce(sum(f.size), 0) FROM clip_files f WHERE f.clip_id = c.id
                  AND f.role IN {EVICT_ROLES_SQL} AND f.local_state = 'present') AS bytes,
                (SELECT count(*) FROM clip_files f WHERE f.clip_id = c.id
                  AND f.role IN {EVICT_ROLES_SQL} AND f.local_state = 'present') AS files
         FROM clips c
         WHERE c.source_profile != 'demo'
         ORDER BY c.start_utc IS NULL, c.start_utc, c.id"
    ))
    .bind(remote)
    .bind(now - REHYDRATE_GRACE_MS)
    .fetch_all(db.pool())
    .await?;
    let names: Vec<&str> = policy.required.0.iter().map(|r| r.stage.as_str()).collect();
    let mut outputs: HashMap<(i64, String), String> = HashMap::new();
    if !names.is_empty() {
        let list = names
            .iter()
            .map(|n| format!("'{}'", n.replace('\'', "")))
            .collect::<Vec<_>>()
            .join(",");
        for (c, s, v) in sqlx::query_as::<_, (i64, String, String)>(&format!(
            "SELECT clip_id, stage, pipeline_version FROM stage_outputs WHERE stage IN ({list})"
        ))
        .fetch_all(db.pool())
        .await?
        {
            outputs.insert((c, s), v);
        }
    }
    let mut out = Vec::new();
    let mut blocked = Blocked::default();
    for r in rows {
        let files: i64 = r.get("files");
        if files == 0 {
            continue; // nothing local to free
        }
        let id: i64 = r.get("id");
        let profile: String = r.get("source_profile");
        let card_files: i64 = r.get("card_files");
        let card_verified: i64 = r.get("card_verified");
        let rating: i64 = r.get("rating");
        if r.get::<i64, _>("pinned") != 0 {
            blocked.pinned += 1;
        } else if policy.protect_min_rating > 0 && rating >= policy.protect_min_rating {
            blocked.starred += 1;
        } else if policy.protect_collections && r.get::<bool, _>("in_coll") {
            blocked.in_collection += 1;
        } else if r.get::<bool, _>("busy") {
            blocked.pending_jobs += 1;
        } else if card_files == 0 || card_files != card_verified {
            blocked.not_backed_up += 1;
        } else if policy.required.0.iter().any(|q| {
            (q.applies)(&profile)
                && outputs.get(&(id, q.stage.clone())).map(String::as_str)
                    != Some(q.version.as_str())
        }) {
            blocked.outputs_not_current += 1;
        } else if r.get::<bool, _>("recent") {
            blocked.recently_downloaded += 1;
        } else {
            out.push(PlanClip {
                clip_id: id,
                name: r.get("original_name"),
                local_date: r.get("local_date"),
                start_utc: r.get("start_utc"),
                bytes: r.get::<i64, _>("bytes") as u64,
                files: files as usize,
            });
        }
    }
    Ok((out, blocked))
}

/// Measure and plan (no side effects).
pub async fn plan(
    db: &Db,
    library: &Library,
    remote: Option<&str>,
    cfg: &dailies_core::config::EvictionConfig,
    policy: &Policy,
    disk: &dyn DiskProbe,
) -> anyhow::Result<StoragePlan> {
    let (free, total) = disk.space(library.root())?;
    let threshold = cfg.free_floor_bytes(total);
    let mut p = StoragePlan {
        enabled: cfg.enabled,
        free_bytes: free,
        total_bytes: total,
        threshold_bytes: threshold,
        min_free_percent: cfg.min_free_percent,
        min_free_bytes: cfg.min_free_bytes,
        below_threshold: free < threshold,
        ..Default::default()
    };
    let (n, bytes): (i64, i64) = sqlx::query_as(&format!(
        "SELECT count(DISTINCT clip_id), coalesce(sum(size), 0) FROM clip_files
         WHERE local_state = 'evicted' AND role IN {EVICT_ROLES_SQL} AND clip_id IS NOT NULL
           AND clip_id IN (SELECT id FROM clips WHERE deleted_state IS NOT 'purged')"
    ))
    .fetch_one(db.pool())
    .await?;
    p.evicted_clips = n;
    p.evicted_bytes = bytes;
    let Some(remote) = remote else {
        return Ok(p);
    };
    let (cands, blocked) = candidates(db, remote, policy).await?;
    p.blocked = blocked;
    p.evictable_clips = cands.len();
    p.evictable_bytes = cands.iter().map(|c| c.bytes).sum();
    p.next = cands.iter().take(20).cloned().collect();
    if p.below_threshold {
        let mut freed = 0u64;
        for c in &cands {
            if free + freed >= threshold {
                break;
            }
            freed += c.bytes;
            p.would_evict.push(c.clone());
        }
        p.would_free_bytes = freed;
    }
    Ok(p)
}

/// Test hooks: simulate a crash or a locked file at a given point of [`evict_clip`].
#[derive(Debug, Default)]
pub struct EvictFaults {
    /// Stop (as if the process died) right after the `evicted` state is committed.
    pub crash_after_commit: AtomicBool,
    /// Stop right after the files were moved to `.evicting/`, before deleting them.
    pub crash_after_stage: AtomicBool,
    /// Moving the file of this role to `.evicting/` fails (file in use).
    pub fail_move_role: std::sync::Mutex<Option<String>>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum ClipOutcome {
    Evicted {
        bytes: u64,
    },
    /// The remote copy failed the re-check: nothing deleted, failing files re-queued.
    Refused {
        reason: String,
        requeued: Vec<String>,
    },
    /// Not evicted this time (local file differs, clip changed during the check, a file
    /// couldn't be moved); nothing deleted.
    Skipped {
        reason: String,
    },
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EvictReport {
    pub free_before: u64,
    pub target_free: u64,
    pub freed_bytes: u64,
    pub evicted: Vec<i64>,
    pub refused: Vec<(i64, String)>,
    pub skipped: Vec<(i64, String)>,
    /// Paths whose backup row was cleared by the re-check (they upload again).
    pub requeued: Vec<String>,
    /// Why the pass stopped early (auth/network error, eviction turned off, crash hook).
    pub aborted: Option<String>,
}

struct EvFile {
    id: i64,
    role: String,
    path: String,
    size: i64,
}

/// Evict one clip, with the fresh re-check. `Err` only for DB/IO failures that stop the
/// pass (and for the crash hooks); remote errors that aren't the file's fault are
/// `Err` too, so nothing is concluded from a flaky network.
pub async fn evict_clip(
    ctx: &Ctx<'_>,
    policy: &Policy,
    clip_id: i64,
    faults: Option<&EvictFaults>,
) -> anyhow::Result<ClipOutcome> {
    let db = ctx.db;
    let remote_id = ctx.remote.id().to_owned();
    // Every card file must be verified (sidecars, thumbnails, loose parts of the clip).
    if !verify::clip_is_backed_up(db, clip_id, &remote_id).await? {
        return Ok(ClipOutcome::Skipped {
            reason: "not every file of the clip is verified in the backup".into(),
        });
    }
    let files: Vec<EvFile> = sqlx::query(&format!(
        "SELECT id, role, path, size FROM clip_files
         WHERE clip_id = ?1 AND role IN {EVICT_ROLES_SQL} AND local_state = 'present'
         ORDER BY id"
    ))
    .bind(clip_id)
    .fetch_all(db.pool())
    .await?
    .into_iter()
    .map(|r| EvFile {
        id: r.get("id"),
        role: r.get("role"),
        path: r.get("path"),
        size: r.get("size"),
    })
    .collect();
    if files.is_empty() {
        return Ok(ClipOutcome::Skipped {
            reason: "nothing local to evict".into(),
        });
    }
    // The local files are what the catalogue says (else something else is going on).
    let mut locals: Vec<PathBuf> = Vec::new();
    for f in &files {
        let p = ctx.library.join_relative(&f.path)?;
        match std::fs::metadata(&p) {
            Ok(m) if m.is_file() && m.len() as i64 == f.size => locals.push(p),
            _ => {
                return Ok(ClipOutcome::Skipped {
                    reason: format!("{} is not on disk as catalogued", f.path),
                });
            }
        }
    }
    // Re-check every file to be removed against the remote, now.
    let mut failed: Vec<String> = Vec::new();
    let mut reasons: Vec<String> = Vec::new();
    for f in &files {
        let observed = match ctx.remote.stat(&f.path).await {
            Ok(o) => o,
            Err(e) if e.kind == ErrorKind::NotFound => None,
            Err(e) => anyhow::bail!("re-checking {} in the backup: {}", f.path, e.message),
        };
        let v = verify::recheck(db, f.id, &remote_id, observed.as_ref()).await?;
        if !v.is_verified() {
            reasons.push(format!("{}: {v:?}", f.path));
            failed.push(f.path.clone());
        }
    }
    if !failed.is_empty() {
        let reason = format!("backup copy failed the re-check: {}", reasons.join("; "));
        tracing::warn!(clip_id, %reason, "not evicting");
        ctx.emit(BackupEvent::EvictionRefused {
            clip_id,
            reason: reason.clone(),
        });
        return Ok(ClipOutcome::Refused {
            reason,
            requeued: failed,
        });
    }

    // Commit `evicted` for all files at once; the same statement re-checks that no job is
    // pending and the clip wasn't pinned/starred/collected meanwhile, and the trigger
    // re-checks the fresh remote check.
    let ids = serde_json::to_string(&files.iter().map(|f| f.id).collect::<Vec<_>>())?;
    let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
    let r = sqlx::query(
        "UPDATE clip_files SET local_state = 'evicted'
         WHERE id IN (SELECT value FROM json_each(?1)) AND local_state = 'present'
           AND NOT EXISTS (SELECT 1 FROM jobs j WHERE j.clip_id = clip_files.clip_id
                           AND j.state IN ('queued', 'running'))
           AND NOT EXISTS (SELECT 1 FROM clips c WHERE c.id = clip_files.clip_id AND (
                   c.pinned != 0
                   OR (?2 > 0 AND coalesce(c.rating, 0) >= ?2)
                   OR (?3 AND (EXISTS (SELECT 1 FROM collection_items i WHERE i.clip_id = c.id)
                               OR EXISTS (SELECT 1 FROM sequence_items q WHERE q.clip_id = c.id)))))",
    )
    .bind(&ids)
    .bind(policy.protect_min_rating)
    .bind(policy.protect_collections)
    .execute(&mut *tx)
    .await;
    match r {
        Ok(r) if r.rows_affected() == files.len() as u64 => tx.commit().await?,
        Ok(_) => {
            tx.rollback().await?;
            return Ok(ClipOutcome::Skipped {
                reason: "the clip changed during the check (new job, pinned, rated or collected)"
                    .into(),
            });
        }
        Err(e) => {
            let _ = tx.rollback().await;
            return Ok(ClipOutcome::Skipped {
                reason: format!("the database refused the eviction: {e}"),
            });
        }
    }
    if faults.is_some_and(|f| f.crash_after_commit.load(Ordering::SeqCst)) {
        anyhow::bail!("simulated crash after commit");
    }

    // Move all files out of the way (all or nothing), then delete.
    let staging = ctx.library.root().join(STAGING_DIR);
    std::fs::create_dir_all(&staging)?;
    let mut moved: Vec<(usize, PathBuf)> = Vec::new();
    let mut move_err: Option<String> = None;
    for (i, f) in files.iter().enumerate() {
        let dst = staging.join(f.id.to_string());
        let forced = faults
            .and_then(|x| x.fail_move_role.lock().unwrap().clone())
            .is_some_and(|r| r == f.role);
        let res = if forced {
            Err(std::io::Error::other("file in use (simulated)"))
        } else {
            std::fs::rename(&locals[i], &dst)
        };
        match res {
            Ok(()) => moved.push((i, dst)),
            Err(e) => {
                move_err = Some(format!("{}: {e}", f.path));
                break;
            }
        }
    }
    if let Some(err) = move_err {
        // Put everything back and undo the state; nothing was deleted.
        for (i, staged) in &moved {
            if let Err(e) = std::fs::rename(staged, &locals[*i]) {
                tracing::error!(path = %files[*i].path, error = %e, "could not move a file back from .evicting (recovered at next start)");
                continue;
            }
        }
        let back: Vec<i64> = files
            .iter()
            .enumerate()
            .filter(|(i, _)| locals[*i].is_file())
            .map(|(_, f)| f.id)
            .collect();
        sqlx::query(
            "UPDATE clip_files SET local_state = 'present'
             WHERE id IN (SELECT value FROM json_each(?1)) AND local_state = 'evicted'",
        )
        .bind(serde_json::to_string(&back)?)
        .execute(db.pool())
        .await?;
        return Ok(ClipOutcome::Skipped {
            reason: format!("could not move {err}; nothing deleted"),
        });
    }
    if faults.is_some_and(|f| f.crash_after_stage.load(Ordering::SeqCst)) {
        anyhow::bail!("simulated crash after moving to .evicting");
    }
    let mut bytes = 0u64;
    let now = now_ms();
    for (i, staged) in &moved {
        let f = &files[*i];
        if let Err(e) = std::fs::remove_file(staged) {
            // Still here: put it back and keep it present.
            tracing::warn!(path = %f.path, error = %e, "delete failed; keeping the file");
            if std::fs::rename(staged, &locals[*i]).is_ok() {
                sqlx::query("UPDATE clip_files SET local_state = 'present' WHERE id = ?1")
                    .bind(f.id)
                    .execute(db.pool())
                    .await?;
            }
            continue;
        }
        bytes += f.size as u64;
        sqlx::query(
            "INSERT INTO storage_log (at, action, clip_id, file_id, path, size, remote)
             VALUES (?1, 'evict', ?2, ?3, ?4, ?5, ?6)",
        )
        .bind(now)
        .bind(clip_id)
        .bind(f.id)
        .bind(&f.path)
        .bind(f.size)
        .bind(&remote_id)
        .execute(db.pool())
        .await?;
    }
    tracing::info!(clip_id, bytes, "evicted (verified in the backup just now)");
    ctx.emit(BackupEvent::ClipEvicted { clip_id, bytes });
    Ok(ClipOutcome::Evicted { bytes })
}

/// Evict clips, oldest first, until `target_free` bytes are free (by the probe at the
/// start plus what was freed). `keep_going` is asked before each clip: turning eviction
/// off stops the pass at once.
pub async fn run_pass(
    ctx: &Ctx<'_>,
    policy: &Policy,
    disk: &dyn DiskProbe,
    target_free: u64,
    keep_going: &(dyn Fn() -> bool + Send + Sync),
    faults: Option<&EvictFaults>,
) -> anyhow::Result<EvictReport> {
    let (free, _) = disk.space(ctx.library.root())?;
    let mut rep = EvictReport {
        free_before: free,
        target_free,
        ..Default::default()
    };
    if free >= target_free {
        return Ok(rep);
    }
    let (cands, _) = candidates(ctx.db, ctx.remote.id(), policy).await?;
    for c in cands {
        if free + rep.freed_bytes >= target_free {
            break;
        }
        if !keep_going() {
            rep.aborted = Some("eviction was turned off".into());
            break;
        }
        match evict_clip(ctx, policy, c.clip_id, faults).await {
            Ok(ClipOutcome::Evicted { bytes }) => {
                rep.freed_bytes += bytes;
                rep.evicted.push(c.clip_id);
            }
            Ok(ClipOutcome::Refused { reason, requeued }) => {
                rep.refused.push((c.clip_id, reason));
                rep.requeued.extend(requeued);
            }
            Ok(ClipOutcome::Skipped { reason }) => rep.skipped.push((c.clip_id, reason)),
            Err(e) => {
                rep.aborted = Some(format!("{e:#}"));
                break;
            }
        }
    }
    Ok(rep)
}

async fn alert(
    db: &Db,
    events: Option<&broadcast::Sender<BackupEvent>>,
    kind: &str,
    message: &str,
) -> anyhow::Result<()> {
    let existed: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM backup_alerts WHERE kind = ?1)")
            .bind(kind)
            .fetch_one(db.pool())
            .await?;
    state::set_alert(db, kind, message).await?;
    if !existed {
        tracing::warn!(kind, "storage alert: {message}");
        if let Some(tx) = events {
            let _ = tx.send(BackupEvent::Alert {
                kind: kind.to_owned(),
                message: message.to_owned(),
            });
        }
    }
    Ok(())
}

/// The periodic storage check: measure, plan, and keep `low_disk` and `unbacked_48h`
/// current. Deletes nothing (that is [`run_pass`], and only when eviction is on).
pub async fn check(
    db: &Db,
    library: &Library,
    remote: Option<&str>,
    cfg: &dailies_core::config::EvictionConfig,
    policy: &Policy,
    disk: &dyn DiskProbe,
    events: Option<&broadcast::Sender<BackupEvent>>,
) -> anyhow::Result<StoragePlan> {
    let p = plan(db, library, remote, cfg, policy, disk).await?;
    if p.below_threshold {
        let base = format!(
            "Low disk space: {} free on the library drive, below the {} threshold.",
            human_bytes(p.free_bytes),
            human_bytes(p.threshold_bytes)
        );
        let msg = if !cfg.enabled {
            if remote.is_none() {
                format!(
                    "{base} Connect a backup to be able to free space by removing originals that are safely in it."
                )
            } else if p.evictable_clips == 0 {
                format!(
                    "{base} No original can be removed yet (none is fully verified in the backup and unprotected)."
                )
            } else {
                format!(
                    "{base} Turning on \u{201c}Free up space automatically\u{201d} (Settings \u{2192} Storage) would free {} now ({} clip(s) whose originals are verified in the backup).",
                    human_bytes(p.would_free_bytes),
                    p.would_evict.len()
                )
            }
        } else if p.free_bytes + p.evictable_bytes < p.threshold_bytes {
            format!(
                "{base} Eviction is on but can free only {} (the rest isn't backed up yet, or is pinned, starred or in a collection).",
                human_bytes(p.evictable_bytes)
            )
        } else {
            String::new()
        };
        if msg.is_empty() {
            state::clear_alert(db, "low_disk").await?;
        } else {
            alert(db, events, "low_disk", &msg).await?;
        }
    } else {
        state::clear_alert(db, "low_disk").await?;
    }
    if let Some(remote) = remote {
        let (n, oldest): (i64, Option<i64>) = sqlx::query_as(&format!(
            "SELECT count(*), min(f.ingested_at) FROM clip_files f
             WHERE f.role IN {CARD_ROLES_SQL} AND f.local_state = 'present'
               AND f.ingested_at IS NOT NULL AND f.ingested_at < ?2
               AND NOT EXISTS (SELECT 1 FROM backups b WHERE b.file_id = f.id
                               AND b.remote = ?1 AND b.verified_at IS NOT NULL)"
        ))
        .bind(remote)
        .bind(now_ms() - UNBACKED_ALERT_MS)
        .fetch_one(db.pool())
        .await?;
        if n > 0 {
            let since = oldest
                .and_then(chrono::DateTime::from_timestamp_millis)
                .map(|t| {
                    t.with_timezone(&chrono::Local)
                        .format("%Y-%m-%d %H:%M")
                        .to_string()
                })
                .unwrap_or_default();
            alert(
                db,
                events,
                "unbacked_48h",
                &format!("{n} file(s) are still not backed up more than 48 hours after import (oldest from {since})."),
            )
            .await?;
        } else {
            state::clear_alert(db, "unbacked_48h").await?;
        }
    } else {
        state::clear_alert(db, "unbacked_48h").await?;
    }
    Ok(p)
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecoverReport {
    /// Files moved back from `.evicting/` and marked present.
    pub restored: Vec<String>,
    /// `evicted` rows whose file was found on disk: marked present.
    pub present_again: Vec<String>,
    /// Files left in `.evicting/` (no matching row or the destination is taken).
    pub left: Vec<String>,
}

/// Start-up recovery after a crash mid-eviction (or mid-rehydrate). Conservative: files
/// are put back and kept, never deleted.
pub async fn recover(db: &Db, library: &Library) -> anyhow::Result<RecoverReport> {
    let mut rep = RecoverReport::default();
    let staging = library.root().join(STAGING_DIR);
    if let Ok(entries) = std::fs::read_dir(&staging) {
        for e in entries.flatten() {
            let staged = e.path();
            let name = e.file_name().to_string_lossy().into_owned();
            let row: Option<(String, i64)> = match name.parse::<i64>() {
                Ok(id) => {
                    sqlx::query_as("SELECT path, size FROM clip_files WHERE id = ?1")
                        .bind(id)
                        .fetch_optional(db.pool())
                        .await?
                }
                Err(_) => None,
            };
            let Some((path, size)) = row else {
                tracing::warn!(file = %staged.display(), "unknown file in .evicting; left there");
                rep.left.push(name);
                continue;
            };
            let dest = library.join_relative(&path)?;
            let len = std::fs::metadata(&staged).map(|m| m.len()).unwrap_or(0);
            if dest.exists() || len as i64 != size {
                tracing::warn!(%path, "can't put back from .evicting; left there");
                rep.left.push(name);
                continue;
            }
            if let Some(d) = dest.parent() {
                std::fs::create_dir_all(d)?;
            }
            std::fs::rename(&staged, &dest)?;
            sqlx::query("UPDATE clip_files SET local_state = 'present' WHERE path = ?1")
                .bind(&path)
                .execute(db.pool())
                .await?;
            tracing::info!(%path, "interrupted eviction: file put back");
            rep.restored.push(path);
        }
    }
    let rows: Vec<(i64, String, i64)> = sqlx::query_as(&format!(
        "SELECT id, path, size FROM clip_files WHERE local_state = 'evicted' AND role IN {CARD_ROLES_SQL}"
    ))
    .fetch_all(db.pool())
    .await?;
    for (id, path, size) in rows {
        let Ok(p) = library.join_relative(&path) else {
            continue;
        };
        if std::fs::metadata(&p).is_ok_and(|m| m.is_file() && m.len() as i64 == size) {
            sqlx::query("UPDATE clip_files SET local_state = 'present' WHERE id = ?1")
                .bind(id)
                .execute(db.pool())
                .await?;
            rep.present_again.push(path);
        }
    }
    Ok(rep)
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RehydrateReport {
    pub clips: Vec<i64>,
    pub files_downloaded: usize,
    pub bytes_downloaded: u64,
    /// Clips that already had every file here.
    pub already_local: Vec<i64>,
    pub failures: Vec<String>,
}

/// "Download original" (P9-T5): bring every evicted card file of `clips` back, each one
/// downloaded to a `.part`, checked against the catalogue's xxh3 and size, given the
/// card's mtime and renamed into place, then marked present. AI reprocessing never calls
/// this (D17). `reserve_bytes` is kept free on the library drive.
pub async fn rehydrate(
    ctx: &Ctx<'_>,
    clips: &[i64],
    disk: &dyn DiskProbe,
    reserve_bytes: u64,
) -> anyhow::Result<RehydrateReport> {
    let mut rep = RehydrateReport::default();
    for &clip_id in clips {
        let rows = sqlx::query(&format!(
            "SELECT id, path, size, xxh3, md5, mtime FROM clip_files
             WHERE clip_id = ?1 AND role IN {CARD_ROLES_SQL} AND local_state = 'evicted'
             ORDER BY role != 'original', id"
        ))
        .bind(clip_id)
        .fetch_all(ctx.db.pool())
        .await?;
        if rows.is_empty() {
            rep.already_local.push(clip_id);
            continue;
        }
        let mut clip_bytes = 0u64;
        let mut ok = true;
        for r in rows {
            let id: i64 = r.get("id");
            let path: String = r.get("path");
            let size = r.get::<i64, _>("size") as u64;
            let md5: Option<String> = r.get("md5");
            let res: anyhow::Result<()> = async {
                let dest = ctx.library.join_relative(&path)?;
                // A file put back by hand (or by an interrupted rehydrate) that matches.
                if dest.is_file() {
                    let d = dest.clone();
                    let (h, n) =
                        tokio::task::spawn_blocking(move || dailies_ingest::copy::xxh3_file(&d))
                            .await??;
                    anyhow::ensure!(
                        n == size
                            && Some(h.as_str()) == r.get::<Option<String>, _>("xxh3").as_deref(),
                        "{} exists locally with other content; not overwritten",
                        dest.display()
                    );
                    return Ok(());
                }
                let (free, _) = disk.space(ctx.library.root())?;
                anyhow::ensure!(
                    free >= size.saturating_add(reserve_bytes),
                    "not enough space: {} needed (plus {} headroom), {} free",
                    human_bytes(size),
                    human_bytes(reserve_bytes),
                    human_bytes(free)
                );
                let observed = ctx
                    .remote
                    .stat(&path)
                    .await
                    .map_err(|e| anyhow::anyhow!("{}", e.message))?;
                let v = verify::judge(&path, md5.as_deref(), size, observed.as_ref());
                anyhow::ensure!(v.is_verified(), "the backup copy is not intact: {v:?}");
                let p2 = path.clone();
                let progress = move |p: crate::rclone::Progress| {
                    ctx.emit(BackupEvent::RehydrateProgress {
                        clip_id,
                        file_id: id,
                        path: p2.clone(),
                        bytes: p.bytes,
                        total: if p.total_bytes > 0 {
                            p.total_bytes
                        } else {
                            size
                        },
                    });
                };
                crate::restore::download_verified(
                    ctx.library,
                    ctx.remote,
                    &path,
                    size,
                    r.get("xxh3"),
                    r.get("mtime"),
                    &progress,
                )
                .await
            }
            .await;
            match res {
                Ok(()) => {
                    sqlx::query(
                        "UPDATE clip_files SET local_state = 'present' WHERE id = ?1 AND local_state = 'evicted'",
                    )
                    .bind(id)
                    .execute(ctx.db.pool())
                    .await?;
                    sqlx::query(
                        "INSERT INTO storage_log (at, action, clip_id, file_id, path, size, remote)
                         VALUES (?1, 'rehydrate', ?2, ?3, ?4, ?5, ?6)",
                    )
                    .bind(now_ms())
                    .bind(clip_id)
                    .bind(id)
                    .bind(&path)
                    .bind(size as i64)
                    .bind(ctx.remote.id())
                    .execute(ctx.db.pool())
                    .await?;
                    rep.files_downloaded += 1;
                    rep.bytes_downloaded += size;
                    clip_bytes += size;
                }
                Err(e) => {
                    ok = false;
                    let msg = format!("{path}: {e:#}");
                    ctx.emit(BackupEvent::RehydrateFailed {
                        clip_id,
                        error: msg.clone(),
                    });
                    rep.failures.push(msg);
                }
            }
        }
        if ok {
            rep.clips.push(clip_id);
            ctx.emit(BackupEvent::ClipRehydrated {
                clip_id,
                bytes: clip_bytes,
            });
        }
    }
    Ok(rep)
}

/// "Keep original on this computer" (`clips.pinned`): a pinned clip is never evicted.
pub async fn set_pinned(db: &Db, clips: &[i64], pinned: bool) -> anyhow::Result<u64> {
    Ok(
        sqlx::query("UPDATE clips SET pinned = ?2 WHERE id IN (SELECT value FROM json_each(?1))")
            .bind(serde_json::to_string(clips)?)
            .bind(pinned as i64)
            .execute(db.pool())
            .await?
            .rows_affected(),
    )
}

/// Recent storage actions (newest first), for the dashboard.
#[derive(Debug, Clone, Serialize, PartialEq, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct LogRow {
    pub at: i64,
    pub action: String,
    pub clip_id: Option<i64>,
    pub path: String,
    pub size: i64,
}

pub async fn recent_log(db: &Db, limit: i64) -> anyhow::Result<Vec<LogRow>> {
    Ok(sqlx::query_as(
        "SELECT at, action, clip_id, path, size FROM storage_log ORDER BY id DESC LIMIT ?1",
    )
    .bind(limit)
    .fetch_all(db.pool())
    .await?)
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TickReport {
    pub plan: StoragePlan,
    /// Only when eviction is on, a backup is connected and space is below the threshold.
    pub pass: Option<EvictReport>,
}

/// What the service runs after every backup cycle (and on its timer even without a
/// backup): [`check`], then, **only if eviction is enabled** and space is low, a
/// [`run_pass`] back up to the threshold. `ctx` is `None` when no backup is connected.
#[allow(clippy::too_many_arguments)]
pub async fn tick(
    db: &Db,
    library: &Library,
    ctx: Option<&Ctx<'_>>,
    cfg: &dailies_core::config::EvictionConfig,
    policy: &Policy,
    disk: &dyn DiskProbe,
    events: Option<&broadcast::Sender<BackupEvent>>,
    keep_going: &(dyn Fn() -> bool + Send + Sync),
) -> anyhow::Result<TickReport> {
    let remote = ctx.map(|c| c.remote.id());
    let plan = check(db, library, remote, cfg, policy, disk, events).await?;
    let mut rep = TickReport { plan, pass: None };
    if !cfg.enabled || !rep.plan.below_threshold {
        return Ok(rep);
    }
    let Some(ctx) = ctx else {
        return Ok(rep);
    };
    let pass = run_pass(
        ctx,
        policy,
        disk,
        rep.plan.threshold_bytes,
        keep_going,
        None,
    )
    .await?;
    if !pass.evicted.is_empty() {
        rep.plan = check(db, library, remote, cfg, policy, disk, events).await?;
    }
    rep.pass = Some(pass);
    Ok(rep)
}
