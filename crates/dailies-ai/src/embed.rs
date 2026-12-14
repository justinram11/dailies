//! Embeddings (P5-T4) and the `embed` stage.
//!
//! - **Image**: SigLIP 2 base patch16-224 (ONNX, CPU) on every keyframe of a scene; the
//!   keyframe vectors are **averaged into one vector per scene** (L2-normalised) →
//!   `vec.segment_image_vec__siglip2_base_patch16_224` (768-d, rowid = segment id).
//! - **Text**: Qwen3-Embedding-0.6B (llama-server `--embedding`, last-token pooling) of
//!   the caption + activity + setting + tags → `vec.segment_text_vec__qwen3_embedding_0_6b_q8_0`
//!   (1024-d, rowid = segment id); and of ~30 s transcript chunks (`transcript_chunks`) →
//!   `vec.transcript_chunk_vec__qwen3_embedding_0_6b_q8_0` (rowid = chunk id).
//!
//! Every vector is L2-normalised and the tables use `distance_metric=cosine`. Queries
//! (P7) go through [`EmbedModels::text_query`] (Qwen3 with its instruction prefix) and
//! [`EmbedModels::image_query`] (SigLIP's text tower). ONNX Runtime is loaded at run time
//! from the same library sherpa-onnx uses (D40: one onnxruntime per process).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use anyhow::Context;
use async_trait::async_trait;
use dailies_core::db::{VecKind, f32_blob, vec_table_name};
use dailies_core::sidecar::{self, Sidecar};
use dailies_core::{ClipId, Config, Db, Library};
use dailies_jobs::{JobCtx, ResourceClass, Stage};
use dailies_media::keyframes;
use tokio::sync::OnceCell;

use crate::llm::{Embedder, normalize};

pub const EMBED_RECIPE: &str = "emb-v1";
/// Transcript chunks are at most this long (a single longer line stays one chunk).
pub const CHUNK_S: f64 = 30.0;
pub const SIGLIP_SIZE: usize = 224;
/// SigLIP's text tower takes exactly this many tokens (padded with id 0).
pub const SIGLIP_TEXT_LEN: usize = 64;

// ---- ONNX Runtime ----

static ORT: OnceLock<Result<ort::environment::Environment, String>> = OnceLock::new();

/// The onnxruntime library next to the sherpa-onnx C API library (D40).
pub fn onnxruntime_path(config: &Config) -> anyhow::Result<PathBuf> {
    let sherpa = sidecar::locate_sherpa_onnx(config)?;
    let name = if cfg!(windows) {
        "onnxruntime.dll"
    } else if cfg!(target_os = "macos") {
        "libonnxruntime.dylib"
    } else {
        "libonnxruntime.so"
    };
    let p = sherpa
        .parent()
        .map(|d| d.join(name))
        .context("sherpa-onnx path has no folder")?;
    anyhow::ensure!(p.is_file(), "{} not found", p.display());
    Ok(p)
}

/// Load ONNX Runtime once per process; the environment lives as long as the process.
pub fn init_ort(path: &Path) -> anyhow::Result<&'static ort::environment::Environment> {
    let r = ORT.get_or_init(|| {
        ort::init_from(path)
            .map_err(|e| format!("loading {}: {e}", path.display()))?
            .with_name("dailies")
            .with_telemetry(false)
            .build()
            .map_err(|e| e.to_string())
    });
    match r {
        Ok(env) => Ok(env),
        Err(e) => anyhow::bail!("ONNX Runtime: {e}"),
    }
}

// ---- SigLIP 2 ----

pub struct Siglip {
    vision: Mutex<ort::session::Session>,
    text: Mutex<ort::session::Session>,
    tokenizer: tokenizers::Tokenizer,
    /// Folder name, e.g. `siglip2-base-patch16-224` (the vector table's model id).
    pub model_id: String,
}

fn session(
    env: &ort::environment::Environment,
    path: &Path,
    threads: usize,
) -> anyhow::Result<ort::session::Session> {
    let mut b = ort::session::Session::builder(env)
        .map_err(|e| anyhow::anyhow!("{e}"))?
        .with_intra_threads(threads)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    b.commit_from_file(path)
        .map_err(|e| anyhow::anyhow!("loading {}: {e}", path.display()))
}

