//! Events and day summaries (P5-T5): the `day` stage.
//!
//! Jobs are per clip, but this is per day: a clip's `day` job (after its captions and
//! embeddings) rebuilds the clip's whole day **once nothing upstream is pending for any
//! other clip of that day**; until then it does nothing, and the last clip to finish does
//! the work. A new clip on an existing day runs its own job and rebuilds the day. At
//! start-up [`sweep`] re-queues days whose clips aren't all in an event (e.g. the last
//! pending clip failed for good).
//!
//! 1. **Events**: the day's clips in time order; a gap longer than
//!    `vision.event_gap_minutes` (45) starts a new event, and so does a gap of at least
//!    `vision.event_soft_gap_minutes` (10) when the next clip's captions are unlike the
//!    event so far (cosine of the mean caption vectors below `vision.event_similarity`).
//!    No place signal (D13).
//! 2. The **LLM** (the same loaded VLM, one job at a time) names each event and writes a
//!    2–3 sentence summary from its scene captions, transcript highlights and people. An
//!    event whose inputs didn't change (`input_hash`) keeps its id, title and summary, so a
//!    rebuild only calls the model for what is new.
//! 3. The **day summary** comes from the events; **highlights** are the day's `notable`
//!    scenes (up to 8, spread over the events). Laughter/applause cues and named faces join
//!    when the audio-event and people stages exist (M5).

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use chrono::{DateTime, FixedOffset, Timelike, Utc};
use dailies_core::db::now_ms;
use dailies_core::{ClipId, Config, Db};
use dailies_jobs::{JobCtx, ResourceClass, Stage};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::caption::{SharedLlm, part_of_day};
use crate::embed::{EmbedModels, mean_vector};
use crate::llm::{Llm, Part, cosine, fnv1a};

pub const DAY_RECIPE: &str = "day-v2";
pub const MAX_HIGHLIGHTS: usize = 8;

pub const EVENT_SYSTEM: &str = "You write titles and short summaries of events in a family's personal video library, \
from descriptions of the scenes that were filmed and what was said. Be specific and factual; \
do not invent names, places or feelings that the scenes don't support. Answer with JSON only.";

pub const DAY_SYSTEM: &str = "You write the summary of one day in a family's personal video library, from its events. \
Be specific and factual, in plain past tense; do not invent names or places. Answer with JSON only.";

pub fn event_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "title": {"type": "string"},
            "summary": {"type": "string"},
        },
        "required": ["title", "summary"],
        "additionalProperties": false,
    })
}

pub fn day_schema() -> Value {
    json!({
        "type": "object",
        "properties": {"summary": {"type": "string"}},
        "required": ["summary"],
        "additionalProperties": false,
    })
}

pub fn prompt_hash() -> String {
    let s = format!(
        "{EVENT_SYSTEM}{DAY_SYSTEM}{}{}{EVENT_GUIDE}{DAY_GUIDE}",
        event_schema(),
        day_schema()
    );
    format!("{:08x}", fnv1a(s.as_bytes()))
}

const EVENT_GUIDE: &str = "Write a short title (2-6 words, like \"Brunch at the cafe\" or \"Evening walk by the river\") \
and a 2-3 sentence summary of what happened.";
const DAY_GUIDE: &str = "Write a 2-4 sentence summary of the day as a whole, in time order.";

/// One clip of the day, as the grouping sees it.
#[derive(Debug, Clone)]
pub struct DayClip {
    pub id: ClipId,
    pub name: String,
    pub start_ms: i64,
    pub duration_s: f64,
    pub tz_min: i64,
    /// Mean caption vector of the clip's scenes (L2-normalised), if any.
    pub vector: Option<Vec<f32>>,
}

impl DayClip {
    fn end_ms(&self) -> i64 {
        self.start_ms + (self.duration_s * 1000.0) as i64
    }
}

#[derive(Debug, Clone, Copy)]
pub struct GroupParams {
    pub gap_min: f64,
    pub soft_gap_min: f64,
    pub similarity: f32,
}

impl GroupParams {
    pub fn from_config(c: &Config) -> Self {
        Self {
            gap_min: c.vision.event_gap_minutes,
            soft_gap_min: c.vision.event_soft_gap_minutes,
            similarity: c.vision.event_similarity,
        }
    }
}

