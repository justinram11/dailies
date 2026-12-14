//! The ingest run (P2-T2..T5): scan → cheap skip → space check → verified copy →
//! metadata → time/colour rules → catalogue → reconcile.
//!
//! Safety properties:
//! - The source is only opened read-only and nothing on it is ever written or deleted.
//! - Every file is copied to `tmp/ingest/<run>/<name>.part`, verified, and renamed into
//!   `originals/YYYY/YYYY-MM-DD/`; a destination is never overwritten.
//! - Files land on disk before their DB rows. If a run dies in between, the next run finds
//!   the destination, re-hashes it and adopts it when it matches. Nothing is copied twice
//!   and nothing is catalogued without a verified file.
//! - A card file whose `(name, size, mtime)` already has a `clip_files` row is skipped
//!   without being read (unless `verify_full`).

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use chrono::{DateTime, NaiveDate, Utc};
use dailies_core::db::now_ms;
use dailies_core::sidecar::exiftool::ExifTool;
use dailies_core::{ClipId, Db, Library};
use serde::Serialize;
use sqlx::Row;
use tokio::sync::broadcast;

use crate::color::{self, ColorDecision, Profile};
use crate::copy::{self, CopyError, Faults, Hashes};
use crate::djmd;
use crate::meta::{self, ClipMeta};
use crate::source::{CardFile, ClipGroup, FileRole, SourceProfile, parse_dji_name};
use crate::timing::{self, ClipTime, Zone};
use crate::volume::VolumeInfo;

