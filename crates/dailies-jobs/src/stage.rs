//! Stages: the units of work the reconciler derives jobs from.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use dailies_core::{ClipId, Db, Library};
use serde::Serialize;
use tokio::sync::broadcast;

use crate::events::JobEvent;

/// Concurrency budget a stage draws from (P1-T4). The scheduler caps running jobs per class
/// so the VLM and Whisper don't fight over memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceClass {
    Io,
    Cpu,
    /// The VLM / LLM (llama-server).
    GpuHeavy,
    /// Whisper, ONNX models.
    GpuLight,
    /// Hardware video encode/decode (proxies, P3-T1): one at a time, the encoder block is
    /// shared and two encodes run no faster than one.
    Media,
}

impl ResourceClass {
    pub const ALL: [ResourceClass; 5] = [
        ResourceClass::Io,
        ResourceClass::Cpu,
        ResourceClass::GpuHeavy,
        ResourceClass::GpuLight,
        ResourceClass::Media,
    ];
}

/// Job priorities: new ingest > backfill > reprocess. Higher runs first.
pub mod priority {
    pub const INGEST: i64 = 100;
    pub const BACKFILL: i64 = 50;
    pub const REPROCESS: i64 = 10;
}

/// Everything a running job gets.
#[derive(Clone)]
pub struct JobCtx {
    pub job_id: i64,
    pub clip_id: ClipId,
    pub kind: String,
    /// 1 on the first try.
    pub attempt: i64,
    pub pipeline_version: String,
    pub db: Db,
    pub library: Library,
    pub(crate) events: broadcast::Sender<JobEvent>,
}

impl JobCtx {
    /// Report progress in 0..=1. Sent to the UI as an event; the DB copy is best effort.
    pub async fn progress(&self, fraction: f64) {
        let fraction = fraction.clamp(0.0, 1.0);
        let _ = self.events.send(JobEvent::progress(self, fraction));
        let _ = sqlx::query("UPDATE jobs SET progress = ?1 WHERE id = ?2")
            .bind(fraction)
            .bind(self.job_id)
            .execute(self.db.pool())
            .await;
    }

    /// A temp path on the library volume for write-then-rename outputs.
    pub fn temp_path(&self, name: &str) -> std::path::PathBuf {
        self.library
            .tmp_dir()
            .join(format!("job{}-a{}-{name}", self.job_id, self.attempt))
    }
}

/// A pipeline stage. Implementations must be **idempotent**: write outputs under a temp
/// name and swap them in, so a job killed mid-run can simply run again.
#[async_trait]
pub trait Stage: Send + Sync + 'static {
    /// Stable id, used as `jobs.kind` and `stage_outputs.stage`.
    fn name(&self) -> &'static str;
    /// This stage's own pipeline version (model id + prompt hash, or a code version).
    /// Bump it and the reconciler reprocesses every clip.
    fn version(&self) -> String;
    /// Stages whose current output this one needs.
    fn deps(&self) -> &'static [&'static str] {
        &[]
    }
    fn resource_class(&self) -> ResourceClass;
    /// Whether this stage applies to clips from `source_profile` (`clips.source_profile`,
    /// D14). Default: every source.
    fn applies_to(&self, source_profile: &str) -> bool {
        let _ = source_profile;
        true
    }
    /// Attempts before the job is marked `failed`.
    fn max_attempts(&self) -> i64 {
        5
    }
    async fn run(&self, ctx: &JobCtx) -> anyhow::Result<()>;
}

#[derive(Debug, thiserror::Error)]
pub enum RegistryError {
    #[error("stage {0:?} registered twice")]
    Duplicate(String),
    #[error("stage {stage:?} depends on unknown stage {dep:?}")]
    UnknownDep { stage: String, dep: String },
    #[error("dependency cycle involving {0:?}")]
    Cycle(String),
}

/// The stages that exist in this build, in dependency order.
///
/// Cheap to clone; clones share the effective versions, so a reprocess generation set
/// with [`Registry::set_generation`] is seen by the scheduler, the reconciler and every
/// other holder at once (P10-T3).
#[derive(Clone, Default)]
pub struct Registry {
    ordered: Vec<Arc<dyn Stage>>,
    versions: Arc<RwLock<Versions>>,
}

#[derive(Default)]
struct Versions {
    /// Reprocess generation per stage ("Reprocess library", P10-T3); 0 = never bumped.
    generations: HashMap<String, u32>,
    effective: HashMap<&'static str, String>,
}

