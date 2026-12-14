//! Ingest inside the service (P2-T1, P2-T6): the volume watcher, a sequential ingest
//! worker, post-ingest reconcile, and the notification texts.
//!
//! Flow: a volume arrives (or the user imports a folder / drops one on the window) →
//! [`IngestEvent::Requested`] → the worker runs [`Ingestor::ingest`] → after each verified
//! clip the reconciler derives its jobs → [`IngestEvent::Finished`] → once those jobs have
//! all run, [`IngestEvent::Ready`]. The app turns these into OS notifications.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use dailies_core::sidecar::{self, Sidecar, exiftool::ExifTool};
use dailies_core::{Config, Db, Library};
use dailies_ingest::copy::Faults;
use dailies_ingest::ingest::{self, human_bytes};
use dailies_ingest::source::{self, SourceProfile};
use dailies_ingest::timing::Zone;
use dailies_ingest::volume::{
    FolderVolumes, SystemVolumes, VolumeEvent, VolumeTracker, VolumeWatcher,
};
use dailies_ingest::{IngestEvent, IngestSettings, IngestSummary, Ingestor, Tools, VolumeInfo};
use dailies_jobs::{Scheduler, priority};
use tokio::sync::{broadcast, mpsc, oneshot};

pub struct Request {
    pub volume: VolumeInfo,
    pub profile_id: &'static str,
    pub verify_full: bool,
    /// "Import anyway": clips deleted earlier come back instead of being skipped (D78).
    pub include_deleted: bool,
    pub reply: Option<oneshot::Sender<Result<IngestSummary, String>>>,
}

/// Handle to the ingest worker. Cheap to clone.
#[derive(Clone)]
pub struct IngestHandle {
    tx: mpsc::UnboundedSender<Request>,
    events: broadcast::Sender<IngestEvent>,
    recent: Arc<std::sync::Mutex<Vec<IngestEvent>>>,
    pub faults: Arc<Faults>,
    allow_generic: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum IngestRequestError {
    #[error("{0} is not a folder")]
    NotAFolder(PathBuf),
    #[error("no camera media found in {0}")]
    NotMedia(PathBuf),
    #[error("ingest worker stopped")]
    Stopped,
    #[error("{0}")]
    Failed(String),
}

impl IngestHandle {
    pub fn subscribe(&self) -> broadcast::Receiver<IngestEvent> {
        self.events.subscribe()
    }

    /// The events of the latest import (from its `Requested`, the latest `Progress` and
    /// `Processing` only), so a window opened mid-import can show where it is.
    pub fn recent(&self) -> Vec<IngestEvent> {
        self.recent.lock().map(|r| r.clone()).unwrap_or_default()
    }

    /// Queue an import of `path` (volume root or folder). Returns when it is queued.
    pub fn request(
        &self,
        path: &Path,
        verify_full: bool,
    ) -> Result<oneshot::Receiver<Result<IngestSummary, String>>, IngestRequestError> {
        self.request_with(path, verify_full, false)
    }

    /// [`Self::request`], with "import anyway" for clips deleted earlier (D78).
    pub fn request_with(
        &self,
        path: &Path,
        verify_full: bool,
        include_deleted: bool,
    ) -> Result<oneshot::Receiver<Result<IngestSummary, String>>, IngestRequestError> {
        if !path.is_dir() {
            return Err(IngestRequestError::NotAFolder(path.to_owned()));
        }
        // A manual import always means "yes, import this", so a generic DCIM is allowed.
        let profile = source::detect(path, true)
            .ok_or_else(|| IngestRequestError::NotMedia(path.to_owned()))?;
        let (reply, rx) = oneshot::channel();
        self.enqueue(
            dailies_ingest::volume::describe(path),
            profile.as_ref(),
            verify_full,
            include_deleted,
            Some(reply),
        )?;
        Ok(rx)
    }

