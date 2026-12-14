// Hide the console window on Windows release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! Dailies desktop app: hosts `dailies-service` in-process (D9), owns the tray icon.
//! Closing the window hides it; "Quit" in the tray stops processing.

mod settings;

use std::sync::Arc;

use dailies_service::demo::{DemoStage, add_demo_clip};
use dailies_service::{Service, ServiceOptions, StartError};
use serde::Serialize;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, DragDropEvent, Emitter, Manager, RunEvent, State, WindowEvent};
use tauri_plugin_autostart::{MacosLauncher, ManagerExt};
use tauri_plugin_notification::NotificationExt;

/// Copy this file into `proxies/selftest.mp4` at startup and run the media self-test.
const SELFTEST_ENV: &str = "DAILIES_SELFTEST_MEDIA";
const SELFTEST_NAME: &str = "selftest.mp4";

pub(crate) struct AppState {
    /// Swapped when a restore replaces the library (the service is stopped, the library
    /// restored, a fresh service started).
    pub(crate) svc: std::sync::RwLock<Arc<Service>>,
    pub(crate) config_dir: std::path::PathBuf,
    selftest: Option<String>,
}

impl AppState {
    pub(crate) fn svc(&self) -> Arc<Service> {
        self.svc.read().unwrap().clone()
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Status {
    version: &'static str,
    base_url: String,
    library: String,
    paused: bool,
    running: usize,
    jobs: dailies_jobs::queue::QueueCounts,
    demo_enabled: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MediaAccess {
    base_url: String,
    token: String,
    selftest: Option<String>,
    /// Run the viewer self-test (`DAILIES_SELFTEST_VIEWER`): seek accuracy, LUT against an
    /// ffmpeg reference, grid scrolling with synthetic clips.
    selftest_viewer: bool,
    /// Also run a demo job and check its events reach the UI (`DAILIES_SELFTEST_DEMO`).
    selftest_demo: bool,
}

pub(crate) fn demo_enabled() -> bool {
    cfg!(debug_assertions) || std::env::var_os("DAILIES_DEMO").is_some()
}

pub(crate) fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

#[tauri::command]
async fn status(state: State<'_, AppState>) -> Result<Status, String> {
    let svc = &state.svc();
    Ok(Status {
        version: env!("CARGO_PKG_VERSION"),
        base_url: svc.base_url(),
        library: svc.library().root().display().to_string(),
        paused: svc.scheduler().is_paused(),
        running: svc.scheduler().running_jobs(),
        jobs: dailies_jobs::queue::counts(svc.db()).await.map_err(err)?,
        demo_enabled: demo_enabled(),
    })
}

/// Settings for connecting Claude Code / Claude Desktop to this library over MCP (P8-T1):
/// the snippets behind the Status page's copy buttons.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct McpConfigView {
    #[serde(flatten)]
    config: dailies_core::mcp_client::McpClientConfig,
    /// Whether `dailies-mcp-stdio` sits next to the app (installed layout, or a workspace
    /// build that built it).
    stdio_found: bool,
}

#[tauri::command]
fn mcp_config(state: State<'_, AppState>) -> Result<McpConfigView, String> {
    let svc = state.svc();
    let exe = std::env::current_exe().map_err(err)?;
    let stdio = exe.with_file_name(format!("dailies-mcp-stdio{}", std::env::consts::EXE_SUFFIX));
    // Only a non-default config dir has to be spelled out for the shim.
    let custom_dir = std::env::var_os(dailies_core::config::CONFIG_DIR_ENV)
        .filter(|v| !v.is_empty())
        .map(|_| state.config_dir.as_path());
    Ok(McpConfigView {
        stdio_found: stdio.is_file(),
        config: dailies_core::mcp_client::client_config(
            &stdio,
            svc.addr().port(),
            svc.api_token(),
            custom_dir,
        ),
    })
}

/// The media base URL and per-run token (D24). Only the UI gets this.
#[tauri::command]
fn media_access(state: State<'_, AppState>) -> MediaAccess {
    MediaAccess {
        base_url: state.svc().base_url(),
        token: state.svc().media_token().to_owned(),
        selftest: state.selftest.clone(),
        selftest_viewer: std::env::var_os("DAILIES_SELFTEST_VIEWER").is_some(),
        selftest_demo: demo_enabled() && std::env::var_os("DAILIES_SELFTEST_DEMO").is_some(),
    }
}

#[tauri::command]
async fn list_jobs(state: State<'_, AppState>) -> Result<Vec<dailies_jobs::queue::JobRow>, String> {
    dailies_jobs::queue::list_jobs(state.svc().db(), 100)
        .await
        .map_err(err)
}

#[tauri::command]
async fn add_demo_job(state: State<'_, AppState>) -> Result<i64, String> {
    if !demo_enabled() {
        return Err("demo stage is not enabled in this build".into());
    }
    add_demo_clip(state.svc().scheduler()).await.map_err(err)
}

#[tauri::command]
async fn list_clips(
    state: State<'_, AppState>,
) -> Result<Vec<dailies_service::catalog::ClipRow>, String> {
    dailies_service::catalog::list_clips(state.svc().db(), 500)
        .await
        .map_err(err)
}

#[tauri::command]
async fn list_ingests(
    state: State<'_, AppState>,
) -> Result<Vec<dailies_service::catalog::IngestRow>, String> {
    dailies_service::catalog::list_ingests(state.svc().db(), 20)
        .await
        .map_err(err)
}

/// The latest import's events (see `IngestHandle::recent`): the window's import
/// indicator replays them on load, then follows `ingest-event`s.
#[tauri::command]
fn ingest_recent(state: State<'_, AppState>) -> Vec<dailies_service::IngestEvent> {
    state.svc().ingest().recent()
}

/// "Import folder…": queue an import of a folder or volume. Progress arrives as
/// `ingest-event`s.
#[tauri::command]
fn import_folder(
    state: State<'_, AppState>,
    path: String,
    verify_full: Option<bool>,
    include_deleted: Option<bool>,
) -> Result<(), String> {
    state
        .svc()
        .ingest()
        .request_with(
            std::path::Path::new(&path),
            verify_full.unwrap_or(false),
            include_deleted.unwrap_or(false),
        )
        .map(|_| ())
        .map_err(err)
}

#[tauri::command]
fn set_paused(state: State<'_, AppState>, paused: bool) {
    if paused {
        state.svc().scheduler().pause();
    } else {
        state.svc().scheduler().resume();
    }
}

#[tauri::command]
async fn retry_job(state: State<'_, AppState>, id: i64) -> Result<bool, String> {
    let ok = dailies_jobs::queue::retry_failed(state.svc().db(), id)
        .await
        .map_err(err)?;
    state.svc().scheduler().kick();
    Ok(ok)
}

/// Get (enable = None) or set the start-on-login option; also saved to the config.
#[tauri::command]
fn start_on_login(
    app: AppHandle,
    state: State<'_, AppState>,
    enable: Option<bool>,
) -> Result<bool, String> {
    let al = app.autolaunch();
    if let Some(on) = enable {
        if on { al.enable() } else { al.disable() }.map_err(err)?;
        let dir = &state.config_dir;
        let mut cfg = dailies_core::Config::load_or_init(dir).map_err(err)?;
        cfg.service.start_on_login = on;
        cfg.save(dir).map_err(err)?;
    }
    al.is_enabled().map_err(err)
}

#[tauri::command]
async fn backup_status(
    state: State<'_, AppState>,
) -> Result<dailies_service::backup::BackupStatus, String> {
    state.svc().backup().status().await.map_err(err)
}

/// Settings → "Connect Google Drive" (P9-T1). The sign-in link also arrives as a
/// `backup-signin-url` event, in case the browser doesn't open by itself.
#[tauri::command]
async fn backup_connect_drive(
    app: AppHandle,
    state: State<'_, AppState>,
    client_id: Option<String>,
    client_secret: Option<String>,
    full_drive_scope: Option<bool>,
    confirm_client_switch: Option<bool>,
) -> Result<dailies_core::config::BackupConfig, String> {
    use dailies_backup::setup::{ConnectDrive, DriveScope, OAuthClient};
    let client = match client_id.filter(|c| !c.trim().is_empty()) {
        Some(id) => OAuthClient::Own {
            client_id: id,
            client_secret: client_secret.unwrap_or_default(),
        },
        None => OAuthClient::RcloneShared,
    };
    let mut req = ConnectDrive::new(client);
    if full_drive_scope.unwrap_or(false) {
        req.scope = DriveScope::Drive;
    }
    req.confirm_client_switch = confirm_client_switch.unwrap_or(false);
    let h = app.clone();
    state
        .svc()
        .backup()
        .connect_drive(req, &move |url| {
            let _ = h.emit("backup-signin-url", url.to_owned());
        })
        .await
        .map_err(|e| format!("{e:#}"))
}

/// Back up to a folder instead (external disk, NAS share).
#[tauri::command]
async fn backup_connect_folder(
    state: State<'_, AppState>,
    path: String,
) -> Result<dailies_core::config::BackupConfig, String> {
    state
        .svc()
        .backup()
        .connect_folder(std::path::Path::new(&path))
        .await
        .map_err(|e| format!("{e:#}"))
}

#[tauri::command]
async fn backup_now(state: State<'_, AppState>) -> Result<(), String> {
    state.svc().backup().kick_library();
    Ok(())
}

// ---- P9-T4..T6: storage manager (eviction, off by default), download original ----

/// Settings → Storage → "Free up space automatically". `enabled: true` without `confirm`
/// only previews what would be evicted first; `enabled: false` stops eviction at once.
#[tauri::command]
async fn storage_set_eviction(
    state: State<'_, AppState>,
    enabled: bool,
    confirm: Option<bool>,
) -> Result<dailies_service::backup::EvictionChange, String> {
    state
        .svc()
        .backup()
        .set_eviction(enabled, confirm.unwrap_or(false))
        .await
        .map_err(|e| format!("{e:#}"))
}

/// The free-space threshold (D22: larger of 15 % and 200 GB by default).
#[tauri::command]
async fn storage_set_threshold(
    state: State<'_, AppState>,
    min_free_percent: f64,
    min_free_bytes: u64,
) -> Result<dailies_backup::storage::StoragePlan, String> {
    state
        .svc()
        .backup()
        .set_eviction_threshold(min_free_percent, min_free_bytes)
        .await
        .map_err(|e| format!("{e:#}"))
}

/// Run the storage check now (evicts only when eviction is on and space is low).
#[tauri::command]
async fn storage_check(
    state: State<'_, AppState>,
) -> Result<dailies_backup::storage::TickReport, String> {
    state
        .svc()
        .backup()
        .storage_tick()
        .await
        .map_err(|e| format!("{e:#}"))
}

/// "Download original" (P9-T5) for one clip or a selection; progress arrives as
/// `backup-event` `rehydrateProgress`.
#[tauri::command]
async fn download_originals(
    state: State<'_, AppState>,
    clips: Vec<i64>,
) -> Result<dailies_backup::storage::RehydrateReport, String> {
    state
        .svc()
        .backup()
        .rehydrate(&clips)
        .await
        .map_err(|e| format!("{e:#}"))
}

/// "Keep original on this computer": pinned clips are never evicted.
#[tauri::command]
async fn set_keep_local(
    state: State<'_, AppState>,
    clips: Vec<i64>,
    keep: bool,
) -> Result<u64, String> {
    state
        .svc()
        .backup()
        .set_keep_local(&clips, keep)
        .await
        .map_err(|e| format!("{e:#}"))
}

/// First run → "Restore from Google Drive" (P9-T7): only into a library without clips.
/// Stops the service, restores, starts a fresh service on the restored library.
#[tauri::command]
async fn restore_from_backup(
    app: AppHandle,
    state: State<'_, AppState>,
    snapshot: Option<String>,
    download_originals: Option<bool>,
) -> Result<dailies_backup::restore::RestoreReport, String> {
    let old = state.svc();
    let clips = dailies_service::catalog::list_clips(old.db(), 1)
        .await
        .map_err(err)?;
    if !clips.is_empty() {
        return Err("this library already has clips; restore only into an empty library".into());
    }
    if !old.backup().status().await.map_err(err)?.configured {
        return Err("connect Google Drive first, with the same OAuth client as the backup".into());
    }
    old.shutdown().await;
    let opts = dailies_backup::restore::RestoreOptions {
        snapshot,
        download_originals: download_originals.unwrap_or(true),
        ..Default::default()
    };
    let report = dailies_service::backup::restore_library(&state.config_dir, &opts).await;
    // Whatever happened, bring a service back up on the (restored) library.
    let mut o = ServiceOptions::new(state.config_dir.clone());
    if demo_enabled() {
        o.extra_stages.push(Arc::new(DemoStage::default()));
    }
    let svc = Arc::new(Service::start(o).await.map_err(err)?);
    *state.svc.write().unwrap() = svc.clone();
    forward_events(&app, &svc);
    settings::forward_model_events(&app, &svc);
    let _ = app.emit("library-replaced", ());
    report.map_err(|e| format!("{e:#}"))
}

// ---- Phase 3: library grid, day timeline, viewer, detail panel (P3-T3..T6) ----

fn backup_remote(svc: &Service) -> String {
    dailies_core::Config::load_or_init(svc.config_dir())
        .map(|c| c.backup.rclone_remote)
        .unwrap_or_default()
}

#[tauri::command]
async fn library_clips(
    state: State<'_, AppState>,
) -> Result<Vec<dailies_service::views::LibraryClip>, String> {
    let svc = state.svc();
    dailies_service::views::library(svc.db(), &backup_remote(&svc))
        .await
        .map_err(err)
}

#[tauri::command]
async fn library_clip(
    state: State<'_, AppState>,
    id: i64,
) -> Result<Option<dailies_service::views::LibraryClip>, String> {
    let svc = state.svc();
    dailies_service::views::library_clip(svc.db(), &backup_remote(&svc), id)
        .await
        .map_err(err)
}

#[tauri::command]
async fn day_view(
    state: State<'_, AppState>,
    date: String,
) -> Result<dailies_service::views::DayView, String> {
    let svc = state.svc();
    dailies_service::views::day(svc.db(), &backup_remote(&svc), &date)
        .await
        .map_err(err)
}

#[tauri::command]
async fn clip_detail(
    state: State<'_, AppState>,
    id: i64,
) -> Result<Option<dailies_service::views::ClipDetail>, String> {
    let svc = state.svc();
    dailies_service::views::clip_detail(svc.db(), &backup_remote(&svc), id)
        .await
        .map_err(err)
}

// ---- Phase 6: people ----

/// The People page: named people, unnamed face and voice groups, link questions, the
/// operator suggestion (snake_case payloads, like the People API).
#[tauri::command]
async fn people_overview(
    state: State<'_, AppState>,
) -> Result<dailies_ai::faces::people::PeopleOverview, String> {
    dailies_service::people::overview(&state.svc())
        .await
        .map_err(err)
}

#[tauri::command]
async fn person_page(
    state: State<'_, AppState>,
    id: i64,
) -> Result<Option<dailies_ai::faces::people::PersonPage>, String> {
    dailies_service::people::person(&state.svc(), id)
        .await
        .map_err(err)
}

/// Every face of a face group (for split / not a person).
#[tauri::command]
async fn face_cluster(
    state: State<'_, AppState>,
    id: i64,
) -> Result<Vec<dailies_ai::faces::service::FaceRef>, String> {
    dailies_service::people::face_cluster(&state.svc(), id)
        .await
        .map_err(err)
}

/// The speaker tracks of a voice group (a sample to play per clip).
#[tauri::command]
async fn voice_cluster(
    state: State<'_, AppState>,
    id: i64,
) -> Result<Vec<dailies_ai::voices::ClusterMember>, String> {
    let svc = state.svc();
    svc.voices()
        .cluster_members(svc.db(), id)
        .await
        .map_err(err)
}

/// Name, merge, split, ignore, hide, link, rename, undo (every change is undoable).
#[tauri::command]
async fn people_action(
    state: State<'_, AppState>,
    action: dailies_service::people::PeopleAction,
) -> Result<dailies_ai::faces::people::Outcome, String> {
    dailies_service::people::act(&state.svc(), action, dailies_ai::voices::Actor::Ui)
        .await
        .map_err(|e| format!("{e:#}"))
}

#[tauri::command]
async fn people_history(
    state: State<'_, AppState>,
    limit: Option<i64>,
) -> Result<Vec<dailies_ai::faces::people::ActionRow>, String> {
    let svc = state.svc();
    svc.people()
        .history(svc.db(), limit.unwrap_or(30))
        .await
        .map_err(err)
}

/// "Forget this person" (P6-T5); `purge` also deletes older backup snapshots now.
#[tauri::command]
async fn forget_person(
    state: State<'_, AppState>,
    id: i64,
    purge: bool,
) -> Result<dailies_ai::faces::people::ForgetReport, String> {
    dailies_service::people::forget(&state.svc(), id, purge)
        .await
        .map_err(|e| format!("{e:#}"))
}

// ---- P8-T3: curation (rating, tags, collections) ----

#[tauri::command]
async fn clip_curation(
    state: State<'_, AppState>,
    id: i64,
) -> Result<dailies_service::curation::CurationView, String> {
    dailies_service::curation::view(&state.svc(), id)
        .await
        .map_err(err)
}

#[tauri::command]
async fn curate(
    state: State<'_, AppState>,
    action: dailies_service::curation::CurateAction,
) -> Result<dailies_service::curation::CurateOutcome, String> {
    dailies_service::curation::act(&state.svc(), action, dailies_core::audit::Actor::Ui)
        .await
        .map_err(|e| format!("{e:#}"))
}

/// Every tag and collection, for the selection bar's menus (D78).
#[tauri::command]
async fn curation_lists(
    state: State<'_, AppState>,
) -> Result<dailies_service::curation::CurationLists, String> {
    dailies_service::curation::lists(&state.svc())
        .await
        .map_err(err)
}

// ---- D78: delete, Recently deleted, restore ----

/// What "Remove N clips" would do; with `purge` the backup is re-checked now.
#[tauri::command]
async fn delete_plan(
    state: State<'_, AppState>,
    clip_ids: Vec<i64>,
    purge: bool,
) -> Result<dailies_service::trash::DeletePlan, String> {
    let cx = dailies_service::trash::TrashCtx::of(&state.svc());
    dailies_service::trash::plan(&cx, &clip_ids, purge)
        .await
        .map_err(|e| format!("{e:#}"))
}

/// Remove clips (Recently deleted), or with `purge` delete their footage from this
/// computer; clips without a verified backup need `confirm_unbacked` typed back.
#[tauri::command]
async fn delete_clips(
    state: State<'_, AppState>,
    clip_ids: Vec<i64>,
    purge: bool,
    confirm_unbacked: Option<String>,
) -> Result<dailies_service::trash::DeleteOutcome, String> {
    let cx = dailies_service::trash::TrashCtx::of(&state.svc());
    dailies_service::trash::delete(
        &cx,
        &clip_ids,
        purge,
        confirm_unbacked.as_deref(),
        dailies_core::audit::Actor::Ui,
    )
    .await
    .map_err(|e| format!("{e:#}"))
}

#[tauri::command]
async fn deleted_clips(
    state: State<'_, AppState>,
) -> Result<Vec<dailies_service::trash::DeletedClip>, String> {
    let cx = dailies_service::trash::TrashCtx::of(&state.svc());
    dailies_service::trash::list_deleted(&cx).await.map_err(err)
}

/// Back from Recently deleted, or (footage deleted) from the backup.
#[tauri::command]
async fn restore_clips(
    state: State<'_, AppState>,
    clip_ids: Vec<i64>,
) -> Result<dailies_service::trash::RestoreOutcome, String> {
    let cx = dailies_service::trash::TrashCtx::of(&state.svc());
    dailies_service::trash::restore(&cx, &clip_ids, dailies_core::audit::Actor::Ui)
        .await
        .map_err(|e| format!("{e:#}"))
}

// ---- P11: sequences, exports, renders, the Resolve hand-off ----

#[tauri::command]
async fn sequences_list(
    state: State<'_, AppState>,
) -> Result<Vec<dailies_core::sequences::SequenceInfo>, String> {
    dailies_service::editing::list(&state.svc())
        .await
        .map_err(err)
}

#[tauri::command]
async fn sequence_view(
    state: State<'_, AppState>,
    id: i64,
) -> Result<Option<dailies_service::editing::SequenceView>, String> {
    dailies_service::editing::view(&state.svc(), id)
        .await
        .map_err(err)
}

#[tauri::command]
async fn sequence_act(
    state: State<'_, AppState>,
    action: dailies_service::editing::SequenceAction,
) -> Result<dailies_service::editing::SequenceOutcome, String> {
    dailies_service::editing::act(&state.svc(), action, dailies_core::audit::Actor::Ui)
        .await
        .map_err(|e| format!("{e:#}"))
}

/// Start an export / render / Resolve hand-off; returns its output id.
#[tauri::command]
async fn sequence_output(
    state: State<'_, AppState>,
    request: dailies_service::editing::OutputRequest,
) -> Result<i64, String> {
    dailies_service::editing::start(&state.svc(), request)
        .await
        .map_err(|e| format!("{e:#}"))
}

#[tauri::command]
async fn edit_output(
    state: State<'_, AppState>,
    id: i64,
) -> Result<Option<dailies_edit::Output>, String> {
    state.svc().editor().output(id).await.map_err(err)
}

/// The default export folder (Settings `[edit] export_dir`, else `<library>/exports`).
#[tauri::command]
fn export_dir(state: State<'_, AppState>) -> String {
    state.svc().config().export_dir().display().to_string()
}

/// Show an export or render in the file manager.
#[tauri::command]
fn reveal_output(path: String) -> Result<(), String> {
    let p = std::path::PathBuf::from(path);
    if !p.is_absolute() || !p.exists() {
        return Err("that file is no longer there".into());
    }
    reveal(&p)
}

/// Undo any audited change (curation, colour profile, people) by its audit id.
#[tauri::command]
async fn undo_change(state: State<'_, AppState>, audit_id: i64) -> Result<i64, String> {
    state
        .svc()
        .undo(audit_id, dailies_core::audit::Actor::Ui)
        .await
        .map_err(|e| format!("{e:#}"))
}

#[tauri::command]
fn faces_available(state: State<'_, AppState>) -> bool {
    state.svc().faces_available()
}

/// Search (P7-T1..T3): the search bar's live results. `query` is the typed text;
/// `rewrite` asks the LLM rewrite too (answers only if the model is loaded and idle, else
/// the plain result comes back at once), for the bar's second, refining request.
#[tauri::command]
async fn search(
    state: State<'_, AppState>,
    query: String,
    limit: Option<usize>,
    offset: Option<usize>,
    rewrite: Option<bool>,
) -> Result<dailies_service::search::SearchResponse, String> {
    let svc = state.svc();
    let mut req = dailies_service::search::SearchRequest::new(query);
    req.limit = limit;
    req.offset = offset;
    req.rewrite = rewrite.unwrap_or(false);
    svc.search(&req).await.map_err(err)
}

/// The search bar got focus: load the query-embedding models now, in the background.
#[tauri::command]
async fn search_warm(state: State<'_, AppState>) -> Result<(), String> {
    state.svc().search_engine().warm();
    Ok(())
}

/// LUT files, what each profile's looks resolve to, and the viewer default (P3-T3).
#[tauri::command]
fn looks(state: State<'_, AppState>) -> dailies_service::views::LooksView {
    let svc = state.svc();
    dailies_service::views::looks_view(svc.library(), &svc.looks())
}

/// Change a profile's look (`standard`/`vivid`/`off`) and/or the viewer default; stale
/// thumbnails are re-rendered. Returns the number of clips queued.
#[tauri::command]
async fn set_look(
    state: State<'_, AppState>,
    profile: Option<String>,
    look: Option<String>,
    viewer_rec709: Option<bool>,
) -> Result<usize, String> {
    let svc = state.svc();
    let mut looks = svc.looks();
    if let (Some(p), Some(l)) = (profile, look) {
        if !dailies_core::config::LooksConfig::LOOKS.contains(&l.as_str()) {
            return Err(format!("unknown look {l:?}"));
        }
        match p.as_str() {
            "dlog" => looks.dlog = l,
            "dlog2" => looks.dlog2 = l,
            _ => return Err(format!("profile {p:?} has no looks")),
        }
    }
    if let Some(v) = viewer_rec709 {
        looks.viewer_rec709 = v;
    }
    svc.set_looks(looks).await.map_err(|e| format!("{e:#}"))
}

/// Inline colour-profile correction (P2-T4 override, P3-T6 UI): the clip's proxy,
/// thumbnails, keyframes, faces and people are redone. Returns the audit id (undoable).
#[tauri::command]
async fn set_color_profile(
    state: State<'_, AppState>,
    id: i64,
    profile: String,
) -> Result<i64, String> {
    let p = dailies_service::ColorProfile::parse(&profile)
        .ok_or_else(|| format!("unknown profile {profile:?}"))?;
    state
        .svc()
        .set_color_profile(&[id], p)
        .await
        .map_err(|e| format!("{e:#}"))
}

/// The original's absolute path, if it is on this disk.
async fn original_file(svc: &Service, id: i64) -> Result<std::path::PathBuf, String> {
    let (rel, st) = dailies_service::views::original_path(svc.db(), id)
        .await
        .map_err(err)?
        .ok_or("clip has no original")?;
    if st != "present" {
        return Err(format!(
            "the original is not on this disk ({st}); it is in the backup"
        ));
    }
    svc.library().join_relative(&rel).map_err(err)
}

pub(crate) fn spawn_detached(cmd: &mut std::process::Command) -> Result<(), String> {
    cmd.spawn().map(|_| ()).map_err(err)
}

pub(crate) fn reveal(p: &std::path::Path) -> Result<(), String> {
    if cfg!(windows) {
        let mut arg = std::ffi::OsString::from("/select,");
        arg.push(p.as_os_str());
        spawn_detached(std::process::Command::new("explorer.exe").arg(arg))
    } else {
        spawn_detached(std::process::Command::new("open").arg("-R").arg(p))
    }
}

/// "Reveal original": select the file in Explorer / Finder.
#[tauri::command]
async fn reveal_original(state: State<'_, AppState>, id: i64) -> Result<(), String> {
    reveal(&original_file(&state.svc(), id).await?)
}

/// "Open in external player": the OS default app for the original (4K60 plays badly in
/// the webview, P0-T5).
#[tauri::command]
async fn open_original(state: State<'_, AppState>, id: i64) -> Result<(), String> {
    let p = original_file(&state.svc(), id).await?;
    if cfg!(windows) {
        spawn_detached(std::process::Command::new("explorer.exe").arg(&p))
    } else {
        spawn_detached(std::process::Command::new("open").arg(&p))
    }
}

/// "Open in Resolve": start DaVinci Resolve with the original as an argument and reveal
/// the file. Resolve may ignore the argument (it opens its project manager), so the file is
/// selected in Explorer for dragging into the media pool. A real bridge is P11-T3.
#[tauri::command]
async fn open_in_resolve(state: State<'_, AppState>, id: i64) -> Result<String, String> {
    let p = original_file(&state.svc(), id).await?;
    let candidates = [
        "C:/Program Files/Blackmagic Design/DaVinci Resolve/Resolve.exe",
        "/Applications/DaVinci Resolve/DaVinci Resolve.app/Contents/MacOS/Resolve",
    ];
    let exe = candidates
        .iter()
        .map(std::path::Path::new)
        .find(|p| p.is_file())
        .ok_or("DaVinci Resolve is not installed in its default location")?;
    spawn_detached(std::process::Command::new(exe).arg(&p))?;
    reveal(&p)?;
    Ok(exe.display().to_string())
}

/// The webview says whether it can decode HEVC (`canPlayType`). If not, proxies switch to
/// H.264 (D24 fallback) from the next start. Returns the configured codec.
#[tauri::command]
fn report_codec_support(state: State<'_, AppState>, hevc: bool) -> Result<String, String> {
    let dir = &state.config_dir;
    let mut cfg = dailies_core::Config::load_or_init(dir).map_err(err)?;
    if !hevc && cfg.proxy.codec == "hevc" {
        tracing::warn!("webview cannot decode HEVC; proxies switch to H.264 from the next start");
        cfg.proxy.codec = "h264".into();
        cfg.save(dir).map_err(err)?;
    }
    Ok(cfg.proxy.codec)
}

/// Viewer self-test only (`DAILIES_SELFTEST_VIEWER`): render the ffmpeg reference of proxy
/// frame `frame` with the LUT of `look` (`off` = none) into
/// `thumbs/selftest-ref-<clip>-<frame>-<look>.rgb` (raw rgb24) and return that file name
/// (served by the media endpoint).
#[tauri::command]
async fn selftest_reference(
    state: State<'_, AppState>,
    clip_id: i64,
    frame: u64,
    look: String,
) -> Result<String, String> {
    if std::env::var_os("DAILIES_SELFTEST_VIEWER").is_none() {
        return Err("viewer self-test is not enabled".into());
    }
    let svc = state.svc();
    let profile: String = sqlx_profile(&svc, clip_id).await?;
    let luts = dailies_media::lut::scan(&svc.library().luts_dir());
    let lut = dailies_media::lut::resolve(&luts, &svc.looks(), &profile, &look);
    let name = format!("selftest-ref-{clip_id}-{frame}-{look}.rgb");
    let out = svc.library().resolve_media("thumbs", &name).map_err(err)?;
    let tools = dailies_media::ffmpeg::Tools::locate(svc.config()).map_err(err)?;
    dailies_media::thumbs::render_reference(
        &tools,
        &svc.library().proxy_path(clip_id),
        frame,
        lut.map(|l| l.path.as_path()),
        &out,
    )
    .await
    .map_err(|e| format!("{e:#}"))?;
    Ok(name)
}

/// Viewer self-test only: apply the LUT of `look` with ffmpeg to the browser's own frame
/// (`rgb` = base64 rgb24), so the shader is compared on identical input. Returns the file
/// name of the result in `thumbs/`.
#[tauri::command]
async fn selftest_apply_lut(
    state: State<'_, AppState>,
    clip_id: i64,
    look: String,
    width: u32,
    height: u32,
    rgb: String,
) -> Result<String, String> {
    use base64::Engine;
    if std::env::var_os("DAILIES_SELFTEST_VIEWER").is_none() {
        return Err("viewer self-test is not enabled".into());
    }
    let svc = state.svc();
    let profile = sqlx_profile(&svc, clip_id).await?;
    let luts = dailies_media::lut::scan(&svc.library().luts_dir());
    let lut = dailies_media::lut::resolve(&luts, &svc.looks(), &profile, &look)
        .ok_or("no LUT for this clip and look")?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(rgb)
        .map_err(err)?;
    let name = format!("selftest-shader-{clip_id}-{look}.rgb");
    let out = svc.library().resolve_media("thumbs", &name).map_err(err)?;
    let tools = dailies_media::ffmpeg::Tools::locate(svc.config()).map_err(err)?;
    dailies_media::thumbs::apply_lut_raw(&tools, &bytes, width, height, &lut.path, &out)
        .await
        .map_err(|e| format!("{e:#}"))?;
    Ok(name)
}

async fn sqlx_profile(svc: &Service, clip_id: i64) -> Result<String, String> {
    let d = dailies_service::views::library_clip(svc.db(), "", clip_id)
        .await
        .map_err(err)?
        .ok_or("no such clip")?;
    Ok(d.color_profile)
}

/// The UI's media self-test result (video plays, seeks, WebGL can read the frame).
#[tauri::command]
fn report_selftest(state: State<'_, AppState>, result: serde_json::Value, name: Option<String>) {
    tracing::info!(target: "dailies::selftest", result = %result, "media self-test");
    let file = match name.as_deref() {
        Some(n) if !n.is_empty() && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') => {
            format!("selftest-{n}.json")
        }
        _ => "selftest.json".into(),
    };
    let path = state.svc().library().logs_dir().join(file);
    let _ = std::fs::write(path, serde_json::to_vec_pretty(&result).unwrap_or_default());
    let progress = name.as_deref().is_some_and(|n| n.ends_with("-progress"));
    if !progress && std::env::var_os("DAILIES_SELFTEST_EXIT").is_some() {
        std::process::exit(if result["ok"] == true { 0 } else { 3 });
    }
}

/// Job, ingest and backup events to the UI, plus OS notifications for ingests (P2-T6)
/// and backup alerts (P9-T1 token health).
pub(crate) fn forward_events(app: &AppHandle, svc: &Arc<Service>) {
    use tokio::sync::broadcast::error::RecvError;
    let handle = app.clone();
    let mut rx = svc.subscribe();
    tauri::async_runtime::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(ev) => {
                    let _ = handle.emit("job-event", ev);
                }
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => break,
            }
        }
    });
    let handle = app.clone();
    let mut irx = svc.subscribe_ingest();
    tauri::async_runtime::spawn(async move {
        loop {
            match irx.recv().await {
                Ok(ev) => {
                    if let Some((title, body)) = dailies_service::notification_text(&ev) {
                        notify(&handle, &title, &body);
                    }
                    let _ = handle.emit("ingest-event", ev);
                }
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => break,
            }
        }
    });
    let handle = app.clone();
    let mut brx = svc.subscribe_backup();
    tauri::async_runtime::spawn(async move {
        loop {
            match brx.recv().await {
                Ok(ev) => {
                    if let dailies_service::BackupEvent::Alert { message, .. } = &ev {
                        notify(&handle, "Dailies: backup needs attention", message);
                    }
                    // Per-file progress is chatty; the UI polls the status instead.
                    if !matches!(ev, dailies_service::BackupEvent::FileProgress { .. }) {
                        let _ = handle.emit("backup-event", ev);
                    }
                }
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => break,
            }
        }
    });
}

