//! Shared test harness: a library ingested from the synthetic fake card, a local rclone
//! remote (an `alias` to a temp folder, same code path as Drive), and a fault-injecting
//! remote wrapper used to try to break the safety rules.
#![allow(dead_code)]

pub mod compare;
pub mod fake;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use async_trait::async_trait;
use dailies_backup::rclone::Rclone;
use dailies_backup::remote::{About, ErrorKind, ProgressFn};
use dailies_backup::{RcloneRemote, Remote, RemoteEntry, RemoteError, setup};
use dailies_core::sidecar::{self, Sidecar, exiftool::ExifTool};
use dailies_core::{Config, Db, Library};
use dailies_ingest::copy::Faults;
use dailies_ingest::source::DjiPocket4Pro;
use dailies_ingest::timing::Zone;
use dailies_ingest::{IngestSettings, IngestSummary, Ingestor, Tools, VolumeInfo};

pub fn fake_card() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../dailies-ingest/tests/fixtures/fake-card")
}

pub fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap().flatten() {
        let p = e.path();
        let dst = to.join(e.file_name());
        if p.is_dir() {
            copy_tree(&p, &dst);
        } else {
            std::fs::copy(&p, &dst).unwrap();
        }
    }
}

pub fn rclone_exe() -> Option<PathBuf> {
    sidecar::locate(Sidecar::Rclone, &Config::default()).ok()
}

pub fn tools() -> Option<Tools> {
    let cfg = Config::default();
    let et = sidecar::locate(Sidecar::ExifTool, &cfg).ok()?;
    let fp = sidecar::locate(Sidecar::Ffprobe, &cfg).ok()?;
    Some(Tools {
        exiftool: Arc::new(ExifTool::new(et)),
        ffprobe: fp,
        ffmpeg: sidecar::locate(Sidecar::Ffmpeg, &cfg).ok(),
    })
}

/// The config the test stages run with: defaults, plus the real models folder (read only)
/// when it exists, so the audio stages can run (M3).
pub fn stage_config() -> Config {
    let mut cfg = Config::default();
    if let Some(home) = directories::UserDirs::new() {
        let d = home.home_dir().join("DailiesLibrary").join("models");
        if d.is_dir() {
            cfg.models.dir = Some(d);
        }
    }
    cfg
}

/// Whether transcription and diarization can run here (sidecars + models present).
pub fn ai_available(cfg: &Config) -> bool {
    let a = &cfg.audio;
    cfg.models.dir.is_some()
        && [
            &a.whisper_model,
            &a.vad_model,
            &a.segmentation_model,
            &a.embedding_model,
        ]
        .iter()
        .all(|m| cfg.model_path(m).is_file())
        && sidecar::locate(Sidecar::WhisperServer, cfg).is_ok()
        && sidecar::locate_sherpa_onnx(cfg).is_ok()
}

/// A library (config dir + library root) under `dir`.
pub struct Site {
    pub config_dir: PathBuf,
    pub library: Library,
    pub db: Db,
}

impl Site {
    pub async fn new(dir: &Path) -> Site {
        let config_dir = dir.join("cfg");
        std::fs::create_dir_all(&config_dir).unwrap();
        let root = dir.join("lib");
        std::fs::write(
            config_dir.join("config.toml"),
            format!(
                "library_root = {:?}\ntimezone = \"America/Los_Angeles\"\n",
                root.to_str().unwrap()
            ),
        )
        .unwrap();
        let (_, library) = dailies_core::bootstrap(&config_dir).unwrap();
        let db = Db::open(&library).await.unwrap();
        Site {
            config_dir,
            library,
            db,
        }
    }

    /// Config dir + empty library root, no DB opened (a restore target).
    pub fn bare(dir: &Path) -> (PathBuf, Library) {
        let config_dir = dir.join("cfg");
        std::fs::create_dir_all(&config_dir).unwrap();
        let root = dir.join("lib");
        std::fs::write(
            config_dir.join("config.toml"),
            format!("library_root = {:?}\n", root.to_str().unwrap()),
        )
        .unwrap();
        let (_, library) = dailies_core::bootstrap(&config_dir).unwrap();
        (config_dir, library)
    }

    pub async fn ingest(&self, card: &Path, tools: &Tools) -> IngestSummary {
        let (tx, _rx) = tokio::sync::broadcast::channel(4096);
        let ing = Ingestor {
            db: self.db.clone(),
            library: self.library.clone(),
            tools: tools.clone(),
            settings: IngestSettings {
                zone: Zone::parse("America/Los_Angeles").unwrap(),
                ..Default::default()
            },
            faults: Arc::new(Faults::default()),
            events: tx,
        };
        let v = VolumeInfo {
            root: card.to_owned(),
            label: Some("Pocket4P".into()),
            serial: Some("31E1D9D7".into()),
            filesystem: Some("exFAT".into()),
        };
        let s = ing.ingest(&v, &DjiPocket4Pro, &|_| {}).await.unwrap();
        assert_eq!(s.state, "done", "{s:?}");
        s
    }

