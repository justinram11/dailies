//! Settings page and first-run wizard commands (P10-T1, P10-T3, P10-T5, P10-T6).

use std::sync::Arc;

use dailies_service::{Service, ServiceOptions};
use serde::Serialize;
use tauri::{AppHandle, Emitter, State};

use crate::{AppState, demo_enabled, err, forward_events, spawn_detached};

/// Stop the service and start a fresh one on whatever the config says now (a new library
/// folder, new models picked up by the stages, D41).
pub async fn restart_service(app: &AppHandle, state: &AppState) -> Result<(), String> {
    let old = state.svc();
    old.shutdown().await;
    let mut o = ServiceOptions::new(state.config_dir.clone());
    o.launcher = std::env::current_exe()
        .ok()
        .map(|exe| dailies_service::Launcher {
            exe,
            args: vec!["--hidden".into()],
            only_if_missing: false,
        });
    if demo_enabled() {
        o.extra_stages
            .push(Arc::new(dailies_service::demo::DemoStage::default()));
    }
    let svc = Arc::new(Service::start(o).await.map_err(err)?);
    *state.svc.write().unwrap() = svc.clone();
    forward_events(app, &svc);
    forward_model_events(app, &svc);
    let _ = app.emit("library-replaced", ());
    Ok(())
}

pub fn forward_model_events(app: &AppHandle, svc: &Arc<Service>) {
    use tokio::sync::broadcast::error::RecvError;
    let handle = app.clone();
    let mut rx = svc.models().subscribe();
    tauri::async_runtime::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(ev) => {
                    let _ = handle.emit("model-event", ev);
                }
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => break,
            }
        }
    });
}

#[tauri::command]
pub async fn setup_state(
    state: State<'_, AppState>,
) -> Result<dailies_service::setup::SetupState, String> {
    dailies_service::setup::state(&state.svc())
        .await
        .map_err(err)
}

/// "Finish" (or "Skip setup"): remember it and restart the service so the stages see the
/// models that were downloaded.
#[tauri::command]
pub async fn setup_finish(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    dailies_service::setup::finish(&state.config_dir).map_err(err)?;
    restart_service(&app, &state).await
}

/// Use another library folder (new or existing); nothing is moved. Restarts the service.
#[tauri::command]
pub async fn set_library_root(
    app: AppHandle,
    state: State<'_, AppState>,
    path: String,
) -> Result<String, String> {
    let p =
        dailies_service::setup::set_library_root(&state.config_dir, std::path::Path::new(&path))
            .map_err(|e| format!("{e:#}"))?;
    restart_service(&app, &state).await?;
    Ok(p.display().to_string())
}

#[tauri::command]
pub async fn restart_service_cmd(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    restart_service(&app, &state).await
}

/// Import DJI's LUTs (a folder, searched recursively, or one `.cube`). Thumbnails whose
/// look now resolves to another LUT are re-rendered.
#[tauri::command]
pub async fn import_luts(
    state: State<'_, AppState>,
    path: String,
) -> Result<dailies_service::setup::LutImport, String> {
    let svc = state.svc();
    let r =
        dailies_service::setup::import_luts(&svc.library().luts_dir(), std::path::Path::new(&path))
            .map_err(|e| format!("{e:#}"))?;
    if !r.imported.is_empty() {
        svc.set_looks(svc.looks()).await.map_err(err)?;
    }
    Ok(r)
}

#[tauri::command]
pub fn models_view(state: State<'_, AppState>) -> dailies_service::model_downloads::ModelsView {
    state.svc().models().view()
}

#[tauri::command]
pub fn models_download(state: State<'_, AppState>, ids: Vec<String>) -> Result<usize, String> {
    state.svc().models().start(&ids).map_err(err)
}

#[tauri::command]
pub fn models_cancel(state: State<'_, AppState>) {
    state.svc().models().cancel();
}