fn notify(app: &AppHandle, title: &str, body: &str) {
    if let Err(e) = app.notification().builder().title(title).body(body).show() {
        tracing::warn!(error = %e, "notification failed");
    }
    tracing::info!(target: "dailies::notify", "{title}: {body}");
}

fn show_main(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
}

/// Quit for real; the service is shut down in the `ExitRequested` handler.
fn quit(app: &AppHandle) {
    app.exit(0);
}

fn build_tray(app: &tauri::App) -> tauri::Result<()> {
    let show = MenuItem::with_id(app, "show", "Show Dailies", true, None::<&str>)?;
    let pause = MenuItem::with_id(app, "pause", "Pause processing", true, None::<&str>)?;
    let resume = MenuItem::with_id(app, "resume", "Resume processing", true, None::<&str>)?;
    let quit_i = MenuItem::with_id(app, "quit", "Quit (stops processing)", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show, &pause, &resume, &quit_i])?;
    let mut tray = TrayIconBuilder::with_id("main")
        .tooltip("Dailies")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, ev| match ev.id().as_ref() {
            "show" => show_main(app),
            "pause" => app.state::<AppState>().svc().scheduler().pause(),
            "resume" => app.state::<AppState>().svc().scheduler().resume(),
            "quit" => quit(app),
            _ => {}
        })
        .on_tray_icon_event(|tray, ev| {
            if let tauri::tray::TrayIconEvent::DoubleClick { .. } = ev {
                show_main(tray.app_handle());
            }
        });
    if let Some(icon) = app.default_window_icon() {
        tray = tray.icon(icon.clone());
    }
    tray.build(app)?;
    Ok(())
}