    /// Queue an import of `path` with a given source profile (the phone watcher, P11-T6).
    pub fn request_profile(
        &self,
        path: &Path,
        profile_id: &str,
    ) -> Result<oneshot::Receiver<Result<IngestSummary, String>>, IngestRequestError> {
        if !path.is_dir() {
            return Err(IngestRequestError::NotAFolder(path.to_owned()));
        }
        let profile = source::profile_by_id(profile_id)
            .ok_or_else(|| IngestRequestError::Failed(format!("unknown source {profile_id}")))?;
        let (reply, rx) = oneshot::channel();
        let mut v = dailies_ingest::volume::describe(path);
        if profile_id == dailies_ingest::phone::PHONE {
            // One "card" per watched folder, named after it.
            v.label = path.file_name().map(|n| n.to_string_lossy().into_owned());
            v.serial = Some("phone-folder".into());
        }
        self.enqueue(v, profile.as_ref(), false, false, Some(reply))?;
        Ok(rx)
    }

    /// Import and wait for the result.
    pub async fn ingest_path(
        &self,
        path: &Path,
        verify_full: bool,
    ) -> Result<IngestSummary, IngestRequestError> {
        let rx = self.request(path, verify_full)?;
        rx.await
            .map_err(|_| IngestRequestError::Stopped)?
            .map_err(IngestRequestError::Failed)
    }