impl Registry {
    pub fn new(stages: Vec<Arc<dyn Stage>>) -> Result<Self, RegistryError> {
        let mut by_name: HashMap<&'static str, Arc<dyn Stage>> = HashMap::new();
        for s in &stages {
            if by_name.insert(s.name(), s.clone()).is_some() {
                return Err(RegistryError::Duplicate(s.name().into()));
            }
        }
        for s in &stages {
            for d in s.deps() {
                if !by_name.contains_key(d) {
                    return Err(RegistryError::UnknownDep {
                        stage: s.name().into(),
                        dep: (*d).into(),
                    });
                }
            }
        }
        // Topological order (Kahn), stable with respect to registration order.
        let mut ordered: Vec<Arc<dyn Stage>> = Vec::new();
        let mut done: std::collections::HashSet<&'static str> = Default::default();
        while ordered.len() < stages.len() {
            let before = ordered.len();
            for s in &stages {
                if !done.contains(s.name()) && s.deps().iter().all(|d| done.contains(d)) {
                    done.insert(s.name());
                    ordered.push(s.clone());
                }
            }
            if ordered.len() == before {
                let stuck = stages.iter().find(|s| !done.contains(s.name())).unwrap();
                return Err(RegistryError::Cycle(stuck.name().into()));
            }
        }
        let versions = Versions {
            generations: HashMap::new(),
            effective: effective_versions(&ordered, &HashMap::new()),
        };
        Ok(Self {
            ordered,
            versions: Arc::new(RwLock::new(versions)),
        })
    }

    /// Apply reprocess generations (`[reprocess]` in the config): a stage at generation
    /// `n > 0` has the effective version `<own>+r<n>`, so every clip whose output is at
    /// another version gets a reprocess job, and its dependents follow (P10-T3). Unknown
    /// stage names are ignored.
    pub fn set_generations(&self, gens: &BTreeMap<String, u32>) {
        let mut v = self.versions.write().unwrap();
        v.generations = gens
            .iter()
            .filter(|(k, n)| **n > 0 && self.get(k).is_some())
            .map(|(k, n)| (k.clone(), *n))
            .collect();
        v.effective = effective_versions(&self.ordered, &v.generations);
    }

    /// Set one stage's reprocess generation (see [`Registry::set_generations`]).
    pub fn set_generation(&self, stage: &str, generation: u32) {
        let mut v = self.versions.write().unwrap();
        if generation == 0 {
            v.generations.remove(stage);
        } else {
            v.generations.insert(stage.to_owned(), generation);
        }
        v.effective = effective_versions(&self.ordered, &v.generations);
    }

    /// The stage's current reprocess generation (0 = never bumped).
    pub fn generation(&self, stage: &str) -> u32 {
        self.versions
            .read()
            .unwrap()
            .generations
            .get(stage)
            .copied()
            .unwrap_or(0)
    }

    /// Stages that (transitively) depend on `stage`, in dependency order.
    pub fn dependents(&self, stage: &str) -> Vec<&'static str> {
        let mut hit: std::collections::HashSet<&str> = std::collections::HashSet::new();
        hit.insert(stage);
        let mut out = Vec::new();
        for s in &self.ordered {
            if s.deps().iter().any(|d| hit.contains(d)) {
                hit.insert(s.name());
                out.push(s.name());
            }
        }
        out
    }

    pub fn stages(&self) -> &[Arc<dyn Stage>] {
        &self.ordered
    }

    pub fn get(&self, name: &str) -> Option<&Arc<dyn Stage>> {
        self.ordered.iter().find(|s| s.name() == name)
    }

    /// The pipeline_version jobs and outputs of `stage` are recorded at.
    pub fn effective_version(&self, stage: &str) -> Option<String> {
        self.versions.read().unwrap().effective.get(stage).cloned()
    }

    /// Every stage's effective version (one consistent snapshot).
    pub fn effective_versions(&self) -> HashMap<&'static str, String> {
        self.versions.read().unwrap().effective.clone()
    }

    pub fn kinds_for(&self, class: ResourceClass) -> Vec<&'static str> {
        self.ordered
            .iter()
            .filter(|s| s.resource_class() == class)
            .map(|s| s.name())
            .collect()
    }
}

/// Effective version: own version (plus `+r<generation>` after a reprocess), plus a hash
/// of the deps' effective versions, so reprocessing an upstream stage cascades downstream.
fn effective_versions(
    ordered: &[Arc<dyn Stage>],
    generations: &HashMap<String, u32>,
) -> HashMap<&'static str, String> {
    let mut versions: HashMap<&'static str, String> = HashMap::new();
    for s in ordered {
        let mut own = s.version();
        if let Some(g) = generations.get(s.name()).filter(|g| **g > 0) {
            own = format!("{own}+r{g}");
        }
        let v = if s.deps().is_empty() {
            own
        } else {
            let mut dep_key = String::new();
            for d in s.deps() {
                dep_key.push_str(d);
                dep_key.push('=');
                dep_key.push_str(&versions[d]);
                dep_key.push(';');
            }
            format!("{own}#{:08x}", fnv1a(dep_key.as_bytes()) as u32)
        };
        versions.insert(s.name(), v);
    }
    versions
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}
