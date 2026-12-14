//! Backup inside the service (P9-T1..T3): the upload loop, the library backup schedule,
//! connecting Drive, and restore (which runs while no service owns the library).
//!
//! Upload cycles run every `backup.interval_minutes` and right after an ingest finishes;
//! the library backup (DB snapshot, config, proxies, manifest) runs once an ingest's
//! clips are processed (`Ready`) and at least daily. The config is re-read each cycle, so
//! connecting Drive takes effect without a restart.
//!
//! Storage (P9-T4..T6): after every cycle (and on the same timer when no backup is
//! connected) the storage check measures free space and keeps the `low_disk` /
//! `unbacked_48h` alerts current; **only when eviction is switched on** (off by default,
//! D22) does it evict, oldest first, back up to the threshold. "Download original"
//! (rehydrate) and "Keep original on this computer" (pin) are here too.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dailies_backup::library::{self, LibraryBackupOptions};
use dailies_backup::purge;
use dailies_backup::rclone::Rclone;
use dailies_backup::restore::{RestoreOptions, RestoreReport};
use dailies_backup::setup::{self, ConnectDrive};
use dailies_backup::state::{self, Alert};
use dailies_backup::storage::{
    self, EvictReport, LogRow, Policy, RehydrateReport, RequiredOutputs, StoragePlan, SystemDisk,
};
use dailies_backup::upload::{self, Ctx, UploadOptions};
use dailies_backup::verify::{self, BackupCounts};
use dailies_backup::{BackupEvent, CycleReport, RcloneRemote, Remote};
use dailies_core::config::{BackupConfig, EvictionConfig};
use dailies_core::db::now_ms;
use dailies_core::sidecar::{self, Sidecar};
use dailies_core::{Config, Db, Library};
use serde::Serialize;
use tokio::sync::{Notify, broadcast, watch};

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupStatus {
    pub configured: bool,
    pub remote: String,
    pub remote_type: String,
    pub client_id: String,
    pub scope: String,
    pub running: bool,
    pub counts: BackupCounts,
    /// Seconds to upload what's pending at the last measured speed (None = unknown).
    pub eta_s: Option<f64>,
    pub speed_bps: Option<f64>,
    pub last_cycle: Option<CycleReport>,
    pub last_cycle_at: Option<i64>,
    pub last_snapshot: Option<String>,
    pub last_snapshot_at: Option<i64>,
    pub last_error: Option<String>,
    pub alerts: Vec<Alert>,
    /// P9-T4/T6: free space, threshold, eviction on/off, what would be evicted next.
    pub storage: Option<StoragePlan>,
    /// The last eviction pass (this run of the app).
    pub last_eviction: Option<EvictReport>,
    pub last_eviction_at: Option<i64>,
    /// Recent evictions and downloads (newest first).
    pub storage_log: Vec<LogRow>,
}

/// What turning eviction on would do now (P9-T4: shown before the user confirms).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EvictionChange {
    pub enabled: bool,
    /// False when the call only previewed (turning on without `confirm`).
    pub applied: bool,
    pub plan: StoragePlan,
}

/// What the last cycle did (in memory; the counts and alerts are in the DB).
#[derive(Default)]
struct Last {
    cycle: Option<CycleReport>,
    cycle_at: Option<i64>,
    snapshot: Option<String>,
    error: Option<String>,
    storage: Option<(i64, StoragePlan)>,
    eviction: Option<(i64, EvictReport)>,
}

struct Inner {
    config_dir: PathBuf,
    db: Db,
    library: Library,
    events: broadcast::Sender<BackupEvent>,
    kick: Notify,
    library_due: AtomicBool,
    running: AtomicBool,
    /// Serialises cycles with connect (which rewrites rclone's config).
    work: tokio::sync::Mutex<()>,
    rclone: tokio::sync::Mutex<Option<(String, Arc<Rclone>)>>,
    last: Mutex<Last>,
    /// Stages that read the original (telemetry, proxy, audio) at their current versions.
    required: RequiredOutputs,
    /// Serialises eviction passes and rehydrates (not with upload cycles, which can be
    /// long: the DB guards make concurrent uploads safe).
    storage: tokio::sync::Mutex<()>,
    /// Cleared the moment the user turns eviction off: a running pass stops before the
    /// next clip.
    evict_on: AtomicBool,
    /// Card cleanup confirmations handed out by the plan (P10-T6): token → offer.
    cleanup_offers: Mutex<std::collections::HashMap<String, CleanupOffer>>,
}