/// External tools the ingest needs.
#[derive(Clone)]
pub struct Tools {
    pub exiftool: Arc<ExifTool>,
    pub ffprobe: PathBuf,
    /// Only needed for the colour heuristic (files without the DJI tag).
    pub ffmpeg: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct IngestSettings {
    /// Import / display zone (config `timezone`).
    pub zone: Zone,
    /// Free space to keep on the library volume after the copy.
    pub reserve_bytes: u64,
    /// Hash every card file even when the cheap skip matches ("verify card fully").
    pub verify_full: bool,
    /// Retries for a copy whose verification fails.
    pub copy_attempts: u32,
    /// "Import anyway" (D78): clips the user deleted come back (from Recently deleted, or
    /// with their files copied from the card again) instead of being skipped.
    pub include_deleted: bool,
}

impl Default for IngestSettings {
    fn default() -> Self {
        Self {
            zone: Zone::Local,
            reserve_bytes: 1_000_000_000,
            verify_full: false,
            copy_attempts: 3,
            include_deleted: false,
        }
    }
}

/// Progress and results, broadcast to the UI (Tauri events) and notifications.
// `Finished` carries the whole summary; a handful of these per import, so not boxed.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum IngestEvent {
    #[serde(rename_all = "camelCase")]
    Requested {
        root: String,
        label: Option<String>,
        profile: String,
    },
    #[serde(rename_all = "camelCase")]
    Started {
        ingest_id: i64,
        root: String,
        clips_total: usize,
        files_total: usize,
        bytes_to_copy: u64,
    },
    #[serde(rename_all = "camelCase")]
    Progress {
        ingest_id: i64,
        files_done: usize,
        files_total: usize,
        /// Recordings copied and verified so far, of the `clips_total` that need copying.
        clips_done: usize,
        clips_total: usize,
        bytes_done: u64,
        bytes_to_copy: u64,
        current: String,
        /// `copying` (bytes flowing) or `verifying` (re-reading the copy of `current`).
        phase: String,
        /// Since the copy started (`Started`): with `bytes_done`, the speed and time left.
        elapsed_ms: u64,
    },
    /// Not enough space: nothing was copied, the card is untouched.
    #[serde(rename_all = "camelCase")]
    PausedForSpace {
        ingest_id: i64,
        needed_bytes: u64,
        free_bytes: u64,
        message: String,
    },
    #[serde(rename_all = "camelCase")]
    Finished {
        ingest_id: i64,
        summary: IngestSummary,
    },
    #[serde(rename_all = "camelCase")]
    Failed { ingest_id: i64, error: String },
    /// After [`IngestEvent::Finished`]: the new clips' jobs still to run (sent when the
    /// count changes, until [`IngestEvent::Ready`]).
    #[serde(rename_all = "camelCase")]
    Processing {
        ingest_id: i64,
        clips: usize,
        jobs_pending: i64,
        jobs_failed: i64,
    },
    /// Every stage that exists in this build has run for the clips of an ingest.
    #[serde(rename_all = "camelCase")]
    Ready {
        ingest_id: i64,
        clips: usize,
        days: Vec<String>,
        failed_jobs: i64,
    },
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct IngestSummary {
    pub ingest_id: i64,
    pub card_id: i64,
    pub source_name: String,
    pub root: String,
    pub state: String,
    pub clips_new: usize,
    pub clips_existing: usize,
    pub new_clip_ids: Vec<ClipId>,
    /// Real-world seconds of the new clips (slow motion counted at capture length).
    pub new_duration_s: f64,
    pub files_copied: usize,
    pub files_adopted: usize,
    pub files_skipped: usize,
    pub files_dup: usize,
    pub files_unclassified: usize,
    pub files_ignored: usize,
    pub bytes_copied: u64,
    pub copy_retries: u32,
    pub elapsed_s: f64,
    pub days: Vec<String>,
    pub warnings: Vec<String>,
    /// Clips on the card that the user deleted from the library (D78): not imported again.
    pub clips_deleted_skipped: usize,
    pub deleted_skipped_ids: Vec<ClipId>,
    /// Deleted clips brought back by "import anyway" (`include_deleted`).
    pub clips_undeleted: usize,
}

#[derive(Debug, thiserror::Error)]
pub enum IngestError {
    #[error("the source went away or can't be read: {0}")]
    SourceLost(String),
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

pub struct Ingestor {
    pub db: Db,
    pub library: Library,
    pub tools: Tools,
    pub settings: IngestSettings,
    pub faults: Arc<Faults>,
    pub events: broadcast::Sender<IngestEvent>,
}

/// Per-run constants.
struct RunCtx {
    card_id: i64,
    ingest_id: i64,
    zone: Zone,
    profile_id: &'static str,
}

/// A card file plus what the catalogue already knows about it.
struct Planned<'a> {
    role: FileRole,
    file: &'a CardFile,
    /// `clip_files` row matching (name, size, mtime): skip without reading.
    known: Option<(i64, Option<ClipId>)>,
}

struct Copied {
    role: FileRole,
    file: CardFile,
    rel_path: String,
    hashes: Hashes,
}

/// Library-relative `/` path of an absolute path under the library root.
fn rel_of(library: &Library, abs: &Path) -> String {
    abs.strip_prefix(library.root())
        .unwrap_or(abs)
        .components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// `NAME.EXT` → `NAME~2.EXT`.
fn alt_name(name: &str, n: u32) -> String {
    match name.rsplit_once('.') {
        Some((s, e)) => format!("{s}~{n}.{e}"),
        None => format!("{name}~{n}"),
    }
}

impl Ingestor {
    fn emit(&self, ev: IngestEvent) {
        let _ = self.events.send(ev);
    }

    /// Insert or find the card for this volume.
    async fn card_id(&self, v: &VolumeInfo) -> anyhow::Result<i64> {
        let id: Option<i64> = sqlx::query_scalar(
            "SELECT id FROM cards WHERE serial IS ?1 AND volume_label IS ?2 ORDER BY id LIMIT 1",
        )
        .bind(&v.serial)
        .bind(&v.label)
        .fetch_optional(self.db.pool())
        .await?;
        if let Some(id) = id {
            return Ok(id);
        }
        Ok(sqlx::query_scalar(
            "INSERT INTO cards (volume_label, serial, first_seen) VALUES (?1, ?2, ?3) RETURNING id",
        )
        .bind(&v.label)
        .bind(&v.serial)
        .bind(now_ms())
        .fetch_one(self.db.pool())
        .await?)
    }

    /// The card's display zone (override) or the import zone.
    async fn zone_for(&self, card_id: i64) -> Zone {
        // Decode as `Option<String>`: SQLite NULL read as a plain `String` comes back as ""
        // (sqlx), which `Zone::parse` takes for "auto" and the import zone was ignored.
        let o: Option<String> =
            sqlx::query_scalar::<_, Option<String>>("SELECT tz_override FROM cards WHERE id = ?1")
                .bind(card_id)
                .fetch_optional(self.db.pool())
                .await
                .ok()
                .flatten()
                .flatten();
        o.filter(|s| !s.trim().is_empty())
            .and_then(|s| Zone::parse(&s).ok())
            .unwrap_or_else(|| self.settings.zone.clone())
    }

    async fn known(&self, f: &CardFile) -> anyhow::Result<Option<(i64, Option<ClipId>)>> {
        if self.settings.verify_full {
            return Ok(None);
        }
        let r = sqlx::query(
            "SELECT id, clip_id FROM clip_files WHERE name = ?1 AND size = ?2 AND mtime = ?3
             AND role NOT IN ('proxy', 'audio') ORDER BY id LIMIT 1",
        )
        .bind(&f.name)
        .bind(f.size as i64)
        .bind(f.mtime_ms)
        .fetch_optional(self.db.pool())
        .await?;
        Ok(r.map(|r| (r.get("id"), r.get("clip_id"))))
    }

    async fn by_hash(&self, h: &Hashes) -> anyhow::Result<Option<(i64, Option<ClipId>)>> {
        let r = sqlx::query(
            "SELECT id, clip_id FROM clip_files WHERE xxh3 = ?1 AND size = ?2 ORDER BY id LIMIT 1",
        )
        .bind(&h.xxh3)
        .bind(h.size as i64)
        .fetch_optional(self.db.pool())
        .await?;
        Ok(r.map(|r| (r.get("id"), r.get("clip_id"))))
    }

    /// Ingest everything `profile` finds on `volume`.
    pub async fn ingest(
        &self,
        volume: &VolumeInfo,
        profile: &dyn SourceProfile,
        on_clip: &(dyn Fn(ClipId) + Send + Sync),
    ) -> Result<IngestSummary, IngestError> {
        let t0 = Instant::now();
        let root = volume.root.clone();
        let scan = {
            let r = root.clone();
            let p = profile.id();
            tokio::task::spawn_blocking(move || {
                crate::source::profile_by_id(p)
                    .expect("known profile")
                    .scan(&r)
            })
            .await
            .map_err(|e| anyhow::anyhow!("scan task: {e}"))?
            .map_err(|e| IngestError::SourceLost(format!("{}: {e}", root.display())))?
        };
        let card_id = self.card_id(volume).await?;
        let zone = self.zone_for(card_id).await;
        let ingest_id: i64 = sqlx::query_scalar(
            "INSERT INTO ingests (card_id, source_root, started_at) VALUES (?1, ?2, ?3) RETURNING id",
        )
        .bind(card_id)
        .bind(root.to_string_lossy())
        .bind(now_ms())
        .fetch_one(self.db.pool())
        .await
        .map_err(anyhow::Error::from)?;

        let mut summary = IngestSummary {
            ingest_id,
            card_id,
            source_name: profile.display_name().to_owned(),
            root: root.to_string_lossy().into_owned(),
            files_ignored: scan.ignored.len(),
            ..Default::default()
        };
        for (path, why) in &scan.ignored {
            tracing::debug!(path, why, "not imported");
        }

        let cx = RunCtx {
            card_id,
            ingest_id,
            zone,
            profile_id: profile.id(),
        };
        let r = self.run(&scan, &cx, &mut summary, on_clip).await;
        summary.elapsed_s = t0.elapsed().as_secs_f64();
        let (state, msg) = match &r {
            Ok(state) => (state.clone(), None),
            Err(IngestError::SourceLost(m)) => ("interrupted".to_owned(), Some(m.clone())),
            Err(e) => ("failed".to_owned(), Some(format!("{e:#}"))),
        };
        summary.state = state.clone();
        let _ = sqlx::query(
            "UPDATE ingests SET state = ?1, finished_at = ?2, files_total = ?3, bytes_total = ?4,
                files_copied = ?5, files_skipped = ?6, files_dup = ?7, clips_new = ?8, message = ?9
             WHERE id = ?10",
        )
        .bind(&state)
        .bind(now_ms())
        .bind(scan.total_files() as i64)
        .bind(scan.total_bytes() as i64)
        .bind((summary.files_copied + summary.files_adopted) as i64)
        .bind(summary.files_skipped as i64)
        .bind(summary.files_dup as i64)
        .bind(summary.clips_new as i64)
        .bind(
            msg.clone()
                .or_else(|| (!summary.warnings.is_empty()).then(|| summary.warnings.join("; "))),
        )
        .bind(ingest_id)
        .execute(self.db.pool())
        .await;
        let _ = std::fs::remove_dir_all(self.run_tmp(ingest_id));
        match r {
            Ok(_) => {
                if summary.state == "done" {
                    self.emit(IngestEvent::Finished {
                        ingest_id,
                        summary: summary.clone(),
                    });
                }
                Ok(summary)
            }
            Err(e) => {
                self.emit(IngestEvent::Failed {
                    ingest_id,
                    error: format!("{e:#}"),
                });
                Err(e)
            }
        }
    }

    fn run_tmp(&self, ingest_id: i64) -> PathBuf {
        self.library
            .tmp_dir()
            .join("ingest")
            .join(ingest_id.to_string())
    }

    async fn run(
        &self,
        scan: &crate::source::CardScan,
        cx: &RunCtx,
        summary: &mut IngestSummary,
        on_clip: &(dyn Fn(ClipId) + Send + Sync),
    ) -> Result<String, IngestError> {
        let ingest_id = cx.ingest_id;
        // Plan: cheap skip first, without reading anything.
        let mut plans: Vec<Vec<Planned<'_>>> = Vec::new();
        for g in &scan.clips {
            let mut v = Vec::new();
            for (role, f) in g.files() {
                v.push(Planned {
                    role,
                    file: f,
                    known: self.known(f).await?,
                });
            }
            plans.push(v);
        }
        let mut loose = Vec::new();
        for (role, f) in &scan.unclassified {
            loose.push(Planned {
                role: *role,
                file: f,
                known: self.known(f).await?,
            });
        }
        let to_copy: u64 = plans
            .iter()
            .flatten()
            .chain(loose.iter())
            .filter(|p| p.known.is_none())
            .map(|p| p.file.size)
            .sum();
        let files_total = scan.total_files();
        self.emit(IngestEvent::Started {
            ingest_id,
            root: summary.root.clone(),
            clips_total: scan.clips.len(),
            files_total,
            bytes_to_copy: to_copy,
        });

        // Pre-flight space check: never start a copy that can't finish.
        if to_copy > 0 {
            let (free, _total) = copy::disk_space(self.library.root())
                .map_err(|e| anyhow::anyhow!("free space of the library volume: {e}"))?;
            let needed = to_copy + self.settings.reserve_bytes;
            if free < needed {
                let message = format!(
                    "Not enough space: this import needs {} (plus {} headroom), {} is free on the library drive. Nothing was copied; the card is untouched.",
                    human_bytes(to_copy),
                    human_bytes(self.settings.reserve_bytes),
                    human_bytes(free)
                );
                summary.warnings.push(message.clone());
                self.emit(IngestEvent::PausedForSpace {
                    ingest_id,
                    needed_bytes: needed,
                    free_bytes: free,
                    message,
                });
                return Ok("paused_space".into());
            }
        }

        let mut progress = Progress {
            ingest_id,
            files_total,
            // The recordings that need copying ("12 of 30 clips"); known ones are instant.
            clips_total: plans.iter().filter(|v| v[0].known.is_none()).count(),
            clips_done: 0,
            bytes_to_copy: to_copy,
            files_done: 0,
            bytes_done: 0,
            phase: "copying",
            started: Instant::now(),
            last_emit: Instant::now(),
        };
        let mut days: BTreeSet<String> = BTreeSet::new();
        for (g, plan) in scan.clips.iter().zip(&plans) {
            let n = self
                .ingest_group(g, plan, cx, summary, &mut progress)
                .await?;
            if plan[0].known.is_none() {
                progress.clip_done(self, &g.original.name);
            }
            if let Some((clip, date, new)) = n {
                days.insert(date.to_string());
                if new {
                    on_clip(clip);
                }
            }
        }
        for p in &loose {
            self.ingest_loose(p, cx, summary, &mut progress).await?;
        }
        self.flag_mixed_sync(cx.card_id).await?;
        summary.days = days.into_iter().collect();
        Ok("done".into())
    }

    /// One recording. Returns `(clip id, day, newly created)`.
    async fn ingest_group(
        &self,
        g: &ClipGroup,
        plan: &[Planned<'_>],
        cx: &RunCtx,
        summary: &mut IngestSummary,
        progress: &mut Progress,
    ) -> Result<Option<(ClipId, NaiveDate, bool)>, IngestError> {
        debug_assert_eq!(plan[0].file, &g.original);
        let (card_id, ingest_id, zone) = (cx.card_id, cx.ingest_id, &cx.zone);
        let orig = &plan[0];
        // Already catalogued: only sidecars that appeared since need copying.
        if let Some((_, Some(clip_id))) = orig.known {
            if let Some(st) = self.deleted_state(clip_id).await? {
                return self
                    .deleted_again(clip_id, &st, plan, None, cx, summary, progress)
                    .await;
            }
            summary.files_skipped += 1;
            progress.file_done(self, &orig.file.name, 0);
            let (date, dir) = self.clip_dir(clip_id).await?;
            for p in &plan[1..] {
                if p.known.is_some() {
                    summary.files_skipped += 1;
                    progress.file_done(self, &p.file.name, 0);
                    continue;
                }
                if let Some(c) = self
                    .copy_file(p.role, p.file, &dir, ingest_id, summary, progress)
                    .await?
                {
                    self.insert_files(Some(clip_id), card_id, &[c]).await?;
                }
            }
            summary.clips_existing += 1;
            return Ok(Some((clip_id, date, false)));
        }

        // Copy the original into the run's tmp dir; metadata decides the day folder.
        let part = self
            .run_tmp(ingest_id)
            .join(format!("{}.part", orig.file.name));
        let hashes = self
            .copy_verified(orig.file, &part, summary, progress)
            .await?;
        if let Some((_, clip)) = self.by_hash(&hashes).await? {
            if let Some(clip_id) = clip
                && let Some(st) = self.deleted_state(clip_id).await?
            {
                let r = self
                    .deleted_again(
                        clip_id,
                        &st,
                        plan,
                        Some((&part, &hashes)),
                        cx,
                        summary,
                        progress,
                    )
                    .await;
                let _ = std::fs::remove_file(&part);
                return r;
            }
            // Same bytes already in the library (renamed file, overlapping import).
            let _ = std::fs::remove_file(&part);
            summary.files_dup += 1;
            progress.file_done(self, &orig.file.name, 0);
            tracing::info!(file = %orig.file.rel, "duplicate of a catalogued file; not copied again");
            if let Some(clip_id) = clip {
                summary.clips_existing += 1;
                let (date, dir) = self.clip_dir(clip_id).await?;
                for p in &plan[1..] {
                    if p.known.is_some() {
                        summary.files_skipped += 1;
                        continue;
                    }
                    if let Some(c) = self
                        .copy_file(p.role, p.file, &dir, ingest_id, summary, progress)
                        .await?
                    {
                        self.insert_files(Some(clip_id), card_id, &[c]).await?;
                    }
                }
                return Ok(Some((clip_id, date, false)));
            }
            return Ok(None);
        }

        let mut warnings = Vec::new();
        let probe = meta::probe(&self.tools.exiftool, &self.tools.ffprobe, &part).await;
        let (exif, ff) = match probe {
            Ok(v) => v,
            Err(e) => {
                warnings.push(format!("{}: metadata unreadable: {e:#}", orig.file.name));
                (serde_json::Value::Null, serde_json::Value::Null)
            }
        };
        let mut m = meta::map(&exif, &ff);
        // Phone videos (P11-T6): make/model/GPS/orientation, and the same recording
        // exported twice (re-muxed, so different bytes) is not imported again.
        let phone = (cx.profile_id == crate::phone::PHONE).then(|| crate::phone::facts(&exif));
        if let Some(f) = &phone {
            crate::phone::enrich(&mut m, f);
            let twin = match self.phone_twin(&m).await? {
                // A deleted twin: skipped (reported), restored from Recently deleted, or
                // (footage deleted, and these are other bytes) imported as a new clip.
                Some(t) => match self.deleted_state(t).await? {
                    Some(st) if !self.settings.include_deleted || st == "trash" => {
                        let _ = std::fs::remove_file(&part);
                        return self
                            .deleted_again(t, &st, plan, None, cx, summary, progress)
                            .await;
                    }
                    Some(_) => None,
                    None => Some(t),
                },
                None => None,
            };
            if let Some(twin) = twin {
                let _ = std::fs::remove_file(&part);
                summary.files_dup += 1;
                summary.clips_existing += 1;
                progress.file_done(self, &orig.file.name, 0);
                tracing::info!(file = %orig.file.rel, clip = twin, "same phone recording already in the library; not imported again");
                let (date, _) = self.clip_dir(twin).await?;
                return Ok(Some((twin, date, false)));
            }
        }
        let ftime =
            parse_dji_name(&orig.file.name).and_then(|d| timing::parse_filename_time(&d.timestamp));
        let creation = m.creation_time.or_else(|| {
            DateTime::from_timestamp_millis(orig.file.mtime_ms) // last resort
        });
        let time = timing::resolve(ftime, creation, zone).expect("a creation time exists");
        let date = time.local_date;
        let dir = self.library.originals_dir(date);
        let (orig_rel, adopted) = self.place(&part, &orig.file.name, &dir, &hashes).await?;
        if adopted {
            summary.files_adopted += 1;
        } else {
            summary.files_copied += 1;
            summary.bytes_copied += hashes.size;
        }
        progress.file_done(self, &orig.file.name, 0);
        let mut files = vec![Copied {
            role: FileRole::Original,
            file: orig.file.clone(),
            rel_path: orig_rel.clone(),
            hashes,
        }];
        // Sidecars catalogued earlier as loose files (an orphan LRF whose MP4 turned up
        // later) are attached to the new clip instead of copied again.
        let mut claim = Vec::new();
        for p in &plan[1..] {
            match p.known {
                Some((fid, None)) => {
                    claim.push((fid, p.role));
                    summary.files_skipped += 1;
                    continue;
                }
                Some(_) => {
                    summary.files_skipped += 1;
                    continue;
                }
                None => {}
            }
            if let Some(c) = self
                .copy_file(p.role, p.file, &dir, ingest_id, summary, progress)
                .await?
            {
                files.push(c);
            }
        }

        // Capture rate, slow motion, ISO/shutter from the local copy.
        let orig_abs = self
            .library
            .join_relative(&orig_rel)
            .map_err(anyhow::Error::from)?;
        let first = {
            let p = orig_abs.clone();
            tokio::task::spawn_blocking(move || djmd::first_sample(&p))
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?
                .unwrap_or_else(|e| {
                    tracing::debug!(error = %e, "no djmd sample");
                    None
                })
        };
        let mut aac_ff = None;
        if let Some(aac) = files.iter().find(|c| c.role == FileRole::Aac) {
            let p = self
                .library
                .join_relative(&aac.rel_path)
                .map_err(anyhow::Error::from)?;
            match meta::ffprobe_json(&self.tools.ffprobe, &p).await {
                Ok(v) => aac_ff = Some(v),
                Err(e) => warnings.push(format!("{}: {e:#}", aac.file.name)),
            }
        }
        let aac_dur = aac_ff.as_ref().and_then(meta::audio_duration);
        meta::apply_capture(&mut m, first.as_ref(), aac_dur);

        let color = if phone.is_some() {
            crate::phone::color(m.color_transfer.as_deref())
        } else {
            match color::from_metadata(m.color_gamma.as_deref(), m.color_transfer.as_deref()) {
                Some(c) => c,
                None => self.color_heuristic(&orig_abs, &m).await,
            }
        };
        if color.is_flagged() {
            warnings.push(format!(
                "{}: unknown colour tag {:?}",
                orig.file.name,
                color.raw.as_deref().unwrap_or("")
            ));
        }

        let mut raw = serde_json::json!({
            "exiftool": exif,
            "ffprobe": ff,
            "aac_ffprobe": aac_ff,
            "djmd_first": first,
            "time": time,
        });
        if let Some(f) = &phone {
            raw["phone"] = serde_json::json!(f);
        }
        let clip_id = self
            .insert_clip(cx, &orig.file.name, &m, &time, &color, &files, &raw)
            .await?;
        for (fid, role) in claim {
            sqlx::query("UPDATE clip_files SET clip_id = ?1, role = ?2 WHERE id = ?3")
                .bind(clip_id)
                .bind(role.as_str())
                .bind(fid)
                .execute(self.db.pool())
                .await
                .map_err(anyhow::Error::from)?;
        }
        summary.clips_new += 1;
        summary.new_clip_ids.push(clip_id);
        summary.new_duration_s +=
            m.duration_s.unwrap_or(0.0) / m.slowmo_factor.unwrap_or(1.0).max(1.0);
        summary.warnings.extend(warnings);
        Ok(Some((clip_id, date, true)))
    }

    /// `clips.deleted_state` (`trash` / `purged`), `None` while the clip is in the library.
    async fn deleted_state(&self, clip: ClipId) -> anyhow::Result<Option<String>> {
        Ok(
            sqlx::query_scalar::<_, Option<String>>(
                "SELECT deleted_state FROM clips WHERE id = ?1",
            )
            .bind(clip)
            .fetch_optional(self.db.pool())
            .await?
            .flatten(),
        )
    }

    /// A clip the user deleted turned up on the card again (D78). Normally it is skipped
    /// and reported (`clips_deleted_skipped`). With `include_deleted` ("import anyway") a
    /// clip in Recently deleted comes back as it was, and a clip whose footage was deleted
    /// gets its catalogued files copied from the card again, each verified against the
    /// xxh3 recorded at the first import, before it comes back. `orig_part`: the original
    /// already copied to a verified `.part` (the by-hash path).
    #[allow(clippy::too_many_arguments)]
    async fn deleted_again(
        &self,
        clip_id: ClipId,
        state: &str,
        plan: &[Planned<'_>],
        orig_part: Option<(&Path, &Hashes)>,
        cx: &RunCtx,
        summary: &mut IngestSummary,
        progress: &mut Progress,
    ) -> Result<Option<(ClipId, NaiveDate, bool)>, IngestError> {
        if !self.settings.include_deleted {
            for p in plan {
                progress.file_done(self, &p.file.name, 0);
            }
            summary.clips_deleted_skipped += 1;
            summary.deleted_skipped_ids.push(clip_id);
            tracing::info!(clip = clip_id, file = %plan[0].file.rel, "deleted from the library earlier; not imported again");
            return Ok(None);
        }
        if state == "trash" {
            sqlx::query(
                "UPDATE clips SET deleted_at = NULL, deleted_state = NULL WHERE id = ?1 AND deleted_state = 'trash'",
            )
            .bind(clip_id)
            .execute(self.db.pool())
            .await
            .map_err(anyhow::Error::from)?;
            let (date, dir) = self.clip_dir(clip_id).await?;
            progress.file_done(self, &plan[0].file.name, 0);
            for p in &plan[1..] {
                if p.known.is_some() {
                    summary.files_skipped += 1;
                    progress.file_done(self, &p.file.name, 0);
                    continue;
                }
                if let Some(c) = self
                    .copy_file(p.role, p.file, &dir, cx.ingest_id, summary, progress)
                    .await?
                {
                    self.insert_files(Some(clip_id), cx.card_id, &[c]).await?;
                }
            }
            summary.clips_undeleted += 1;
            return Ok(Some((clip_id, date, true)));
        }
        // Footage deleted: put each catalogued card file back from the card.
        let (date, dir) = self.clip_dir(clip_id).await?;
        for (i, p) in plan.iter().enumerate() {
            let row: Option<(i64, String, Option<String>, i64, String)> = if i == 0 {
                sqlx::query_as(
                    "SELECT id, path, xxh3, size, local_state FROM clip_files
                     WHERE clip_id = ?1 AND role = 'original' LIMIT 1",
                )
                .bind(clip_id)
                .fetch_optional(self.db.pool())
                .await
                .map_err(anyhow::Error::from)?
            } else {
                sqlx::query_as(
                    "SELECT id, path, xxh3, size, local_state FROM clip_files
                     WHERE clip_id = ?1 AND name = ?2 AND size = ?3 AND role NOT IN ('proxy', 'audio')
                     LIMIT 1",
                )
                .bind(clip_id)
                .bind(&p.file.name)
                .bind(p.file.size as i64)
                .fetch_optional(self.db.pool())
                .await
                .map_err(anyhow::Error::from)?
            };
            let Some((fid, path, xxh3, size, local)) = row else {
                // A sidecar that wasn't catalogued before: an ordinary copy.
                if let Some(c) = self
                    .copy_file(p.role, p.file, &dir, cx.ingest_id, summary, progress)
                    .await?
                {
                    self.insert_files(Some(clip_id), cx.card_id, &[c]).await?;
                }
                continue;
            };
            if local == "present" {
                summary.files_skipped += 1;
                progress.file_done(self, &p.file.name, 0);
                continue;
            }
            let own_part;
            let (part, hashes): (&Path, Hashes) = match orig_part {
                Some((pp, h)) if i == 0 => (pp, h.clone()),
                _ => {
                    own_part = self
                        .run_tmp(cx.ingest_id)
                        .join(format!("{}.restore.part", p.file.name));
                    let h = self
                        .copy_verified(p.file, &own_part, summary, progress)
                        .await?;
                    (own_part.as_path(), h)
                }
            };
            if xxh3.as_deref() != Some(hashes.xxh3.as_str()) || hashes.size as i64 != size {
                let _ = std::fs::remove_file(part);
                summary.warnings.push(format!(
                    "{}: the card's file is not the one deleted earlier; not restored",
                    p.file.name
                ));
                progress.file_done(self, &p.file.name, 0);
                continue;
            }
            let dest = self
                .library
                .join_relative(&path)
                .map_err(anyhow::Error::from)?;
            if dest.exists() {
                let _ = std::fs::remove_file(part);
            } else {
                if let Some(d) = dest.parent() {
                    std::fs::create_dir_all(d).map_err(anyhow::Error::from)?;
                }
                copy::commit(part, &dest).map_err(anyhow::Error::from)?;
                summary.files_copied += 1;
                summary.bytes_copied += hashes.size;
            }
            sqlx::query("UPDATE clip_files SET local_state = 'present' WHERE id = ?1")
                .bind(fid)
                .execute(self.db.pool())
                .await
                .map_err(anyhow::Error::from)?;
            sqlx::query(
                "INSERT INTO storage_log (at, action, clip_id, file_id, path, size, detail)
                 VALUES (?1, 'restore', ?2, ?3, ?4, ?5, 'copied from the card again (import anyway)')",
            )
            .bind(now_ms())
            .bind(clip_id)
            .bind(fid)
            .bind(&path)
            .bind(size)
            .execute(self.db.pool())
            .await
            .map_err(anyhow::Error::from)?;
            progress.file_done(self, &p.file.name, 0);
        }
        let back = sqlx::query(
            "UPDATE clips SET deleted_at = NULL, deleted_state = NULL WHERE id = ?1
               AND EXISTS (SELECT 1 FROM clip_files f WHERE f.clip_id = ?1 AND f.role = 'original'
                           AND f.local_state = 'present')",
        )
        .bind(clip_id)
        .execute(self.db.pool())
        .await
        .map_err(anyhow::Error::from)?
        .rows_affected();
        if back == 0 {
            summary.clips_deleted_skipped += 1;
            summary.deleted_skipped_ids.push(clip_id);
            return Ok(None);
        }
        summary.clips_undeleted += 1;
        Ok(Some((clip_id, date, true)))
    }

    async fn color_heuristic(&self, file: &Path, m: &ClipMeta) -> ColorDecision {
        let (Some(ffmpeg), Some(dur)) = (&self.tools.ffmpeg, m.duration_s) else {
            return ColorDecision {
                profile: Profile::Unknown,
                source: color::Source::Heuristic,
                raw: None,
            };
        };
        let stats = color::measure(ffmpeg, file, dur, m.bit_depth.unwrap_or(8))
            .await
            .unwrap_or_default();
        ColorDecision {
            profile: color::heuristic(&stats),
            source: color::Source::Heuristic,
            raw: None,
        }
    }

    /// A file without a clip: copied and verified into the day of its mtime.
    async fn ingest_loose(
        &self,
        p: &Planned<'_>,
        cx: &RunCtx,
        summary: &mut IngestSummary,
        progress: &mut Progress,
    ) -> Result<(), IngestError> {
        let (card_id, ingest_id, zone) = (cx.card_id, cx.ingest_id, &cx.zone);
        if p.known.is_some() {
            summary.files_skipped += 1;
            progress.file_done(self, &p.file.name, 0);
            return Ok(());
        }
        let t = DateTime::from_timestamp_millis(p.file.mtime_ms).unwrap_or_else(Utc::now);
        let dir = self.library.originals_dir(zone.local_date(t));
        if let Some(c) = self
            .copy_file(p.role, p.file, &dir, ingest_id, summary, progress)
            .await?
        {
            summary.files_unclassified += 1;
            self.insert_files(None, card_id, &[c]).await?;
        }
        Ok(())
    }

    /// Copy one sidecar/loose file straight into `dir` (verified via `.part`).
    async fn copy_file(
        &self,
        role: FileRole,
        f: &CardFile,
        dir: &Path,
        ingest_id: i64,
        summary: &mut IngestSummary,
        progress: &mut Progress,
    ) -> Result<Option<Copied>, IngestError> {
        let part = self.run_tmp(ingest_id).join(format!("{}.part", f.name));
        let hashes = self.copy_verified(f, &part, summary, progress).await?;
        if self.by_hash(&hashes).await?.is_some() {
            let _ = std::fs::remove_file(&part);
            summary.files_dup += 1;
            progress.file_done(self, &f.name, 0);
            return Ok(None);
        }
        let (rel, adopted) = self.place(&part, &f.name, dir, &hashes).await?;
        if adopted {
            summary.files_adopted += 1;
        } else {
            summary.files_copied += 1;
            summary.bytes_copied += hashes.size;
        }
        progress.file_done(self, &f.name, 0);
        Ok(Some(Copied {
            role,
            file: f.clone(),
            rel_path: rel,
            hashes,
        }))
    }

    /// Stream-copy with hashes, retrying verification failures.
    async fn copy_verified(
        &self,
        f: &CardFile,
        part: &Path,
        summary: &mut IngestSummary,
        progress: &mut Progress,
    ) -> Result<Hashes, IngestError> {
        let attempts = self.settings.copy_attempts.max(1);
        let mut last = None;
        for attempt in 1..=attempts {
            let (src, dst, faults) = (f.abs.clone(), part.to_owned(), self.faults.clone());
            // `Some(n)`: n more bytes copied; `None`: copied, now re-reading to verify.
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Option<u64>>();
            let job = tokio::task::spawn_blocking(move || {
                let verify_tx = tx.clone();
                copy::copy_to_part_phased(
                    &src,
                    &dst,
                    &faults,
                    &mut |n| {
                        let _ = tx.send(Some(n));
                    },
                    &mut || {
                        let _ = verify_tx.send(None);
                    },
                )
            });
            let mut copied = 0u64;
            progress.phase(self, &f.name, "copying");
            while let Some(m) = rx.recv().await {
                match m {
                    Some(n) => {
                        copied += n;
                        progress.bytes(self, &f.name, n);
                    }
                    None => progress.phase(self, &f.name, "verifying"),
                }
            }
            let r = job.await.map_err(|e| anyhow::anyhow!("copy task: {e}"))?;
            match r {
                Ok(h) => return Ok(h),
                Err(e) if e.is_source_failure() => {
                    return Err(IngestError::SourceLost(e.to_string()));
                }
                Err(e @ CopyError::Mismatch { .. }) if attempt < attempts => {
                    tracing::warn!(file = %f.rel, attempt, error = %e, "copy failed verification; retrying");
                    summary.copy_retries += 1;
                    progress.unbytes(copied);
                    last = Some(e);
                }
                Err(e) => return Err(IngestError::Other(e.into())),
            }
        }
        Err(IngestError::Other(
            last.map(anyhow::Error::from)
                .unwrap_or_else(|| anyhow::anyhow!("copy failed")),
        ))
    }

    /// Rename a verified part into `dir/name`. If a file is already there with the same
    /// content (an earlier run died before cataloguing), adopt it; if different content,
    /// use `name~2`, `name~3`… Returns `(library-relative path, adopted)`.
    async fn place(
        &self,
        part: &Path,
        name: &str,
        dir: &Path,
        h: &Hashes,
    ) -> Result<(String, bool), IngestError> {
        for n in 1..1000u32 {
            let candidate = if n == 1 {
                name.to_owned()
            } else {
                alt_name(name, n)
            };
            dailies_core::layout::safe_file_name(&candidate).map_err(anyhow::Error::from)?;
            let dest = dir.join(&candidate);
            let rel = rel_of(&self.library, &dest);
            if dest.exists() {
                let taken: bool =
                    sqlx::query_scalar("SELECT count(*) > 0 FROM clip_files WHERE path = ?1")
                        .bind(&rel)
                        .fetch_one(self.db.pool())
                        .await
                        .map_err(anyhow::Error::from)?;
                if !taken {
                    let d2 = dest.clone();
                    let (x, size) = tokio::task::spawn_blocking(move || copy::xxh3_file(&d2))
                        .await
                        .map_err(|e| anyhow::anyhow!("{e}"))?
                        .map_err(anyhow::Error::from)?;
                    if x == h.xxh3 && size == h.size {
                        let _ = std::fs::remove_file(part);
                        return Ok((rel, true));
                    }
                }
                continue;
            }
            copy::commit(part, &dest).map_err(anyhow::Error::from)?;
            return Ok((rel, false));
        }
        Err(anyhow::anyhow!("no free name for {name} in {}", dir.display()).into())
    }

    async fn clip_dir(&self, clip: ClipId) -> anyhow::Result<(NaiveDate, PathBuf)> {
        let r = sqlx::query(
            "SELECT c.local_date, f.path FROM clips c JOIN clip_files f ON f.clip_id = c.id
             WHERE c.id = ?1 AND f.role = 'original' LIMIT 1",
        )
        .bind(clip)
        .fetch_one(self.db.pool())
        .await?;
        let date: Option<String> = r.get("local_date");
        let path: String = r.get("path");
        let abs = self.library.join_relative(&path)?;
        let dir = abs.parent().map(Path::to_owned).unwrap_or_default();
        let date = date
            .and_then(|d| NaiveDate::parse_from_str(&d, "%Y-%m-%d").ok())
            .unwrap_or_else(|| Utc::now().date_naive());
        Ok((date, dir))
    }

    async fn insert_files(
        &self,
        clip: Option<ClipId>,
        card_id: i64,
        files: &[Copied],
    ) -> anyhow::Result<()> {
        let mut tx = self.db.pool().begin_with("BEGIN IMMEDIATE").await?;
        for c in files {
            insert_file(&mut tx, clip, card_id, c).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn insert_clip(
        &self,
        cx: &RunCtx,
        name: &str,
        m: &ClipMeta,
        t: &ClipTime,
        color: &ColorDecision,
        files: &[Copied],
        raw: &serde_json::Value,
    ) -> anyhow::Result<ClipId> {
        let card_id = cx.card_id;
        let mut tx = self.db.pool().begin_with("BEGIN IMMEDIATE").await?;
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO clips (card_id, original_name, source_profile, camera_make, camera_model,
                serial, start_utc, tz_offset_min, time_source, local_date, duration_s, fps,
                capture_fps, slowmo_factor, width, height, codec, bit_depth, color_profile,
                color_profile_source, color_profile_raw, iso, shutter, wb, lens, time_flag,
                creation_time_raw, filename_time_raw, audio_setup, ingested_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17,
                ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28, ?29, ?30)
             RETURNING id",
        )
        .bind(card_id)
        .bind(name)
        .bind(cx.profile_id)
        .bind(&m.camera_make)
        .bind(&m.camera_model)
        .bind(&m.serial)
        .bind(t.start_utc.timestamp_millis())
        .bind(t.tz_offset_min)
        .bind(t.source.as_str())
        .bind(t.local_date.to_string())
        .bind(m.duration_s)
        .bind(m.fps)
        .bind(m.capture_fps)
        .bind(m.slowmo_factor)
        .bind(m.width)
        .bind(m.height)
        .bind(&m.codec)
        .bind(m.bit_depth)
        .bind(color.profile.as_str())
        .bind(color.source.as_str())
        .bind(&color.raw)
        .bind(m.iso)
        .bind(&m.shutter)
        .bind(m.wb_kelvin)
        .bind(&m.lens)
        .bind(t.flag.map(|f| f.as_str()))
        .bind(m.creation_time.map(|c| c.timestamp_millis()))
        .bind(
            parse_dji_name(name)
                .and_then(|d| timing::parse_filename_time(&d.timestamp))
                .map(|f| f.and_utc().timestamp_millis()),
        )
        // Slow motion has no audio track (its audio is the AAC); P4-T1 refines the rest.
        .bind(
            if !m.has_audio && !files.iter().any(|f| f.role == FileRole::Aac) {
                "none"
            } else {
                "unknown"
            },
        )
        .bind(now_ms())
        .fetch_one(&mut *tx)
        .await?;
        for c in files {
            insert_file(&mut tx, Some(id), card_id, c).await?;
        }
        sqlx::query("INSERT INTO clip_raw_metadata (clip_id, json) VALUES (?1, ?2)")
            .bind(id)
            .bind(raw.to_string())
            .execute(&mut *tx)
            .await?;
        if m.serial.is_some() {
            sqlx::query(
                "UPDATE cards SET camera_serial = coalesce(camera_serial, ?1) WHERE id = ?2",
            )
            .bind(&m.serial)
            .bind(card_id)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(id)
    }

    /// A phone clip already catalogued with the same capture time (±1 s), duration
    /// (±0.25 s) and model: the same recording from another export (P11-T6).
    async fn phone_twin(&self, m: &ClipMeta) -> anyhow::Result<Option<ClipId>> {
        let (Some(t), Some(d)) = (m.creation_time, m.duration_s) else {
            return Ok(None);
        };
        Ok(sqlx::query_scalar(
            "SELECT id FROM clips WHERE source_profile = ?1 AND abs(start_utc - ?2) <= 1000
               AND abs(duration_s - ?3) <= 0.25 AND coalesce(camera_model, '') = coalesce(?4, '')
             ORDER BY id LIMIT 1",
        )
        .bind(crate::phone::PHONE)
        .bind(t.timestamp_millis())
        .bind(d)
        .bind(&m.camera_model)
        .fetch_optional(self.db.pool())
        .await?)
    }

    /// Flag the card when its clips disagree about clock sync (P2-T5).
    async fn flag_mixed_sync(&self, card_id: i64) -> anyhow::Result<()> {
        sqlx::query(
            "UPDATE cards SET mixed_sync = (
                SELECT count(DISTINCT time_source) > 1 FROM clips
                WHERE card_id = ?1 AND time_source IN ('synced', 'unsynced_assumed'))
             WHERE id = ?1",
        )
        .bind(card_id)
        .execute(self.db.pool())
        .await?;
        Ok(())
    }
}

async fn insert_file(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    clip: Option<ClipId>,
    card_id: i64,
    c: &Copied,
) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO clip_files (clip_id, card_id, role, name, source_path, path, size, mtime,
            xxh3, md5, local_state, ingested_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'present', ?11)",
    )
    .bind(clip)
    .bind(card_id)
    .bind(c.role.as_str())
    .bind(&c.file.name)
    .bind(&c.file.rel)
    .bind(&c.rel_path)
    .bind(c.hashes.size as i64)
    .bind(c.file.mtime_ms)
    .bind(&c.hashes.xxh3)
    .bind(&c.hashes.md5)
    .bind(now_ms())
    .execute(&mut **tx)
    .await?;
    Ok(())
}

struct Progress {
    ingest_id: i64,
    files_total: usize,
    clips_total: usize,
    clips_done: usize,
    bytes_to_copy: u64,
    files_done: usize,
    bytes_done: u64,
    phase: &'static str,
    started: Instant,
    last_emit: Instant,
}

impl Progress {
    fn send(&mut self, ing: &Ingestor, current: &str, force: bool) {
        if !force && self.last_emit.elapsed().as_millis() < 250 {
            return;
        }
        self.last_emit = Instant::now();
        ing.emit(IngestEvent::Progress {
            ingest_id: self.ingest_id,
            files_done: self.files_done,
            files_total: self.files_total,
            clips_done: self.clips_done,
            clips_total: self.clips_total,
            bytes_done: self.bytes_done,
            bytes_to_copy: self.bytes_to_copy,
            current: current.to_owned(),
            phase: self.phase.to_owned(),
            elapsed_ms: self.started.elapsed().as_millis() as u64,
        });
    }
    /// A phase change is always sent (verifying a large file takes a while).
    fn phase(&mut self, ing: &Ingestor, current: &str, phase: &'static str) {
        if self.phase != phase {
            self.phase = phase;
            self.send(ing, current, true);
        }
    }
    fn clip_done(&mut self, ing: &Ingestor, current: &str) {
        self.clips_done += 1;
        self.phase = "copying";
        self.send(ing, current, self.clips_done == self.clips_total);
    }
    fn bytes(&mut self, ing: &Ingestor, current: &str, n: u64) {
        self.bytes_done += n;
        self.send(ing, current, false);
    }
    fn unbytes(&mut self, n: u64) {
        self.bytes_done = self.bytes_done.saturating_sub(n);
    }
    fn file_done(&mut self, ing: &Ingestor, current: &str, _bytes: u64) {
        self.files_done += 1;
        self.send(ing, current, self.files_done == self.files_total);
    }
}

pub fn human_bytes(b: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = b as f64;
    let mut u = 0;
    while v >= 1000.0 && u < UNITS.len() - 1 {
        v /= 1000.0;
        u += 1;
    }
    if u == 0 {
        format!("{b} B")
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

/// Per-card corrections (P2-T5): shift every clip of a card by `shift_ms` (e.g. the
/// camera clock was an hour off). Sets `time_source = 'user'`; the originals folder is
/// not moved (the DB is the source of truth). `local_date` follows the new time.
pub async fn shift_card_times(db: &Db, card_id: i64, shift_ms: i64) -> anyhow::Result<u64> {
    let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
    let rows: Vec<(i64, i64, Option<i64>)> =
        sqlx::query_as("SELECT id, start_utc, tz_offset_min FROM clips WHERE card_id = ?1 AND start_utc IS NOT NULL")
            .bind(card_id)
            .fetch_all(&mut *tx)
            .await?;
    let tz: Option<String> = sqlx::query_scalar("SELECT tz_override FROM cards WHERE id = ?1")
        .bind(card_id)
        .fetch_optional(&mut *tx)
        .await?
        .flatten();
    let zone = tz.and_then(|z| Zone::parse(&z).ok());
    for (id, start, off) in &rows {
        let t = DateTime::from_timestamp_millis(start + shift_ms).unwrap_or_else(Utc::now);
        let off = zone
            .as_ref()
            .map(|z| z.offset_min(t))
            .unwrap_or(off.unwrap_or(0) as i32);
        let date =
            Zone::Fixed(chrono::FixedOffset::east_opt(off * 60).expect("offset")).local_date(t);
        sqlx::query(
            "UPDATE clips SET start_utc = ?1, time_source = 'user', time_flag = NULL,
                tz_offset_min = ?2, local_date = ?3 WHERE id = ?4",
        )
        .bind(t.timestamp_millis())
        .bind(off)
        .bind(date.to_string())
        .bind(id)
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query("UPDATE cards SET time_shift_ms = time_shift_ms + ?1 WHERE id = ?2")
        .bind(shift_ms)
        .bind(card_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(rows.len() as u64)
}

/// Set a card's display zone (travel). Recomputes `tz_offset_min` and `local_date` of its
/// clips; unsynced clips (local time labelled UTC) are reinterpreted in the new zone.
pub async fn set_card_zone(
    db: &Db,
    card_id: i64,
    zone_text: Option<&str>,
    default: &Zone,
) -> anyhow::Result<()> {
    let zone = match zone_text {
        Some(z) => Zone::parse(z).map_err(anyhow::Error::msg)?,
        None => default.clone(),
    };
    let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query("UPDATE cards SET tz_override = ?1 WHERE id = ?2")
        .bind(zone_text)
        .bind(card_id)
        .execute(&mut *tx)
        .await?;
    let rows: Vec<(i64, i64, String, Option<i64>)> = sqlx::query_as(
        "SELECT id, start_utc, time_source, creation_time_raw FROM clips WHERE card_id = ?1 AND start_utc IS NOT NULL",
    )
    .bind(card_id)
    .fetch_all(&mut *tx)
    .await?;
    for (id, start, source, creation) in rows {
        let mut t = DateTime::from_timestamp_millis(start).unwrap_or_else(Utc::now);
        if source == "unsynced_assumed"
            && let Some(c) = creation.and_then(DateTime::from_timestamp_millis)
        {
            t = zone.to_utc(c.naive_utc());
        }
        sqlx::query(
            "UPDATE clips SET start_utc = ?1, tz_offset_min = ?2, local_date = ?3 WHERE id = ?4",
        )
        .bind(t.timestamp_millis())
        .bind(zone.offset_min(t))
        .bind(zone.local_date(t).to_string())
        .bind(id)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Stages whose output depends on the colour profile (thumbnails, AI keyframes and the
/// frames faces are detected on are rendered with the LUT applied). Phase 3/5/6 register
/// them; listed here so a profile override invalidates them (`people` too, so the re-made
/// face tracks are clustered and named again).
pub const COLOR_DEPENDENT_STAGES: &[&str] = &["proxy", "thumbs", "keyframes", "faces", "people"];

/// User override of the colour profile for some clips (P2-T4; batch per card/day is a
/// `WHERE` away). Marks colour-dependent stage outputs stale so the reconciler redoes them.
pub async fn set_color_profile(db: &Db, clips: &[ClipId], profile: Profile) -> anyhow::Result<()> {
    for &c in clips {
        sqlx::query(
            "UPDATE clips SET color_profile = ?1, color_profile_source = 'user' WHERE id = ?2",
        )
        .bind(profile.as_str())
        .bind(c)
        .execute(db.pool())
        .await?;
        dailies_jobs::queue::invalidate_stages(db, c, COLOR_DEPENDENT_STAGES).await?;
    }
    Ok(())
}

/// The audited override (P8-T3) the UI and the MCP `set_color_profile` tool both call:
/// [`set_color_profile`], one `color.set_profile` audit row (each clip's previous profile and
/// its source), and the clips re-queued on `scheduler` so the colour-dependent stages
/// (proxy, thumbnails, keyframes, faces, people: [`COLOR_DEPENDENT_STAGES`]) run again.
pub async fn apply_color_profile(
    db: &Db,
    scheduler: &dailies_jobs::Scheduler,
    clips: &[ClipId],
    profile: Profile,
    actor: dailies_core::audit::Actor,
) -> anyhow::Result<i64> {
    let mut ids: Vec<ClipId> = clips.to_vec();
    ids.sort_unstable();
    ids.dedup();
    anyhow::ensure!(!ids.is_empty(), "give at least one clip");
    let mut before = Vec::new();
    for &c in &ids {
        let row: Option<(String, String)> =
            sqlx::query_as("SELECT color_profile, color_profile_source FROM clips WHERE id = ?1")
                .bind(c)
                .fetch_optional(db.pool())
                .await?;
        let Some((p, src)) = row else {
            anyhow::bail!("no clip {c}")
        };
        before.push(serde_json::json!([c, p, src]));
    }
    set_color_profile(db, &ids, profile).await?;
    let mut conn = db.pool().acquire().await?;
    let id = dailies_core::audit::record(
        &mut conn,
        actor,
        "color.set_profile",
        &serde_json::json!({ "profiles": before }),
        &serde_json::json!({ "profile": profile.as_str(), "clip_ids": ids }),
    )
    .await?;
    drop(conn);
    requeue(scheduler, &ids).await?;
    Ok(id)
}

/// Undo a `color.set_profile` action: each clip gets its previous profile and source back
/// (refused for a clip whose profile was changed again since) and the colour-dependent
/// stages run again. Returns the `undo` row's id.
pub async fn undo_color_profile(
    db: &Db,
    scheduler: &dailies_jobs::Scheduler,
    audit_id: i64,
    actor: dailies_core::audit::Actor,
) -> anyhow::Result<i64> {
    let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
    let (action, before, after) = dailies_core::audit::row(&mut tx, audit_id).await?;
    anyhow::ensure!(
        action == "color.set_profile",
        "audit entry {audit_id} ({action}) is not a colour profile change"
    );
    let set_to = after["profile"].as_str().unwrap_or_default().to_owned();
    let mut ids = Vec::new();
    for p in before["profiles"].as_array().into_iter().flatten() {
        let (Some(c), Some(old), Some(src)) = (p[0].as_i64(), p[1].as_str(), p[2].as_str()) else {
            continue;
        };
        let now: Option<(String, String)> =
            sqlx::query_as("SELECT color_profile, color_profile_source FROM clips WHERE id = ?1")
                .bind(c)
                .fetch_optional(&mut *tx)
                .await?;
        let Some(now) = now else { continue };
        anyhow::ensure!(
            now.0 == set_to && now.1 == "user",
            "clip {c}'s colour profile was changed again since (now {}); not undone",
            now.0
        );
        sqlx::query("UPDATE clips SET color_profile = ?1, color_profile_source = ?2 WHERE id = ?3")
            .bind(old)
            .bind(src)
            .bind(c)
            .execute(&mut *tx)
            .await?;
        ids.push(c);
    }
    let undo =
        dailies_core::audit::mark_undone(&mut tx, actor, audit_id, &action, 0, ids.len()).await?;
    tx.commit().await?;
    for &c in &ids {
        dailies_jobs::queue::invalidate_stages(db, c, COLOR_DEPENDENT_STAGES).await?;
    }
    requeue(scheduler, &ids).await?;
    Ok(undo)
}

async fn requeue(scheduler: &dailies_jobs::Scheduler, clips: &[ClipId]) -> anyhow::Result<()> {
    for &c in clips {
        scheduler
            .reconcile_clip(c, dailies_jobs::priority::INGEST)
            .await?;
    }
    scheduler.kick();
    Ok(())
}

/// Clip ids of a card or a day, for batch overrides.
pub async fn clips_where(
    db: &Db,
    card_id: Option<i64>,
    local_date: Option<&str>,
) -> anyhow::Result<Vec<ClipId>> {
    Ok(sqlx::query_scalar(
        "SELECT id FROM clips WHERE (?1 IS NULL OR card_id = ?1) AND (?2 IS NULL OR local_date = ?2) ORDER BY id",
    )
    .bind(card_id)
    .bind(local_date)
    .fetch_all(db.pool())
    .await?)
}

/// Which clips of an ingest still have work queued or running, and how many failed.
pub async fn pending_jobs(db: &Db, clips: &[ClipId]) -> anyhow::Result<(i64, i64)> {
    let mut pending = 0;
    let mut failed = 0;
    let mut counts: HashMap<String, i64> = HashMap::new();
    for &c in clips {
        let rows: Vec<(String, i64)> =
            sqlx::query_as("SELECT state, count(*) FROM jobs WHERE clip_id = ?1 GROUP BY state")
                .bind(c)
                .fetch_all(db.pool())
                .await?;
        for (s, n) in rows {
            *counts.entry(s).or_default() += n;
        }
    }
    for (s, n) in counts {
        match s.as_str() {
            "queued" | "running" => pending += n,
            "failed" => failed += n,
            _ => {}
        }
    }
    Ok((pending, failed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_sizes() {
        assert_eq!(alt_name("A.MP4", 2), "A~2.MP4");
        assert_eq!(alt_name("README", 3), "README~3");
        assert_eq!(human_bytes(999), "999 B");
        assert_eq!(human_bytes(2_200_000_000), "2.2 GB");
    }
}
