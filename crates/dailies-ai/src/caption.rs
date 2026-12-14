//! The `caption` stage (P5-T3): one structured caption per scene from the VLM, given the
//! scene's keyframes (LUT applied, P5-T2), the transcript lines that overlap it and the
//! clip's context (local time of day, slow motion, people known to be present once the
//! faces stage exists).
//!
//! The answer is constrained by a JSON schema (llama-server grammar) and parsed into
//! [`Caption`]; invalid JSON is retried. `caption` + `tags` feed `segment_fts` (keyword
//! search), every field is kept in `segments.caption_json`, and `caption_version` records
//! the stage's pipeline version (model + projector + prompt hash, D10).
//!
//! `vision.caption_mode = "segment"` sends all of a scene's keyframes in one request (the
//! default: one call per scene); `keyframe` sends one request per keyframe and keeps the
//! middle keyframe's answer (the P0-T4 benchmark setup, kept for comparison).

use std::sync::Arc;
use std::time::Instant;

use anyhow::Context;
use async_trait::async_trait;
use chrono::{DateTime, FixedOffset, Utc};
use dailies_core::sidecar::{self, Sidecar};
use dailies_core::{ClipId, Config, Db};
use dailies_jobs::{JobCtx, ResourceClass, Stage};
use dailies_media::keyframes::{self, Keyframe};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::OnceCell;

use crate::llm::{Llm, LlmOptions, Part, fnv1a};

pub const CAPTION_RECIPE: &str = "cap-v1";

/// The structured caption (P5-T3).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Caption {
    pub caption: String,
    pub activity: String,
    pub setting: String,
    pub objects: Vec<String>,
    pub people_count: u32,
    pub people_descriptions: Vec<String>,
    pub mood: String,
    pub shot_type: String,
    pub camera_motion: String,
    pub notable: bool,
    pub tags: Vec<String>,
}

pub const SYSTEM_PROMPT: &str = "You describe scenes from a family's personal video library so they can be found again by searching. \
Be concrete and specific: name the objects, places, animals, vehicles, food, clothing colours and any readable text you see, and say what people are doing. \
Never say only \"a person is outside\". Do not invent names; describe people by appearance (\"boy in a blue jacket\"). \
Use the speech transcript, if given, to understand what is happening, but describe what is visible. \
Answer with JSON only.";

/// Field guide appended to every request.
pub const FIELD_GUIDE: &str = "Fields: caption = 1-2 sentences describing the scene for search; \
activity = what is happening, a short phrase; setting = where (e.g. \"busy street at dusk\", \"living room\", \"beach\"); \
objects = up to 12 notable things visible; people_count = how many people are visible (0 if none); \
people_descriptions = one short appearance description per visible person (max 8); mood = one or two words; \
shot_type = wide | medium | close-up | extreme close-up | pov | other; \
camera_motion = static | pan | tilt | handheld | tracking | zoom | other; \
notable = true only for moments worth a highlight reel (laughter, a milestone, something unusual, a beautiful view, an animal doing something), false for ordinary b-roll and test shots; \
tags = 3-12 lowercase search keywords.";

/// The JSON schema the answer must follow.
pub fn caption_schema() -> Value {
    let s = json!({"type": "string"});
    let list = |max: u32| json!({"type": "array", "items": {"type": "string"}, "maxItems": max});
    json!({
        "type": "object",
        "properties": {
            "caption": s,
            "activity": s,
            "setting": s,
            "objects": list(12),
            "people_count": {"type": "integer", "minimum": 0},
            "people_descriptions": list(8),
            "mood": s,
            "shot_type": {"type": "string", "enum": ["wide", "medium", "close-up", "extreme close-up", "pov", "other"]},
            "camera_motion": {"type": "string", "enum": ["static", "pan", "tilt", "handheld", "tracking", "zoom", "other"]},
            "notable": {"type": "boolean"},
            "tags": list(12),
        },
        "required": ["caption", "activity", "setting", "objects", "people_count", "people_descriptions",
                     "mood", "shot_type", "camera_motion", "notable", "tags"],
        "additionalProperties": false,
    })
}