/// Group clips (sorted by start) into events; returns index ranges.
pub fn group(clips: &[DayClip], p: &GroupParams) -> Vec<std::ops::Range<usize>> {
    let mut out: Vec<std::ops::Range<usize>> = Vec::new();
    let mut start = 0;
    let mut end_ms = i64::MIN;
    let mut vecs: Vec<Vec<f32>> = Vec::new();
    for (i, c) in clips.iter().enumerate() {
        if i > start {
            let gap_min = (c.start_ms - end_ms) as f64 / 60_000.0;
            let unlike = gap_min >= p.soft_gap_min
                && match (mean_vector(&vecs), &c.vector) {
                    (Some(m), Some(v)) => cosine(&m, v) < p.similarity,
                    _ => false,
                };
            if gap_min > p.gap_min || unlike {
                out.push(start..i);
                start = i;
                vecs.clear();
            }
        }
        end_ms = end_ms.max(c.end_ms());
        if let Some(v) = &c.vector {
            vecs.push(v.clone());
        }
    }
    if start < clips.len() {
        out.push(start..clips.len());
    }
    out
}

fn local(ms: i64, tz_min: i64) -> Option<DateTime<FixedOffset>> {
    let utc = DateTime::<Utc>::from_timestamp_millis(ms)?;
    Some(utc.with_timezone(&FixedOffset::east_opt((tz_min * 60) as i32)?))
}

fn hhmm(ms: i64, tz_min: i64) -> String {
    local(ms, tz_min)
        .map(|t| t.format("%H:%M").to_string())
        .unwrap_or_default()
}

/// A scene as the summaries see it.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct SceneRow {
    pub clip_id: ClipId,
    pub t0: f64,
    pub t1: f64,
    pub caption: Option<String>,
    pub tags_json: Option<String>,
    pub notable: Option<i64>,
    pub caption_version: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct EventAnswer {
    title: String,
    summary: String,
}

#[derive(Debug, Clone, Deserialize)]
struct DayAnswer {
    summary: String,
}

/// A highlight in `days.highlights_json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Highlight {
    pub clip_id: ClipId,
    pub t0: f64,
    pub t1: f64,
    pub caption: Option<String>,
    pub reason: String,
}

/// Pick up to [`MAX_HIGHLIGHTS`] notable scenes, spread over the events (round robin).
pub fn pick_highlights(events: &[Vec<&SceneRow>]) -> Vec<Highlight> {
    let mut queues: Vec<Vec<&SceneRow>> = events
        .iter()
        .map(|e| e.iter().copied().filter(|s| s.notable == Some(1)).collect())
        .collect();
    let mut out = Vec::new();
    let mut i = 0;
    while out.len() < MAX_HIGHLIGHTS && queues.iter().any(|q| !q.is_empty()) {
        let q = &mut queues[i % events.len()];
        if !q.is_empty() {
            let s = q.remove(0);
            out.push(Highlight {
                clip_id: s.clip_id,
                t0: s.t0,
                t1: s.t1,
                caption: s.caption.clone(),
                reason: "notable".into(),
            });
        }
        i += 1;
    }
    out
}