#[derive(Debug, Clone)]
struct CleanupOffer {
    card_id: i64,
    root: PathBuf,
    label: String,
    expires: i64,
}

/// What the "Clear this card" dialog shows (P10-T6). `confirm_token` is only present when
/// the card can be cleared; the second step needs it plus the card's label typed back.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CardCleanupOffer {
    pub plan: dailies_backup::card_cleanup::CleanupPlan,
    pub ok: bool,
    pub confirm_token: Option<String>,
    /// What the user types to confirm (the card's label, or its folder name).
    pub confirm_text: String,
    pub expires_at: Option<i64>,
}

/// How long the first confirmation stays valid.
pub const CLEANUP_OFFER_MS: i64 = 10 * 60 * 1000;

/// Handle to the backup worker. Cheap to clone.
#[derive(Clone)]
pub struct BackupHandle {
    inner: Arc<Inner>,
}

impl BackupHandle {
    pub fn subscribe(&self) -> broadcast::Receiver<BackupEvent> {
        self.inner.events.subscribe()
    }

    /// Run an upload cycle now.
    pub fn kick(&self) {
        self.inner.kick.notify_one();
    }

    /// Run an upload cycle and then the library backup.
    pub fn kick_library(&self) {
        self.inner.library_due.store(true, Ordering::SeqCst);
        self.inner.kick.notify_one();
    }

