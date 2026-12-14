//! The core service (D9), hosted inside the Tauri process or by the headless `dailiesd`.
//!
//! [`Service::start`] loads the config, takes the library lock (one owner per library),
//! opens the DB, starts the job scheduler and the loopback HTTP listener.

pub mod backup;
pub mod catalog;
pub mod curation;
pub mod demo;
pub mod diagnostics;
pub mod editing;
pub mod http;
pub mod hybrid;
pub mod ingest;
pub mod integrity;
pub mod logging;
pub mod mobile;
pub mod mobile_api;
pub mod mobile_shell;
pub mod model_downloads;
pub mod people;
pub mod reprocess;
pub mod setup;
pub mod trash;
pub mod views;

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dailies_core::{Config, Db, Library, config, fsutil};
use dailies_jobs::{Registry, Scheduler, SchedulerConfig, Stage};
use tokio::sync::watch;

pub use backup::BackupHandle;
pub use dailies_backup::BackupEvent;
pub use dailies_ingest::color::Profile as ColorProfile;
pub use dailies_ingest::{IngestEvent, IngestSummary};
pub use dailies_jobs::JobEvent;
/// Search (Phase 7): `dailies_service::search::search(db, &SearchRequest)`.
pub use dailies_search as search;
pub use ingest::{IngestHandle, IngestRequestError, notification_text};

/// File in the config dir that tells local clients (CLI, `dailies-mcp-stdio`) where the
/// running service listens. Holds no secrets. Removed at shutdown.
pub const SERVICE_INFO_FILE: &str = "service.json";

/// File in the config dir that tells `dailies-mcp-stdio` how to start the service when it
/// isn't running (P8-T1): `{"exe": "...", "args": [...]}`. Written by the host at start-up
/// and kept after shutdown. Holds no secrets.
pub const LAUNCH_INFO_FILE: &str = "launch.json";