/// The text the LLM gets for one event.
pub fn event_prompt(
    clips: &[DayClip],
    scenes: &BTreeMap<ClipId, Vec<&SceneRow>>,
    speech: &BTreeMap<ClipId, Vec<(Option<String>, String)>>,
    people: &[String],
) -> String {
    let first = &clips[0];
    let last_end = clips
        .iter()
        .map(|c| c.end_ms())
        .max()
        .unwrap_or(first.start_ms);
    let footage: f64 = clips.iter().map(|c| c.duration_s).sum();
    let when = local(first.start_ms, first.tz_min)
        .map(|t| {
            format!(
                "{}, {}-{} ({})",
                t.format("%A %Y-%m-%d"),
                t.format("%H:%M"),
                hhmm(last_end, first.tz_min),
                part_of_day(t.hour())
            )
        })
        .unwrap_or_default();
    let mut s = format!(
        "Event on {when}: {} clip(s), {:.0} s of footage.\nScenes in time order:\n",
        clips.len(),
        footage
    );
    // At most ~60 scene lines, sampled evenly.
    let all: Vec<(&DayClip, &SceneRow)> = clips
        .iter()
        .flat_map(|c| {
            scenes
                .get(&c.id)
                .into_iter()
                .flatten()
                .map(move |sc| (c, *sc))
        })
        .filter(|(_, sc)| sc.caption.is_some())
        .collect();
    let step = all.len().div_ceil(60).max(1);
    for (c, sc) in all.iter().step_by(step) {
        let at = c.start_ms + (sc.t0 * 1000.0) as i64;
        let tags: Vec<String> = sc
            .tags_json
            .as_deref()
            .and_then(|j| serde_json::from_str(j).ok())
            .unwrap_or_default();
        s.push_str(&format!(
            "- {} {}{}\n",
            hhmm(at, c.tz_min),
            sc.caption.as_deref().unwrap_or(""),
            if tags.is_empty() {
                String::new()
            } else {
                format!(" [{}]", tags.join(", "))
            }
        ));
    }
    if all.is_empty() {
        s.push_str("- (no scene descriptions)\n");
    }
    let lines: Vec<String> = clips
        .iter()
        .flat_map(|c| speech.get(&c.id).into_iter().flatten())
        .map(|(who, t)| match who {
            Some(w) => format!("- {w}: \"{t}\"\n"),
            None => format!("- \"{t}\"\n"),
        })
        .collect();
    if !lines.is_empty() {
        s.push_str("What was said (excerpts):\n");
        let step = lines.len().div_ceil(20).max(1);
        for l in lines.iter().step_by(step) {
            s.push_str(l);
        }
    }
    if !people.is_empty() {
        s.push_str(&format!("People present: {}.\n", people.join(", ")));
    }
    s.push_str(EVENT_GUIDE);
    s
}

/// `events`: `(start time, title, summary)`; `notable`: `(time, caption)`.
pub fn day_prompt(
    date: &str,
    events: &[(String, String, String)],
    notable: &[(String, String)],
) -> String {
    let mut s = format!("Day: {date}. Events in time order:\n");
    for (time, title, summary) in events {
        s.push_str(&format!("- {time} {title}: {summary}\n"));
    }
    if !notable.is_empty() {
        s.push_str("Notable moments (time, what was seen):\n");
        for (t, c) in notable {
            s.push_str(&format!("- {t} {c}\n"));
        }
    }
    s.push_str(DAY_GUIDE);
    s
}

/// Stages a day waits for on every one of its clips.
const UPSTREAM: &[&str] = &[
    "proxy",
    "segment",
    "keyframes",
    "audio",
    "transcribe",
    "diarize",
    "caption",
    "embed",
];

/// Clips of `date` that still have upstream work queued or running.
pub async fn pending_clips(db: &Db, date: &str) -> anyhow::Result<i64> {
    let kinds = UPSTREAM
        .iter()
        .map(|k| format!("'{k}'"))
        .collect::<Vec<_>>()
        .join(",");
    Ok(sqlx::query_scalar(&format!(
        "SELECT count(DISTINCT j.clip_id) FROM jobs j JOIN clips c ON c.id = j.clip_id
         WHERE c.local_date = ?1 AND j.state IN ('queued', 'running') AND j.kind IN ({kinds})"
    ))
    .bind(date)
    .fetch_one(db.pool())
    .await?)
}

#[derive(Debug, Clone, Default)]
pub struct DayStats {
    pub events: usize,
    pub events_reused: usize,
    pub llm_calls: usize,
    pub llm_seconds: f64,
    pub highlights: usize,
    pub skipped: bool,
}

/// Mean caption vector per clip, from the current segment_text table.
async fn clip_vectors(
    db: &Db,
    models: Option<&EmbedModels>,
    clips: &[ClipId],
) -> anyhow::Result<HashMap<ClipId, Vec<f32>>> {
    let mut out = HashMap::new();
    let Some(model) = models.and_then(|m| m.text_model_id()) else {
        return Ok(out);
    };
    let table = dailies_core::db::vec_table_name(dailies_core::db::VecKind::SegmentText, &model);
    let exists: i64 = sqlx::query_scalar("SELECT count(*) FROM vec.vec_tables WHERE name = ?1")
        .bind(&table)
        .fetch_one(db.pool())
        .await?;
    if exists == 0 {
        return Ok(out);
    }
    for c in clips {
        let blobs: Vec<Vec<u8>> = sqlx::query_scalar(&format!(
            "SELECT v.embedding FROM vec.{table} v JOIN segments s ON s.id = v.rowid WHERE s.clip_id = ?1"
        ))
        .bind(c)
        .fetch_all(db.pool())
        .await?;
        let vs: Vec<Vec<f32>> = blobs
            .iter()
            .map(|b| {
                b.as_chunks::<4>()
                    .0
                    .iter()
                    .map(|x| f32::from_le_bytes(*x))
                    .collect()
            })
            .collect();
        if let Some(m) = mean_vector(&vs) {
            out.insert(*c, m);
        }
    }
    Ok(out)
}