impl Siglip {
    /// Load the vision and text towers from `dir` (`onnx/vision_model.onnx`,
    /// `onnx/text_model.onnx`, `tokenizer.json`).
    pub fn load(dir: &Path, ort_lib: &Path) -> anyhow::Result<Self> {
        let env = init_ort(ort_lib)?;
        let threads = std::thread::available_parallelism()
            .map(|n| n.get().clamp(1, 16))
            .unwrap_or(4);
        let tokenizer = tokenizers::Tokenizer::from_file(dir.join("tokenizer.json"))
            .map_err(|e| anyhow::anyhow!("tokenizer: {e}"))?;
        Ok(Self {
            vision: Mutex::new(session(env, &dir.join("onnx/vision_model.onnx"), threads)?),
            text: Mutex::new(session(env, &dir.join("onnx/text_model.onnx"), threads)?),
            tokenizer,
            model_id: dir
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "siglip".into()),
        })
    }

    /// Embed preprocessed images ([`preprocess`]), batched; L2-normalised.
    pub fn embed_images(&self, images: &[Vec<f32>]) -> anyhow::Result<Vec<Vec<f32>>> {
        let mut out = Vec::with_capacity(images.len());
        for batch in images.chunks(8) {
            let mut data = Vec::with_capacity(batch.len() * 3 * SIGLIP_SIZE * SIGLIP_SIZE);
            for im in batch {
                anyhow::ensure!(im.len() == 3 * SIGLIP_SIZE * SIGLIP_SIZE, "bad image size");
                data.extend_from_slice(im);
            }
            let t =
                ort::value::Tensor::from_array(([batch.len(), 3, SIGLIP_SIZE, SIGLIP_SIZE], data))
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
            let mut s = self.vision.lock().unwrap();
            let res = s
                .run(ort::inputs!["pixel_values" => t])
                .map_err(|e| anyhow::anyhow!("siglip vision: {e}"))?;
            out.extend(pooled(&res, batch.len())?);
        }
        Ok(out)
    }

    /// Embed a text query with the text tower (lowercased, 64 tokens); L2-normalised.
    pub fn embed_text(&self, text: &str) -> anyhow::Result<Vec<f32>> {
        let enc = self
            .tokenizer
            .encode(text.to_lowercase(), true)
            .map_err(|e| anyhow::anyhow!("tokenizer: {e}"))?;
        let mut ids: Vec<i64> = enc.get_ids().iter().map(|&i| i as i64).collect();
        ids.truncate(SIGLIP_TEXT_LEN);
        ids.resize(SIGLIP_TEXT_LEN, 0);
        let t = ort::value::Tensor::from_array(([1usize, SIGLIP_TEXT_LEN], ids))
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        let mut s = self.text.lock().unwrap();
        let res = s
            .run(ort::inputs!["input_ids" => t])
            .map_err(|e| anyhow::anyhow!("siglip text: {e}"))?;
        pooled(&res, 1)?.pop().context("no output")
    }
}

/// `pooler_output` rows, L2-normalised.
fn pooled(res: &ort::session::SessionOutputs<'_>, n: usize) -> anyhow::Result<Vec<Vec<f32>>> {
    let v = res
        .get("pooler_output")
        .context("model has no pooler_output")?;
    let (shape, data) = v
        .try_extract_tensor::<f32>()
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let dim = *shape.last().context("empty shape")? as usize;
    anyhow::ensure!(data.len() == n * dim, "unexpected output size");
    Ok(data.chunks(dim).map(|r| normalize(r.to_vec())).collect())
}

/// Decode a JPEG and turn it into SigLIP's input: squashed to 224×224 (area average),
/// RGB, scaled to [-1, 1] (mean = std = 0.5), channel-first.
pub fn preprocess(path: &Path) -> anyhow::Result<Vec<f32>> {
    let img = image::open(path)
        .with_context(|| format!("decoding {}", path.display()))?
        .to_rgb8();
    let (w, h) = (img.width() as usize, img.height() as usize);
    Ok(preprocess_rgb(img.as_raw(), w, h))
}