fn main() {
    let config_dir = dailies_core::config::default_config_dir().expect("config dir");
    let (_, library) = dailies_core::bootstrap(&config_dir).expect("library setup");
    let _log = dailies_service::logging::init(&library.logs_dir(), cfg!(debug_assertions)).ok();

    let app = tauri::Builder::default()
        // Must be the first plugin: a second launch focuses this window and exits.
        .plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            // `--hidden` (login autostart, or `dailies-mcp-stdio` starting the app for an
            // agent) must not pop the window up.
            if args.iter().any(|a| a == "--hidden") {
                tracing::info!("second instance launched hidden; already running");
                return;
            }
            tracing::info!("second instance launched; focusing the existing window");
            show_main(app);
        }))
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_autostart::init(
            MacosLauncher::LaunchAgent,
            Some(vec!["--hidden"]),
        ))
        .setup(move |app| {
            let mut opts = ServiceOptions::new(config_dir.clone());
            // `dailies-mcp-stdio` starts the app minimised to the tray from this (P8-T1).
            opts.launcher = std::env::current_exe()
                .ok()
                .map(|exe| dailies_service::Launcher {
                    exe,
                    args: vec!["--hidden".into()],
                    only_if_missing: false,
                });
            if demo_enabled() {
                opts.extra_stages.push(Arc::new(DemoStage::default()));
            }
            let svc = match tauri::async_runtime::block_on(Service::start(opts)) {
                Ok(s) => Arc::new(s),
                Err(StartError::AlreadyRunning(root)) => {
                    // e.g. dailiesd owns the library. The single-instance plugin covers a
                    // second copy of the app itself.
                    tracing::error!(library = %root.display(), "library already in use; exiting");
                    eprintln!("Dailies: another process already owns {}", root.display());
                    std::process::exit(1);
                }
                Err(e) => return Err(e.into()),
            };

            let selftest = std::env::var_os(SELFTEST_ENV).and_then(|src| {
                let dst = svc.library().resolve_media("proxies", SELFTEST_NAME).ok()?;
                std::fs::copy(&src, &dst)
                    .map_err(|e| tracing::error!(error = %e, "self-test copy failed"))
                    .ok()?;
                Some(SELFTEST_NAME.to_owned())
            });

            forward_events(app.handle(), &svc);
            settings::forward_model_events(app.handle(), &svc);
            app.manage(AppState {
                svc: std::sync::RwLock::new(svc),
                config_dir: config_dir.clone(),
                selftest,
            });
            build_tray(app)?;
            // Started at login: stay in the tray.
            if std::env::args().any(|a| a == "--hidden")
                && let Some(w) = app.get_webview_window("main")
            {
                let _ = w.hide();
            }
            Ok(())
        })
        .on_window_event(|window, event| match event {
            // Closing the window hides to the tray; processing keeps going.
            WindowEvent::CloseRequested { api, .. } => {
                api.prevent_close();
                let _ = window.hide();
            }
            // Drag-and-drop import: every dropped folder is imported (P2-T1).
            WindowEvent::DragDrop(DragDropEvent::Drop { paths, .. }) => {
                if let Some(state) = window.app_handle().try_state::<AppState>() {
                    for p in paths {
                        match state.svc().ingest().request(p, false) {
                            Ok(_) => tracing::info!(path = %p.display(), "dropped folder queued"),
                            Err(e) => {
                                tracing::warn!(path = %p.display(), error = %e, "drop ignored")
                            }
                        }
                    }
                }
            }
            _ => {}
        })
        .invoke_handler(tauri::generate_handler![
            status,
            media_access,
            list_jobs,
            list_clips,
            list_ingests,
            ingest_recent,
            import_folder,
            add_demo_job,
            set_paused,
            retry_job,
            start_on_login,
            backup_status,
            backup_connect_drive,
            backup_connect_folder,
            backup_now,
            restore_from_backup,
            storage_set_eviction,
            storage_set_threshold,
            storage_check,
            download_originals,
            set_keep_local,
            report_selftest,
            library_clips,
            library_clip,
            day_view,
            clip_detail,
            search,
            search_warm,
            looks,
            set_look,
            set_color_profile,
            clip_curation,
            sequences_list,
            sequence_view,
            sequence_act,
            sequence_output,
            edit_output,
            export_dir,
            reveal_output,
            curate,
            curation_lists,
            delete_plan,
            delete_clips,
            deleted_clips,
            restore_clips,
            undo_change,
            reveal_original,
            open_original,
            open_in_resolve,
            report_codec_support,
            selftest_reference,
            selftest_apply_lut,
            mcp_config,
            people_overview,
            person_page,
            face_cluster,
            voice_cluster,
            people_action,
            people_history,
            forget_person,
            faces_available,
            settings::setup_state,
            settings::setup_finish,
            settings::set_library_root,
            settings::restart_service_cmd,
            settings::import_luts,
            settings::models_view,
            settings::models_download,
            settings::models_cancel,
            settings::reprocess_stages,
            settings::reprocess_stage,
            settings::integrity_check,
            settings::integrity_last,
            settings::export_diagnostics,
            settings::open_folder,
            settings::reveal_file,
            settings::app_info,
            settings::card_cleanup_setting,
            settings::card_cleanup_cards,
            settings::card_cleanup_check,
            settings::card_cleanup_clear
        ])
        .build(tauri::generate_context!())
        .expect("error while building Dailies");

    app.run(|app, event| {
        if let RunEvent::ExitRequested { api, code, .. } = event {
            // No windows left (code None) is not a reason to quit: we live in the tray.
            if code.is_none() {
                api.prevent_exit();
            } else if let Some(state) = app.try_state::<AppState>() {
                let svc = state.svc().clone();
                tauri::async_runtime::block_on(svc.shutdown());
            }
        }
    });
}