/// How to start this service's host again (the app minimised to the tray, or `dailiesd`).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Launcher {
    pub exe: PathBuf,
    #[serde(default)]
    pub args: Vec<String>,
    /// Keep an existing `launch.json` (a headless `dailiesd` must not replace the app's).
    #[serde(skip)]
    pub only_if_missing: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum StartError {
    #[error("another Dailies process already owns the library at {0}")]
    AlreadyRunning(PathBuf),
    #[error("could not listen on 127.0.0.1:{port}: {source}")]
    Bind { port: u16, source: std::io::Error },
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

pub struct ServiceOptions {
    pub config_dir: PathBuf,
    /// Exact webview origins allowed to load media (see [`webview_origins`]).
    pub allowed_origins: Vec<String>,
    /// Stages beyond the built-in ones (tests, the demo stage).
    pub extra_stages: Vec<Arc<dyn Stage>>,
    /// Override the configured HTTP port (tests use 0).
    pub http_port: Option<u16>,
    pub scheduler: Option<SchedulerConfig>,
    /// Recorded in [`LAUNCH_INFO_FILE`] so the stdio MCP shim can start the host.
    pub launcher: Option<Launcher>,
    /// Override `[mobile] port` (tests use 0).
    pub mobile_port: Option<u16>,
}

impl ServiceOptions {
    pub fn new(config_dir: impl Into<PathBuf>) -> Self {
        Self {
            config_dir: config_dir.into(),
            allowed_origins: webview_origins(cfg!(debug_assertions)),
            extra_stages: Vec::new(),
            http_port: None,
            scheduler: None,
            launcher: None,
            mobile_port: None,
        }
    }
}

/// The webview's origin on each OS (P0-T5), plus the Vite dev server in debug builds.
pub fn webview_origins(include_dev_server: bool) -> Vec<String> {
    let mut v = vec![
        "http://tauri.localhost".to_owned(),  // Windows (WebView2)
        "https://tauri.localhost".to_owned(), // Windows with useHttpsScheme
        "tauri://localhost".to_owned(),       // macOS (WKWebView), untested here
    ];
    if include_dev_server {
        v.push("http://127.0.0.1:1420".to_owned());
        v.push("http://localhost:1420".to_owned());
    }
    v
}

/// Stages that ship in this build: `telemetry` (djmd decode, P2-T7), `proxy` (P3-T1),
/// `thumbs` (P3-T2), `audio` (kept 16 kHz audio + mic setup, P4-T1), `transcribe`
/// (Whisper, P4-T2), `diarize` (sherpa-onnx, P4-T3), `segment` (scenes, P5-T1),
/// `keyframes` (P5-T2), `caption` (VLM, P5-T3), `embed` (SigLIP + Qwen3-Embedding, P5-T4)
/// and `day` (events and day summaries, P5-T5); `voices` (P4-T4), `faces` (detect, track,
/// embed, P6-T1) and `people` (face clusters, links, face–voice evidence, P6-T2/T3) in M5.
/// The runtimes some of
/// them start (whisper-server, the VLM, the embedder) are returned too, so the service can
/// stop them at shutdown and search can embed queries.
pub struct BuiltinStages {
    pub stages: Vec<Arc<dyn Stage>>,
    pub transcribe: Arc<dailies_ai::TranscribeStage>,
    pub llm: Arc<dailies_ai::SharedLlm>,
    pub embed: Arc<dailies_ai::EmbedModels>,
    /// Voice clusters and voice → person links (P4-T4): the stage and the People API share it.
    pub voices: dailies_ai::SharedVoices,
    /// Face clusters and links (P6), shared by the `people` stage and the People API.
    pub faces: dailies_ai::SharedFaces,
    pub face_models: Arc<dailies_ai::FaceModels>,
}

pub fn builtin_stages(
    config: &Config,
    looks: &dailies_media::SharedLooks,
    logs_dir: PathBuf,
) -> BuiltinStages {
    let transcribe = Arc::new(dailies_ai::TranscribeStage::new(config));
    let llm = dailies_ai::SharedLlm::new(config, logs_dir.clone());
    let embed = dailies_ai::EmbedModels::new(config, logs_dir);
    let with_transcript = transcribe.unavailable().is_none();
    let with_caption = llm.unavailable().is_none();
    let with_embed = config.vision.enabled && (embed.has_image() || embed.has_text());
    let diarize = Arc::new(dailies_ai::DiarizeStage::new(config));
    let voices = dailies_ai::Voices::new(&config.voices);
    let face_models = dailies_ai::FaceModels::new(config);
    let faces = dailies_ai::Faces::new(&config.faces);
    let with_voices = config.voices.enabled && diarize.available();
    BuiltinStages {
        stages: vec![
            Arc::new(dailies_ingest::telemetry::TelemetryStage),
            Arc::new(dailies_media::ProxyStage::new(config)),
            Arc::new(dailies_media::ThumbsStage::new(config, looks.clone())),
            Arc::new(dailies_media::AudioStage::new(config)),
            transcribe.clone(),
            diarize.clone(),
            Arc::new(dailies_ai::VoicesStage::new(
                config,
                voices.clone(),
                diarize.available(),
            )),
            Arc::new(dailies_ai::FacesStage::new(config, face_models.clone())),
            Arc::new(dailies_ai::PeopleStage::new(
                config,
                faces.clone(),
                face_models.available(),
                with_voices,
            )),
            Arc::new(dailies_media::SegmentStage::new(config)),
            Arc::new(dailies_media::KeyframesStage::new(config)),
            Arc::new(dailies_ai::CaptionStage::new(
                config,
                llm.clone(),
                with_transcript,
            )),
            Arc::new(dailies_ai::EmbedStage::new(
                config,
                embed.clone(),
                with_caption,
                with_transcript,
            )),
            Arc::new(dailies_ai::DayStage::new(
                config,
                llm.clone(),
                embed.clone(),
                with_embed,
            )),
        ],
        transcribe,
        llm,
        embed,
        voices,
        faces,
        face_models,
    }
}

pub struct Service {
    config: Config,
    looks: dailies_media::SharedLooks,
    config_dir: PathBuf,
    library: Library,
    db: Db,
    scheduler: Scheduler,
    addr: SocketAddr,
    media_token: String,
    api_token: String,
    ingest: IngestHandle,
    backup: BackupHandle,
    /// Exports, quick renders and the Resolve hand-off (Phase 11).
    editor: dailies_edit::Editor,
    transcribe: Arc<dailies_ai::TranscribeStage>,
    llm: Arc<dailies_ai::SharedLlm>,
    embed: Arc<dailies_ai::EmbedModels>,
    /// Voice clusters and links (P4-T4), the API the People UI (P6-T4) calls.
    voices: dailies_ai::SharedVoices,
    /// Faces + voices behind one API (P6): the People page, person pages, privacy.
    people: dailies_ai::faces::people::SharedPeople,
    face_models: Arc<dailies_ai::FaceModels>,
    /// Hybrid search over the installed models (P7, [`hybrid`]).
    engine: dailies_search::Engine,
    http_stop: watch::Sender<bool>,
    mcp_cancel: tokio_util::sync::CancellationToken,
    /// Background model downloads (P10-T1).
    models: model_downloads::ModelDownloads,
    http_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// The phone listener (Phase 12), when `[mobile] enabled` and it could bind.
    mobile_addr: Option<SocketAddr>,
    mobile_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    bg_tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    /// Released in [`Service::shutdown`], so a restore can take the library right after.
    lock: Mutex<Option<std::fs::File>>,
}

impl Service {
    pub async fn start(opts: ServiceOptions) -> Result<Self, StartError> {
        let (config, library) = dailies_core::bootstrap(&opts.config_dir)?;
        let lock = take_library_lock(&library)?;
        clear_tmp(&library);
        let db = Db::open(&library).await?;
        // An eviction or download interrupted by a crash: files are put back, never lost
        // (P9-T4). Before the scheduler starts, so no job sees a half-moved original.
        // An interrupted clip delete (D78): finished if it had committed, else put back.
        match dailies_backup::purge::recover(&db, &library).await {
            Ok(r) if !r.finished.is_empty() || !r.rolled_back.is_empty() || !r.left.is_empty() => {
                tracing::warn!(?r, "interrupted clip delete recovered")
            }
            Ok(_) => {}
            Err(e) => tracing::error!(error = %format!("{e:#}"), "clip delete recovery failed"),
        }
        match dailies_backup::storage::recover(&db, &library).await {
            Ok(r)
                if !r.restored.is_empty() || !r.present_again.is_empty() || !r.left.is_empty() =>
            {
                tracing::warn!(?r, "interrupted eviction recovered")
            }
            Ok(_) => {}
            Err(e) => tracing::error!(error = %format!("{e:#}"), "eviction recovery failed"),
        }

        let looks: dailies_media::SharedLooks =
            Arc::new(std::sync::RwLock::new(config.looks.clone()));
        // Thumbnails whose sprite is gone (a restored library, D12) or whose look changed
        // while the app was closed are re-rendered.
        match dailies_media::thumbs::invalidate_stale(&db, &library, &config.looks).await {
            Ok(v) if !v.is_empty() => tracing::info!(clips = v.len(), "stale thumbnails queued"),
            Ok(_) => {}
            Err(e) => tracing::warn!(error = %e, "thumbnail check failed"),
        }
        let BuiltinStages {
            mut stages,
            transcribe,
            llm,
            embed,
            voices,
            faces,
            face_models,
        } = builtin_stages(&config, &looks, library.logs_dir());
        let people = dailies_ai::People::new(faces, voices.clone());
        // Vectors whose scene is gone, or scenes without vectors (a restore brings back a
        // weekly vectors snapshot with a daily DB snapshot), and days left half-built.
        match dailies_ai::embed::reconcile_vectors(&db, &embed).await {
            Ok(v) if !v.is_empty() => {
                tracing::info!(clips = v.len(), "clips re-queued for embeddings")
            }
            Ok(_) => {}
            Err(e) => tracing::warn!(error = %e, "vector check failed"),
        }
        match dailies_ai::days::sweep(&db).await {
            Ok(v) if !v.is_empty() => tracing::info!(days = ?v, "days re-queued for summaries"),
            Ok(_) => {}
            Err(e) => tracing::warn!(error = %e, "day check failed"),
        }
        stages.extend(opts.extra_stages);
        let registry = Registry::new(stages).map_err(anyhow::Error::from)?;
        // "Reprocess library" generations (P10-T3), before the first reconcile.
        registry.set_generations(&config.reprocess);
        let mut sched_cfg = opts.scheduler.unwrap_or_default();
        sched_cfg.only_on_ac_power = config.jobs.only_on_ac_power;
        sched_cfg.only_when_idle = config
            .jobs
            .only_when_idle
            .then(|| Duration::from_secs(config.jobs.idle_minutes as u64 * 60));
        let scheduler = Scheduler::start(
            db.clone(),
            library.clone(),
            registry,
            sched_cfg,
            dailies_jobs::power::system(),
        )
        .await?;

        let (http_stop, stop_rx) = watch::channel(false);
        // Backup (P9): upload after each ingest, library backup once its clips are processed;
        // storage check / eviction (P9-T4) after each cycle.
        let (backup, backup_task) = backup::start(
            opts.config_dir.clone(),
            db.clone(),
            library.clone(),
            scheduler.registry(),
            http_stop.subscribe(),
        );
        let (ingest, bg_tasks) = ingest::start(
            ingest::IngestDeps {
                config: config.clone(),
                config_dir: opts.config_dir.clone(),
                db: db.clone(),
                library: library.clone(),
                scheduler: scheduler.clone(),
                storage: Some(backup.clone()),
            },
            stop_rx,
        );
        let mut bg_tasks = bg_tasks;
        bg_tasks.push(backup_task);
        {
            let b = backup.clone();
            let mut irx = ingest.subscribe();
            let mut stop = http_stop.subscribe();
            bg_tasks.push(tokio::spawn(async move {
                use tokio::sync::broadcast::error::RecvError;
                loop {
                    tokio::select! {
                        ev = irx.recv() => match ev {
                            Ok(IngestEvent::Finished { summary, .. })
                                if summary.files_copied + summary.files_adopted > 0 => b.kick(),
                            Ok(IngestEvent::Ready { .. }) => b.kick_library(),
                            Ok(_) | Err(RecvError::Lagged(_)) => {}
                            Err(RecvError::Closed) => break,
                        },
                        _ = stop.changed() => break,
                    }
                }
            }));
        }

        let port = opts.http_port.unwrap_or(config.service.http_port);
        let listener = http::bind_loopback(port)
            .await
            .map_err(|source| StartError::Bind { port, source })?;
        let addr = listener.local_addr().map_err(anyhow::Error::from)?;
        let api_token =
            config::load_or_create_api_token(&opts.config_dir).map_err(anyhow::Error::from)?;
        let media_token = fsutil::random_token();
        let engine = hybrid::engine(&embed, &llm);
        let state = Arc::new(http::HttpState {
            port: addr.port(),
            api_token: api_token.clone(),
            media_token: media_token.clone(),
            allowed_origins: opts.allowed_origins,
            library: library.clone(),
            scheduler: scheduler.clone(),
            ingest: ingest.clone(),
            backup: backup.clone(),
            engine: engine.clone(),
            trash: trash::TrashCtx {
                db: db.clone(),
                config_dir: opts.config_dir.clone(),
                backup: backup.clone(),
                scheduler: scheduler.clone(),
                people: people.clone(),
            },
        });
        // Agent editing (Phase 11): rehydrates evicted originals through the backup worker.
        let editor =
            dailies_edit::Editor::new(db.clone(), library.clone(), opts.config_dir.clone())
                .with_rehydrate(Arc::new(editing::BackupRehydrate(backup.clone())));
        match editor.recover().await {
            Ok(n) if n > 0 => {
                tracing::warn!(outputs = n, "interrupted exports/renders marked failed")
            }
            Ok(_) => {}
            Err(e) => tracing::warn!(error = %e, "edit output check failed"),
        }
        // MCP (P8-T1/T2): read tools over the same DB, on `/mcp` behind the bearer token.
        let mcp_cancel = tokio_util::sync::CancellationToken::new();
        let mcp = dailies_mcp::http_service(
            dailies_mcp::McpContext {
                db: db.clone(),
                library: library.clone(),
                config_dir: opts.config_dir.clone(),
                engine: engine.clone(),
                people: people.clone(),
                scheduler: scheduler.clone(),
                editor: editor.clone(),
            },
            mcp_cancel.child_token(),
        );
        let mut stop_rx = http_stop.subscribe();
        let app = http::router(state, mcp);
        let http_task = tokio::spawn(async move {
            let shutdown = async move {
                let _ = stop_rx.changed().await;
            };
            if let Err(e) = axum::serve(listener, app)
                .with_graceful_shutdown(shutdown)
                .await
            {
                tracing::error!(error = %e, "http server stopped");
            }
        });
        let (mobile_addr, mobile_task) = start_mobile(
            &config,
            opts.mobile_port,
            mobile::MobileState::new(
                &config.mobile,
                0,
                opts.config_dir.clone(),
                library.clone(),
                db.clone(),
                engine.clone(),
                looks.clone(),
                editor.clone(),
            ),
            http_stop.subscribe(),
        )
        .await;
        let info = serde_json::json!({
            "port": addr.port(),
            "pid": std::process::id(),
            "version": env!("CARGO_PKG_VERSION"),
            "library": library.root(),
            "mcp": dailies_mcp::MCP_PATH,
        });
        if let Some(l) = &opts.launcher {
            write_launcher(&opts.config_dir, l);
        }
        let _ = fsutil::write_atomic(
            &opts.config_dir.join(SERVICE_INFO_FILE),
            serde_json::to_string_pretty(&info)
                .unwrap_or_default()
                .as_bytes(),
        );
        tracing::info!(%addr, library = %library.root().display(), "service started");
        // Report sidecar availability (P1-T6) without delaying start-up.
        let sidecar_cfg = config.clone();
        tokio::spawn(async move {
            for (s, r) in dailies_core::sidecar::check_all(&sidecar_cfg).await {
                match r {
                    Ok(i) => {
                        tracing::info!(sidecar = i.name, version = %i.version, path = %i.path.display(), "sidecar ok")
                    }
                    Err(e) => tracing::warn!(sidecar = s.name(), error = %e, "sidecar unavailable"),
                }
            }
        });
        let models_dir = config.models_dir();
        Ok(Self {
            config,
            looks,
            config_dir: opts.config_dir,
            library,
            db,
            scheduler,
            addr,
            media_token,
            api_token,
            ingest,
            backup,
            editor,
            transcribe,
            llm,
            embed,
            voices,
            people,
            face_models,
            engine,
            http_stop,
            mcp_cancel,
            models: model_downloads::ModelDownloads::new(models_dir),
            http_task: Mutex::new(Some(http_task)),
            mobile_addr,
            mobile_task: Mutex::new(mobile_task),
            bg_tasks: Mutex::new(bg_tasks),
            lock: Mutex::new(Some(lock)),
        })
    }

    /// The embedding models (P5-T4), shared with search for query vectors (P7):
    /// `embed_models().text_query(q)` (Qwen3-Embedding) and `.image_query(q)` (SigLIP).
    pub fn embed_models(&self) -> &Arc<dailies_ai::EmbedModels> {
        &self.embed
    }
    /// The search engine (keyword + vector lists, LLM rewrite when idle): what the app,
    /// `/search` and MCP use.
    pub fn search_engine(&self) -> &dailies_search::Engine {
        &self.engine
    }
    /// Search the library with [`search_engine`](Self::search_engine).
    pub async fn search(
        &self,
        req: &dailies_search::SearchRequest,
    ) -> anyhow::Result<dailies_search::SearchResponse> {
        self.engine.search(&self.db, req).await
    }
    /// The shared VLM / LLM (captions, summaries, the P7 query rewrite when idle).
    pub fn llm(&self) -> &Arc<dailies_ai::SharedLlm> {
        &self.llm
    }
    pub fn config(&self) -> &Config {
        &self.config
    }
    /// The looks the thumbnail stage renders with (changed by [`Service::set_look`]).
    pub fn looks(&self) -> dailies_core::config::LooksConfig {
        self.looks.read().unwrap().clone()
    }

    /// Change a profile's look (`standard`/`vivid`/`off`) or the viewer default; saves the
    /// config and re-renders the thumbnails that now look different.
    pub async fn set_looks(
        &self,
        looks: dailies_core::config::LooksConfig,
    ) -> anyhow::Result<usize> {
        let mut cfg = Config::load_or_init(&self.config_dir)?;
        cfg.looks = looks.clone();
        cfg.save(&self.config_dir)?;
        *self.looks.write().unwrap() = looks.clone();
        let stale =
            dailies_media::thumbs::invalidate_stale(&self.db, &self.library, &looks).await?;
        for c in &stale {
            self.scheduler
                .reconcile_clip(*c, dailies_jobs::priority::REPROCESS)
                .await?;
        }
        self.scheduler.kick();
        Ok(stale.len())
    }

    /// User override of clips' colour profile (P2-T4): the colour-dependent outputs (proxy
    /// for HLG tone-mapping, thumbnails, keyframes, faces and people) are redone right away.
    /// Audited (`color.set_profile`, P8-T3) and undoable through [`Service::undo`].
    pub async fn set_color_profile(
        &self,
        clips: &[dailies_core::ClipId],
        profile: ColorProfile,
    ) -> anyhow::Result<i64> {
        dailies_ingest::ingest::apply_color_profile(
            &self.db,
            &self.scheduler,
            clips,
            profile,
            dailies_core::audit::Actor::Ui,
        )
        .await
    }

    /// Undo any audited change (people, tags, ratings, collections, colour profile) by its
    /// audit id, as `actor`; returns the `undo` row's id (P8-T3, the dispatcher MCP uses).
    pub async fn undo(
        &self,
        audit_id: i64,
        actor: dailies_core::audit::Actor,
    ) -> anyhow::Result<i64> {
        let action: Option<String> =
            sqlx::query_scalar("SELECT action FROM audit_log WHERE id = ?1")
                .bind(audit_id)
                .fetch_optional(self.db.pool())
                .await?;
        let id =
            dailies_mcp::changes::undo(&self.db, &self.people, &self.scheduler, audit_id, actor)
                .await?;
        // A delete undone brings clips back: their stages and days run again (D78).
        if let Some(a) = action
            && dailies_core::trash::ACTIONS.contains(&a.as_str())
        {
            let clips = dailies_core::trash::audit_clips(&self.db, audit_id).await?;
            trash::after_restore(&trash::TrashCtx::of(self), &clips).await?;
        }
        Ok(id)
    }

    pub fn config_dir(&self) -> &Path {
        &self.config_dir
    }
    pub fn library(&self) -> &Library {
        &self.library
    }
    /// Voice clusters, voice → person links and their undo (P4-T4; P6 builds the People UI
    /// on it). Call with [`Service::db`].
    pub fn voices(&self) -> &dailies_ai::SharedVoices {
        &self.voices
    }
    /// Faces and voices behind one API (P6-T3/T4/T5): the People page, person pages,
    /// naming, merging, splitting, undo, link questions, "forget this person".
    pub fn people(&self) -> &dailies_ai::faces::people::SharedPeople {
        &self.people
    }
    /// Whether face recognition runs on this machine (models and onnxruntime found).
    pub fn faces_available(&self) -> bool {
        self.face_models.available()
    }
    /// Re-render a clip's missing face crops (`frames/` is purgeable and not backed up).
    pub async fn ensure_face_thumbs(&self, clip: dailies_core::ClipId) -> anyhow::Result<usize> {
        dailies_ai::faces::stage::ensure_thumbs(&self.config, &self.db, &self.library, clip).await
    }

    pub fn db(&self) -> &Db {
        &self.db
    }
    /// Model downloads (wizard, Settings → Models, restore).
    pub fn models(&self) -> &model_downloads::ModelDownloads {
        &self.models
    }
    pub fn scheduler(&self) -> &Scheduler {
        &self.scheduler
    }
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }
    /// The phone listener's address (Phase 12), when it runs.
    pub fn mobile_addr(&self) -> Option<SocketAddr> {
        self.mobile_addr
    }
    pub fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }
    /// The per-run media token. Only hand it to the UI (Tauri command), never log it.
    pub fn media_token(&self) -> &str {
        &self.media_token
    }
    /// The per-install API bearer token (also the MCP token).
    pub fn api_token(&self) -> &str {
        &self.api_token
    }
    /// The streamable-HTTP MCP endpoint (P8-T1).
    pub fn mcp_url(&self) -> String {
        format!("http://{}{}", self.addr, dailies_mcp::MCP_PATH)
    }
    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<JobEvent> {
        self.scheduler.subscribe()
    }
    /// The ingest worker: import folders, subscribe to ingest progress (P2-T1/T6).
    pub fn ingest(&self) -> &IngestHandle {
        &self.ingest
    }
    /// The backup worker (P9).
    pub fn backup(&self) -> &BackupHandle {
        &self.backup
    }
    /// Exports, quick renders, the Resolve hand-off and editing signals (Phase 11).
    pub fn editor(&self) -> &dailies_edit::Editor {
        &self.editor
    }
    pub fn subscribe_backup(&self) -> tokio::sync::broadcast::Receiver<BackupEvent> {
        self.backup.subscribe()
    }
    pub fn subscribe_ingest(&self) -> tokio::sync::broadcast::Receiver<IngestEvent> {
        self.ingest.subscribe()
    }

    /// Stop HTTP and the scheduler; interrupted jobs are requeued on the next start.
    pub async fn shutdown(&self) {
        self.mcp_cancel.cancel();
        let _ = self.http_stop.send(true);
        let task = self.http_task.lock().unwrap().take();
        if let Some(t) = task {
            let _ = tokio::time::timeout(Duration::from_secs(5), t).await;
        }
        let task = self.mobile_task.lock().unwrap().take();
        if let Some(t) = task {
            let _ = tokio::time::timeout(Duration::from_secs(5), t).await;
        }
        // The ingest worker finishes the file it is copying only if that takes < 10 s;
        // anything cut short is resumed on the next start (P2-T2).
        let bg: Vec<_> = std::mem::take(&mut *self.bg_tasks.lock().unwrap());
        for t in bg {
            if tokio::time::timeout(Duration::from_secs(10), &mut Box::pin(t))
                .await
                .is_err()
            {
                tracing::warn!("ingest task did not stop in time");
            }
        }
        self.scheduler.shutdown().await;
        self.llm.stop().await;
        self.embed.stop().await;
        if let Some(w) = self.transcribe.whisper() {
            w.stop().await;
        }
        self.db.close().await;
        let _ = std::fs::remove_file(self.config_dir.join(SERVICE_INFO_FILE));
        drop(self.lock.lock().unwrap().take());
        tracing::info!("service stopped");
    }
}