    pub async fn status(&self) -> anyhow::Result<BackupStatus> {
        let cfg = Config::load_or_init(&self.inner.config_dir)?;
        let b = &cfg.backup;
        let mut s = BackupStatus {
            configured: b.is_configured(),
            remote: b.rclone_remote.clone(),
            remote_type: b.remote_type.clone(),
            client_id: b.client_id.clone(),
            scope: b.scope.clone(),
            running: self.inner.running.load(Ordering::SeqCst),
            alerts: state::alerts(&self.inner.db).await?,
            ..Default::default()
        };
        {
            let l = self.inner.last.lock().unwrap();
            s.last_cycle = l.cycle.clone();
            s.last_cycle_at = l.cycle_at;
            s.last_snapshot = l.snapshot.clone();
            s.last_error = l.error.clone();
            if let Some((at, r)) = &l.eviction {
                s.last_eviction = Some(r.clone());
                s.last_eviction_at = Some(*at);
            }
        }
        // A disk that can't be measured shouldn't hide the rest of the status.
        s.storage = match self.storage_plan(&cfg, false).await {
            Ok(p) => Some(p),
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "storage plan");
                None
            }
        };
        s.storage_log = storage::recent_log(&self.inner.db, 20).await?;
        if s.configured {
            s.counts = verify::counts(&self.inner.db, &b.rclone_remote).await?;
            s.speed_bps = state::get(&self.inner.db, "upload_speed_bps")
                .await?
                .and_then(|v| v.parse::<f64>().ok())
                .filter(|v| *v > 0.0);
            s.eta_s = s.speed_bps.map(|bps| s.counts.bytes_pending as f64 / bps);
            s.last_snapshot_at = state::get(
                &self.inner.db,
                &format!("last_snapshot_at:{}", b.rclone_remote),
            )
            .await?
            .and_then(|v| v.parse().ok());
        }
        Ok(s)
    }

    fn policy(&self, cfg: &EvictionConfig) -> Policy {
        Policy::new(cfg, self.inner.required.clone())
    }

    /// The storage picture (cached for 30 s unless `fresh`).
    pub async fn storage_plan(&self, cfg: &Config, fresh: bool) -> anyhow::Result<StoragePlan> {
        if !fresh {
            let cached = self.inner.last.lock().unwrap().storage.clone();
            if let Some((at, p)) = cached
                && now_ms() - at < 30_000
                && p.enabled == cfg.eviction.enabled
            {
                return Ok(p);
            }
        }
        let remote = cfg
            .backup
            .is_configured()
            .then_some(cfg.backup.rclone_remote.as_str());
        let p = storage::plan(
            &self.inner.db,
            &self.inner.library,
            remote,
            &cfg.eviction,
            &self.policy(&cfg.eviction),
            &SystemDisk,
        )
        .await?;
        self.inner.last.lock().unwrap().storage = Some((now_ms(), p.clone()));
        Ok(p)
    }

    /// Settings → Storage → "Free up space automatically" (P9-T4, D22). Turning it **on**
    /// without `confirm` changes nothing and returns what would be evicted first; with
    /// `confirm` it is saved and a pass runs. Turning it **off** is immediate: a running
    /// pass stops before its next clip; evicted clips stay evicted (download them back
    /// with [`rehydrate`](Self::rehydrate)).
    pub async fn set_eviction(
        &self,
        enabled: bool,
        confirm: bool,
    ) -> anyhow::Result<EvictionChange> {
        let mut cfg = Config::load_or_init(&self.inner.config_dir)?;
        if !enabled {
            self.inner.evict_on.store(false, Ordering::SeqCst);
            cfg.eviction.enabled = false;
            cfg.save(&self.inner.config_dir)?;
            let plan = self.storage_plan(&cfg, true).await?;
            return Ok(EvictionChange {
                enabled: false,
                applied: true,
                plan,
            });
        }
        anyhow::ensure!(
            cfg.backup.is_configured(),
            "connect a backup first: only originals verified in the backup can be removed"
        );
        let mut preview = cfg.clone();
        preview.eviction.enabled = true;
        let plan = self.storage_plan(&preview, true).await?;
        if !confirm {
            return Ok(EvictionChange {
                enabled: cfg.eviction.enabled,
                applied: false,
                plan,
            });
        }
        cfg.eviction.enabled = true;
        cfg.save(&self.inner.config_dir)?;
        self.inner.evict_on.store(true, Ordering::SeqCst);
        self.kick();
        Ok(EvictionChange {
            enabled: true,
            applied: true,
            plan,
        })
    }

    /// The free-space threshold: evict below `min_free_percent` % of the volume or
    /// `min_free_bytes`, whichever is larger (D22 default: 15 % / 200 GB).
    pub async fn set_eviction_threshold(
        &self,
        min_free_percent: f64,
        min_free_bytes: u64,
    ) -> anyhow::Result<StoragePlan> {
        anyhow::ensure!(
            (0.0..=90.0).contains(&min_free_percent),
            "the percentage must be between 0 and 90"
        );
        let mut cfg = Config::load_or_init(&self.inner.config_dir)?;
        cfg.eviction.min_free_percent = min_free_percent;
        cfg.eviction.min_free_bytes = min_free_bytes;
        cfg.save(&self.inner.config_dir)?;
        self.kick();
        self.storage_plan(&cfg, true).await
    }

    /// The storage check, plus an eviction pass when it is on and space is low. Runs after
    /// every cycle; also callable on its own ("Check now").
    pub async fn storage_tick(&self) -> anyhow::Result<storage::TickReport> {
        let cfg = Config::load_or_init(&self.inner.config_dir)?;
        self.inner
            .evict_on
            .store(cfg.eviction.enabled, Ordering::SeqCst);
        let _g = self.inner.storage.lock().await;
        let policy = self.policy(&cfg.eviction);
        let on = || self.inner.evict_on.load(Ordering::SeqCst);
        let rep = if cfg.backup.is_configured() {
            let rc = self.rclone(&cfg).await?;
            let remote = RcloneRemote::new(rc, cfg.backup.rclone_remote.clone());
            let ctx = Ctx {
                db: &self.inner.db,
                library: &self.inner.library,
                remote: &remote,
                events: Some(&self.inner.events),
            };
            storage::tick(
                &self.inner.db,
                &self.inner.library,
                Some(&ctx),
                &cfg.eviction,
                &policy,
                &SystemDisk,
                Some(&self.inner.events),
                &on,
            )
            .await?
        } else {
            storage::tick(
                &self.inner.db,
                &self.inner.library,
                None,
                &cfg.eviction,
                &policy,
                &SystemDisk,
                Some(&self.inner.events),
                &on,
            )
            .await?
        };
        let mut l = self.inner.last.lock().unwrap();
        l.storage = Some((now_ms(), rep.plan.clone()));
        if let Some(p) = &rep.pass {
            l.eviction = Some((now_ms(), p.clone()));
        }
        Ok(rep)
    }

    /// Ingest pre-flight (P2-T2 / P9-T4): a card needs `needed_free` bytes free. With
    /// eviction **on**, evict (oldest first, fresh re-check) until that much is free and
    /// return the bytes freed; with it off, do nothing (the ingest pauses instead).
    pub async fn make_room(&self, needed_free: u64) -> anyhow::Result<u64> {
        let cfg = Config::load_or_init(&self.inner.config_dir)?;
        if !cfg.eviction.enabled || !cfg.backup.is_configured() {
            return Ok(0);
        }
        self.inner.evict_on.store(true, Ordering::SeqCst);
        let _g = self.inner.storage.lock().await;
        let rc = self.rclone(&cfg).await?;
        let remote = RcloneRemote::new(rc, cfg.backup.rclone_remote.clone());
        let ctx = Ctx {
            db: &self.inner.db,
            library: &self.inner.library,
            remote: &remote,
            events: Some(&self.inner.events),
        };
        let on = || self.inner.evict_on.load(Ordering::SeqCst);
        let rep = storage::run_pass(
            &ctx,
            &self.policy(&cfg.eviction),
            &SystemDisk,
            needed_free,
            &on,
            None,
        )
        .await?;
        tracing::info!(
            freed = rep.freed_bytes,
            evicted = rep.evicted.len(),
            "made room for an import"
        );
        let freed = rep.freed_bytes;
        let mut l = self.inner.last.lock().unwrap();
        l.eviction = Some((now_ms(), rep));
        l.storage = None;
        Ok(freed)
    }

    /// "Download original" (P9-T5) for these clips: every evicted card file comes back,
    /// re-verified by xxh3, and the clip is `present` again. Progress is broadcast as
    /// [`BackupEvent::RehydrateProgress`]. Failed jobs of stages that read the original
    /// (e.g. telemetry on a restored library) are retried afterwards. AI reprocessing
    /// never calls this (D17).
    pub async fn rehydrate(&self, clips: &[i64]) -> anyhow::Result<RehydrateReport> {
        let cfg = Config::load_or_init(&self.inner.config_dir)?;
        anyhow::ensure!(
            cfg.backup.is_configured(),
            "no backup is connected to download from"
        );
        let _g = self.inner.storage.lock().await;
        let rc = self.rclone(&cfg).await?;
        let remote = RcloneRemote::new(rc, cfg.backup.rclone_remote.clone());
        let ctx = Ctx {
            db: &self.inner.db,
            library: &self.inner.library,
            remote: &remote,
            events: Some(&self.inner.events),
        };
        let rep = storage::rehydrate(&ctx, clips, &SystemDisk, cfg.ingest.reserve_bytes).await?;
        let kinds = storage::ORIGINAL_STAGES
            .iter()
            .map(|s| format!("'{s}'"))
            .collect::<Vec<_>>()
            .join(",");
        for c in &rep.clips {
            let failed: Vec<i64> = sqlx::query_scalar(&format!(
                "SELECT id FROM jobs WHERE clip_id = ?1 AND state = 'failed' AND kind IN ({kinds})"
            ))
            .bind(c)
            .fetch_all(self.inner.db.pool())
            .await?;
            for j in failed {
                dailies_jobs::queue::retry_failed(&self.inner.db, j).await?;
            }
        }
        self.inner.last.lock().unwrap().storage = None;
        Ok(rep)
    }

    /// Re-check the backup of `clips` against the remote now (D78): every card file's
    /// copy must exist with its MD5 and size. No backup connected (or unreachable): the
    /// clips count as not backed up.
    pub async fn check_backups(&self, clips: &[i64]) -> anyhow::Result<purge::BackupCheck> {
        let cfg = Config::load_or_init(&self.inner.config_dir)?;
        if !cfg.backup.is_configured() {
            return purge::check_backups(&self.inner.db, None, clips).await;
        }
        let rc = match self.rclone(&cfg).await {
            Ok(rc) => rc,
            Err(e) => {
                let mut c = purge::check_backups(&self.inner.db, None, clips).await?;
                c.remote_error = Some(format!("the backup can't be reached: {e:#}"));
                return Ok(c);
            }
        };
        let remote = RcloneRemote::new(rc, cfg.backup.rclone_remote.clone());
        purge::check_backups(&self.inner.db, Some(&remote), clips).await
    }

    /// Delete the footage of clips already in Recently deleted (D78), each right after a
    /// fresh backup re-check; a clip that isn't verified now is only deleted when it is in
    /// `only_copy_ok` (the user typed the confirmation for it). Returns per clip what
    /// happened and whether it was backed up.
    pub async fn purge(
        &self,
        clips: &[i64],
        only_copy_ok: &std::collections::HashSet<i64>,
    ) -> anyhow::Result<Vec<(i64, purge::PurgeOutcome)>> {
        let cfg = Config::load_or_init(&self.inner.config_dir)?;
        let _g = self.inner.storage.lock().await;
        let remote = if cfg.backup.is_configured() {
            match self.rclone(&cfg).await {
                Ok(rc) => Some(RcloneRemote::new(rc, cfg.backup.rclone_remote.clone())),
                Err(e) => {
                    tracing::warn!(error = %format!("{e:#}"), "backup unreachable; deleting only clips confirmed as the only copy");
                    None
                }
            }
        } else {
            None
        };
        let remote_id = remote.as_ref().map(|r| r.id().to_owned());
        let mut out = Vec::new();
        for &c in clips {
            let check = purge::check_backups(
                &self.inner.db,
                remote.as_ref().map(|r| r as &dyn dailies_backup::Remote),
                &[c],
            )
            .await?;
            let backed = check.backed_up.get(&c).copied().unwrap_or(false);
            if !backed && !only_copy_ok.contains(&c) {
                out.push((
                    c,
                    purge::PurgeOutcome::Skipped {
                        reason: match &check.remote_error {
                            Some(e) => format!("not deleted: {e}"),
                            None => "not deleted: its backup copy is not verified (any more), and deleting the only copy wasn't confirmed for it".into(),
                        },
                    },
                ));
                continue;
            }
            let o = purge::purge_clip(
                &self.inner.db,
                &self.inner.library,
                remote_id.as_deref(),
                c,
                None,
            )
            .await?;
            out.push((c, o));
        }
        self.inner.last.lock().unwrap().storage = None;
        Ok(out)
    }

    /// "Keep original on this computer" (`clips.pinned`): never evicted (D63).
    pub async fn set_keep_local(&self, clips: &[i64], keep: bool) -> anyhow::Result<u64> {
        let n = storage::set_pinned(&self.inner.db, clips, keep).await?;
        self.inner.last.lock().unwrap().storage = None;
        Ok(n)
    }

    /// "Connect Google Drive" (P9-T1). `on_url` gets the sign-in link.
    pub async fn connect_drive(
        &self,
        req: ConnectDrive,
        on_url: &(dyn Fn(&str) + Send + Sync),
    ) -> anyhow::Result<BackupConfig> {
        let _g = self.inner.work.lock().await;
        self.stop_rclone().await;
        let cfg = Config::load_or_init(&self.inner.config_dir)?;
        let exe = sidecar::locate(Sidecar::Rclone, &cfg)?;
        let exists = setup::backup_exists(&self.inner.db, &cfg.backup).await?;
        let b = setup::connect_drive(&self.inner.config_dir, exe, &req, exists, on_url).await?;
        drop(_g);
        self.kick_library();
        Ok(b)
    }

    /// Back up to a folder (external disk, NAS share; also what the tests use).
    pub async fn connect_folder(&self, folder: &Path) -> anyhow::Result<BackupConfig> {
        let _g = self.inner.work.lock().await;
        self.stop_rclone().await;
        let cfg = Config::load_or_init(&self.inner.config_dir)?;
        let exe = sidecar::locate(Sidecar::Rclone, &cfg)?;
        let b =
            setup::connect_folder(&self.inner.config_dir, exe, "dailies-folder", folder).await?;
        drop(_g);
        self.kick_library();
        Ok(b)
    }

    async fn stop_rclone(&self) {
        if let Some((_, rc)) = self.inner.rclone.lock().await.take() {
            rc.shutdown().await;
        }
    }

    // ---- P10-T6: optional card cleanup (off by default, double confirmation) ----

    /// Step 1: check the card at `root` (fresh: local hashes and the backup, now) and, if
    /// it can be cleared, hand out a one-time confirmation token.
    pub async fn card_cleanup_plan(&self, root: &Path) -> anyhow::Result<CardCleanupOffer> {
        let cfg = Config::load_or_init(&self.inner.config_dir)?;
        anyhow::ensure!(
            cfg.ingest.offer_card_cleanup,
            "card cleanup is off (Settings → Import → Offer to clear cards)"
        );
        anyhow::ensure!(
            cfg.backup.is_configured(),
            "connect a backup first: a card is only cleared once every clip is in the backup"
        );
        let v = dailies_ingest::volume::describe(root);
        let card_id: Option<i64> = sqlx::query_scalar(
            "SELECT id FROM cards WHERE serial IS ?1 AND volume_label IS ?2 ORDER BY id DESC LIMIT 1",
        )
        .bind(&v.serial)
        .bind(&v.label)
        .fetch_optional(self.inner.db.pool())
        .await?;
        let Some(card_id) = card_id else {
            anyhow::bail!("this card was never imported into this library");
        };
        let _g = self.inner.storage.lock().await;
        let rc = self.rclone(&cfg).await?;
        let remote = RcloneRemote::new(rc, cfg.backup.rclone_remote.clone());
        let ctx = Ctx {
            db: &self.inner.db,
            library: &self.inner.library,
            remote: &remote,
            events: Some(&self.inner.events),
        };
        let plan = dailies_backup::card_cleanup::plan(&ctx, card_id, root).await?;
        let confirm_text = plan
            .label
            .clone()
            .or_else(|| v.label.clone())
            .unwrap_or_else(|| root.display().to_string());
        let ok = plan.ok();
        let (token, expires) = if ok {
            let t = dailies_core::fsutil::random_token();
            let exp = now_ms() + CLEANUP_OFFER_MS;
            let mut offers = self.inner.cleanup_offers.lock().unwrap();
            offers.retain(|_, o| o.expires > now_ms());
            offers.insert(
                t.clone(),
                CleanupOffer {
                    card_id,
                    root: root.to_owned(),
                    label: confirm_text.clone(),
                    expires: exp,
                },
            );
            (Some(t), Some(exp))
        } else {
            (None, None)
        };
        Ok(CardCleanupOffer {
            plan,
            ok,
            confirm_token: token,
            confirm_text,
            expires_at: expires,
        })
    }

    /// Step 2: the token from step 1 plus the card's label typed by the user. Every check
    /// runs again before anything is deleted.
    pub async fn card_cleanup_clear(
        &self,
        token: &str,
        typed: &str,
    ) -> anyhow::Result<dailies_backup::card_cleanup::CleanupReport> {
        let cfg = Config::load_or_init(&self.inner.config_dir)?;
        anyhow::ensure!(cfg.ingest.offer_card_cleanup, "card cleanup is off");
        let offer = self.inner.cleanup_offers.lock().unwrap().remove(token);
        let Some(offer) = offer else {
            anyhow::bail!("this confirmation is unknown or was already used; check the card again");
        };
        anyhow::ensure!(
            offer.expires > now_ms(),
            "the confirmation expired; check the card again"
        );
        anyhow::ensure!(
            typed.trim() == offer.label,
            "type the card's name exactly ({}) to confirm",
            offer.label
        );
        let _g = self.inner.storage.lock().await;
        let rc = self.rclone(&cfg).await?;
        let remote = RcloneRemote::new(rc, cfg.backup.rclone_remote.clone());
        let ctx = Ctx {
            db: &self.inner.db,
            library: &self.inner.library,
            remote: &remote,
            events: Some(&self.inner.events),
        };
        dailies_backup::card_cleanup::clear(&ctx, offer.card_id, &offer.root, None).await
    }

    /// The rclone daemon for the current config (recreated if bwlimit changed).
    async fn rclone(&self, cfg: &Config) -> anyhow::Result<Arc<Rclone>> {
        let mut g = self.inner.rclone.lock().await;
        let key = cfg.backup.bwlimit.clone();
        if let Some((k, rc)) = g.as_ref()
            && *k == key
        {
            return Ok(rc.clone());
        }
        if let Some((_, old)) = g.take() {
            old.shutdown().await;
        }
        let exe = sidecar::locate(Sidecar::Rclone, cfg)?;
        let rc = Arc::new(setup::rclone_for(
            &self.inner.config_dir,
            exe,
            &cfg.backup.bwlimit,
        ));
        *g = Some((key, rc.clone()));
        Ok(rc)
    }

    /// One cycle (and the library backup if due). Public for `dailiesd backup now`.
    pub async fn run_once(&self, with_library: bool) -> anyhow::Result<Option<CycleReport>> {
        self.run_once_with(with_library, false).await
    }

    /// "Purge now" (P6-T5): a fresh library snapshot, then every older snapshot is deleted
    /// from the backup (normally they age out over up to 8 weeks). Used after "forget this
    /// person". Does nothing when no backup is configured.
    pub async fn purge_old_snapshots(&self) -> anyhow::Result<Option<CycleReport>> {
        self.run_once_with(true, true).await
    }

    async fn run_once_with(
        &self,
        with_library: bool,
        purge: bool,
    ) -> anyhow::Result<Option<CycleReport>> {
        let _g = self.inner.work.lock().await;
        let cfg = Config::load_or_init(&self.inner.config_dir)?;
        if !cfg.backup.is_configured() {
            drop(_g);
            // No backup: the storage check still warns about low disk space.
            if let Err(e) = self.storage_tick().await {
                tracing::warn!(error = %format!("{e:#}"), "storage check failed");
            }
            return Ok(None);
        }
        self.inner.running.store(true, Ordering::SeqCst);
        let r = self.cycle(&cfg, with_library, purge).await;
        self.inner.running.store(false, Ordering::SeqCst);
        drop(_g);
        // P9-T4: after the uploads (newly verified clips may now be evictable).
        if let Err(e) = self.storage_tick().await {
            tracing::warn!(error = %format!("{e:#}"), "storage check failed");
        }
        let mut l = self.inner.last.lock().unwrap();
        match &r {
            Ok(rep) => {
                l.cycle = Some(rep.0.clone());
                l.cycle_at = Some(now_ms());
                if let Some(s) = &rep.1 {
                    l.snapshot = Some(s.clone());
                }
                l.error = rep.0.aborted.clone();
            }
            Err(e) => l.error = Some(format!("{e:#}")),
        }
        r.map(|(c, _)| Some(c))
    }

    async fn cycle(
        &self,
        cfg: &Config,
        with_library: bool,
        purge: bool,
    ) -> anyhow::Result<(CycleReport, Option<String>)> {
        let rc = self.rclone(cfg).await?;
        let remote = RcloneRemote::new(rc, cfg.backup.rclone_remote.clone());
        let ctx = Ctx {
            db: &self.inner.db,
            library: &self.inner.library,
            remote: &remote,
            events: Some(&self.inner.events),
        };
        let opts = UploadOptions {
            audit_every: Duration::from_secs(cfg.backup.audit_hours.max(1) * 3600),
            ..Default::default()
        };
        let rep = upload::run_cycle(&ctx, &opts).await?;
        let mut snap = None;
        if rep.aborted.is_none() && cfg.backup.library {
            let last: Option<i64> = state::get(
                &self.inner.db,
                &format!("last_snapshot_at:{}", cfg.backup.rclone_remote),
            )
            .await?
            .and_then(|v| v.parse().ok());
            let daily = last.is_none_or(|t| now_ms() - t >= 24 * 3600 * 1000);
            if with_library || self.inner.library_due.swap(false, Ordering::SeqCst) || daily {
                let mut o = LibraryBackupOptions::new(&self.inner.config_dir);
                o.purge_old = purge;
                o.vector_every =
                    Duration::from_secs(cfg.backup.vector_snapshot_days.max(1) * 24 * 3600);
                let lr = library::run_library_backup(&ctx, &o).await?;
                tracing::info!(snapshot = %lr.snapshot.path, secs = lr.elapsed_s, "library backed up");
                snap = Some(lr.snapshot.path);
            }
        }
        Ok((rep, snap))
    }
}