    /// Run the stages that exist at this milestone through the real scheduler: telemetry
    /// (M1), proxy and thumbs (M2), audio (M3) and, when the Whisper/sherpa runtimes and
    /// models are installed ([`ai_config`]), transcribe and diarize (M3) and voice clusters
    /// (M5); scenes, keyframes, captions, embeddings, events and day summaries (M4). The VLM and the text
    /// embedder are a fake OpenAI-compatible server (`dailies_ai::fake`, deterministic
    /// answers), SigLIP is the real model when installed. Like the service, it first drops
    /// orphan vectors and re-queues clips whose vectors are missing (a restore brings a
    /// weekly vectors snapshot back with a daily DB snapshot).
    pub async fn run_stages(&self) {
        use dailies_jobs::{Registry, Scheduler, SchedulerConfig, Stage};
        let mut cfg = stage_config();
        let fake = dailies_ai::fake::start().await;
        cfg.models.llm_base_url = Some(fake.url.clone());
        cfg.vision.embed_base_url = Some(fake.url.clone());
        let looks: dailies_media::SharedLooks = Arc::new(std::sync::RwLock::new(cfg.looks.clone()));
        let mut stages: Vec<Arc<dyn Stage>> = vec![
            Arc::new(dailies_ingest::telemetry::TelemetryStage),
            Arc::new(dailies_media::ProxyStage::new(&cfg)),
            Arc::new(dailies_media::ThumbsStage::new(&cfg, looks)),
            Arc::new(dailies_media::AudioStage::new(&cfg)),
        ];
        // Without the Whisper/sherpa runtime these apply to no clip (no jobs).
        let tr = Arc::new(dailies_ai::TranscribeStage::new(&cfg));
        let whisper = Some(tr.clone());
        let with_tr = tr.unavailable().is_none();
        stages.push(tr);
        let di = Arc::new(dailies_ai::DiarizeStage::new(&cfg));
        // M5: voice clusters and links (P4-T4).
        stages.push(Arc::new(dailies_ai::VoicesStage::new(
            &cfg,
            dailies_ai::Voices::new(&cfg.voices),
            di.available(),
        )));
        stages.push(di);
        let llm = dailies_ai::SharedLlm::new(&cfg, self.library.logs_dir());
        let embed = dailies_ai::EmbedModels::new(&cfg, self.library.logs_dir());
        stages.push(Arc::new(dailies_media::SegmentStage::new(&cfg)));
        stages.push(Arc::new(dailies_media::KeyframesStage::new(&cfg)));
        stages.push(Arc::new(dailies_ai::CaptionStage::new(
            &cfg,
            llm.clone(),
            with_tr,
        )));
        stages.push(Arc::new(dailies_ai::EmbedStage::new(
            &cfg,
            embed.clone(),
            true,
            with_tr,
        )));
        stages.push(Arc::new(dailies_ai::DayStage::new(
            &cfg,
            llm.clone(),
            embed.clone(),
            true,
        )));
        dailies_ai::embed::reconcile_vectors(&self.db, &embed)
            .await
            .unwrap();
        dailies_ai::days::sweep(&self.db).await.unwrap();
        let reg = Registry::new(stages).unwrap();
        let sched = Scheduler::start(
            self.db.clone(),
            self.library.clone(),
            reg,
            SchedulerConfig::default(),
            dailies_jobs::power::system(),
        )
        .await
        .unwrap();
        sched
            .wait_idle(std::time::Duration::from_secs(1200))
            .await
            .unwrap();
        sched.shutdown().await;
        if let Some(w) = whisper.and_then(|t| t.whisper()) {
            w.stop().await;
        }
        let failed: Vec<(i64, String, Option<String>)> =
            sqlx::query_as("SELECT clip_id, kind, last_error FROM jobs WHERE state = 'failed'")
                .fetch_all(self.db.pool())
                .await
                .unwrap();
        assert!(failed.is_empty(), "stage jobs failed: {failed:?}");
    }

    pub async fn scalar(&self, sql: &str) -> i64 {
        sqlx::query_scalar(sql)
            .fetch_one(self.db.pool())
            .await
            .unwrap()
    }
}

/// A folder remote through rclone (`alias` → `<dir>/remote-store`), connected with the
/// real setup code. Returns the remote and the folder it writes into.
pub async fn folder_remote(
    site_cfg: &Path,
    dir: &Path,
    name: &str,
) -> (Arc<Rclone>, RcloneRemote, PathBuf) {
    let exe = rclone_exe().expect("rclone");
    let store = dir.join(format!("{name}-store"));
    let b = setup::connect_folder(site_cfg, exe.clone(), name, &store)
        .await
        .unwrap();
    let rc = Arc::new(setup::rclone_for(site_cfg, exe, ""));
    let remote = RcloneRemote::new(rc.clone(), b.rclone_remote);
    (rc, remote, store.join("Dailies"))
}