/// Hash of everything that shapes the answer besides the images (prompt, guide, schema).
pub fn prompt_hash() -> String {
    let mut s = String::from(SYSTEM_PROMPT);
    s.push_str(FIELD_GUIDE);
    s.push_str(&caption_schema().to_string());
    s.push_str(USER_TEMPLATE_VERSION);
    format!("{:08x}", fnv1a(s.as_bytes()))
}

/// Bump when [`user_prompt`] changes shape.
const USER_TEMPLATE_VERSION: &str = "u1";

/// What the model is told about the scene besides the images.
#[derive(Debug, Clone, Default)]
pub struct SceneContext {
    /// Local start of the scene, e.g. "Monday 2026-11-24, 15:30 (afternoon)".
    pub when: Option<String>,
    pub index: usize,
    pub count: usize,
    pub t0: f64,
    pub t1: f64,
    pub clip_duration: f64,
    pub slowmo: Option<f64>,
    /// `(speaker, text)` lines overlapping the scene.
    pub speech: Vec<(Option<String>, String)>,
    /// Names of people known to be in the clip (faces/voices, M5).
    pub people: Vec<String>,
    /// Keyframe times (seconds from clip start) of the images sent.
    pub keyframe_times: Vec<f64>,
}

pub fn part_of_day(hour: u32) -> &'static str {
    match hour {
        5..=11 => "morning",
        12..=16 => "afternoon",
        17..=20 => "evening",
        _ => "night",
    }
}