/// `(id, name, start_utc, duration_s, tz_offset_min)`.
type ClipFacts = (i64, String, Option<i64>, Option<f64>, Option<i64>);
/// `(id, input_hash, title, summary)` of an event already stored for the day.
type OldEvent = (i64, Option<String>, Option<String>, Option<String>);
/// `(existing id or None, input hash, title, summary, clip index range)`.
type PlannedEvent = (
    Option<i64>,
    String,
    Option<String>,
    Option<String>,
    std::ops::Range<usize>,
);

/// Rebuild the events and summary of `date`.
pub async fn build_day(
    llm: &Llm,
    config: &Config,
    db: &Db,
    models: Option<&EmbedModels>,
    date: &str,
    version: &str,
) -> anyhow::Result<DayStats> {
    let mut st = DayStats::default();
    let rows: Vec<ClipFacts> = sqlx::query_as(
        "SELECT id, original_name, start_utc, duration_s, tz_offset_min FROM clips
         WHERE local_date = ?1 AND source_profile != 'demo' AND deleted_at IS NULL
         ORDER BY start_utc, id",
    )
    .bind(date)
    .fetch_all(db.pool())
    .await?;
    let ids: Vec<ClipId> = rows.iter().map(|r| r.0).collect();
    let vecs = clip_vectors(db, models, &ids).await?;
    let clips: Vec<DayClip> = rows
        .into_iter()
        .map(|(id, name, start, dur, tz)| DayClip {
            id,
            name,
            start_ms: start.unwrap_or(0),
            duration_s: dur.unwrap_or(0.0),
            tz_min: tz.unwrap_or(0),
            vector: vecs.get(&id).cloned(),
        })
        .collect();
    let scenes_all: Vec<SceneRow> = sqlx::query_as(
        "SELECT s.clip_id, s.t0, s.t1, s.caption, s.tags_json, s.notable, s.caption_version
         FROM segments s JOIN clips c ON c.id = s.clip_id WHERE c.local_date = ?1 AND c.deleted_at IS NULL
         ORDER BY s.clip_id, s.idx",
    )
    .bind(date)
    .fetch_all(db.pool())
    .await?;
    let mut scenes: BTreeMap<ClipId, Vec<&SceneRow>> = BTreeMap::new();
    for s in &scenes_all {
        scenes.entry(s.clip_id).or_default().push(s);
    }
    let lines: Vec<(i64, Option<String>, String)> = sqlx::query_as(
        "SELECT l.clip_id, coalesce(p.name, s.local_label), l.text FROM transcript_lines l
         JOIN clips c ON c.id = l.clip_id
         LEFT JOIN speaker_tracks s ON s.id = l.speaker_track_id
         LEFT JOIN people p ON p.id = s.person_id
         WHERE c.local_date = ?1 AND c.deleted_at IS NULL AND l.low_conf = 0 ORDER BY l.clip_id, l.t0",
    )
    .bind(date)
    .fetch_all(db.pool())
    .await?;
    let mut speech: BTreeMap<ClipId, Vec<(Option<String>, String)>> = BTreeMap::new();
    for (c, who, t) in lines {
        speech.entry(c).or_default().push((who, t));
    }

    let groups = group(&clips, &GroupParams::from_config(config));
    let existing: Vec<OldEvent> =
        sqlx::query_as("SELECT id, input_hash, title, summary FROM events WHERE local_date = ?1")
            .bind(date)
            .fetch_all(db.pool())
            .await?;
    let mut keep: Vec<i64> = Vec::new();
    // (existing id or None, hash, title, summary, clip range)
    let mut planned: Vec<PlannedEvent> = Vec::new();
    for g in &groups {
        let cl = &clips[g.clone()];
        let mut key = format!("{version}|");
        for c in cl {
            key.push_str(&format!("{}@{};", c.id, c.start_ms));
            for s in scenes.get(&c.id).into_iter().flatten() {
                key.push_str(&format!(
                    "{}|{}|{};",
                    s.t0,
                    s.caption_version.as_deref().unwrap_or(""),
                    s.caption.as_deref().unwrap_or("")
                ));
            }
            for (who, t) in speech.get(&c.id).into_iter().flatten() {
                key.push_str(&format!("{}:{t};", who.as_deref().unwrap_or("")));
            }
        }
        let hash = format!("{:016x}", fnv64(key.as_bytes()));
        match existing
            .iter()
            .find(|e| e.1.as_deref() == Some(hash.as_str()) && !keep.contains(&e.0))
        {
            Some(e) => {
                keep.push(e.0);
                st.events_reused += 1;
                planned.push((Some(e.0), hash, e.2.clone(), e.3.clone(), g.clone()));
            }
            None => {
                let people = event_people(db, cl).await?;
                let has_content = cl.iter().any(|c| {
                    scenes
                        .get(&c.id)
                        .is_some_and(|s| s.iter().any(|x| x.caption.is_some()))
                }) || cl.iter().any(|c| speech.contains_key(&c.id));
                let (title, summary) = if has_content {
                    let prompt = event_prompt(cl, &scenes, &speech, &people);
                    let (a, ans, _): (EventAnswer, _, _) = llm
                        .chat_json(
                            Some(EVENT_SYSTEM),
                            &[Part::Text(prompt)],
                            &event_schema(),
                            400,
                            3,
                        )
                        .await?;
                    st.llm_calls += 1;
                    st.llm_seconds += ans.seconds;
                    (
                        Some(a.title.trim().to_owned()),
                        Some(a.summary.trim().to_owned()),
                    )
                } else {
                    (None, None)
                };
                planned.push((None, hash, title, summary, g.clone()));
            }
        }
    }

    // Highlights and the day summary.
    let event_scenes: Vec<Vec<&SceneRow>> = planned
        .iter()
        .map(|p| {
            clips[p.4.clone()]
                .iter()
                .flat_map(|c| scenes.get(&c.id).into_iter().flatten().copied())
                .collect()
        })
        .collect();
    let highlights = pick_highlights(&event_scenes);
    st.highlights = highlights.len();
    let event_lines: Vec<(String, String, String)> = planned
        .iter()
        .filter_map(|p| {
            let c = &clips[p.4.start];
            Some((
                hhmm(c.start_ms, c.tz_min),
                p.2.clone()?,
                p.3.clone().unwrap_or_default(),
            ))
        })
        .collect();
    let day_key = format!(
        "{version}|{}|{}",
        planned
            .iter()
            .map(|p| p.1.as_str())
            .collect::<Vec<_>>()
            .join(","),
        serde_json::to_string(&highlights)?
    );
    let day_hash = format!("{:016x}", fnv64(day_key.as_bytes()));
    let notable: Vec<(String, String)> = highlights
        .iter()
        .filter_map(|h| {
            let c = clips.iter().find(|c| c.id == h.clip_id)?;
            Some((
                hhmm(c.start_ms + (h.t0 * 1000.0) as i64, c.tz_min),
                h.caption.clone()?,
            ))
        })
        .collect();
    let old_day: Option<(Option<String>, Option<String>)> =
        sqlx::query_as("SELECT input_hash, summary FROM days WHERE date = ?1")
            .bind(date)
            .fetch_optional(db.pool())
            .await?;
    let day_summary = match old_day {
        Some((Some(h), s)) if h == day_hash => s,
        _ if event_lines.is_empty() => None,
        _ => {
            let (a, ans, _): (DayAnswer, _, _) = llm
                .chat_json(
                    Some(DAY_SYSTEM),
                    &[Part::Text(day_prompt(date, &event_lines, &notable))],
                    &day_schema(),
                    400,
                    3,
                )
                .await?;
            st.llm_calls += 1;
            st.llm_seconds += ans.seconds;
            Some(a.summary.trim().to_owned())
        }
    };

    // Write it all in one transaction.
    let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
    for (id, ..) in &existing {
        if !keep.contains(id) {
            sqlx::query("DELETE FROM events WHERE id = ?1")
                .bind(id)
                .execute(&mut *tx)
                .await?;
        }
    }
    for (id, hash, title, summary, range) in &planned {
        let cl = &clips[range.clone()];
        let start = cl.iter().map(|c| c.start_ms).min().unwrap_or(0);
        let end = cl.iter().map(|c| c.end_ms()).max().unwrap_or(start);
        let eid: i64 = match id {
            Some(id) => *id,
            None => {
                sqlx::query_scalar(
                    "INSERT INTO events (title, summary, t_start_utc, t_end_utc, pipeline_version, local_date, input_hash)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) RETURNING id",
                )
                .bind(title)
                .bind(summary)
                .bind(start)
                .bind(end)
                .bind(version)
                .bind(date)
                .bind(hash)
                .fetch_one(&mut *tx)
                .await?
            }
        };
        sqlx::query("DELETE FROM event_clips WHERE event_id = ?1")
            .bind(eid)
            .execute(&mut *tx)
            .await?;
        for c in cl {
            // A clip belongs to one event: drop it from any other first.
            sqlx::query("DELETE FROM event_clips WHERE clip_id = ?1")
                .bind(c.id)
                .execute(&mut *tx)
                .await?;
            sqlx::query("INSERT INTO event_clips (event_id, clip_id) VALUES (?1, ?2)")
                .bind(eid)
                .bind(c.id)
                .execute(&mut *tx)
                .await?;
        }
    }
    let mut hl_clips: Vec<ClipId> = Vec::new();
    for h in &highlights {
        if !hl_clips.contains(&h.clip_id) {
            hl_clips.push(h.clip_id);
        }
    }
    sqlx::query(
        "INSERT INTO days (date, summary, highlight_clip_ids, highlights_json, input_hash, pipeline_version, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT (date) DO UPDATE SET summary = excluded.summary,
             highlight_clip_ids = excluded.highlight_clip_ids, highlights_json = excluded.highlights_json,
             input_hash = excluded.input_hash, pipeline_version = excluded.pipeline_version,
             updated_at = excluded.updated_at",
    )
    .bind(date)
    .bind(&day_summary)
    .bind(serde_json::to_string(&hl_clips)?)
    .bind(serde_json::to_string(&highlights)?)
    .bind(&day_hash)
    .bind(version)
    .bind(now_ms())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    st.events = planned.len();
    Ok(st)
}