/// [`preprocess`] on raw RGB24 pixels.
pub fn preprocess_rgb(rgb: &[u8], w: usize, h: usize) -> Vec<f32> {
    let n = SIGLIP_SIZE;
    let mut out = vec![0f32; 3 * n * n];
    for oy in 0..n {
        let y0 = oy * h / n;
        let y1 = ((oy + 1) * h / n).max(y0 + 1).min(h);
        for ox in 0..n {
            let x0 = ox * w / n;
            let x1 = ((ox + 1) * w / n).max(x0 + 1).min(w);
            let mut acc = [0f32; 3];
            for y in y0..y1 {
                for x in x0..x1 {
                    let p = (y * w + x) * 3;
                    for c in 0..3 {
                        acc[c] += rgb[p + c] as f32;
                    }
                }
            }
            let cnt = ((y1 - y0) * (x1 - x0)) as f32;
            for c in 0..3 {
                out[c * n * n + oy * n + ox] = (acc[c] / cnt / 255.0 - 0.5) / 0.5;
            }
        }
    }
    out
}

/// Mean of vectors, L2-normalised.
pub fn mean_vector(vs: &[Vec<f32>]) -> Option<Vec<f32>> {
    let first = vs.first()?;
    let mut m = vec![0f32; first.len()];
    for v in vs {
        for (a, b) in m.iter_mut().zip(v) {
            *a += b;
        }
    }
    Some(normalize(m))
}

// ---- the models, shared by the stage and search ----

/// What the embed stage (and query embedding, P7) can use on this machine.
pub struct EmbedModels {
    config: Config,
    log_dir: PathBuf,
    /// The SigLIP folder and onnxruntime library, when both are there.
    image: Option<(PathBuf, PathBuf)>,
    /// The text model file, or a configured URL.
    text: bool,
    siglip: OnceCell<Arc<Siglip>>,
    embedder: OnceCell<Arc<Embedder>>,
}

impl EmbedModels {
    pub fn new(config: &Config, log_dir: PathBuf) -> Arc<Self> {
        let v = &config.vision;
        let image = if !v.enabled {
            None
        } else {
            let dir = config.model_path(&v.image_model);
            let ok = dir.join("onnx/vision_model.onnx").is_file()
                && dir.join("onnx/text_model.onnx").is_file()
                && dir.join("tokenizer.json").is_file();
            match (ok, onnxruntime_path(config)) {
                (true, Ok(lib)) => Some((dir, lib)),
                (false, _) => {
                    tracing::warn!(dir = %dir.display(), "image embeddings off: SigLIP model not found");
                    None
                }
                (_, Err(e)) => {
                    tracing::warn!(error = %e, "image embeddings off: no onnxruntime");
                    None
                }
            }
        };
        let text = v.enabled
            && (v.embed_base_url.is_some()
                || (config.model_path(&v.text_model).is_file()
                    && sidecar::locate(Sidecar::LlamaServer, config).is_ok()));
        if v.enabled && !text {
            tracing::warn!("text embeddings off: model or llama-server not found");
        }
        Arc::new(Self {
            config: config.clone(),
            log_dir,
            image,
            text,
            siglip: OnceCell::new(),
            embedder: OnceCell::new(),
        })
    }

    pub fn has_image(&self) -> bool {
        self.image.is_some()
    }
    pub fn has_text(&self) -> bool {
        self.text
    }

    /// Model id of the image vectors (`siglip2-base-patch16-224`).
    pub fn image_model_id(&self) -> Option<String> {
        self.image.as_ref().map(|(d, _)| {
            d.file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default()
        })
    }

    /// Model id of the text vectors (the GGUF file stem, `Qwen3-Embedding-0.6B-Q8_0`).
    pub fn text_model_id(&self) -> Option<String> {
        self.text.then(|| {
            self.config
                .vision
                .text_model
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default()
        })
    }

    /// The vector tables this build writes: `(kind, table name)`.
    pub fn tables(&self) -> Vec<(VecKind, String)> {
        let mut v = Vec::new();
        if let Some(m) = self.image_model_id() {
            v.push((
                VecKind::SegmentImage,
                vec_table_name(VecKind::SegmentImage, &m),
            ));
        }
        if let Some(m) = self.text_model_id() {
            v.push((
                VecKind::SegmentText,
                vec_table_name(VecKind::SegmentText, &m),
            ));
            v.push((
                VecKind::TranscriptChunk,
                vec_table_name(VecKind::TranscriptChunk, &m),
            ));
        }
        v
    }

