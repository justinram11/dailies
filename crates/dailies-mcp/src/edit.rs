//! Agent editing tools (Phase 11): sequences (P11-T1, audited and undoable like the other
//! write tools, D60), exports / quick render / the Resolve hand-off (P11-T2..T4, files
//! written outside the library, originals rehydrated first) and editing signals (P11-T5).
//! No tool deletes media or files.

use std::path::PathBuf;
use std::time::Duration;

use dailies_core::audit::Actor;
use dailies_core::sequences::{self, NewItem};
use dailies_edit::{ExportRequest, Format, RenderRequest, ResolveRequest, Source, TimelineOptions};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::Row;

use crate::fmt::{secs, timecode};
use crate::read::ToolError;
use crate::{McpContext, schemars};

type R = Result<Value, ToolError>;

const ACTOR: Actor = Actor::Mcp;

/// How long export / Resolve calls wait for their result before answering "running".
const WAIT: Duration = Duration::from_secs(25);

fn refused(e: anyhow::Error) -> ToolError {
    if e.downcast_ref::<sqlx::Error>().is_some() || e.downcast_ref::<std::io::Error>().is_some() {
        return ToolError::Internal(e);
    }
    let msg = format!("{e:#}");
    if msg.starts_with("no ") {
        ToolError::NotFound(msg)
    } else {
        ToolError::Invalid(msg)
    }
}

fn done(audit_id: i64, mut extra: Value, next: Vec<String>) -> Value {
    let mut steps = next;
    steps.push(format!(
        "undo({{\"audit_id\": {audit_id}}}) reverts this change"
    ));
    if let Value::Object(m) = &mut extra {
        m.insert("ok".into(), json!(true));
        m.insert("audit_id".into(), json!(audit_id));
        m.insert("next_steps".into(), json!(steps));
    }
    extra
}