#[tauri::command]
pub async fn reprocess_stages(
    state: State<'_, AppState>,
) -> Result<Vec<dailies_service::reprocess::StageInfo>, String> {
    dailies_service::reprocess::stages(&state.svc())
        .await
        .map_err(err)
}

#[tauri::command]
pub async fn reprocess_stage(
    state: State<'_, AppState>,
    stage: String,
) -> Result<dailies_service::reprocess::ReprocessReport, String> {
    dailies_service::reprocess::reprocess(&state.svc(), &stage)
        .await
        .map_err(|e| format!("{e:#}"))
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct IntegrityProgress {
    done: u64,
    total: u64,
}

/// Library integrity check; progress arrives as `integrity-progress` events.
#[tauri::command]
pub async fn integrity_check(
    app: AppHandle,
    state: State<'_, AppState>,
    full: bool,
) -> Result<dailies_service::integrity::IntegrityReport, String> {
    let svc = state.svc();
    let last = std::sync::Mutex::new(std::time::Instant::now());
    dailies_service::integrity::check(
        svc.db(),
        svc.library(),
        dailies_service::integrity::IntegrityOptions { full },
        &|done, total, _| {
            let mut l = last.lock().unwrap();
            if done == total || l.elapsed() > std::time::Duration::from_millis(200) {
                *l = std::time::Instant::now();
                let _ = app.emit("integrity-progress", IntegrityProgress { done, total });
            }
        },
    )
    .await
    .map_err(|e| format!("{e:#}"))
}

#[tauri::command]
pub fn integrity_last(
    state: State<'_, AppState>,
) -> Option<dailies_service::integrity::IntegrityReport> {
    dailies_service::integrity::last_report(state.svc().library())
}

/// Write the diagnostics zip to the Downloads folder (or the logs folder) and return it.
#[tauri::command]
pub async fn export_diagnostics(
    state: State<'_, AppState>,
) -> Result<dailies_service::diagnostics::BundleReport, String> {
    let svc = state.svc();
    let out = dirs_download().unwrap_or_else(|| svc.library().logs_dir());
    let sidecars: serde_json::Map<String, serde_json::Value> =
        dailies_core::sidecar::check_all(svc.config())
            .await
            .into_iter()
            .map(|(s, r)| {
                (
                    s.name().to_owned(),
                    match r {
                        Ok(i) => serde_json::json!(i.version),
                        Err(e) => serde_json::json!(format!("unavailable: {e}")),
                    },
                )
            })
            .collect();
    let jobs = dailies_jobs::queue::counts(svc.db()).await.map_err(err)?;
    dailies_service::diagnostics::export(
        &dailies_service::diagnostics::BundleInputs {
            config_dir: &state.config_dir,
            library: svc.library(),
            db: svc.db(),
            app_version: env!("CARGO_PKG_VERSION"),
            extra: serde_json::json!({
                "host": "app",
                "sidecars": sidecars,
                "queue": jobs,
                "paused": svc.scheduler().is_paused(),
            }),
        },
        &out,
    )
    .await
    .map_err(|e| format!("{e:#}"))
}

fn dirs_download() -> Option<std::path::PathBuf> {
    // `directories` is a dependency of dailies-core; use the OS default folder.
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))?;
    let d = std::path::Path::new(&home).join("Downloads");
    d.is_dir().then_some(d)
}

/// Open one of Dailies' own folders in Explorer / Finder.
#[tauri::command]
pub fn open_folder(state: State<'_, AppState>, which: String) -> Result<(), String> {
    let svc = state.svc();
    let cfg = dailies_core::Config::load_or_init(&state.config_dir).map_err(err)?;
    let p = match which.as_str() {
        "logs" => svc.library().logs_dir(),
        "library" => svc.library().root().to_owned(),
        "models" => cfg.models_dir(),
        "luts" => svc.library().luts_dir(),
        "config" => state.config_dir.clone(),
        "downloads" => dirs_download().ok_or("no Downloads folder")?,
        _ => return Err(format!("unknown folder {which:?}")),
    };
    std::fs::create_dir_all(&p).map_err(err)?;
    let exe = if cfg!(windows) {
        "explorer.exe"
    } else {
        "open"
    };
    spawn_detached(std::process::Command::new(exe).arg(&p))
}