async fn event_people(db: &Db, clips: &[DayClip]) -> anyhow::Result<Vec<String>> {
    let mut names: Vec<String> = Vec::new();
    for c in clips {
        for n in crate::caption::people_in_clip(db, c.id).await? {
            if !names.contains(&n) {
                names.push(n);
            }
        }
    }
    Ok(names)
}

fn fnv64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// Days whose clips have finished the `day` stage but aren't all in an event (the clip
/// that should have rebuilt the day failed upstream for good, or a crash): their newest
/// clip's `day` output is dropped so the reconciler runs it again. Returns the dates.
pub async fn sweep(db: &Db) -> anyhow::Result<Vec<String>> {
    let rows: Vec<(String, i64)> = sqlx::query_as(
        "SELECT c.local_date, max(c.id) FROM clips c
         JOIN stage_outputs o ON o.clip_id = c.id AND o.stage = 'day'
         WHERE c.local_date IS NOT NULL AND c.deleted_at IS NULL
           AND (c.id NOT IN (SELECT clip_id FROM event_clips)
                OR NOT EXISTS (SELECT 1 FROM days d WHERE d.date = c.local_date))
         GROUP BY c.local_date",
    )
    .fetch_all(db.pool())
    .await?;
    let mut dates = Vec::new();
    for (date, clip) in rows {
        dailies_jobs::queue::invalidate_stages(db, clip, &[dailies_core::stage_names::DAY]).await?;
        dates.push(date);
    }
    Ok(dates)
}