    pub async fn siglip(&self) -> anyhow::Result<Arc<Siglip>> {
        let (dir, lib) = self.image.clone().context("no image embedding model")?;
        self.siglip
            .get_or_try_init(|| async move {
                let s = tokio::task::spawn_blocking(move || Siglip::load(&dir, &lib)).await??;
                Ok::<_, anyhow::Error>(Arc::new(s))
            })
            .await
            .cloned()
    }

    pub async fn embedder(&self) -> anyhow::Result<Arc<Embedder>> {
        anyhow::ensure!(self.text, "no text embedding model");
        self.embedder
            .get_or_try_init(|| async {
                let c = &self.config;
                let program = match &c.vision.embed_base_url {
                    Some(_) => PathBuf::new(),
                    None => sidecar::locate(Sidecar::LlamaServer, c)?,
                };
                Ok::<_, anyhow::Error>(Embedder::new(
                    program,
                    c.model_path(&c.vision.text_model),
                    Some(std::time::Duration::from_secs(
                        c.jobs.llm_idle_timeout_secs.max(10),
                    )),
                    Some(self.log_dir.join("llama-server-embed.log")),
                    c.vision.embed_base_url.clone(),
                ))
            })
            .await
            .cloned()
    }

    /// Query vector for the text tables (P7): Qwen3-Embedding with its instruction.
    pub async fn text_query(&self, q: &str) -> anyhow::Result<Vec<f32>> {
        self.embedder().await?.embed_query(q).await
    }

    /// Query vector for the image table (P7): SigLIP's text tower.
    pub async fn image_query(&self, q: &str) -> anyhow::Result<Vec<f32>> {
        let s = self.siglip().await?;
        let q = q.to_owned();
        tokio::task::spawn_blocking(move || s.embed_text(&q)).await?
    }

    /// Stop the embedding server if it was started.
    pub async fn stop(&self) {
        if let Some(e) = self.embedder.get() {
            e.stop().await;
        }
    }
}

/// The text a scene's text vector is made from.
pub fn caption_document(caption_json: &str) -> Option<String> {
    let c: crate::caption::Caption = serde_json::from_str(caption_json).ok()?;
    let mut s = c.caption.clone();
    for extra in [&c.activity, &c.setting] {
        if !extra.trim().is_empty() {
            s.push_str(&format!(" {}.", extra.trim().trim_end_matches('.')));
        }
    }
    if !c.tags.is_empty() {
        s.push_str(&format!(" Tags: {}.", c.tags.join(", ")));
    }
    Some(s)
}

/// Group transcript lines (`(t0, t1, speaker, text)`, in time order) into chunks of at
/// most [`CHUNK_S`] seconds.
pub fn chunk_lines(lines: &[(f64, f64, Option<String>, String)]) -> Vec<(f64, f64, String)> {
    let mut out: Vec<(f64, f64, String)> = Vec::new();
    for (t0, t1, who, text) in lines {
        let piece = match who {
            Some(w) => format!("{w}: {}", text.trim()),
            None => text.trim().to_owned(),
        };
        if let Some(last) = out.last_mut()
            && t1 - last.0 <= CHUNK_S
        {
            last.1 = last.1.max(*t1);
            last.2.push('\n');
            last.2.push_str(&piece);
            continue;
        }
        out.push((*t0, *t1, piece));
    }
    out
}