/// Bind and serve the phone listener (D79) when `[mobile] enabled`. A failure to bind is
/// logged, not fatal: the desktop app works without it.
async fn start_mobile(
    config: &Config,
    port_override: Option<u16>,
    mut state: mobile::MobileState,
    mut stop: watch::Receiver<bool>,
) -> (Option<SocketAddr>, Option<tokio::task::JoinHandle<()>>) {
    if !config.mobile.enabled {
        return (None, None);
    }
    let port = port_override.unwrap_or(config.mobile.port);
    let listener = match http::bind_loopback(port).await {
        Ok(l) => l,
        Err(e) => {
            tracing::error!(port, error = %e, "phone listener could not bind; phone access is off");
            return (None, None);
        }
    };
    let Ok(addr) = listener.local_addr() else {
        return (None, None);
    };
    state.port = addr.port();
    if state.allowed_logins.is_empty() {
        tracing::warn!(
            "phone access is on but no Tailscale login is allowed; every request will be refused"
        );
    }
    let state = Arc::new(state);
    if config.mobile.hostname.trim().is_empty() {
        // Ask Tailscale for this machine's MagicDNS name in the background.
        let st = state.clone();
        tokio::spawn(async move {
            match mobile::tailscale_dns_name().await {
                Some(n) => {
                    tracing::info!(host = %n, "phone access host from tailscale");
                    st.hostnames.write().unwrap().push(n);
                }
                None => tracing::warn!(
                    "phone access: no MagicDNS name from `tailscale status`; set [mobile] hostname"
                ),
            }
        });
    }
    // Phone exports past their retention are deleted (D82), at start and hourly.
    {
        let dir = mobile_api::exports_dir(&state.library);
        let days = state.retention_days;
        let mut stop = stop.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(3600));
            loop {
                tokio::select! {
                    _ = tick.tick() => {
                        let n = mobile_api::sweep_exports(&dir, days, std::time::SystemTime::now());
                        if n > 0 {
                            tracing::info!(files = n, "old phone exports deleted");
                        }
                    }
                    _ = stop.changed() => break,
                }
            }
        });
    }
    let app = mobile::router(state);
    tracing::info!(%addr, shell = mobile_shell::built(), "phone listener started");
    if !mobile_shell::built() {
        tracing::warn!("the phone app is not built into this binary: run `pnpm -C app build`");
    }
    let task = tokio::spawn(async move {
        let shutdown = async move {
            let _ = stop.changed().await;
        };
        if let Err(e) = axum::serve(listener, app)
            .with_graceful_shutdown(shutdown)
            .await
        {
            tracing::error!(error = %e, "phone listener stopped");
        }
    });
    (Some(addr), Some(task))
}

