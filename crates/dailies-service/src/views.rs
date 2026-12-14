//! Read models for the Phase 3 UI: the library grid (P3-T4), the day timeline (P3-T5) and
//! the clip detail panel (P3-T6). Shared by the Tauri commands and the local API.

use std::collections::{HashMap, HashSet};

use dailies_core::Db;
use serde::Serialize;

use crate::catalog::ClipRow;

/// Sprite layout of a clip's thumbnails (`thumbs/<id>.webp`, P3-T2).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ThumbInfo {
    pub tile_w: i64,
    pub tile_h: i64,
    pub cols: i64,
    pub count: i64,
    pub poster_index: i64,
    pub fps: f64,
    /// Proxy frame index of each tile.
    pub frames: Vec<i64>,
    pub look: String,
    /// Changes when the sprite is re-rendered (cache-busting query value).
    pub rev: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PersonRef {
    pub id: i64,
    pub name: Option<String>,
}

/// One grid tile's worth of data. Everything the grid filters on is here, so 10k clips
/// filter on the client without round trips.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LibraryClip {
    pub id: i64,
    pub original_name: String,
    pub start_utc: Option<i64>,
    pub tz_offset_min: Option<i64>,
    pub local_date: Option<String>,
    pub time_flag: Option<String>,
    pub duration_s: Option<f64>,
    pub fps: Option<f64>,
    pub slowmo_factor: Option<f64>,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub color_profile: String,
    pub color_profile_source: String,
    /// `proxy` (encoded proxy), `lrf` (camera LRF only, the instant proxy) or `none`.
    pub playable: String,
    pub proxy_w: Option<i64>,
    pub proxy_h: Option<i64>,
    /// Proxy frame rate (thumbnail and seek maths use it).
    pub proxy_fps: Option<f64>,
    /// Changes when the proxy is re-encoded (start of its xxh3): the media URL carries it
    /// so the webview's HTTP cache never serves an old proxy.
    pub proxy_rev: Option<String>,
    pub thumbs: Option<ThumbInfo>,
    /// `backed_up` (every card file verified), `partial`, `pending` (none yet) or `off`
    /// (backup not configured).
    pub backup: String,
    /// The original's local state: `present`, `evicted` or `missing`.
    pub original_state: Option<String>,
    /// Phase 4: whether anyone speaks (`None` until the clip is transcribed).
    pub has_speech: Option<bool>,
    /// Phase 6: people seen or heard (empty until then).
    pub people: Vec<PersonRef>,
    /// "Keep original on this computer" (never evicted, P9-T4).
    pub pinned: bool,
}

#[derive(sqlx::FromRow)]
pub(crate) struct LibRow {
    id: i64,
    original_name: String,
    start_utc: Option<i64>,
    tz_offset_min: Option<i64>,
    local_date: Option<String>,
    time_flag: Option<String>,
    duration_s: Option<f64>,
    fps: Option<f64>,
    slowmo_factor: Option<f64>,
    width: Option<i64>,
    height: Option<i64>,
    color_profile: String,
    color_profile_source: String,
    pinned: bool,
}

/// Every clip, deleted ones too (Recently deleted reads through this).
pub(crate) const LIB_SELECT_ANY: &str =
    "SELECT c.id, c.original_name, c.start_utc, c.tz_offset_min, c.local_date,
        c.time_flag, c.duration_s, c.fps, c.slowmo_factor, c.width, c.height, c.color_profile,
        c.color_profile_source, c.pinned != 0 AS pinned
     FROM clips c WHERE c.source_profile != 'demo'";

/// Clips in the library (not deleted, D78).
const LIB_SELECT: &str = "SELECT c.id, c.original_name, c.start_utc, c.tz_offset_min, c.local_date,
        c.time_flag, c.duration_s, c.fps, c.slowmo_factor, c.width, c.height, c.color_profile,
        c.color_profile_source, c.pinned != 0 AS pinned
     FROM clips c WHERE c.source_profile != 'demo' AND c.deleted_at IS NULL";

#[derive(sqlx::FromRow)]
struct ThumbDb {
    clip_id: i64,
    tile_w: i64,
    tile_h: i64,
    cols: i64,
    count: i64,
    poster_index: i64,
    fps: f64,
    frames_json: String,
    look: String,
    lut_hash: Option<String>,
    produced_at: Option<i64>,
}

/// Up to this many clips, [`decorate`] reads only their side rows (else every row once).
const SCOPED_DECORATE_MAX: usize = 2000;

