//! Faces and people (Phase 6, M5).
//!
//! - [`model`]: SCRFD detection and ArcFace embeddings on ONNX Runtime (CPU), alignment,
//!   quality, mouth activity, the screen/frame test. **InsightFace's weights are for
//!   non-commercial research use only**; the detector and recogniser are traits, so they
//!   can be replaced.
//! - [`track`]: detections → face tracks within a clip.
//! - [`stage`]: the `faces` stage (P6-T1): detect, track, embed on the proxy.
//! - [`service`]: face clusters, exemplars, derived face → person links and the face
//!   actions (P6-T2, P6-T4), the [`Faces`] service.
//! - [`joint`]: face–voice evidence and link questions (P6-T3).
//! - [`people`]: the People facade over faces and voices that the UI and `dailiesd` call
//!   (naming, merging, splitting, undo, person pages, "forget this person").
//! - [`eval`]: the labelled people test set (P6-T6).
//!
//! The `people` stage ([`PeopleStage`]) runs per clip after `faces` (and `voices` when
//! diarization is available): face–voice evidence, cluster assignment, person links.

#![allow(clippy::type_complexity)] // wide SQL rows

pub mod eval;
pub mod joint;
pub mod model;
pub mod people;
pub mod service;
pub mod stage;
pub mod track;

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use dailies_core::Config;
use dailies_jobs::{JobCtx, ResourceClass, Stage};
use tokio::sync::OnceCell;

pub use people::People;
pub use service::{Faces, SharedFaces};
pub use stage::FacesStage;

pub use crate::voices::{decode, encode};

type Loaded = (Arc<dyn model::FaceDetector>, Arc<dyn model::FaceEmbedder>);

/// The face models this machine has: found at start-up, loaded on first use.
pub struct FaceModels {
    paths: Option<(PathBuf, PathBuf, PathBuf)>,
    det_id: String,
    rec_id: String,
    loaded: OnceCell<Loaded>,
}

impl FaceModels {
    pub fn new(config: &Config) -> Arc<Self> {
        let f = &config.faces;
        let det = config.model_path(&f.detector_model);
        let rec = config.model_path(&f.recognizer_model);
        let stem = |p: &std::path::Path| {
            p.file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default()
        };
        let paths = if !f.enabled {
            None
        } else if !(det.is_file() && rec.is_file()) {
            tracing::warn!(detector = %det.display(), recogniser = %rec.display(), "faces off: models not found");
            None
        } else {
            match crate::embed::onnxruntime_path(config) {
                Ok(lib) => Some((det.clone(), rec.clone(), lib)),
                Err(e) => {
                    tracing::warn!(error = %e, "faces off: no onnxruntime");
                    None
                }
            }
        };
        Arc::new(Self {
            det_id: stem(&det),
            rec_id: stem(&rec),
            paths,
            loaded: OnceCell::new(),
        })
    }

    /// Models given directly (tests, another detector).
    pub fn from_parts(
        det: Arc<dyn model::FaceDetector>,
        rec: Arc<dyn model::FaceEmbedder>,
    ) -> Arc<Self> {
        let cell = OnceCell::new();
        let (d, r) = (det.model_id().to_owned(), rec.model_id().to_owned());
        let _ = cell.set((det, rec));
        Arc::new(Self {
            paths: None,
            det_id: d,
            rec_id: r,
            loaded: cell,
        })
    }

    pub fn available(&self) -> bool {
        self.paths.is_some() || self.loaded.initialized()
    }
    pub fn detector_id(&self) -> String {
        self.det_id.clone()
    }
    /// The embedding model id (`w600k_r50`), stored with every embedding and cluster.
    pub fn recognizer_id(&self) -> String {
        self.rec_id.clone()
    }

    pub async fn load(&self) -> anyhow::Result<Loaded> {
        self.loaded
            .get_or_try_init(|| async {
                let (det, rec, lib) = self
                    .paths
                    .clone()
                    .ok_or_else(|| anyhow::anyhow!("no face models"))?;
                let r = tokio::task::spawn_blocking(move || -> anyhow::Result<Loaded> {
                    Ok((
                        Arc::new(model::Scrfd::load(&det, &lib)?),
                        Arc::new(model::ArcFace::load(&rec, &lib)?),
                    ))
                })
                .await??;
                Ok::<_, anyhow::Error>(r)
            })
            .await
            .cloned()
    }
}

/// The `people` stage (per clip, after `faces` and, when diarization runs here, `voices`):
/// [`Faces::process_clip`].
pub struct PeopleStage {
    faces: SharedFaces,
    available: bool,
    deps: &'static [&'static str],
    version: String,
}

impl PeopleStage {
    pub fn new(
        config: &Config,
        faces: SharedFaces,
        faces_available: bool,
        with_voices: bool,
    ) -> Self {
        use dailies_core::stage_names::{FACES, VOICES};
        let f = &config.faces;
        Self {
            faces,
            available: faces_available,
            deps: if with_voices {
                &[FACES, VOICES]
            } else {
                &[FACES]
            },
            version: format!(
                "people-v1+j{}+m{}+a{}+c{}+g{}+q{}+lq{}",
                f.join_similarity,
                f.merge_similarity,
                f.assign_similarity,
                f.candidate_similarity,
                f.margin,
                f.exemplar_quality,
                f.low_quality
            ),
        }
    }
}

#[async_trait]
impl Stage for PeopleStage {
    fn name(&self) -> &'static str {
        dailies_core::stage_names::PEOPLE
    }
    fn version(&self) -> String {
        self.version.clone()
    }
    fn deps(&self) -> &'static [&'static str] {
        self.deps
    }
    fn resource_class(&self) -> ResourceClass {
        ResourceClass::Cpu
    }
    fn applies_to(&self, _source_profile: &str) -> bool {
        self.available
    }
    fn max_attempts(&self) -> i64 {
        3
    }
    async fn run(&self, ctx: &JobCtx) -> anyhow::Result<()> {
        let t = std::time::Instant::now();
        let r = self.faces.process_clip(&ctx.db, ctx.clip_id).await?;
        tracing::info!(
            clip = ctx.clip_id,
            tracks = r.tracks,
            joined = r.joined,
            new = r.new_clusters,
            merged = r.merged,
            assigned = r.assigned,
            evidence = r.evidence,
            full = r.full_recluster,
            seconds = t.elapsed().as_secs_f64(),
            "people"
        );
        Ok(())
    }
}