/// Replace the vectors of `rows` (`(rowid, vector)`) in `table` (created if missing).
async fn put_vectors(
    db: &Db,
    kind: VecKind,
    model: &str,
    rows: &[(i64, Vec<f32>)],
) -> anyhow::Result<()> {
    let Some(dim) = rows.first().map(|r| r.1.len()) else {
        return Ok(());
    };
    let table = db.ensure_vec_table(kind, model, dim).await?;
    let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
    for (id, v) in rows {
        // `table` is built by vec_table_name ([a-z0-9_] only).
        sqlx::query(&format!("DELETE FROM vec.{table} WHERE rowid = ?1"))
            .bind(id)
            .execute(&mut *tx)
            .await?;
        sqlx::query(&format!(
            "INSERT INTO vec.{table} (rowid, embedding) VALUES (?1, ?2)"
        ))
        .bind(id)
        .bind(f32_blob(v))
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Delete a clip's transcript chunks and their vectors.
pub async fn delete_chunks(db: &Db, clip: ClipId) -> anyhow::Result<()> {
    let tables: Vec<String> =
        sqlx::query_scalar("SELECT name FROM vec.vec_tables WHERE kind = 'transcript_chunk'")
            .fetch_all(db.pool())
            .await?;
    let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
    for t in tables {
        sqlx::query(&format!(
            "DELETE FROM vec.{t} WHERE rowid IN (SELECT id FROM transcript_chunks WHERE clip_id = ?1)"
        ))
        .bind(clip)
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query("DELETE FROM transcript_chunks WHERE clip_id = ?1")
        .bind(clip)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

#[derive(Debug, Clone, Default)]
pub struct EmbedStats {
    pub images: usize,
    pub image_s: f64,
    pub segments_text: usize,
    pub chunks: usize,
    pub text_s: f64,
}

/// Embed one clip: scene images, scene captions, transcript chunks. Shared by the stage
/// and tests.
pub async fn embed_clip(
    models: &EmbedModels,
    config: &Config,
    db: &Db,
    library: &Library,
    clip: ClipId,
    version: &str,
) -> anyhow::Result<EmbedStats> {
    let mut st = EmbedStats::default();
    // Images.
    if let Some(model) = models.image_model_id() {
        keyframes::ensure_files(config, db, library, clip).await?;
        let segs = keyframes::load(db, clip).await?;
        let paths: Vec<(i64, Vec<PathBuf>)> = segs
            .iter()
            .map(|(id, k)| {
                let ps = k
                    .iter()
                    .map(|k| library.join_relative(&k.path))
                    .collect::<Result<Vec<_>, _>>()?;
                Ok::<_, anyhow::Error>((*id, ps))
            })
            .collect::<Result<_, _>>()?;
        if paths.iter().any(|(_, p)| !p.is_empty()) {
            let s = models.siglip().await?;
            let t = Instant::now();
            let rows =
                tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<(i64, Vec<f32>)>> {
                    let mut rows = Vec::new();
                    for (id, ps) in paths {
                        if ps.is_empty() {
                            continue;
                        }
                        let imgs = ps
                            .iter()
                            .map(|p| preprocess(p))
                            .collect::<anyhow::Result<Vec<_>>>()?;
                        let vs = s.embed_images(&imgs)?;
                        rows.push((id, mean_vector(&vs).expect("non-empty")));
                    }
                    Ok(rows)
                })
                .await??;
            st.image_s = t.elapsed().as_secs_f64();
            st.images = segs.iter().map(|(_, k)| k.len()).sum();
            put_vectors(db, VecKind::SegmentImage, &model, &rows).await?;
        }
    }
    // Text: captions and transcript chunks.
    if let Some(model) = models.text_model_id() {
        let t = Instant::now();
        let caps: Vec<(i64, String)> = sqlx::query_as(
            "SELECT id, caption_json FROM segments
             WHERE clip_id = ?1 AND caption_json IS NOT NULL ORDER BY idx",
        )
        .bind(clip)
        .fetch_all(db.pool())
        .await?;
        let docs: Vec<(i64, String)> = caps
            .into_iter()
            .filter_map(|(id, j)| caption_document(&j).map(|d| (id, d)))
            .collect();
        let lines: Vec<(f64, f64, Option<String>, String)> = sqlx::query_as(
            "SELECT l.t0, l.t1, coalesce(p.name, s.local_label), l.text FROM transcript_lines l
             LEFT JOIN speaker_tracks s ON s.id = l.speaker_track_id
             LEFT JOIN people p ON p.id = s.person_id
             WHERE l.clip_id = ?1 ORDER BY l.t0",
        )
        .bind(clip)
        .fetch_all(db.pool())
        .await?;
        let chunks = chunk_lines(&lines);
        if !docs.is_empty() || !chunks.is_empty() {
            let e = models.embedder().await?;
            let texts: Vec<String> = docs.iter().map(|d| d.1.clone()).collect();
            let vs = e.embed_documents(&texts).await?;
            let rows: Vec<(i64, Vec<f32>)> = docs.iter().map(|d| d.0).zip(vs).collect();
            put_vectors(db, VecKind::SegmentText, &model, &rows).await?;
            st.segments_text = rows.len();

            delete_chunks(db, clip).await?;
            let mut ids = Vec::new();
            for (t0, t1, text) in &chunks {
                let id: i64 = sqlx::query_scalar(
                    "INSERT INTO transcript_chunks (clip_id, t0, t1, text, pipeline_version)
                     VALUES (?1, ?2, ?3, ?4, ?5) RETURNING id",
                )
                .bind(clip)
                .bind(t0)
                .bind(t1)
                .bind(text)
                .bind(version)
                .fetch_one(db.pool())
                .await?;
                ids.push(id);
            }
            let texts: Vec<String> = chunks.iter().map(|c| c.2.clone()).collect();
            let vs = e.embed_documents(&texts).await?;
            let rows: Vec<(i64, Vec<f32>)> = ids.into_iter().zip(vs).collect();
            put_vectors(db, VecKind::TranscriptChunk, &model, &rows).await?;
            st.chunks = rows.len();
        } else {
            delete_chunks(db, clip).await?;
        }
        st.text_s = t.elapsed().as_secs_f64();
    }
    Ok(st)
}

pub struct EmbedStage {
    config: Config,
    models: Arc<EmbedModels>,
    deps: &'static [&'static str],
}

impl EmbedStage {
    /// `with_caption` / `with_transcript`: those stages run on this machine, so the
    /// embeddings wait for them (otherwise they go ahead with what there is).
    pub fn new(
        config: &Config,
        models: Arc<EmbedModels>,
        with_caption: bool,
        with_transcript: bool,
    ) -> Self {
        use dailies_core::stage_names::{CAPTION, KEYFRAMES, TRANSCRIBE};
        let deps: &'static [&'static str] = match (with_caption, with_transcript) {
            (true, true) => &[KEYFRAMES, CAPTION, TRANSCRIBE],
            (true, false) => &[KEYFRAMES, CAPTION],
            (false, true) => &[KEYFRAMES, TRANSCRIBE],
            (false, false) => &[KEYFRAMES],
        };
        Self {
            config: config.clone(),
            models,
            deps,
        }
    }
}

#[async_trait]
impl Stage for EmbedStage {
    fn name(&self) -> &'static str {
        dailies_core::stage_names::EMBED
    }
    fn version(&self) -> String {
        format!(
            "{EMBED_RECIPE}+img:{}+txt:{}+chunk{CHUNK_S}",
            self.models
                .image_model_id()
                .unwrap_or_else(|| "none".into()),
            self.models.text_model_id().unwrap_or_else(|| "none".into()),
        )
    }
    fn deps(&self) -> &'static [&'static str] {
        self.deps
    }
    fn resource_class(&self) -> ResourceClass {
        // The text embedder is a llama-server on the GPU: never next to the VLM.
        ResourceClass::GpuLight
    }
    fn applies_to(&self, _source_profile: &str) -> bool {
        self.config.vision.enabled && (self.models.has_image() || self.models.has_text())
    }
    fn max_attempts(&self) -> i64 {
        3
    }
    async fn run(&self, ctx: &JobCtx) -> anyhow::Result<()> {
        let started = Instant::now();
        let s = embed_clip(
            &self.models,
            &self.config,
            &ctx.db,
            &ctx.library,
            ctx.clip_id,
            &ctx.pipeline_version,
        )
        .await?;
        tracing::info!(
            clip = ctx.clip_id,
            images = s.images,
            image_s = s.image_s,
            captions = s.segments_text,
            chunks = s.chunks,
            text_s = s.text_s,
            seconds = started.elapsed().as_secs_f64(),
            "embedded"
        );
        Ok(())
    }
}