pub(crate) async fn decorate(
    db: &Db,
    remote: &str,
    rows: Vec<LibRow>,
) -> anyhow::Result<Vec<LibraryClip>> {
    let pool = db.pool();
    // Side tables in one query each: a 10k-clip library is a handful of queries. A day or
    // a single clip only reads its own rows (P10-T4: on a year of footage the day view
    // and clip detail spent ~0.3 s reading every clip's side rows).
    let only = |col: &str| -> String {
        if rows.len() > SCOPED_DECORATE_MAX {
            return String::new();
        }
        let ids: Vec<String> = rows.iter().map(|r| r.id.to_string()).collect();
        format!(
            " AND {col} IN ({})",
            if ids.is_empty() {
                "NULL".into()
            } else {
                ids.join(",")
            }
        )
    };
    type ProxyCols = (i64, i64, i64, f64, Option<String>);
    let proxies: HashMap<i64, (i64, i64, f64, Option<String>)> = sqlx::query_as::<_, ProxyCols>(
        &format!(
            "SELECT p.clip_id, p.width, p.height, p.fps, substr(f.xxh3, 1, 12) FROM proxies p
             JOIN clip_files f ON f.clip_id = p.clip_id AND f.role = 'proxy' AND f.local_state = 'present'
             WHERE 1{}",
            only("p.clip_id")
        ),
    )
    .fetch_all(pool)
    .await?
    .into_iter()
    .map(|(c, w, h, f, rev)| (c, (w, h, f, rev)))
    .collect();
    let lrfs: HashSet<i64> = sqlx::query_scalar(&format!(
        "SELECT clip_id FROM clip_files
             WHERE role = 'lrf' AND local_state = 'present' AND clip_id IS NOT NULL{}",
        only("clip_id")
    ))
    .fetch_all(pool)
    .await?
    .into_iter()
    .collect();
    let thumbs: HashMap<i64, ThumbInfo> = sqlx::query_as::<_, ThumbDb>(&format!(
        "SELECT t.clip_id, t.tile_w, t.tile_h, t.cols, t.count, t.poster_index, t.fps,
                    t.frames_json, t.look, t.lut_hash, s.produced_at
             FROM thumbs t JOIN stage_outputs s ON s.clip_id = t.clip_id AND s.stage = 'thumbs'
             WHERE 1{}",
        only("t.clip_id")
    ))
    .fetch_all(pool)
    .await?
    .into_iter()
    .map(|t| {
        let hash = t.lut_hash.as_deref().unwrap_or("none");
        let rev = format!(
            "{}-{}",
            t.produced_at.unwrap_or(0),
            &hash[..hash.len().min(8)]
        );
        (
            t.clip_id,
            ThumbInfo {
                tile_w: t.tile_w,
                tile_h: t.tile_h,
                cols: t.cols,
                count: t.count,
                poster_index: t.poster_index,
                fps: t.fps,
                frames: serde_json::from_str(&t.frames_json).unwrap_or_default(),
                look: t.look,
                rev,
            },
        )
    })
    .collect();
    let backup: HashMap<i64, (i64, i64)> = sqlx::query_as::<_, (i64, i64, i64)>(&format!(
        "SELECT f.clip_id, count(*),
                sum(EXISTS (SELECT 1 FROM backups b WHERE b.file_id = f.id AND b.remote = ?1
                                                       AND b.verified_at IS NOT NULL))
         FROM clip_files f WHERE f.clip_id IS NOT NULL AND f.role IN {}{}
         GROUP BY f.clip_id",
        dailies_backup::verify::CARD_ROLES_SQL,
        only("f.clip_id")
    ))
    .bind(remote)
    .fetch_all(pool)
    .await?
    .into_iter()
    .map(|(c, n, v)| (c, (n, v)))
    .collect();
    let originals: HashMap<i64, String> = sqlx::query_as::<_, (i64, String)>(
        &format!(
            "SELECT clip_id, local_state FROM clip_files WHERE role = 'original' AND clip_id IS NOT NULL{}",
            only("clip_id")
        ),
    )
    .fetch_all(pool)
    .await?
    .into_iter()
    .collect();
    let mut people: HashMap<i64, Vec<PersonRef>> = HashMap::new();
    let rows_people: Vec<(i64, i64, Option<String>)> = sqlx::query_as(&format!(
        "SELECT DISTINCT x.clip_id, p.id, p.name FROM (
                 SELECT clip_id, person_id FROM face_tracks WHERE person_id IS NOT NULL{0}
                 UNION SELECT clip_id, person_id FROM speaker_tracks WHERE person_id IS NOT NULL{0}
             ) x JOIN people p ON p.id = x.person_id",
        only("clip_id")
    ))
    .fetch_all(pool)
    .await?;
    for (c, id, name) in rows_people {
        people.entry(c).or_default().push(PersonRef { id, name });
    }
    let speech: HashSet<i64> = sqlx::query_scalar(&format!(
        "SELECT DISTINCT clip_id FROM transcript_lines WHERE 1{}",
        only("clip_id")
    ))
    .fetch_all(pool)
    .await?
    .into_iter()
    .collect();
    let transcribed: HashSet<i64> = sqlx::query_scalar(&format!(
        "SELECT clip_id FROM stage_outputs WHERE stage = 'transcribe'{}",
        only("clip_id")
    ))
    .fetch_all(pool)
    .await?
    .into_iter()
    .collect();
    Ok(rows
        .into_iter()
        .map(|r| {
            let id = r.id;
            let proxy = proxies.get(&id);
            let playable = match (proxy, lrfs.contains(&id)) {
                (Some(_), _) => "proxy",
                (None, true) => "lrf",
                _ => "none",
            };
            let backup = if remote.is_empty() {
                "off"
            } else {
                match backup.get(&id) {
                    Some((n, v)) if v >= n && *n > 0 => "backed_up",
                    Some((_, v)) if *v > 0 => "partial",
                    _ => "pending",
                }
            };
            let has_speech = if speech.contains(&id) {
                Some(true)
            } else if transcribed.contains(&id) {
                Some(false)
            } else {
                None
            };
            LibraryClip {
                id,
                original_name: r.original_name,
                start_utc: r.start_utc,
                tz_offset_min: r.tz_offset_min,
                local_date: r.local_date,
                time_flag: r.time_flag,
                duration_s: r.duration_s,
                fps: r.fps,
                slowmo_factor: r.slowmo_factor,
                width: r.width,
                height: r.height,
                color_profile: r.color_profile,
                color_profile_source: r.color_profile_source,
                playable: playable.into(),
                proxy_w: proxy.map(|p| p.0),
                proxy_h: proxy.map(|p| p.1),
                proxy_fps: proxy.map(|p| p.2),
                proxy_rev: proxy.and_then(|p| p.3.clone()),
                thumbs: thumbs.get(&id).cloned(),
                backup: backup.into(),
                original_state: originals.get(&id).cloned(),
                has_speech,
                people: people.remove(&id).unwrap_or_default(),
                pinned: r.pinned,
            }
        })
        .collect())
}