/// Select a file Dailies just wrote (the diagnostics zip) in Explorer / Finder.
#[tauri::command]
pub fn reveal_file(path: String) -> Result<(), String> {
    let p = std::path::PathBuf::from(&path);
    if !p.is_file() {
        return Err("file not found".into());
    }
    crate::reveal(&p)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppInfo {
    version: &'static str,
    os: &'static str,
    arch: &'static str,
    sidecars: Vec<SidecarInfo>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SidecarInfo {
    name: &'static str,
    version: Option<String>,
    path: Option<String>,
    error: Option<String>,
}

#[tauri::command]
pub async fn app_info(state: State<'_, AppState>) -> Result<AppInfo, String> {
    let svc = state.svc();
    let sidecars = dailies_core::sidecar::check_all(svc.config())
        .await
        .into_iter()
        .map(|(s, r)| match r {
            Ok(i) => SidecarInfo {
                name: s.name(),
                version: Some(i.version),
                path: Some(i.path.display().to_string()),
                error: None,
            },
            Err(e) => SidecarInfo {
                name: s.name(),
                version: None,
                path: None,
                error: Some(e.to_string()),
            },
        })
        .collect();
    Ok(AppInfo {
        version: env!("CARGO_PKG_VERSION"),
        os: std::env::consts::OS,
        arch: std::env::consts::ARCH,
        sidecars,
    })
}

// ---- P10-T6: card cleanup ----

/// Get (enable = None) or set "Offer to clear cards once they are safe" (off by default).
#[tauri::command]
pub fn card_cleanup_setting(
    state: State<'_, AppState>,
    enable: Option<bool>,
) -> Result<bool, String> {
    let mut cfg = dailies_core::Config::load_or_init(&state.config_dir).map_err(err)?;
    if let Some(on) = enable {
        cfg.ingest.offer_card_cleanup = on;
        cfg.save(&state.config_dir).map_err(err)?;
    }
    Ok(cfg.ingest.offer_card_cleanup)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CardRow {
    #[serde(flatten)]
    card: dailies_backup::card_cleanup::KnownCard,
    /// The folder / drive it was last imported from is there now.
    mounted: bool,
}

#[tauri::command]
pub async fn card_cleanup_cards(state: State<'_, AppState>) -> Result<Vec<CardRow>, String> {
    let svc = state.svc();
    Ok(dailies_backup::card_cleanup::known_cards(svc.db())
        .await
        .map_err(err)?
        .into_iter()
        .map(|c| CardRow {
            mounted: c
                .last_root
                .as_deref()
                .is_some_and(|r| std::path::Path::new(r).is_dir()),
            card: c,
        })
        .collect())
}

/// First confirmation: check the card now; a token comes back only if it can be cleared.
#[tauri::command]
pub async fn card_cleanup_check(
    state: State<'_, AppState>,
    root: String,
) -> Result<dailies_service::backup::CardCleanupOffer, String> {
    state
        .svc()
        .backup()
        .card_cleanup_plan(std::path::Path::new(&root))
        .await
        .map_err(|e| format!("{e:#}"))
}

/// Second confirmation: the token plus the card's name typed by the user.
#[tauri::command]
pub async fn card_cleanup_clear(
    state: State<'_, AppState>,
    token: String,
    typed: String,
) -> Result<dailies_backup::card_cleanup::CleanupReport, String> {
    state
        .svc()
        .backup()
        .card_cleanup_clear(&token, &typed)
        .await
        .map_err(|e| format!("{e:#}"))
}