/// Start the backup loop.
pub fn start(
    config_dir: PathBuf,
    db: Db,
    library: Library,
    registry: &dailies_jobs::Registry,
    mut stop: watch::Receiver<bool>,
) -> (BackupHandle, tokio::task::JoinHandle<()>) {
    let evict_on = Config::load_or_init(&config_dir)
        .map(|c| c.eviction.enabled)
        .unwrap_or(false);
    let (events, _) = broadcast::channel(4096);
    let handle = BackupHandle {
        inner: Arc::new(Inner {
            config_dir,
            db,
            library,
            events,
            kick: Notify::new(),
            library_due: AtomicBool::new(false),
            running: AtomicBool::new(false),
            work: tokio::sync::Mutex::new(()),
            rclone: tokio::sync::Mutex::new(None),
            last: Mutex::new(Last::default()),
            required: RequiredOutputs::from_registry(registry),
            storage: tokio::sync::Mutex::new(()),
            cleanup_offers: Mutex::new(std::collections::HashMap::new()),
            evict_on: AtomicBool::new(evict_on),
        }),
    };
    let h = handle.clone();
    let task = tokio::spawn(async move {
        // First cycle shortly after start-up (don't compete with the launch itself).
        let mut wait = Duration::from_secs(20);
        loop {
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                _ = h.inner.kick.notified() => {}
                _ = stop.changed() => break,
            }
            let interval = Config::load_or_init(&h.inner.config_dir)
                .map(|c| c.backup.interval_minutes.max(1))
                .unwrap_or(15);
            wait = Duration::from_secs(interval * 60);
            let run = h.run_once(false);
            tokio::select! {
                r = run => if let Err(e) = r {
                    tracing::warn!(error = %format!("{e:#}"), "backup cycle failed");
                },
                _ = stop.changed() => break,
            }
        }
        h.stop_rclone().await;
    });
    (handle, task)
}