fn write_launcher(config_dir: &Path, l: &Launcher) {
    let path = config_dir.join(LAUNCH_INFO_FILE);
    if l.only_if_missing && path.exists() {
        return;
    }
    if let Ok(json) = serde_json::to_string_pretty(l)
        && let Err(e) = fsutil::write_atomic(&path, json.as_bytes())
    {
        tracing::warn!(error = %e, "could not write launch.json");
    }
}

/// One process owns a library (D9). The OS releases the lock if we crash.
pub(crate) fn take_library_lock(library: &Library) -> Result<std::fs::File, StartError> {
    let path = library.lock_path();
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&path)
        .map_err(anyhow::Error::from)?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => {
            Err(StartError::AlreadyRunning(library.root().to_owned()))
        }
        Err(std::fs::TryLockError::Error(e)) => Err(anyhow::Error::from(e).into()),
    }
}

/// Temp files left by an interrupted job are garbage; stages always start from scratch.
fn clear_tmp(library: &Library) {
    if let Ok(entries) = std::fs::read_dir(library.tmp_dir()) {
        for e in entries.flatten() {
            let p = e.path();
            let _ = if p.is_dir() {
                std::fs::remove_dir_all(&p)
            } else {
                std::fs::remove_file(&p)
            };
        }
    }
}