// ---- arguments ----

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct CreateSequenceArgs {
    /// Title, e.g. `Saturday recap`.
    pub title: String,
    /// Optional note (what the edit is for).
    #[serde(default)]
    pub note: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SequenceItemArg {
    pub clip_id: i64,
    /// Range start, seconds from clip start (omit both t0 and t1 for the whole clip).
    #[serde(default)]
    pub t0: Option<f64>,
    /// Range end, seconds from clip start.
    #[serde(default)]
    pub t1: Option<f64>,
    /// Optional note on the item (why it's there).
    #[serde(default)]
    pub note: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct AddToSequenceArgs {
    pub sequence_id: i64,
    /// Items to add, in order.
    pub items: Vec<SequenceItemArg>,
    /// Insert before the item now at this 0-based index (default: append at the end).
    #[serde(default)]
    pub at: Option<usize>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ReorderArgs {
    pub sequence_id: i64,
    /// Every `item_id` of the sequence exactly once, in the new order.
    pub item_ids: Vec<i64>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct RemoveFromSequenceArgs {
    pub sequence_id: i64,
    /// `item_id`s to take out (from get_sequence).
    pub item_ids: Vec<i64>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SetSequenceItemArgs {
    pub item_id: i64,
    /// New range start (seconds from clip start); omitted = unchanged.
    #[serde(default)]
    pub t0: Option<f64>,
    /// New range end; omitted = unchanged.
    #[serde(default)]
    pub t1: Option<f64>,
    /// New note ("" clears it); omitted = unchanged.
    #[serde(default)]
    pub note: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SequenceArgs {
    pub sequence_id: i64,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ExportArgs {
    pub sequence_id: i64,
    /// `fcpxml` (Final Cut Pro, DaVinci Resolve), `otio` (OpenTimelineIO) or `edl`
    /// (CMX 3600, any NLE).
    pub format: String,
    /// Absolute folder to write to (default: the export folder in Settings).
    #[serde(default)]
    pub out_dir: Option<String>,
    /// Sequence frame rate, e.g. `23.976`, `29.97`, `25` (default: the rate most of the
    /// footage uses).
    #[serde(default)]
    pub fps: Option<String>,
    /// Force drop-frame (true) or non-drop (false) record timecode at 29.97 / 59.94.
    #[serde(default)]
    pub drop_frame: Option<bool>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct RenderArgs {
    pub sequence_id: i64,
    /// `originals` (full quality; downloads evicted originals first) or `draft` (the
    /// local 1080p proxies: faster, no download).
    #[serde(default)]
    pub source: Option<String>,
    /// Absolute folder to write the MP4 to (default: the export folder in Settings).
    #[serde(default)]
    pub out_dir: Option<String>,
    /// Crossfade between items, seconds (0 = cuts, max 2).
    #[serde(default)]
    pub crossfade_s: Option<f64>,
    /// Absolute path of a music file to lay under the edit (looped, ducked under speech).
    #[serde(default)]
    pub music_path: Option<String>,
    /// Music level in dB (default -14).
    #[serde(default)]
    pub music_db: Option<f64>,
    /// Burn the transcript in as captions.
    #[serde(default)]
    pub captions: bool,
    /// Output height (default 1080; 720 for a small file).
    #[serde(default)]
    pub height: Option<u32>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct OutputArgs {
    /// `output_id` from export_sequence, render_sequence or send_to_resolve.
    pub output_id: i64,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ResolveArgs {
    pub sequence_id: i64,
    /// `lut` (the DJI LUT on each D-Log / D-Log2 clip, default), `cst` (colour-managed
    /// project with each clip's input colour space) or `none`.
    #[serde(default)]
    pub color: Option<String>,
    /// Name of the NEW Resolve project (default `Dailies - <title> - <time>`); an existing
    /// name is refused.
    #[serde(default)]
    pub project_name: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SignalsArgs {
    pub clip_id: i64,
    /// Scenes of other clips at least this similar count as near duplicates (0-1,
    /// default 0.95).
    #[serde(default)]
    pub min_similarity: Option<f32>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct CutArg {
    pub clip_id: i64,
    /// Wished-for in point, seconds from clip start.
    pub t0: f64,
    /// Wished-for out point.
    pub t1: f64,
    /// Pick the best window of this many seconds inside t0-t1.
    #[serde(default)]
    pub target_s: Option<f64>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SuggestCutsArgs {
    /// 1 to 50 ranges to clean up.
    pub items: Vec<CutArg>,
}

#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct SoundArgs {
    /// `laughter` or `applause`.
    pub kind: String,
    /// First local date `YYYY-MM-DD`.
    #[serde(default)]
    pub date_from: Option<String>,
    /// Last local date `YYYY-MM-DD`.
    #[serde(default)]
    pub date_to: Option<String>,
    /// Only clips where one of these people (person_id) is seen or heard; each moment says
    /// whether they are on screen / speaking at that time.
    #[serde(default)]
    pub people: Vec<i64>,
    /// Only these clips.
    #[serde(default)]
    pub clip_ids: Vec<i64>,
    /// Clips examined per call (default 100, max 300); page with `offset`.
    #[serde(default)]
    pub limit: Option<u32>,
    #[serde(default)]
    pub offset: Option<u32>,
}

#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct DupArgs {
    #[serde(default)]
    pub date_from: Option<String>,
    #[serde(default)]
    pub date_to: Option<String>,
    /// Only these clips.
    #[serde(default)]
    pub clip_ids: Vec<i64>,
    /// Similarity threshold 0-1 (default 0.95).
    #[serde(default)]
    pub min_similarity: Option<f32>,
}

// ---- sequences ----

pub async fn create_sequence(ctx: &McpContext, a: CreateSequenceArgs) -> R {
    let (sid, c) = sequences::create_sequence(&ctx.db, &a.title, a.note.as_deref(), ACTOR)
        .await
        .map_err(refused)?;
    Ok(done(
        c.audit_id,
        json!({"sequence_id": sid, "title": dailies_core::curation::clean_name(&a.title).unwrap_or_default()}),
        vec![format!(
            "add_to_sequence({{\"sequence_id\": {sid}, \"items\": [{{\"clip_id\": N, \"t0\": 3.5, \"t1\": 9.0}}]}}) adds clip ranges in order"
        )],
    ))
}

pub async fn add_to_sequence(ctx: &McpContext, a: AddToSequenceArgs) -> R {
    let items: Vec<NewItem> = a
        .items
        .into_iter()
        .map(|i| NewItem {
            clip_id: i.clip_id,
            t0: i.t0,
            t1: i.t1,
            note: i.note,
        })
        .collect();
    let (ids, c) = sequences::add_items(&ctx.db, a.sequence_id, &items, a.at, ACTOR)
        .await
        .map_err(refused)?;
    let (info, _) = sequences::sequence(&ctx.db, a.sequence_id)
        .await?
        .ok_or_else(|| ToolError::NotFound(format!("no sequence {}", a.sequence_id)))?;
    Ok(done(
        c.audit_id,
        json!({
            "sequence_id": a.sequence_id,
            "item_ids": ids,
            "items": info.items,
            "duration_s": secs(info.duration_s),
        }),
        vec![
            format!(
                "get_sequence({{\"sequence_id\": {}}}) shows the cut list",
                a.sequence_id
            ),
            format!(
                "export_sequence({{\"sequence_id\": {}, \"format\": \"fcpxml\"}}) or render_sequence to make it",
                a.sequence_id
            ),
        ],
    ))
}

pub async fn reorder(ctx: &McpContext, a: ReorderArgs) -> R {
    let c = sequences::reorder(&ctx.db, a.sequence_id, &a.item_ids, ACTOR)
        .await
        .map_err(refused)?;
    Ok(done(
        c.audit_id,
        json!({"sequence_id": a.sequence_id, "moved": c.changed}),
        vec![],
    ))
}

pub async fn remove_from_sequence(ctx: &McpContext, a: RemoveFromSequenceArgs) -> R {
    let c = sequences::remove_items(&ctx.db, a.sequence_id, &a.item_ids, ACTOR)
        .await
        .map_err(refused)?;
    Ok(done(
        c.audit_id,
        json!({"sequence_id": a.sequence_id, "removed": c.changed}),
        vec![],
    ))
}

pub async fn set_sequence_item(ctx: &McpContext, a: SetSequenceItemArgs) -> R {
    let c = sequences::update_item(&ctx.db, a.item_id, a.t0, a.t1, a.note.as_deref(), ACTOR)
        .await
        .map_err(refused)?;
    Ok(done(
        c.audit_id,
        json!({"item_id": a.item_id, "changed": c.changed}),
        vec![],
    ))
}

pub async fn list_sequences(ctx: &McpContext) -> R {
    let all = sequences::list_sequences(&ctx.db).await?;
    Ok(json!({
        "sequences": all.iter().map(|s| json!({
            "sequence_id": s.sequence_id, "title": s.title, "items": s.items,
            "duration_s": secs(s.duration_s), "note": s.note,
        })).collect::<Vec<_>>(),
        "next_steps": [
            "get_sequence({\"sequence_id\": N}) lists its items",
            "create_sequence({\"title\": \"...\"}) starts a new edit",
        ],
    }))
}

pub async fn get_sequence(ctx: &McpContext, a: SequenceArgs) -> R {
    let Some((info, items)) = sequences::sequence(&ctx.db, a.sequence_id).await? else {
        return Err(ToolError::NotFound(format!(
            "no sequence {}; list_sequences lists them",
            a.sequence_id
        )));
    };
    let outs = ctx.editor.outputs(Some(a.sequence_id), 5).await?;
    Ok(json!({
        "sequence_id": info.sequence_id,
        "title": info.title,
        "note": info.note,
        "duration_s": secs(info.duration_s),
        "items": items.iter().enumerate().map(|(i, it)| json!({
            "index": i,
            "item_id": it.item_id,
            "clip_id": it.clip_id,
            "clip": it.clip_name,
            "date": it.local_date,
            "t0": secs(it.t0),
            "t1": secs(it.t1),
            "timecode": timecode(it.t0),
            "length_s": secs(it.t1 - it.t0),
            "record_in_s": secs(it.record_in),
            "note": it.note,
        })).collect::<Vec<_>>(),
        "outputs": outs.iter().map(output_json).collect::<Vec<_>>(),
        "next_steps": [
            format!("export_sequence({{\"sequence_id\": {}, \"format\": \"fcpxml\"}}) for Final Cut / Resolve, \"otio\" or \"edl\" for others", info.sequence_id),
            format!("render_sequence({{\"sequence_id\": {}, \"source\": \"draft\"}}) for a quick MP4", info.sequence_id),
            "suggest_cut_points cleans up in/out points; set_sequence_item trims an item",
        ],
    }))
}

// ---- outputs ----

fn output_json(o: &dailies_edit::Output) -> Value {
    let mut v = json!({
        "output_id": o.output_id,
        "kind": o.kind,
        "state": o.state,
        "path": o.path,
        "progress": o.progress.map(|p| (p * 100.0).round() / 100.0),
    });
    if let Some(e) = &o.error {
        v["error"] = json!(e);
    }
    if o.state == "done" {
        for k in [
            "duration_s",
            "fps",
            "drop_frame",
            "start_timecode",
            "items",
            "rehydrated_clips",
            "encoder",
            "warnings",
            "fallback",
            "instructions",
            "project",
            "bytes",
        ] {
            if !o.detail[k].is_null() {
                v[k] = o.detail[k].clone();
            }
        }
        if let Some(r) = o.detail.get("resolve") {
            v["resolve"] = json!({
                "ok": r["ok"], "project": r["project"], "timeline": r["timeline"],
                "placed": r["placed"], "luts": r["luts"], "markers": r["markers"],
                "warnings": r["warnings"], "error": r["error"],
            });
        }
    }
    v
}

fn abs_dir(s: Option<&str>) -> Result<Option<PathBuf>, ToolError> {
    match s.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(None),
        Some(d) => {
            let p = PathBuf::from(d);
            if !p.is_absolute() {
                return Err(ToolError::Invalid(format!(
                    "out_dir must be an absolute folder path, got {d:?}"
                )));
            }
            Ok(Some(p))
        }
    }
}

pub async fn export_sequence(ctx: &McpContext, a: ExportArgs) -> R {
    let Some(format) = Format::parse(&a.format) else {
        return Err(ToolError::Invalid(format!(
            "unknown format {:?}: use fcpxml, otio or edl",
            a.format
        )));
    };
    let rate = match a.fps.as_deref() {
        None => None,
        Some(s) => Some(dailies_edit::editor::parse_rate_arg(s).ok_or_else(|| {
            ToolError::Invalid(format!("unknown fps {s:?}: e.g. 23.976, 29.97, 25"))
        })?),
    };
    let req = ExportRequest {
        sequence_id: a.sequence_id,
        format,
        out_dir: abs_dir(a.out_dir.as_deref())?,
        options: TimelineOptions {
            rate,
            drop_frame: a.drop_frame,
            ..TimelineOptions::with_markers()
        },
    };
    let id = ctx.editor.start_export(req).await.map_err(refused)?;
    let o = ctx.editor.wait(id, WAIT).await?;
    finished(o, "export")
}

fn finished(o: dailies_edit::Output, what: &str) -> R {
    let id = o.output_id;
    let mut v = output_json(&o);
    match o.state.as_str() {
        "failed" => Err(ToolError::Invalid(format!(
            "{what} failed: {}",
            o.error.unwrap_or_default()
        ))),
        "running" => {
            v["next_steps"] = json!([format!(
                "get_output({{\"output_id\": {id}}}) until state is done (originals are being downloaded from the backup or the render is running)"
            )]);
            Ok(v)
        }
        _ => {
            v["next_steps"] = json!([
                "tell the user where the file is; it opens in the NLE with the original camera files"
            ]);
            Ok(v)
        }
    }
}

pub async fn render_sequence(ctx: &McpContext, a: RenderArgs) -> R {
    let mut req = RenderRequest::new(a.sequence_id);
    req.source = match a.source.as_deref().map(str::trim) {
        None | Some("") | Some("originals") | Some("original") => Source::Originals,
        Some("draft") | Some("proxy") | Some("proxies") => Source::Draft,
        Some(o) => {
            return Err(ToolError::Invalid(format!(
                "`source` is originals or draft, got {o:?}"
            )));
        }
    };
    req.out_dir = abs_dir(a.out_dir.as_deref())?;
    req.crossfade_s = a.crossfade_s.unwrap_or(0.0).clamp(0.0, 2.0);
    if let Some(m) = a
        .music_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let p = PathBuf::from(m);
        if !p.is_absolute() || !p.is_file() {
            return Err(ToolError::Invalid(format!(
                "music_path must be an existing file's absolute path, got {m:?}"
            )));
        }
        req.music = Some(p);
    }
    req.music_db = a.music_db.unwrap_or(-14.0).clamp(-40.0, 0.0);
    req.captions = a.captions;
    req.height = a.height.unwrap_or(1080).clamp(360, 2160);
    let id = ctx.editor.start_render(req).await.map_err(refused)?;
    let o = ctx.editor.wait(id, Duration::from_secs(2)).await?;
    finished(o, "render")
}

pub async fn get_output(ctx: &McpContext, a: OutputArgs) -> R {
    let o = ctx
        .editor
        .output(a.output_id)
        .await?
        .ok_or_else(|| ToolError::NotFound(format!("no output {}", a.output_id)))?;
    let mut v = output_json(&o);
    if o.state == "running" {
        v["next_steps"] = json!(["call get_output again in a few seconds"]);
    }
    Ok(v)
}

pub async fn send_to_resolve(ctx: &McpContext, a: ResolveArgs) -> R {
    let color = match a.color.as_deref() {
        None => dailies_edit::ColorMode::Lut,
        Some(s) => dailies_edit::ColorMode::parse(s)
            .ok_or_else(|| ToolError::Invalid(format!("`color` is lut, cst or none, got {s:?}")))?,
    };
    let o = ctx
        .editor
        .send_to_resolve(&ResolveRequest {
            sequence_id: a.sequence_id,
            project_name: a.project_name,
            color,
            cleanup: false,
        })
        .await
        .map_err(refused)?;
    finished(o, "the Resolve hand-off")
}

// ---- signals ----

pub async fn get_edit_signals(ctx: &McpContext, a: SignalsArgs) -> R {
    let live: i64 =
        sqlx::query_scalar("SELECT count(*) FROM clips WHERE id = ?1 AND deleted_at IS NULL")
            .bind(a.clip_id)
            .fetch_one(ctx.db.pool())
            .await?;
    if live == 0 {
        return Err(ToolError::NotFound(format!("no clip {}", a.clip_id)));
    }
    let cfg = ctx.config();
    let mut v = dailies_edit::signals::clip_signals(
        &ctx.db,
        &ctx.library,
        &cfg,
        a.clip_id,
        a.min_similarity.unwrap_or(0.95).clamp(0.5, 1.0),
    )
    .await
    .map_err(refused)?;
    // Keep the per-second table short for agents: flagged seconds and a summary.
    if let Some(ws) = v["quality"]["windows"].as_array().cloned() {
        let scores: Vec<f64> = ws.iter().filter_map(|w| w["score"].as_f64()).collect();
        let mean = scores.iter().sum::<f64>() / scores.len().max(1) as f64;
        let flagged: Vec<Value> = ws
            .iter()
            .filter(|w| w["flags"].as_array().is_some_and(|f| !f.is_empty()))
            .cloned()
            .collect();
        v["quality"] = json!({
            "mean_score": (mean * 100.0).round() / 100.0,
            "seconds": ws.len(),
            "flagged_seconds": flagged,
            "gimbal_telemetry": v["quality"]["telemetry"],
        });
    }
    v["next_steps"] = json!([format!(
        "suggest_cut_points({{\"items\": [{{\"clip_id\": {}, \"t0\": A, \"t1\": B}}]}}) snaps a range to pauses and good seconds",
        a.clip_id
    )]);
    Ok(v)
}

pub async fn suggest_cut_points(ctx: &McpContext, a: SuggestCutsArgs) -> R {
    if a.items.is_empty() || a.items.len() > 50 {
        return Err(ToolError::Invalid("`items` takes 1 to 50 ranges".into()));
    }
    let cfg = ctx.config();
    let mut out = Vec::new();
    for it in &a.items {
        let dur: Option<Option<f64>> =
            sqlx::query_scalar("SELECT duration_s FROM clips WHERE id = ?1 AND deleted_at IS NULL")
                .bind(it.clip_id)
                .fetch_optional(ctx.db.pool())
                .await?;
        let Some(dur) = dur else {
            return Err(ToolError::NotFound(format!("no clip {}", it.clip_id)));
        };
        let dur = dur.unwrap_or(it.t1.max(it.t0));
        let q = dailies_edit::signals::quality(&ctx.db, &ctx.library, &cfg, it.clip_id)
            .await
            .ok();
        let words = dailies_edit::signals::words(&ctx.db, it.clip_id).await?;
        let s = dailies_edit::signals::suggest(q.as_ref(), &words, dur, it.t0, it.t1, it.target_s);
        out.push(json!({
            "clip_id": it.clip_id,
            "t0": s.t0,
            "t1": s.t1,
            "timecode": timecode(s.t0),
            "length_s": secs(s.t1 - s.t0),
            "quality": s.quality,
            "reasons": s.reasons,
            "quality_measured": q.is_some(),
        }));
    }
    Ok(json!({
        "cuts": out,
        "next_steps": ["add_to_sequence with these t0/t1, or set_sequence_item to trim an existing item"],
    }))
}

/// Candidate clips for library-wide signal scans.
async fn scan_clips(
    ctx: &McpContext,
    date_from: Option<&str>,
    date_to: Option<&str>,
    people: &[i64],
    clip_ids: &[i64],
) -> Result<Vec<i64>, ToolError> {
    for d in [date_from, date_to].into_iter().flatten() {
        if crate::fmt::date(d).is_none() {
            return Err(ToolError::Invalid(format!(
                "dates are YYYY-MM-DD, got {d:?}"
            )));
        }
    }
    let rows = sqlx::query(
        "SELECT c.id FROM clips c
         WHERE c.deleted_at IS NULL AND (?1 IS NULL OR c.local_date >= ?1) AND (?2 IS NULL OR c.local_date <= ?2)
           AND (json_array_length(?3) = 0 OR c.id IN (SELECT value FROM json_each(?3)))
           AND (json_array_length(?4) = 0
                OR EXISTS (SELECT 1 FROM face_tracks f WHERE f.clip_id = c.id
                           AND f.person_id IN (SELECT value FROM json_each(?4)))
                OR EXISTS (SELECT 1 FROM speaker_tracks s WHERE s.clip_id = c.id
                           AND s.person_id IN (SELECT value FROM json_each(?4))))
         ORDER BY c.start_utc, c.id",
    )
    .bind(date_from)
    .bind(date_to)
    .bind(json!(clip_ids).to_string())
    .bind(json!(people).to_string())
    .fetch_all(ctx.db.pool())
    .await?;
    Ok(rows.iter().map(|r| r.get::<i64, _>(0)).collect())
}

pub async fn find_sound_moments(ctx: &McpContext, a: SoundArgs) -> R {
    let kind = a.kind.trim().to_ascii_lowercase();
    if !["laughter", "applause"].contains(&kind.as_str()) {
        return Err(ToolError::Invalid(format!(
            "`kind` is laughter or applause, got {:?}",
            a.kind
        )));
    }
    let clips = scan_clips(
        ctx,
        a.date_from.as_deref(),
        a.date_to.as_deref(),
        &a.people,
        &a.clip_ids,
    )
    .await?;
    let limit = a.limit.unwrap_or(100).clamp(1, 300) as usize;
    let offset = a.offset.unwrap_or(0) as usize;
    let page: Vec<i64> = clips.iter().skip(offset).take(limit).copied().collect();
    let cfg = ctx.config();
    let mut moments = Vec::new();
    let mut skipped = 0;
    for c in &page {
        let ev = match dailies_edit::signals::sound_events(&ctx.db, &ctx.library, &cfg, *c).await {
            Ok(v) => v,
            Err(_) => {
                skipped += 1;
                continue;
            }
        };
        for e in ev.into_iter().filter(|e| e.kind == kind) {
            let mut m = json!({
                "clip_id": c,
                "t0": secs(e.t0),
                "t1": secs(e.t1),
                "timecode": timecode(e.t0),
                "confidence": e.confidence,
                "source": e.source,
            });
            if !a.people.is_empty() {
                let who: Vec<(i64, String)> = sqlx::query_as(
                    "SELECT person_id, 'seen' FROM face_tracks WHERE clip_id = ?1 AND person_id IN (SELECT value FROM json_each(?2))
                       AND t1 >= ?3 AND t0 <= ?4
                     UNION
                     SELECT s.person_id, 'heard' FROM speaker_turns t JOIN speaker_tracks s ON s.id = t.speaker_track_id
                       WHERE t.clip_id = ?1 AND s.person_id IN (SELECT value FROM json_each(?2))
                       AND t.t1 >= ?3 - 1.0 AND t.t0 <= ?4 + 1.0",
                )
                .bind(c)
                .bind(json!(a.people).to_string())
                .bind(e.t0)
                .bind(e.t1)
                .fetch_all(ctx.db.pool())
                .await?;
                m["people_at_moment"] = json!(
                    who.iter()
                        .map(|(p, s)| json!({"person_id": p, "source": s}))
                        .collect::<Vec<_>>()
                );
            }
            moments.push(m);
        }
    }
    let next = offset + page.len();
    Ok(json!({
        "kind": kind,
        "clips_examined": page.len(),
        "clips_without_audio_analysis": skipped,
        "total_clips": clips.len(),
        "next_offset": if next < clips.len() { json!(next) } else { Value::Null },
        "moments": moments,
        "method": "heuristic on the kept audio (loud voiced bursts with a 3.5-7 Hz rhythm and no transcribed words = laughter; sustained impulsive broadband noise = applause) plus transcript tokens like 'haha'; check with get_frames / get_transcript",
        "next_steps": [
            "get_frames on a moment's clip_id and t0 to check it",
            "add_to_sequence with a little padding around t0/t1 (suggest_cut_points snaps it)",
        ],
    }))
}

pub async fn find_near_duplicates(ctx: &McpContext, a: DupArgs) -> R {
    let clips = scan_clips(
        ctx,
        a.date_from.as_deref(),
        a.date_to.as_deref(),
        &[],
        &a.clip_ids,
    )
    .await?;
    if clips.len() > 2000 {
        return Err(ToolError::Invalid(format!(
            "{} clips: narrow it down with date_from / date_to (at most 2000)",
            clips.len()
        )));
    }
    let thr = a.min_similarity.unwrap_or(0.95).clamp(0.5, 1.0);
    let groups = dailies_edit::signals::duplicate_groups(&ctx.db, &clips, thr).await?;
    let mut out = Vec::new();
    for g in &groups {
        let mut members = Vec::new();
        for (c, sim) in g {
            let r: Option<(String, Option<f64>, Option<i64>)> =
                sqlx::query_as("SELECT original_name, duration_s, rating FROM clips WHERE id = ?1 AND deleted_at IS NULL")
                    .bind(c)
                    .fetch_optional(ctx.db.pool())
                    .await?;
            if let Some((name, dur, rating)) = r {
                members.push(json!({"clip_id": c, "clip": name, "duration_s": dur.map(secs), "rating": rating, "best_similarity": sim}));
            }
        }
        out.push(json!({"clips": members}));
    }
    Ok(json!({
        "clips_examined": clips.len(),
        "min_similarity": thr,
        "groups": out,
        "note": "similarity of the scenes' image embeddings (SigLIP); clips without embeddings yet are never grouped",
        "next_steps": ["get_frames on two members to compare; keep the best one in the sequence"],
    }))
}