/// Restore a library from the configured remote into the configured (empty) library
/// root. Run while **no** service owns the library (the app stops its service first).
pub async fn restore_library(
    config_dir: &Path,
    opts: &RestoreOptions,
) -> anyhow::Result<RestoreReport> {
    let cfg = Config::load_or_init(config_dir)?;
    anyhow::ensure!(
        cfg.backup.is_configured(),
        "connect Google Drive (with the same OAuth client as the backup) first"
    );
    let library = Library::new(&cfg.library_root);
    library.create_tree()?;
    // Same lock as the service: never restore under a running app.
    let _lock = crate::take_library_lock(&library).map_err(|e| anyhow::anyhow!("{e}"))?;
    let exe = sidecar::locate(Sidecar::Rclone, &cfg)?;
    let rc = Arc::new(setup::rclone_for(config_dir, exe, &cfg.backup.bwlimit));
    let remote = RcloneRemote::new(rc.clone(), cfg.backup.rclone_remote.clone());
    let tools = crate::ingest::locate_tools(&cfg).ok();
    let r =
        dailies_backup::restore::restore(config_dir, &library, &remote, tools.clone(), opts).await;
    rc.shutdown().await;
    if let Some(t) = tools {
        t.exiftool.close().await;
    }
    Ok(r?)
}