/// After a restore (the vectors snapshot is weekly, the DB daily) or a crash: drop vector
/// rows whose segment/chunk no longer exists, and re-queue the `embed` stage of any clip
/// whose scenes or chunks lack a vector in the current tables. Returns those clips.
pub async fn reconcile_vectors(db: &Db, models: &EmbedModels) -> anyhow::Result<Vec<ClipId>> {
    let all: Vec<(String, String)> = sqlx::query_as("SELECT name, kind FROM vec.vec_tables")
        .fetch_all(db.pool())
        .await?;
    for (t, kind) in &all {
        let src = match kind.as_str() {
            "segment_text" | "segment_image" => "segments",
            "transcript_chunk" => "transcript_chunks",
            _ => continue,
        };
        let r = sqlx::query(&format!(
            "DELETE FROM vec.{t} WHERE rowid NOT IN (SELECT id FROM main.{src})"
        ))
        .execute(db.pool())
        .await?;
        if r.rows_affected() > 0 {
            tracing::info!(table = %t, removed = r.rows_affected(), "dropped orphan vectors");
        }
    }
    let existing: Vec<String> = all.into_iter().map(|(n, _)| n).collect();
    let mut stale: Vec<ClipId> = Vec::new();
    for (kind, table) in models.tables() {
        let (src, cond) = match kind {
            VecKind::SegmentImage => ("segments", "s.keyframes_json IS NOT NULL"),
            VecKind::SegmentText => ("segments", "s.caption_json IS NOT NULL"),
            VecKind::TranscriptChunk => ("transcript_chunks", "1"),
            _ => continue,
        };
        let missing_sql = if existing.contains(&table) {
            format!(
                "SELECT DISTINCT s.clip_id FROM main.{src} s
                 JOIN stage_outputs o ON o.clip_id = s.clip_id AND o.stage = 'embed'
                 WHERE {cond} AND s.id NOT IN (SELECT rowid FROM vec.{table})"
            )
        } else {
            format!(
                "SELECT DISTINCT s.clip_id FROM main.{src} s
                 JOIN stage_outputs o ON o.clip_id = s.clip_id AND o.stage = 'embed'
                 WHERE {cond}"
            )
        };
        let clips: Vec<i64> = sqlx::query_scalar(&missing_sql)
            .fetch_all(db.pool())
            .await?;
        for c in clips {
            if !stale.contains(&c) {
                stale.push(c);
            }
        }
    }
    for c in &stale {
        dailies_jobs::queue::invalidate_stages(db, *c, &[dailies_core::stage_names::EMBED]).await?;
    }
    if !stale.is_empty() {
        tracing::info!(clips = stale.len(), "clips with missing vectors re-queued");
    }
    Ok(stale)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunks_of_30_seconds() {
        let l = |t0: f64, t1: f64, s: &str| (t0, t1, Some("A".to_owned()), s.to_owned());
        let c = chunk_lines(&[
            l(0.0, 5.0, "one"),
            l(6.0, 20.0, "two"),
            l(21.0, 29.0, "three"),
            l(31.0, 40.0, "four"),
            l(41.0, 120.0, "long"),
        ]);
        assert_eq!(c.len(), 3, "{c:?}");
        assert_eq!(c[0], (0.0, 29.0, "A: one\nA: two\nA: three".to_owned()));
        assert_eq!((c[1].0, c[1].1), (31.0, 40.0));
        assert_eq!((c[2].0, c[2].1), (41.0, 120.0));
    }

    #[test]
    fn preprocess_flat_image() {
        let rgb: Vec<u8> = std::iter::repeat_n([255u8, 0, 128], 300 * 200)
            .flatten()
            .collect();
        let p = preprocess_rgb(&rgb, 300, 200);
        assert_eq!(p.len(), 3 * 224 * 224);
        assert!((p[0] - 1.0).abs() < 1e-6);
        assert!((p[224 * 224] + 1.0).abs() < 1e-6);
        assert!((p[2 * 224 * 224] - (128.0 / 255.0 - 0.5) / 0.5).abs() < 1e-5);
    }

    #[test]
    fn document_from_caption() {
        let j = serde_json::json!({
            "caption": "A boy waves at the camera.", "activity": "waving", "setting": "street",
            "objects": [], "people_count": 1, "people_descriptions": [], "mood": "happy",
            "shot_type": "medium", "camera_motion": "handheld", "notable": true,
            "tags": ["boy", "waving"]
        });
        assert_eq!(
            caption_document(&j.to_string()).unwrap(),
            "A boy waves at the camera. waving. street. Tags: boy, waving."
        );
        let m = mean_vector(&[vec![1.0, 0.0], vec![0.0, 1.0]]).unwrap();
        assert!((m[0] - m[1]).abs() < 1e-6 && (m[0] * m[0] + m[1] * m[1] - 1.0).abs() < 1e-5);
    }
}