/// The same remote opened from another machine's config dir (restore side).
pub async fn same_folder_remote(
    cfg_dir: &Path,
    store_parent: &Path,
    name: &str,
) -> (Arc<Rclone>, RcloneRemote) {
    let exe = rclone_exe().expect("rclone");
    let b = setup::connect_folder(cfg_dir, exe.clone(), name, store_parent)
        .await
        .unwrap();
    let rc = Arc::new(setup::rclone_for(cfg_dir, exe, ""));
    (rc.clone(), RcloneRemote::new(rc, b.rclone_remote))
}

/// Wraps a real remote and lies or fails on demand.
pub struct Faulty<R: Remote> {
    pub inner: R,
    /// Upload reports success without doing anything.
    pub upload_noop: AtomicBool,
    /// Fail the next N uploads with a transient (network) error.
    pub fail_uploads: AtomicU32,
    /// Every call fails with an auth error (revoked token).
    pub auth_broken: AtomicBool,
    /// `stat`/`list` report this MD5 for every file (`Some(None)` = no MD5 at all).
    pub md5_override: Mutex<Option<Option<String>>>,
    /// `stat`/`list` report sizes off by one.
    pub size_lie: AtomicBool,
}

impl<R: Remote> Faulty<R> {
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            upload_noop: AtomicBool::new(false),
            fail_uploads: AtomicU32::new(0),
            auth_broken: AtomicBool::new(false),
            md5_override: Mutex::new(None),
            size_lie: AtomicBool::new(false),
        }
    }
    fn auth(&self) -> Result<(), RemoteError> {
        if self.auth_broken.load(Ordering::SeqCst) {
            return Err(RemoteError::new(
                ErrorKind::Auth,
                "couldn't fetch token: invalid_grant: Token has been expired or revoked.",
            ));
        }
        Ok(())
    }
    fn doctor(&self, mut e: RemoteEntry) -> RemoteEntry {
        if let Some(m) = self.md5_override.lock().unwrap().clone() {
            e.md5 = m;
        }
        if self.size_lie.load(Ordering::SeqCst) {
            e.size += 1;
        }
        e
    }
}

#[async_trait]
impl<R: Remote> Remote for Faulty<R> {
    fn id(&self) -> &str {
        self.inner.id()
    }
    async fn upload(&self, local: &Path, rel: &str, p: ProgressFn<'_>) -> Result<(), RemoteError> {
        self.auth()?;
        if self
            .fail_uploads
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
        {
            return Err(RemoteError::new(
                ErrorKind::Transient,
                "connection reset by peer (simulated)",
            ));
        }
        if self.upload_noop.load(Ordering::SeqCst) {
            return Ok(());
        }
        self.inner.upload(local, rel, p).await
    }
    async fn stat(&self, rel: &str) -> Result<Option<RemoteEntry>, RemoteError> {
        self.auth()?;
        Ok(self.inner.stat(rel).await?.map(|e| self.doctor(e)))
    }
    async fn list(&self, dir: &str) -> Result<Vec<RemoteEntry>, RemoteError> {
        self.auth()?;
        Ok(self
            .inner
            .list(dir)
            .await?
            .into_iter()
            .map(|e| self.doctor(e))
            .collect())
    }
    async fn download(&self, rel: &str, dest: &Path, p: ProgressFn<'_>) -> Result<(), RemoteError> {
        self.auth()?;
        self.inner.download(rel, dest, p).await
    }
    async fn copy_dir_up(&self, local: &Path, dir: &str) -> Result<(), RemoteError> {
        self.auth()?;
        self.inner.copy_dir_up(local, dir).await
    }
    async fn copy_dir_down(&self, dir: &str, local: &Path) -> Result<(), RemoteError> {
        self.auth()?;
        self.inner.copy_dir_down(dir, local).await
    }
    async fn delete_file(&self, rel: &str) -> Result<(), RemoteError> {
        self.auth()?;
        self.inner.delete_file(rel).await
    }
    async fn about(&self) -> Result<About, RemoteError> {
        self.auth()?;
        self.inner.about().await
    }
}

/// Upload options for tests: no backoff, audit on every cycle.
pub fn fast_opts() -> dailies_backup::UploadOptions {
    dailies_backup::UploadOptions {
        audit_every: std::time::Duration::ZERO,
        backoff_base: std::time::Duration::ZERO,
        backoff_max: std::time::Duration::ZERO,
        max_consecutive_transient: 3,
    }
}

pub fn ctx<'a>(site: &'a Site, remote: &'a dyn Remote) -> dailies_backup::upload::Ctx<'a> {
    dailies_backup::upload::Ctx {
        db: &site.db,
        library: &site.library,
        remote,
        events: None,
    }
}

/// Card-role files, verified rows on `remote`.
pub async fn verified_count(db: &Db, remote: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM backups WHERE remote = ?1 AND verified_at IS NOT NULL")
        .bind(remote)
        .fetch_one(db.pool())
        .await
        .unwrap()
}

pub const CARD_FILES_SQL: &str =
    "SELECT count(*) FROM clip_files WHERE role IN ('original','lrf','aac','thm','scr','other')";
