//! "Reprocess library with new model" (P10-T3).
//!
//! A reprocess is a **pipeline_version bump** that the job reconciler (P1-T4) picks up: the
//! stage's reprocess generation (`[reprocess]` in the config) goes up by one, its
//! effective version becomes `<own>+r<n>`, and every clip whose output is at another
//! version gets a job at [`priority::REPROCESS`](dailies_jobs::priority::REPROCESS), below
//! new ingests and backfill. Dependent stages follow once their input is current (their
//! effective version hashes the upstream one).
//!
//! Old outputs stay until the new ones are complete: each stage writes a clip's rows in
//! one transaction (delete + insert, or update in place), and `stage_outputs` moves to the
//! new version only when the job completes, so search, the viewer and MCP keep reading
//! the old transcript / captions / faces of a clip until its new ones replace them.
//!
//! Only stages that read local derivatives can be reprocessed (D17): `telemetry`, `proxy`
//! and `audio` read the original, which may be evicted, so they are refused here and a
//! reprocess never downloads anything from the backup.

use dailies_core::Config;
use dailies_jobs::queue::{self, StageProgress};
use serde::Serialize;

use crate::Service;

/// Stages that read the original (D17); never reprocessed from the library (an evicted
/// clip would need its original downloaded).
pub const NOT_REPROCESSABLE: &[&str] = dailies_backup::storage::ORIGINAL_STAGES;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StageInfo {
    #[serde(flatten)]
    pub progress: StageProgress,
    pub reprocessable: bool,
    /// What the stage makes, for the Settings → Processing table.
    pub label: &'static str,
    /// Stages that run again after this one (their input changes).
    pub dependents: Vec<&'static str>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReprocessReport {
    pub stage: String,
    pub generation: u32,
    pub version: String,
    /// Clips that got a reprocess job for this stage now (dependents follow later).
    pub jobs_created: u64,
    /// Stale queued/failed jobs dropped (they were at the old version).
    pub stale_jobs_dropped: u64,
    pub dependents: Vec<&'static str>,
}

pub fn label(stage: &str) -> &'static str {
    match stage {
        "telemetry" => "Camera telemetry (ISO, shutter, gimbal)",
        "proxy" => "Proxies for playback",
        "thumbs" => "Thumbnails",
        "audio" => "Kept audio and mic setup",
        "transcribe" => "Transcripts (Whisper)",
        "diarize" => "Speakers within a clip",
        "voices" => "Voice groups across clips",
        "faces" => "Faces (detect and embed)",
        "people" => "Face groups and people",
        "segment" => "Scenes",
        "keyframes" => "Keyframes",
        "caption" => "Scene captions (VLM)",
        "embed" => "Search vectors",
        "day" => "Events and day summaries",
        _ => "Other",
    }
}

/// Every registered stage with its progress at the current version.
pub async fn stages(svc: &Service) -> anyhow::Result<Vec<StageInfo>> {
    let reg = svc.scheduler().registry();
    Ok(queue::stage_progress(svc.db(), reg)
        .await?
        .into_iter()
        .map(|p| StageInfo {
            reprocessable: !NOT_REPROCESSABLE.contains(&p.stage.as_str()),
            label: label(&p.stage),
            dependents: reg.dependents(&p.stage),
            progress: p,
        })
        .collect())
}

/// Bump `stage`'s reprocess generation, save it in the config, and queue the work.
pub async fn reprocess(svc: &Service, stage: &str) -> anyhow::Result<ReprocessReport> {
    let reg = svc.scheduler().registry();
    anyhow::ensure!(reg.get(stage).is_some(), "no stage {stage:?} in this build");
    anyhow::ensure!(
        !NOT_REPROCESSABLE.contains(&stage),
        "{stage} reads the original file, which may only be in the backup; it can't be reprocessed from the library"
    );
    let mut cfg = Config::load_or_init(svc.config_dir())?;
    let generation = cfg.reprocess.get(stage).copied().unwrap_or(0) + 1;
    cfg.reprocess.insert(stage.to_owned(), generation);
    cfg.save(svc.config_dir())?;
    reg.set_generation(stage, generation);
    let stale_jobs_dropped = queue::drop_stale_jobs(svc.db(), reg).await?;
    let before = pending(svc, stage).await?;
    svc.scheduler().reconcile_all().await?;
    let after = pending(svc, stage).await?;
    let version = reg.effective_version(stage).unwrap_or_default();
    tracing::info!(stage, generation, %version, jobs = after - before, "reprocess queued");
    Ok(ReprocessReport {
        stage: stage.to_owned(),
        generation,
        version,
        jobs_created: (after - before).max(0) as u64,
        stale_jobs_dropped,
        dependents: reg.dependents(stage),
    })
}

async fn pending(svc: &Service, stage: &str) -> anyhow::Result<i64> {
    Ok(sqlx::query_scalar(
        "SELECT count(*) FROM jobs WHERE kind = ?1 AND state IN ('queued', 'running')",
    )
    .bind(stage)
    .fetch_one(svc.db().pool())
    .await?)
}