    fn enqueue(
        &self,
        volume: VolumeInfo,
        profile: &dyn SourceProfile,
        verify_full: bool,
        include_deleted: bool,
        reply: Option<oneshot::Sender<Result<IngestSummary, String>>>,
    ) -> Result<(), IngestRequestError> {
        let _ = self.events.send(IngestEvent::Requested {
            root: volume.root.to_string_lossy().into_owned(),
            label: volume.label.clone(),
            profile: profile.id().to_owned(),
        });
        self.tx
            .send(Request {
                volume,
                profile_id: profile.id(),
                verify_full,
                include_deleted,
                reply,
            })
            .map_err(|_| IngestRequestError::Stopped)
    }
}

pub struct IngestDeps {
    pub config: Config,
    /// Re-read per import for the eviction setting, which can change while running.
    pub config_dir: std::path::PathBuf,
    pub db: Db,
    pub library: Library,
    pub scheduler: Scheduler,
    /// The storage manager: with eviction on, an import that doesn't fit makes room
    /// (P2-T2 pre-flight, P9-T4).
    pub storage: Option<crate::BackupHandle>,
}

/// Start the worker and (if enabled) the volume watcher.
pub fn start(
    deps: IngestDeps,
    stop: tokio::sync::watch::Receiver<bool>,
) -> (IngestHandle, Vec<tokio::task::JoinHandle<()>>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let (events, _) = broadcast::channel(1024);
    let recent = Arc::new(std::sync::Mutex::new(Vec::new()));
    let handle = IngestHandle {
        tx,
        events: events.clone(),
        recent: recent.clone(),
        faults: Arc::new(Faults::default()),
        allow_generic: deps.config.ingest.import_other_volumes,
    };
    let mut tasks = vec![tokio::spawn(record_recent(
        events.subscribe(),
        recent,
        stop.clone(),
    ))];
    tasks.push(tokio::spawn(worker(
        deps.clone_parts(),
        handle.clone(),
        rx,
        stop.clone(),
    )));
    let cfg = &deps.config.ingest;
    let mut watchers: Vec<Box<dyn VolumeWatcher>> = Vec::new();
    if cfg.auto_detect {
        watchers.push(Box::new(SystemVolumes));
    }
    for f in &cfg.watch_folders {
        watchers.push(Box::new(FolderVolumes { parent: f.clone() }));
    }
    // Phone videos from watched folders (P11-T6): opt in, off by default.
    if deps.config.phone.enabled && !deps.config.phone.watch_folders.is_empty() {
        tasks.push(tokio::spawn(watch_phone(
            deps.config.phone.watch_folders.clone(),
            deps.db.clone(),
            handle.clone(),
            Duration::from_secs(deps.config.phone.poll_secs.max(1)),
            stop.clone(),
        )));
    }
    if !watchers.is_empty() {
        tasks.push(tokio::spawn(watch(
            watchers,
            handle.clone(),
            Duration::from_secs(cfg.poll_secs.max(1)),
            cfg.auto_import,
            stop,
        )));
    }
    (handle, tasks)
}

impl IngestDeps {
    fn clone_parts(&self) -> IngestDeps {
        IngestDeps {
            config: self.config.clone(),
            config_dir: self.config_dir.clone(),
            db: self.db.clone(),
            library: self.library.clone(),
            scheduler: self.scheduler.clone(),
            storage: self.storage.clone(),
        }
    }
}

/// Poll the watchers; hand camera volumes to the worker. Detection is by content
/// (`DCIM/DJI_*`), whatever the drive type (D21).
async fn watch(
    mut watchers: Vec<Box<dyn VolumeWatcher>>,
    handle: IngestHandle,
    every: Duration,
    auto_import: bool,
    mut stop: tokio::sync::watch::Receiver<bool>,
) {
    let mut tracker = VolumeTracker::default();
    loop {
        let (w, listed) = tokio::task::spawn_blocking(move || {
            let mut all = Vec::new();
            for w in watchers.iter_mut() {
                all.extend(w.list());
            }
            (watchers, all)
        })
        .await
        .expect("volume listing task");
        watchers = w;
        for ev in tracker.update(listed) {
            match ev {
                VolumeEvent::Arrived(v) => {
                    let root = v.root.clone();
                    let generic = handle.allow_generic;
                    let found = tokio::task::spawn_blocking(move || source::detect(&root, generic))
                        .await
                        .ok()
                        .flatten();
                    match found {
                        Some(p) => {
                            tracing::info!(root = %v.root.display(), label = ?v.label, serial = ?v.serial, profile = p.id(), "camera media detected");
                            if auto_import {
                                let _ = handle.enqueue(v, p.as_ref(), false, false, None);
                            } else {
                                let _ = handle.events.send(IngestEvent::Requested {
                                    root: v.root.to_string_lossy().into_owned(),
                                    label: v.label.clone(),
                                    profile: p.id().to_owned(),
                                });
                            }
                        }
                        None => {
                            tracing::debug!(root = %v.root.display(), "volume ignored (no camera media)")
                        }
                    }
                }
                VolumeEvent::Removed(root) => {
                    tracing::info!(root = %root.display(), "volume removed")
                }
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(every) => {}
            _ = stop.changed() => return,
        }
    }
}

/// Look at each watched phone folder every `every`; when it holds a settled video the
/// library doesn't know (by name, size and mtime) and that wasn't already looked at, import
/// the folder with the phone profile. Files the import judged duplicates are remembered so
/// they don't trigger again until the app restarts.
async fn watch_phone(
    folders: Vec<PathBuf>,
    db: Db,
    handle: IngestHandle,
    every: Duration,
    mut stop: tokio::sync::watch::Receiver<bool>,
) {
    use std::collections::{BTreeMap, BTreeSet};
    let mut seen: BTreeSet<(String, u64, i64)> = BTreeSet::new();
    let mut pending: BTreeMap<PathBuf, oneshot::Receiver<Result<IngestSummary, String>>> =
        BTreeMap::new();
    loop {
        for f in &folders {
            if let Some(rx) = pending.get_mut(f) {
                match rx.try_recv() {
                    Err(oneshot::error::TryRecvError::Empty) => continue,
                    Ok(Err(e)) => {
                        tracing::warn!(folder = %f.display(), error = %e, "phone import failed")
                    }
                    _ => {}
                }
                pending.remove(f);
            }
            let root = f.clone();
            let scan = tokio::task::spawn_blocking(move || {
                use dailies_ingest::source::SourceProfile;
                dailies_ingest::phone::PhoneVideos::default().scan(&root)
            })
            .await;
            let Ok(Ok(scan)) = scan else { continue };
            let mut new = Vec::new();
            for c in &scan.clips {
                let o = &c.original;
                let key = (o.name.clone(), o.size, o.mtime_ms);
                if seen.contains(&key) {
                    continue;
                }
                let known: bool = sqlx::query_scalar(
                    "SELECT count(*) > 0 FROM clip_files WHERE name = ?1 AND size = ?2 AND mtime = ?3",
                )
                .bind(&o.name)
                .bind(o.size as i64)
                .bind(o.mtime_ms)
                .fetch_one(db.pool())
                .await
                .unwrap_or(false);
                if known {
                    seen.insert(key);
                } else {
                    new.push(key);
                }
            }
            if new.is_empty() {
                continue;
            }
            tracing::info!(folder = %f.display(), files = new.len(), "new phone videos");
            match handle.request_profile(f, dailies_ingest::phone::PHONE) {
                Ok(rx) => {
                    seen.extend(new);
                    pending.insert(f.clone(), rx);
                }
                Err(e) => {
                    tracing::warn!(folder = %f.display(), error = %e, "phone folder not imported")
                }
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(every) => {}
            _ = stop.changed() => return,
        }
    }
}

pub(crate) fn locate_tools(config: &Config) -> Result<Tools, String> {
    let exiftool = sidecar::locate(Sidecar::ExifTool, config).map_err(|e| e.to_string())?;
    let ffprobe = sidecar::locate(Sidecar::Ffprobe, config).map_err(|e| e.to_string())?;
    Ok(Tools {
        exiftool: Arc::new(ExifTool::new(exiftool)),
        ffprobe,
        ffmpeg: sidecar::locate(Sidecar::Ffmpeg, config).ok(),
    })
}

/// Ingests run one at a time, in arrival order.
async fn worker(
    deps: IngestDeps,
    handle: IngestHandle,
    mut rx: mpsc::UnboundedReceiver<Request>,
    mut stop: tokio::sync::watch::Receiver<bool>,
) {
    let zone = Zone::parse(&deps.config.timezone).unwrap_or_else(|e| {
        tracing::warn!(error = %e, "bad timezone in config; using the system zone");
        Zone::Local
    });
    let mut tools: Option<Tools> = None;
    loop {
        let req = tokio::select! {
            r = rx.recv() => match r { Some(r) => r, None => break },
            _ = stop.changed() => break,
        };
        if tools.is_none() {
            match locate_tools(&deps.config) {
                Ok(t) => tools = Some(t),
                Err(e) => {
                    let msg = format!("cannot import: {e}");
                    tracing::error!("{msg}");
                    let _ = handle.events.send(IngestEvent::Failed {
                        ingest_id: 0,
                        error: msg.clone(),
                    });
                    if let Some(r) = req.reply {
                        let _ = r.send(Err(msg));
                    }
                    continue;
                }
            }
        }
        // D29: with eviction off an import needs its size + `ingest.reserve_bytes`; with it
        // on it keeps the D22 floor free, and the storage manager evicts to make room.
        let eviction = Config::load_or_init(&deps.config_dir)
            .map(|c| c.eviction)
            .unwrap_or_else(|_| deps.config.eviction.clone());
        let reserve = if eviction.enabled {
            dailies_ingest::copy::disk_space(deps.library.root())
                .map(|(_, total)| eviction.free_floor_bytes(total))
                .unwrap_or(deps.config.ingest.reserve_bytes)
        } else {
            deps.config.ingest.reserve_bytes
        };
        let ing = Ingestor {
            db: deps.db.clone(),
            library: deps.library.clone(),
            tools: tools.clone().expect("tools located"),
            settings: IngestSettings {
                zone: zone.clone(),
                reserve_bytes: reserve,
                verify_full: req.verify_full,
                copy_attempts: 3,
                include_deleted: req.include_deleted,
            },
            faults: handle.faults.clone(),
            events: handle.events.clone(),
        };
        let profile = source::profile_by_id(req.profile_id).expect("known profile");
        let sched = deps.scheduler.clone();
        let on_clip = move |id| {
            // P2-T6: as soon as a clip is verified, derive its jobs.
            let s = sched.clone();
            tokio::spawn(async move {
                if let Err(e) = s.reconcile_clip(id, priority::INGEST).await {
                    tracing::error!(clip = id, error = %e, "reconcile after ingest failed");
                }
            });
        };
        tracing::info!(root = %req.volume.root.display(), "ingest started");
        let mut paused = handle.events.subscribe();
        let mut r = ing.ingest(&req.volume, profile.as_ref(), &on_clip).await;
        // P9-T4: the card didn't fit and eviction is on: free that much, then try again
        // once (a paused import copied nothing, so re-running it is safe).
        if eviction.enabled
            && let (Ok(s), Some(storage)) = (&r, &deps.storage)
            && s.state == "paused_space"
        {
            let mut needed = None;
            while let Ok(ev) = paused.try_recv() {
                if let IngestEvent::PausedForSpace { needed_bytes, .. } = ev {
                    needed = Some(needed_bytes);
                }
            }
            if let Some(needed) = needed {
                match storage.make_room(needed).await {
                    Ok(freed) if freed > 0 => {
                        tracing::info!(freed, "evicted to make room; importing again");
                        r = ing.ingest(&req.volume, profile.as_ref(), &on_clip).await;
                    }
                    Ok(_) => tracing::warn!("nothing could be evicted to make room for the import"),
                    Err(e) => tracing::warn!(error = %format!("{e:#}"), "making room failed"),
                }
            }
        }
        match &r {
            Ok(s) => {
                tracing::info!(
                    ingest = s.ingest_id, state = %s.state, new = s.clips_new, existing = s.clips_existing,
                    copied = s.files_copied, skipped = s.files_skipped, dup = s.files_dup,
                    bytes = s.bytes_copied, secs = s.elapsed_s, "ingest finished"
                );
                for w in &s.warnings {
                    tracing::warn!(ingest = s.ingest_id, "{w}");
                }
                if s.state == "done" && !s.new_clip_ids.is_empty() {
                    tokio::spawn(announce_ready(
                        deps.db.clone(),
                        handle.events.clone(),
                        s.clone(),
                        stop.clone(),
                    ));
                }
            }
            Err(e) => tracing::warn!(error = %e, "ingest stopped"),
        }
        if let Some(reply) = req.reply {
            let _ = reply.send(r.map_err(|e| format!("{e:#}")));
        }
    }
    if let Some(t) = tools {
        t.exiftool.close().await;
    }
}

/// Keep [`IngestHandle::recent`] up to date.
async fn record_recent(
    mut rx: broadcast::Receiver<IngestEvent>,
    recent: Arc<std::sync::Mutex<Vec<IngestEvent>>>,
    mut stop: tokio::sync::watch::Receiver<bool>,
) {
    use broadcast::error::RecvError;
    loop {
        let ev = tokio::select! {
            r = rx.recv() => match r {
                Ok(ev) => ev,
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => return,
            },
            _ = stop.changed() => return,
        };
        let Ok(mut r) = recent.lock() else { return };
        push_recent(&mut r, ev);
    }
}

fn push_recent(r: &mut Vec<IngestEvent>, ev: IngestEvent) {
    let same_kind = |a: &IngestEvent| std::mem::discriminant(a) == std::mem::discriminant(&ev);
    match &ev {
        // A processing update or a `Ready` for an earlier import doesn't replace the
        // current one; anything else starts afresh at `Requested`.
        IngestEvent::Requested { .. } => r.clear(),
        IngestEvent::Progress { .. } | IngestEvent::Processing { .. } => {
            r.retain(|e| !same_kind(e))
        }
        _ => {}
    }
    r.push(ev);
    // Bounded whatever happens (a long run of events without a `Requested`).
    if r.len() > 32 {
        let extra = r.len() - 32;
        r.drain(..extra);
    }
}

/// Wait until every job for the new clips has run, then emit [`IngestEvent::Ready`].
async fn announce_ready(
    db: Db,
    events: broadcast::Sender<IngestEvent>,
    s: IngestSummary,
    mut stop: tokio::sync::watch::Receiver<bool>,
) {
    // Give the reconcile tasks a moment to create the jobs.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let mut last = None;
    loop {
        match ingest::pending_jobs(&db, &s.new_clip_ids).await {
            Ok((pending, failed)) if pending > 0 => {
                // The window's import indicator shows "Processing N clips…".
                if last != Some((pending, failed)) {
                    last = Some((pending, failed));
                    let _ = events.send(IngestEvent::Processing {
                        ingest_id: s.ingest_id,
                        clips: s.new_clip_ids.len(),
                        jobs_pending: pending,
                        jobs_failed: failed,
                    });
                }
            }
            Ok((_, failed)) => {
                let _ = events.send(IngestEvent::Ready {
                    ingest_id: s.ingest_id,
                    clips: s.new_clip_ids.len(),
                    days: s.days.clone(),
                    failed_jobs: failed,
                });
                return;
            }
            Err(e) => {
                tracing::warn!(error = %e, "checking ingest readiness");
                return;
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(2)) => {}
            _ = stop.changed() => return,
        }
    }
}

fn plural(n: usize, one: &str) -> String {
    if n == 1 {
        format!("1 {one}")
    } else {
        format!("{n} {one}s")
    }
}

fn minutes(secs: f64) -> String {
    let m = (secs / 60.0).round() as u64;
    if m == 0 {
        format!("{} s", secs.round() as u64)
    } else if m < 60 {
        format!("{m} min")
    } else {
        format!("{} h {} min", m / 60, m % 60)
    }
}

fn day_name(date: &str) -> String {
    chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d")
        .map(|d| d.format("%A %-d %b").to_string())
        .unwrap_or_else(|_| date.to_owned())
}

/// The OS notification for an event, if it deserves one: `(title, body)`.
pub fn notification_text(ev: &IngestEvent) -> Option<(String, String)> {
    match ev {
        IngestEvent::Finished { summary: s, .. } if s.clips_new > 0 => Some((
            "Dailies".into(),
            format!(
                "Imported {} ({}) from {}: processing…",
                plural(s.clips_new, "clip"),
                minutes(s.new_duration_s),
                s.source_name
            ),
        )),
        IngestEvent::Finished { summary: s, .. } if s.files_copied + s.files_adopted > 0 => Some((
            "Dailies".into(),
            format!(
                "Imported {} from {}",
                plural(s.files_copied + s.files_adopted, "file"),
                s.source_name
            ),
        )),
        IngestEvent::Finished { .. } => None, // re-inserted card, nothing new: stay quiet
        IngestEvent::PausedForSpace {
            needed_bytes,
            free_bytes,
            ..
        } => Some((
            "Dailies: import paused".into(),
            format!(
                "Not enough space on the library drive ({} needed, {} free). The card is untouched.",
                human_bytes(*needed_bytes),
                human_bytes(*free_bytes)
            ),
        )),
        IngestEvent::Failed { error, .. } => Some((
            "Dailies: import stopped".into(),
            if error.contains("went away") {
                "The card or camera was disconnected. Plug it back in to resume; nothing is lost."
                    .into()
            } else {
                error.clone()
            },
        )),
        IngestEvent::Ready {
            clips,
            days,
            failed_jobs,
            ..
        } => {
            let when = match days.as_slice() {
                [] => String::new(),
                [d] => format!("{}, ", day_name(d)),
                ds => format!("{} days, ", ds.len()),
            };
            let failed = if *failed_jobs > 0 {
                format!(" ({} need attention)", plural(*failed_jobs as usize, "job"))
            } else {
                String::new()
            };
            Some((
                "Dailies".into(),
                format!("Ready: {when}{}{failed}", plural(*clips, "clip")),
            ))
        }
        IngestEvent::Requested { .. }
        | IngestEvent::Started { .. }
        | IngestEvent::Progress { .. }
        | IngestEvent::Processing { .. } => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recent_keeps_the_latest_import_with_one_progress() {
        let mut r = Vec::new();
        let req = |root: &str| IngestEvent::Requested {
            root: root.into(),
            label: None,
            profile: "dji_pocket4p".into(),
        };
        let prog = |n| IngestEvent::Progress {
            ingest_id: 1,
            files_done: n,
            files_total: 9,
            clips_done: n,
            clips_total: 9,
            bytes_done: 0,
            bytes_to_copy: 0,
            current: String::new(),
            phase: "copying".into(),
            elapsed_ms: 0,
        };
        push_recent(&mut r, req("A"));
        push_recent(&mut r, prog(1));
        push_recent(&mut r, prog(2));
        assert_eq!(r.len(), 2);
        assert_eq!(r[1], prog(2));
        push_recent(&mut r, req("B"));
        assert_eq!(r, vec![req("B")]);
    }

    #[test]
    fn notification_texts() {
        let s = IngestSummary {
            clips_new: 17,
            new_duration_s: 312.0,
            source_name: "Pocket 4 Pro".into(),
            ..Default::default()
        };
        let (_, body) = notification_text(&IngestEvent::Finished {
            ingest_id: 1,
            summary: s,
        })
        .unwrap();
        assert_eq!(
            body,
            "Imported 17 clips (5 min) from Pocket 4 Pro: processing…"
        );
        assert!(
            notification_text(&IngestEvent::Finished {
                ingest_id: 1,
                summary: IngestSummary::default()
            })
            .is_none()
        );
        let (_, body) = notification_text(&IngestEvent::Ready {
            ingest_id: 1,
            clips: 17,
            days: vec!["2026-11-24".into()],
            failed_jobs: 0,
        })
        .unwrap();
        assert_eq!(body, "Ready: Tuesday 24 Nov, 17 clips");
    }
}