/// The text part of a caption request.
pub fn user_prompt(c: &SceneContext) -> String {
    let mut s = String::new();
    if let Some(w) = &c.when {
        s.push_str(&format!("Recorded {w}. "));
    }
    s.push_str(&format!(
        "Scene {} of {} ({:.1}-{:.1} s of a {:.0} s clip)",
        c.index + 1,
        c.count,
        c.t0,
        c.t1,
        c.clip_duration
    ));
    if let Some(f) = c.slowmo {
        s.push_str(&format!(", slow motion {f:.0}x"));
    }
    s.push_str(". ");
    match c.keyframe_times.len() {
        0 => {}
        1 => s.push_str("One frame from the scene is attached.\n"),
        n => s.push_str(&format!(
            "{n} frames from the scene are attached in time order (at {}).\n",
            c.keyframe_times
                .iter()
                .map(|t| format!("{t:.1} s"))
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
    if !c.people.is_empty() {
        s.push_str(&format!(
            "People known to be in this clip: {}.\n",
            c.people.join(", ")
        ));
    }
    if c.speech.is_empty() {
        s.push_str("No speech was transcribed during this scene.\n");
    } else {
        s.push_str("Speech during this scene:\n");
        let mut chars = 0;
        for (who, text) in &c.speech {
            let line = match who {
                Some(w) => format!("[{w}] {text}\n"),
                None => format!("{text}\n"),
            };
            chars += line.len();
            if chars > 2000 {
                s.push_str("[…]\n");
                break;
            }
            s.push_str(&line);
        }
    }
    s.push_str(FIELD_GUIDE);
    s
}

/// The VLM, created lazily and shared by the caption and day stages (one model loaded).
pub struct SharedLlm {
    config: Config,
    llm: OnceCell<Arc<Llm>>,
    /// Why it can't run here, if it can't.
    missing: Option<String>,
    log_dir: std::path::PathBuf,
}

/// What the VLM needs that isn't installed (model, projector, llama-server), if anything.
/// A configured `models.llm_base_url` needs nothing local.
pub fn missing_vlm(config: &Config) -> Option<String> {
    if !config.vision.enabled {
        return Some("vision is turned off ([vision] enabled = false)".into());
    }
    if config.models.llm_base_url.is_some() {
        return None;
    }
    for m in [&config.vision.vlm_model, &config.vision.vlm_mmproj] {
        let p = config.model_path(m);
        if !p.is_file() {
            return Some(format!("model {} not found", p.display()));
        }
    }
    sidecar::locate(Sidecar::LlamaServer, config)
        .err()
        .map(|e| e.to_string())
}

impl SharedLlm {
    pub fn new(config: &Config, log_dir: std::path::PathBuf) -> Arc<Self> {
        let missing = missing_vlm(config);
        if let Some(m) = &missing {
            tracing::warn!(reason = %m, "captions and summaries are off until the VLM is installed");
        }
        Arc::new(Self {
            config: config.clone(),
            llm: OnceCell::new(),
            missing,
            log_dir,
        })
    }

    pub fn unavailable(&self) -> Option<&str> {
        self.missing.as_deref()
    }

    /// Model + projector file stems (part of the pipeline versions).
    pub fn model_id(&self) -> String {
        let stem = |p: &std::path::Path| {
            p.file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default()
        };
        // An external server (`models.llm_base_url`) is assumed to serve the configured
        // model; its URL (a port that changes per run) is not part of the version.
        let remote = if self.config.models.llm_base_url.is_some() {
            "url+"
        } else {
            ""
        };
        format!(
            "{remote}{}+{}",
            stem(&self.config.vision.vlm_model),
            stem(&self.config.vision.vlm_mmproj)
        )
    }

    pub async fn get(&self) -> anyhow::Result<Arc<Llm>> {
        if let Some(m) = &self.missing {
            anyhow::bail!("VLM unavailable: {m}");
        }
        self.llm
            .get_or_try_init(|| async {
                let c = &self.config;
                let program = match &c.models.llm_base_url {
                    Some(_) => std::path::PathBuf::new(),
                    None => sidecar::locate(Sidecar::LlamaServer, c)?,
                };
                Ok::<_, anyhow::Error>(Llm::new(LlmOptions {
                    program,
                    model: c.model_path(&c.vision.vlm_model),
                    mmproj: Some(c.model_path(&c.vision.vlm_mmproj)),
                    context: c.vision.vlm_context,
                    idle_timeout: Some(std::time::Duration::from_secs(
                        c.jobs.llm_idle_timeout_secs.max(10),
                    )),
                    log_file: Some(self.log_dir.join("llama-server-vlm.log")),
                    base_url: c.models.llm_base_url.clone(),
                }))
            })
            .await
            .cloned()
    }

    /// Stop the server if it was started (service shutdown, tests).
    pub async fn stop(&self) {
        if let Some(l) = self.llm.get() {
            l.stop().await;
        }
    }

    pub fn started(&self) -> Option<Arc<Llm>> {
        self.llm.get().cloned()
    }
}

pub struct CaptionStage {
    config: Config,
    llm: Arc<SharedLlm>,
    with_transcript: bool,
}

impl CaptionStage {
    /// `with_transcript`: the `transcribe` stage runs on this machine, so captions wait
    /// for it and include the speech (otherwise they go ahead without).
    pub fn new(config: &Config, llm: Arc<SharedLlm>, with_transcript: bool) -> Self {
        Self {
            config: config.clone(),
            llm,
            with_transcript,
        }
    }
}

/// Clip facts for the caption context.
#[derive(sqlx::FromRow)]
struct ClipFacts {
    start_utc: Option<i64>,
    tz_offset_min: Option<i64>,
    duration_s: Option<f64>,
    slowmo_factor: Option<f64>,
}

/// "Monday 2026-11-24, 15:30 (afternoon)" for a moment `offset_s` into a clip.
pub fn when_text(start_ms: Option<i64>, tz_min: Option<i64>, offset_s: f64) -> Option<String> {
    let utc = DateTime::<Utc>::from_timestamp_millis(start_ms? + (offset_s * 1000.0) as i64)?;
    let off = FixedOffset::east_opt((tz_min.unwrap_or(0) * 60) as i32)?;
    let t = utc.with_timezone(&off);
    use chrono::Timelike;
    Some(format!(
        "{}, {} ({})",
        t.format("%A %Y-%m-%d"),
        t.format("%H:%M"),
        part_of_day(t.hour())
    ))
}

/// Transcript lines overlapping `[t0, t1]`, with speaker labels.
pub async fn speech_between(
    db: &Db,
    clip: ClipId,
    t0: f64,
    t1: f64,
) -> anyhow::Result<Vec<(Option<String>, String)>> {
    Ok(sqlx::query_as(
        "SELECT coalesce(p.name, s.local_label), l.text FROM transcript_lines l
         LEFT JOIN speaker_tracks s ON s.id = l.speaker_track_id
         LEFT JOIN people p ON p.id = s.person_id
         WHERE l.clip_id = ?1 AND l.t1 > ?2 AND l.t0 < ?3 ORDER BY l.t0",
    )
    .bind(clip)
    .bind(t0)
    .bind(t1)
    .fetch_all(db.pool())
    .await?)
}

/// Named people linked to a clip (faces or voices; empty until M5).
pub async fn people_in_clip(db: &Db, clip: ClipId) -> anyhow::Result<Vec<String>> {
    Ok(sqlx::query_scalar(
        "SELECT DISTINCT p.name FROM people p WHERE p.name IS NOT NULL AND p.id IN (
            SELECT person_id FROM face_tracks WHERE clip_id = ?1
            UNION SELECT person_id FROM speaker_tracks WHERE clip_id = ?1)
         ORDER BY p.name",
    )
    .bind(clip)
    .fetch_all(db.pool())
    .await?)
}

/// Clean up a caption: trim, lowercase and dedupe tags, clamp lists.
pub fn tidy(mut c: Caption) -> Caption {
    c.caption = c.caption.trim().to_owned();
    let mut tags: Vec<String> = Vec::new();
    for t in c.tags.iter().map(|t| t.trim().to_lowercase()) {
        if !t.is_empty() && !tags.contains(&t) {
            tags.push(t);
        }
    }
    tags.truncate(12);
    c.tags = tags;
    c.objects.truncate(12);
    c.people_descriptions.truncate(8);
    c
}

/// Per-scene timing, for the logs and the fixture test.
#[derive(Debug, Clone, Default)]
pub struct CaptionStats {
    pub segments: usize,
    pub requests: usize,
    pub images: usize,
    pub retries: u32,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub llm_seconds: f64,
}

/// Caption every scene of `clip` and store the results. Shared by the stage and tests.
pub async fn caption_clip(
    llm: &Llm,
    config: &Config,
    db: &Db,
    library: &dailies_core::Library,
    clip: ClipId,
    version: &str,
) -> anyhow::Result<CaptionStats> {
    keyframes::ensure_files(config, db, library, clip).await?;
    let facts: ClipFacts = sqlx::query_as(
        "SELECT start_utc, tz_offset_min, duration_s, slowmo_factor FROM clips WHERE id = ?1",
    )
    .bind(clip)
    .fetch_one(db.pool())
    .await?;
    let segs: Vec<(i64, f64, f64)> =
        sqlx::query_as("SELECT id, t0, t1 FROM segments WHERE clip_id = ?1 ORDER BY idx")
            .bind(clip)
            .fetch_all(db.pool())
            .await?;
    let kfs = keyframes::load(db, clip).await?;
    let people = people_in_clip(db, clip).await?;
    let schema = caption_schema();
    let mut stats = CaptionStats {
        segments: segs.len(),
        ..Default::default()
    };
    let mut results: Vec<(i64, Caption)> = Vec::new();
    for (i, (id, t0, t1)) in segs.iter().enumerate() {
        let frames: &[Keyframe] = kfs
            .iter()
            .find(|(sid, _)| sid == id)
            .map(|(_, k)| k.as_slice())
            .unwrap_or(&[]);
        anyhow::ensure!(!frames.is_empty(), "scene {id} has no keyframes");
        let mut ctx = SceneContext {
            when: when_text(facts.start_utc, facts.tz_offset_min, *t0),
            index: i,
            count: segs.len(),
            t0: *t0,
            t1: *t1,
            clip_duration: facts.duration_s.unwrap_or(*t1),
            slowmo: facts.slowmo_factor.filter(|f| *f > 1.0),
            speech: speech_between(db, clip, *t0, *t1).await?,
            people: people.clone(),
            keyframe_times: Vec::new(),
        };
        let groups: Vec<Vec<&Keyframe>> = if config.vision.caption_mode == "keyframe" {
            frames.iter().map(|k| vec![k]).collect()
        } else {
            vec![frames.iter().collect()]
        };
        let mut answers = Vec::new();
        for g in &groups {
            ctx.keyframe_times = g.iter().map(|k| k.t).collect();
            let mut parts = vec![Part::Text(user_prompt(&ctx))];
            for k in g {
                let p = library.join_relative(&k.path)?;
                parts.push(Part::Jpeg(
                    std::fs::read(&p).with_context(|| format!("reading {}", p.display()))?,
                ));
            }
            let (c, a, tries): (Caption, _, _) = llm
                .chat_json(Some(SYSTEM_PROMPT), &parts, &schema, 700, 3)
                .await
                .with_context(|| format!("captioning scene {} of clip {clip}", i + 1))?;
            stats.requests += 1;
            stats.images += g.len();
            stats.retries += tries - 1;
            stats.prompt_tokens += a.prompt_tokens;
            stats.completion_tokens += a.completion_tokens;
            stats.llm_seconds += a.seconds;
            answers.push(tidy(c));
        }
        let mid = answers.len() / 2;
        results.push((*id, answers.swap_remove(mid)));
    }
    let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
    for (id, c) in &results {
        sqlx::query(
            "UPDATE segments SET caption = ?1, tags_json = ?2, caption_json = ?3, notable = ?4,
                    people_count = ?5, caption_version = ?6 WHERE id = ?7",
        )
        .bind(&c.caption)
        .bind(serde_json::to_string(&c.tags)?)
        .bind(serde_json::to_string(c)?)
        .bind(c.notable as i64)
        .bind(c.people_count as i64)
        .bind(version)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(stats)
}

#[async_trait]
impl Stage for CaptionStage {
    fn name(&self) -> &'static str {
        dailies_core::stage_names::CAPTION
    }
    fn version(&self) -> String {
        format!(
            "{CAPTION_RECIPE}+{}+p{}+{}",
            self.llm.model_id(),
            prompt_hash(),
            self.config.vision.caption_mode
        )
    }
    fn deps(&self) -> &'static [&'static str] {
        use dailies_core::stage_names::{KEYFRAMES, TRANSCRIBE};
        if self.with_transcript {
            &[KEYFRAMES, TRANSCRIBE]
        } else {
            &[KEYFRAMES]
        }
    }
    fn resource_class(&self) -> ResourceClass {
        ResourceClass::GpuHeavy
    }
    fn applies_to(&self, _source_profile: &str) -> bool {
        self.llm.unavailable().is_none()
    }
    fn max_attempts(&self) -> i64 {
        3
    }
    async fn run(&self, ctx: &JobCtx) -> anyhow::Result<()> {
        let started = Instant::now();
        let llm = self.llm.get().await?;
        let s = caption_clip(
            &llm,
            &self.config,
            &ctx.db,
            &ctx.library,
            ctx.clip_id,
            &ctx.pipeline_version,
        )
        .await?;
        tracing::info!(
            clip = ctx.clip_id,
            segments = s.segments,
            requests = s.requests,
            images = s.images,
            retries = s.retries,
            llm_s = s.llm_seconds,
            seconds = started.elapsed().as_secs_f64(),
            "captioned"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_mentions_context() {
        let c = SceneContext {
            when: Some("Monday 2026-11-24, 15:30 (afternoon)".into()),
            index: 1,
            count: 3,
            t0: 10.0,
            t1: 20.0,
            clip_duration: 40.0,
            slowmo: Some(4.0),
            speech: vec![(Some("Speaker 1".into()), "look at the dog".into())],
            people: vec!["Sam".into()],
            keyframe_times: vec![12.0, 18.0],
        };
        let p = user_prompt(&c);
        for want in [
            "Recorded Monday 2026-11-24, 15:30 (afternoon)",
            "Scene 2 of 3",
            "slow motion 4x",
            "2 frames",
            "People known to be in this clip: Sam",
            "[Speaker 1] look at the dog",
            "notable = true only",
        ] {
            assert!(p.contains(want), "{want:?} not in {p}");
        }
        assert_eq!(prompt_hash().len(), 8);
        assert_eq!(part_of_day(7), "morning");
        assert_eq!(
            when_text(Some(1_764_000_000_000), Some(480), 0.0).unwrap(),
            "Tuesday 2025-11-25, 00:00 (night)"
        );
    }

    #[test]
    fn tidy_tags() {
        let c = Caption {
            caption: " A dog. ".into(),
            activity: String::new(),
            setting: String::new(),
            objects: vec![],
            people_count: 0,
            people_descriptions: vec![],
            mood: String::new(),
            shot_type: "wide".into(),
            camera_motion: "static".into(),
            notable: false,
            tags: vec!["Dog".into(), "dog".into(), " beach ".into(), "".into()],
        };
        let t = tidy(c);
        assert_eq!(t.caption, "A dog.");
        assert_eq!(t.tags, vec!["dog", "beach"]);
    }
}