/// Every clip, newest first, with what the grid shows and filters on. `remote` is the
/// configured backup remote (empty = backup off).
pub async fn library(db: &Db, remote: &str) -> anyhow::Result<Vec<LibraryClip>> {
    let rows: Vec<LibRow> = sqlx::query_as(&format!(
        "{LIB_SELECT} ORDER BY c.start_utc DESC, c.id DESC"
    ))
    .fetch_all(db.pool())
    .await?;
    decorate(db, remote, rows).await
}

/// Clips by id in the grid's shape (deleted ones left out), newest first.
pub async fn library_clips_by_id(
    db: &Db,
    remote: &str,
    ids: &[i64],
) -> anyhow::Result<Vec<LibraryClip>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let list = ids
        .iter()
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join(",");
    let rows: Vec<LibRow> = sqlx::query_as(&format!(
        "{LIB_SELECT} AND c.id IN ({list}) ORDER BY c.start_utc DESC, c.id DESC"
    ))
    .fetch_all(db.pool())
    .await?;
    decorate(db, remote, rows).await
}

/// One clip in the grid's shape (refresh after a change such as a colour override).
pub async fn library_clip(db: &Db, remote: &str, id: i64) -> anyhow::Result<Option<LibraryClip>> {
    let rows: Vec<LibRow> = sqlx::query_as(&format!("{LIB_SELECT} AND c.id = ?1"))
        .bind(id)
        .fetch_all(db.pool())
        .await?;
    Ok(decorate(db, remote, rows).await?.into_iter().next())
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct EventRow {
    pub id: i64,
    pub title: Option<String>,
    pub summary: Option<String>,
    pub t_start_utc: i64,
    pub t_end_utc: i64,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct LineRow {
    pub clip_id: i64,
    pub t0: f64,
    pub t1: f64,
    pub text: String,
    pub speaker: Option<String>,
    /// `speaker_tracks.id`, to colour lines by speaker.
    pub speaker_id: Option<i64>,
    /// Mic channel (two-mic clips: 0 = left, 1 = right).
    pub channel: Option<i64>,
    pub low_conf: bool,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct SegmentRow {
    pub clip_id: i64,
    pub t0: f64,
    pub t1: f64,
    pub kind: String,
    pub caption: Option<String>,
    /// JSON array of tags (P5-T3).
    pub tags_json: Option<String>,
    /// The VLM marked the scene as highlight-worthy.
    pub notable: bool,
}

/// A day highlight (P5-T5): a notable scene.
#[derive(Debug, Clone, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HighlightRow {
    /// `days.highlights_json` is written snake_case by the `day` stage.
    #[serde(alias = "clip_id")]
    pub clip_id: i64,
    pub t0: f64,
    pub t1: f64,
    pub caption: Option<String>,
}

/// Everything the day timeline (P3-T5) draws for one local date.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DayView {
    pub date: String,
    pub summary: Option<String>,
    pub clips: Vec<LibraryClip>,
    pub events: Vec<EventRow>,
    pub highlights: Vec<HighlightRow>,
    pub lines: Vec<LineRow>,
    pub segments: Vec<SegmentRow>,
}

const LINE_SELECT: &str = "SELECT l.clip_id, l.t0, l.t1, l.text,
        coalesce(p.name, s.local_label) AS speaker, l.speaker_track_id AS speaker_id,
        l.channel, l.low_conf
     FROM transcript_lines l
     LEFT JOIN speaker_tracks s ON s.id = l.speaker_track_id
     LEFT JOIN people p ON p.id = s.person_id";

pub async fn day(db: &Db, remote: &str, date: &str) -> anyhow::Result<DayView> {
    let rows: Vec<LibRow> = sqlx::query_as(&format!(
        "{LIB_SELECT} AND c.local_date = ?1 ORDER BY c.start_utc, c.id"
    ))
    .bind(date)
    .fetch_all(db.pool())
    .await?;
    let clips = decorate(db, remote, rows).await?;
    let day: Option<(Option<String>, Option<String>)> =
        sqlx::query_as("SELECT summary, highlights_json FROM days WHERE date = ?1")
            .bind(date)
            .fetch_optional(db.pool())
            .await?;
    let (summary, highlights) = day.unwrap_or_default();
    let live: HashSet<i64> = clips.iter().map(|c| c.id).collect();
    let highlights: Vec<HighlightRow> = highlights
        .and_then(|j| serde_json::from_str::<Vec<HighlightRow>>(&j).ok())
        .unwrap_or_default()
        .into_iter()
        .filter(|h| live.contains(&h.clip_id))
        .collect();
    let events: Vec<EventRow> = sqlx::query_as(
        "SELECT DISTINCT e.id, e.title, e.summary, e.t_start_utc, e.t_end_utc
         FROM events e JOIN event_clips ec ON ec.event_id = e.id JOIN clips c ON c.id = ec.clip_id
         WHERE c.local_date = ?1 AND c.deleted_at IS NULL ORDER BY e.t_start_utc",
    )
    .bind(date)
    .fetch_all(db.pool())
    .await?;
    let lines: Vec<LineRow> = sqlx::query_as(&format!(
        "{LINE_SELECT} JOIN clips c ON c.id = l.clip_id WHERE c.local_date = ?1
           AND c.deleted_at IS NULL ORDER BY l.clip_id, l.t0"
    ))
    .bind(date)
    .fetch_all(db.pool())
    .await?;
    let segments: Vec<SegmentRow> = sqlx::query_as(
        "SELECT g.clip_id, g.t0, g.t1, g.kind, g.caption, g.tags_json, coalesce(g.notable, 0) = 1 AS notable FROM segments g
         JOIN clips c ON c.id = g.clip_id WHERE c.local_date = ?1 AND c.deleted_at IS NULL
         ORDER BY g.clip_id, g.t0",
    )
    .bind(date)
    .fetch_all(db.pool())
    .await?;
    Ok(DayView {
        date: date.to_owned(),
        summary,
        clips,
        events,
        highlights,
        lines,
        segments,
    })
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct FileRow {
    pub id: i64,
    pub role: String,
    pub name: Option<String>,
    pub path: String,
    pub size: i64,
    pub local_state: String,
    pub verified: bool,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct ProxyRow {
    pub codec: String,
    pub width: i64,
    pub height: i64,
    pub fps: f64,
    pub frames: Option<i64>,
    pub has_audio: bool,
    pub tonemapped: bool,
    pub encoder: String,
    pub encode_s: Option<f64>,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct ClipExtra {
    pub lens: Option<String>,
    pub audio_setup: String,
    pub serial: Option<String>,
    pub codec: Option<String>,
    pub bit_depth: Option<i64>,
    /// "Keep original on this computer": never evicted (P9-T4).
    pub pinned: bool,
}

/// What the `audio` stage kept (P4-T1).
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct AudioRow {
    pub source: String,
    pub setup: String,
    pub channels: i64,
    pub kept: String,
    pub duration_s: Option<f64>,
    pub time_scale: f64,
}

/// The transcription summary (P4-T2).
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct TranscriptRow {
    pub language: Option<String>,
    pub speech_s: f64,
    pub lines: i64,
    pub words: i64,
    pub dropped: i64,
    pub model: String,
}

/// A speaker track of the clip (P4-T3).
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct SpeakerRow {
    pub id: i64,
    pub label: String,
    pub person: Option<String>,
    pub person_id: Option<i64>,
    pub voice_cluster_id: Option<i64>,
    pub channel: Option<i64>,
    pub speech_s: Option<f64>,
    pub turns: i64,
    pub lines: i64,
}

/// The detail panel (P3-T6): the clip, its files with backup state, the raw metadata dump,
/// scenes, transcript, speakers and audio (P4), people.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClipDetail {
    pub clip: ClipRow,
    pub grid: Option<LibraryClip>,
    pub extra: ClipExtra,
    pub proxy: Option<ProxyRow>,
    pub files: Vec<FileRow>,
    pub raw: Option<serde_json::Value>,
    pub segments: Vec<SegmentRow>,
    pub lines: Vec<LineRow>,
    pub people: Vec<PersonRef>,
    pub audio: Option<AudioRow>,
    pub transcript: Option<TranscriptRow>,
    pub speakers: Vec<SpeakerRow>,
    /// Phase 6: who is seen or heard, with time ranges, and the clip's unnamed faces
    /// (snake_case, as the People API returns it).
    pub cast: Vec<dailies_ai::faces::people::ClipPerson>,
}

pub async fn clip_detail(db: &Db, remote: &str, id: i64) -> anyhow::Result<Option<ClipDetail>> {
    let clip: Option<ClipRow> = sqlx::query_as(
        "SELECT c.id, c.original_name, c.card_id, c.camera_model, c.start_utc, c.tz_offset_min,
                c.local_date, c.time_source, c.time_flag, c.duration_s, c.fps, c.capture_fps,
                c.slowmo_factor, c.width, c.height, c.color_profile, c.color_profile_source,
                c.color_profile_raw, c.iso, c.shutter, c.wb,
                (SELECT count(*) FROM clip_files f WHERE f.clip_id = c.id) AS files,
                (SELECT coalesce(sum(size), 0) FROM clip_files f WHERE f.clip_id = c.id) AS bytes
         FROM clips c WHERE c.id = ?1",
    )
    .bind(id)
    .fetch_optional(db.pool())
    .await?;
    let Some(clip) = clip else { return Ok(None) };
    let extra: ClipExtra = sqlx::query_as(
        "SELECT lens, audio_setup, serial, codec, bit_depth, pinned != 0 AS pinned FROM clips WHERE id = ?1",
    )
    .bind(id)
    .fetch_one(db.pool())
    .await?;
    let proxy: Option<ProxyRow> = sqlx::query_as(
        "SELECT codec, width, height, fps, frames, has_audio, tonemapped, encoder, encode_s
         FROM proxies WHERE clip_id = ?1",
    )
    .bind(id)
    .fetch_optional(db.pool())
    .await?;
    let files: Vec<FileRow> = sqlx::query_as(
        "SELECT f.id, f.role, f.name, f.path, f.size, f.local_state,
                EXISTS (SELECT 1 FROM backups b WHERE b.file_id = f.id AND b.remote = ?2
                        AND b.verified_at IS NOT NULL) AS verified
         FROM clip_files f WHERE f.clip_id = ?1 ORDER BY f.role, f.path",
    )
    .bind(id)
    .bind(remote)
    .fetch_all(db.pool())
    .await?;
    let raw: Option<String> =
        sqlx::query_scalar("SELECT json FROM clip_raw_metadata WHERE clip_id = ?1")
            .bind(id)
            .fetch_optional(db.pool())
            .await?;
    let segments: Vec<SegmentRow> = sqlx::query_as(
        "SELECT clip_id, t0, t1, kind, caption, tags_json, coalesce(notable, 0) = 1 AS notable
         FROM segments WHERE clip_id = ?1 ORDER BY t0",
    )
    .bind(id)
    .fetch_all(db.pool())
    .await?;
    let lines: Vec<LineRow> =
        sqlx::query_as(&format!("{LINE_SELECT} WHERE l.clip_id = ?1 ORDER BY l.t0"))
            .bind(id)
            .fetch_all(db.pool())
            .await?;
    let grid = library_clip(db, remote, id).await?;
    let people = grid.as_ref().map(|g| g.people.clone()).unwrap_or_default();
    let audio: Option<AudioRow> = sqlx::query_as(
        "SELECT source, setup, channels, kept, duration_s, time_scale FROM audio_tracks WHERE clip_id = ?1",
    )
    .bind(id)
    .fetch_optional(db.pool())
    .await?;
    let transcript: Option<TranscriptRow> = sqlx::query_as(
        "SELECT language, speech_s, lines, words, dropped, model FROM transcripts WHERE clip_id = ?1",
    )
    .bind(id)
    .fetch_optional(db.pool())
    .await?;
    let speakers: Vec<SpeakerRow> = sqlx::query_as(
        "SELECT s.id, s.local_label AS label, p.name AS person, s.person_id, s.voice_cluster_id, s.channel, s.speech_s,
            (SELECT count(*) FROM speaker_turns t WHERE t.speaker_track_id = s.id) AS turns,
            (SELECT count(*) FROM transcript_lines l WHERE l.speaker_track_id = s.id) AS lines
         FROM speaker_tracks s LEFT JOIN people p ON p.id = s.person_id
         WHERE s.clip_id = ?1 ORDER BY s.id",
    )
    .bind(id)
    .fetch_all(db.pool())
    .await?;
    let cast = dailies_ai::faces::people::clip_people(db, id).await?;
    Ok(Some(ClipDetail {
        clip,
        grid,
        extra,
        proxy,
        files,
        raw: raw.and_then(|r| serde_json::from_str(&r).ok()),
        segments,
        lines,
        people,
        audio,
        transcript,
        speakers,
        cast,
    }))
}

/// Library-relative path and local state of a clip's original.
pub async fn original_path(db: &Db, id: i64) -> anyhow::Result<Option<(String, String)>> {
    Ok(sqlx::query_as(
        "SELECT path, local_state FROM clip_files WHERE clip_id = ?1 AND role = 'original' LIMIT 1",
    )
    .bind(id)
    .fetch_optional(db.pool())
    .await?)
}

/// LUTs and looks for the viewer (P3-T3): every valid `.cube` in `luts/` and, per profile
/// and look, which file (by name, served at `/media/luts/<name>`) it resolves to.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LooksView {
    pub luts: Vec<dailies_media::lut::LutFile>,
    /// `profile -> look -> LUT file name` (`null` = no LUT for that look).
    pub resolved: HashMap<String, HashMap<String, Option<String>>>,
    pub selected: HashMap<String, String>,
    pub viewer_rec709: bool,
}

pub fn looks_view(
    library: &dailies_core::Library,
    looks: &dailies_core::config::LooksConfig,
) -> LooksView {
    let luts = dailies_media::lut::scan(&library.luts_dir());
    let mut resolved = HashMap::new();
    let mut selected = HashMap::new();
    for profile in ["dlog", "dlog2"] {
        let mut m = HashMap::new();
        for look in ["standard", "vivid"] {
            m.insert(
                look.to_owned(),
                dailies_media::lut::resolve(&luts, looks, profile, look).map(|f| f.name.clone()),
            );
        }
        resolved.insert(profile.to_owned(), m);
        selected.insert(
            profile.to_owned(),
            looks.look_for(profile).unwrap_or("standard").to_owned(),
        );
    }
    LooksView {
        luts,
        resolved,
        selected,
        viewer_rec709: looks.viewer_rec709,
    }
}