pub struct DayStage {
    config: Config,
    llm: Arc<SharedLlm>,
    models: Arc<EmbedModels>,
    deps: &'static [&'static str],
}

impl DayStage {
    /// `with_embed`: the `embed` stage runs here (event grouping uses caption vectors).
    pub fn new(
        config: &Config,
        llm: Arc<SharedLlm>,
        models: Arc<EmbedModels>,
        with_embed: bool,
    ) -> Self {
        use dailies_core::stage_names::{CAPTION, EMBED};
        Self {
            config: config.clone(),
            llm,
            models,
            deps: if with_embed {
                &[CAPTION, EMBED]
            } else {
                &[CAPTION]
            },
        }
    }
}

#[async_trait]
impl Stage for DayStage {
    fn name(&self) -> &'static str {
        dailies_core::stage_names::DAY
    }
    fn version(&self) -> String {
        let v = &self.config.vision;
        format!(
            "{DAY_RECIPE}+{}+p{}+gap{}s{}c{}",
            self.llm.model_id(),
            prompt_hash(),
            v.event_gap_minutes,
            v.event_soft_gap_minutes,
            v.event_similarity
        )
    }
    fn deps(&self) -> &'static [&'static str] {
        self.deps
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
        let date: Option<String> = sqlx::query_scalar("SELECT local_date FROM clips WHERE id = ?1")
            .bind(ctx.clip_id)
            .fetch_optional(ctx.db.pool())
            .await?
            .flatten();
        let Some(date) = date else {
            return Ok(());
        };
        let pending = pending_clips(&ctx.db, &date).await?;
        if pending > 0 {
            tracing::info!(clip = ctx.clip_id, %date, pending, "day not complete yet; its last clip rebuilds it");
            return Ok(());
        }
        let started = Instant::now();
        let llm = self.llm.get().await?;
        let s = build_day(
            &llm,
            &self.config,
            &ctx.db,
            Some(&self.models),
            &date,
            &ctx.pipeline_version,
        )
        .await?;
        tracing::info!(
            %date,
            events = s.events,
            reused = s.events_reused,
            llm_calls = s.llm_calls,
            llm_s = s.llm_seconds,
            highlights = s.highlights,
            seconds = started.elapsed().as_secs_f64(),
            "day built"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clip(id: i64, start_min: i64, dur_s: f64, v: Option<Vec<f32>>) -> DayClip {
        DayClip {
            id,
            name: format!("c{id}"),
            start_ms: start_min * 60_000,
            duration_s: dur_s,
            tz_min: 0,
            vector: v,
        }
    }

    const P: GroupParams = GroupParams {
        gap_min: 45.0,
        soft_gap_min: 10.0,
        similarity: 0.35,
    };

    #[test]
    fn groups_by_gaps_and_similarity() {
        let beach = Some(vec![1.0, 0.0]);
        let city = Some(vec![0.0, 1.0]);
        let clips = vec![
            clip(1, 0, 30.0, beach.clone()),
            clip(2, 5, 30.0, beach.clone()),
            // 20 min later, different content: new event (soft gap).
            clip(3, 26, 30.0, city.clone()),
            // 3 min later, different content but close in time: same event.
            clip(4, 29, 30.0, beach.clone()),
            // 2 h later: new event regardless.
            clip(5, 150, 30.0, beach.clone()),
            clip(6, 160, 30.0, None),
        ];
        let g = group(&clips, &P);
        assert_eq!(g, vec![0..2, 2..4, 4..6]);
        assert_eq!(group(&[], &P), Vec::<std::ops::Range<usize>>::new());
    }

    #[test]
    fn highlights_spread_over_events() {
        let s = |c: i64, n: bool| SceneRow {
            clip_id: c,
            t0: 0.0,
            t1: 1.0,
            caption: Some(format!("scene {c}")),
            tags_json: None,
            notable: Some(n as i64),
            caption_version: None,
        };
        let a: Vec<SceneRow> = (0..10).map(|i| s(i, true)).collect();
        let b = [s(100, true), s(101, false)];
        let events = vec![a.iter().collect::<Vec<_>>(), b.iter().collect()];
        let h = pick_highlights(&events);
        assert_eq!(h.len(), MAX_HIGHLIGHTS);
        assert_eq!(
            h[1].clip_id, 100,
            "the second event's notable scene comes second"
        );
        assert!(pick_highlights(&[vec![&b[1]]]).is_empty());
    }
}
