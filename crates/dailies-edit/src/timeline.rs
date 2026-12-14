//! A sequence as an editable timeline: every item resolved to its clip's original file,
//! exact frame rate, source timecode and colour profile, with source/record frame ranges.
//! The interchange writers ([`crate::fcpxml`], [`crate::otio`], [`crate::edl`]), the quick
//! render and the Resolve bridge all start from a [`Timeline`].
//!
//! Times: an item's `t0`/`t1` are seconds on the clip's video timeline (slow motion
//! included: a 4x clip's file plays at 29.97 and `t` is on that timeline). Source frames
//! are counted from the start of the file at the file's own rate; the media start is the
//! file's timecode (`tmcd`, converted to the video rate), or 0 without one. The record
//! side runs at the sequence rate from 01:00:00:00.

use std::collections::BTreeMap;
use std::path::PathBuf;

use dailies_core::{Db, Library};
use serde::Serialize;
use serde_json::Value;
use sqlx::Row;

use crate::rate::{Rate, TcFormat};

/// One clip used by the timeline.
#[derive(Debug, Clone, Serialize)]
pub struct EditClip {
    pub clip_id: i64,
    /// The original's file name (`DJI_20261125075231_0002_D.MP4`).
    pub name: String,
    /// Absolute path of the original.
    pub path: PathBuf,
    /// `present` / `evicted` / `missing` (`clip_files.local_state`).
    pub local_state: String,
    pub file_size: i64,
    /// Video stream rate (what the NLE plays the file at; slow motion is already conformed).
    pub rate: Rate,
    /// Capture rate for slow motion (`239.76`), for notes only.
    pub capture_fps: Option<f64>,
    pub slowmo_factor: Option<f64>,
    /// The file's own timecode as written by the camera, with its rate and format.
    pub timecode: Option<String>,
    pub tc_rate: Rate,
    pub tc_drop: bool,
    /// Media start in video frames (the timecode converted to `rate`).
    pub start_frame: i64,
    /// Length in video frames.
    pub frames: i64,
    pub width: i64,
    pub height: i64,
    pub has_audio: bool,
    pub audio_channels: i64,
    pub audio_rate: i64,
    /// `dlog` / `dlog2` / `hlg` / `rec709` / `unknown` (D19).
    pub profile: String,
    pub camera: Option<String>,
    pub local_date: Option<String>,
    /// Unix ms of the first frame.
    pub start_utc: Option<i64>,
    pub tz_offset_min: Option<i64>,
}

impl EditClip {
    /// Shown name: `DJI_20261125075231_0002_D`.
    pub fn stem(&self) -> &str {
        self.name.rsplit_once('.').map_or(&self.name, |(s, _)| s)
    }
    /// The file's timecode format at the video rate (drop frame if the camera wrote it so).
    pub fn tc_format(&self) -> TcFormat {
        TcFormat::for_rate(self.rate, self.tc_drop)
    }
    /// `file:///C:/…` URL of the original.
    pub fn url(&self) -> String {
        file_url(&self.path)
    }
    /// Human colour label (D19).
    pub fn profile_label(&self) -> &'static str {
        match self.profile.as_str() {
            "dlog" => "D-Log",
            "dlog2" => "D-Log2",
            "hlg" => "HLG",
            "rec709" => "Rec.709",
            _ => "Unknown",
        }
    }
    pub fn is_log(&self) -> bool {
        matches!(self.profile.as_str(), "dlog" | "dlog2")
    }
}

/// A caption or transcript line inside an item, as a marker.
#[derive(Debug, Clone, Serialize)]
pub struct Marker {
    /// Frames from the item's record start (sequence rate).
    pub at: i64,
    /// Length in sequence frames (at least 1).
    pub len: i64,
    /// `caption` (scene caption, `notable` scenes flagged) or `speech` (transcript line).
    pub kind: &'static str,
    pub text: String,
    pub notable: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct EditItem {
    pub item_id: i64,
    /// Index into [`Timeline::clips`].
    pub clip: usize,
    pub t0: f64,
    pub t1: f64,
    /// Source range in the clip's frames from the file start, `[src_in, src_out)`.
    pub src_in: i64,
    pub src_out: i64,
    /// Record range in sequence frames from the sequence start, `[rec_in, rec_out)`.
    pub rec_in: i64,
    pub rec_out: i64,
    pub note: Option<String>,
    pub markers: Vec<Marker>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Timeline {
    pub sequence_id: i64,
    pub title: String,
    pub rate: Rate,
    /// Record timecode format (drop frame at 29.97/59.94 when the clips use it).
    pub drop: bool,
    /// Record start, frames (01:00:00:00 at the sequence rate).
    pub start_frame: i64,
    pub width: i64,
    pub height: i64,
    pub clips: Vec<EditClip>,
    pub items: Vec<EditItem>,
}

impl Timeline {
    pub fn tc_format(&self) -> TcFormat {
        TcFormat::for_rate(self.rate, self.drop)
    }
    /// Total length in sequence frames.
    pub fn frames(&self) -> i64 {
        self.items.last().map_or(0, |i| i.rec_out)
    }
    pub fn duration_s(&self) -> f64 {
        self.rate.secs(self.frames())
    }
    pub fn clip(&self, item: &EditItem) -> &EditClip {
        &self.clips[item.clip]
    }
    /// Clips whose original is not on this computer (evicted to the backup).
    pub fn evicted_clips(&self) -> Vec<i64> {
        self.clips
            .iter()
            .filter(|c| c.local_state != "present")
            .map(|c| c.clip_id)
            .collect()
    }
}

/// Options for building a timeline.
#[derive(Debug, Clone, Default)]
pub struct TimelineOptions {
    /// Force a sequence rate (else the rate covering most of the running time).
    pub rate: Option<Rate>,
    /// Force drop / non-drop record timecode (else follow the clips' own timecode).
    pub drop_frame: Option<bool>,
    /// Markers from scene captions.
    pub caption_markers: bool,
    /// Markers from transcript lines.
    pub speech_markers: bool,
}

impl TimelineOptions {
    pub fn with_markers() -> Self {
        Self {
            caption_markers: true,
            speech_markers: true,
            ..Default::default()
        }
    }
}

/// `file:///C:/Users/…/A%20B.MP4`.
pub fn file_url(p: &std::path::Path) -> String {
    let s = p.to_string_lossy().replace('\\', "/");
    let s = s.strip_prefix("//?/").unwrap_or(&s);
    let mut out = String::from(if s.starts_with('/') {
        "file://"
    } else {
        "file:///"
    });
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' | b':' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn streams(ff: &Value) -> impl Iterator<Item = &Value> {
    ff.get("streams")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
}

/// What the stored ffprobe dump says about the file: video rate, timecode (+ its track's
/// rate), audio layout.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ProbeFacts {
    pub rate: Option<Rate>,
    pub timecode: Option<String>,
    pub tc_rate: Option<Rate>,
    pub frames: Option<i64>,
    pub audio_channels: Option<i64>,
    pub audio_rate: Option<i64>,
}

pub fn probe_facts(ff: &Value) -> ProbeFacts {
    let mut f = ProbeFacts::default();
    let video = streams(ff).find(|s| {
        s.get("codec_type").and_then(Value::as_str) == Some("video")
            && s.get("disposition")
                .and_then(|d| d.get("attached_pic"))
                .and_then(Value::as_i64)
                != Some(1)
            && s.get("codec_name").and_then(Value::as_str) != Some("mjpeg")
    });
    if let Some(v) = video {
        f.rate = v
            .get("r_frame_rate")
            .and_then(Value::as_str)
            .and_then(Rate::parse);
        f.frames = v
            .get("nb_frames")
            .and_then(|n| n.as_str().and_then(|s| s.parse().ok()).or(n.as_i64()));
        f.timecode = v
            .get("tags")
            .and_then(|t| t.get("timecode"))
            .and_then(Value::as_str)
            .map(str::to_owned);
    }
    if let Some(t) =
        streams(ff).find(|s| s.get("codec_tag_string").and_then(Value::as_str) == Some("tmcd"))
    {
        f.tc_rate = t
            .get("avg_frame_rate")
            .and_then(Value::as_str)
            .and_then(Rate::parse);
        if f.timecode.is_none() {
            f.timecode = t
                .get("tags")
                .and_then(|t| t.get("timecode"))
                .and_then(Value::as_str)
                .map(str::to_owned);
        }
    }
    if f.timecode.is_none() {
        f.timecode = ff
            .get("format")
            .and_then(|x| x.get("tags"))
            .and_then(|t| t.get("timecode"))
            .and_then(Value::as_str)
            .map(str::to_owned);
    }
    if let Some(a) =
        streams(ff).find(|s| s.get("codec_type").and_then(Value::as_str) == Some("audio"))
    {
        f.audio_channels = a.get("channels").and_then(Value::as_i64);
        f.audio_rate = a
            .get("sample_rate")
            .and_then(|n| n.as_str().and_then(|s| s.parse().ok()).or(n.as_i64()));
    }
    f
}

/// Media start in video frames from a timecode string written at `tc_rate`.
pub fn start_frame(tc: Option<&str>, tc_rate: Rate, video: Rate) -> (i64, bool) {
    let Some(tc) = tc else { return (0, false) };
    let drop = tc.contains(';') || tc.contains(',');
    let f = TcFormat::for_rate(tc_rate, drop);
    match f.parse(tc) {
        Some(n) if tc_rate == video => (n, f.drop),
        Some(n) => (tc_rate.convert(n, video), f.drop),
        None => (0, false),
    }
}

async fn load_clip(db: &Db, library: &Library, id: i64) -> anyhow::Result<EditClip> {
    let r = sqlx::query(
        "SELECT c.original_name, c.fps, c.capture_fps, c.slowmo_factor, c.duration_s, c.width,
                c.height, c.color_profile, c.camera_model, c.local_date, c.start_utc,
                c.tz_offset_min, f.path, f.local_state, f.size, m.json AS raw
         FROM clips c
         LEFT JOIN clip_files f ON f.clip_id = c.id AND f.role = 'original'
         LEFT JOIN clip_raw_metadata m ON m.clip_id = c.id
         WHERE c.id = ?1",
    )
    .bind(id)
    .fetch_optional(db.pool())
    .await?
    .ok_or_else(|| anyhow::anyhow!("no clip {id}"))?;
    let rel: Option<String> = r.get("path");
    let rel = rel.ok_or_else(|| anyhow::anyhow!("clip {id} has no original file"))?;
    let raw: Option<String> = r.get("raw");
    let raw: Value = raw
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or(Value::Null);
    let facts = probe_facts(&raw["ffprobe"]);
    let fps: Option<f64> = r.get("fps");
    let rate = facts
        .rate
        .or_else(|| fps.and_then(Rate::from_f64))
        .unwrap_or(Rate::new(30000, 1001));
    let tc_rate = facts.tc_rate.unwrap_or(rate);
    let (start, drop) = start_frame(facts.timecode.as_deref(), tc_rate, rate);
    let duration: Option<f64> = r.get("duration_s");
    let frames = facts
        .frames
        .filter(|n| *n > 0)
        .unwrap_or_else(|| rate.frames_at(duration.unwrap_or(0.0)).max(1));
    let has_audio = facts.audio_channels.is_some();
    Ok(EditClip {
        clip_id: id,
        name: r.get("original_name"),
        path: library.join_relative(&rel)?,
        local_state: r.get("local_state"),
        file_size: r.get("size"),
        rate,
        capture_fps: r.get("capture_fps"),
        slowmo_factor: r.get("slowmo_factor"),
        timecode: facts.timecode,
        tc_rate,
        tc_drop: drop,
        start_frame: start,
        frames,
        width: r.get::<Option<i64>, _>("width").unwrap_or(1920),
        height: r.get::<Option<i64>, _>("height").unwrap_or(1080),
        has_audio,
        audio_channels: facts.audio_channels.unwrap_or(0),
        audio_rate: facts.audio_rate.unwrap_or(48000),
        profile: r.get("color_profile"),
        camera: r.get("camera_model"),
        local_date: r.get("local_date"),
        start_utc: r.get("start_utc"),
        tz_offset_min: r.get("tz_offset_min"),
    })
}

/// A range of one clip, outside any sequence (the phone's single-clip export, P12-T3).
/// `None` ends mean the clip's start / end.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, serde::Deserialize)]
pub struct ClipRange {
    pub clip_id: i64,
    #[serde(default)]
    pub t0: Option<f64>,
    #[serde(default)]
    pub t1: Option<f64>,
}

/// One item before it is resolved against its clip.
struct ItemSpec {
    item_id: i64,
    clip_id: i64,
    t0: f64,
    /// `None` = to the end of the clip.
    t1: Option<f64>,
    note: Option<String>,
}

/// Build the timeline of sequence `id`.
pub async fn load(
    db: &Db,
    library: &Library,
    id: i64,
    opts: &TimelineOptions,
) -> anyhow::Result<Timeline> {
    let (info, items) = dailies_core::sequences::sequence(db, id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("no sequence {id}"))?;
    anyhow::ensure!(!items.is_empty(), "sequence {id} is empty; add clips first");
    let items = items
        .into_iter()
        .map(|it| ItemSpec {
            item_id: it.item_id,
            clip_id: it.clip_id,
            t0: it.t0,
            t1: Some(it.t1),
            note: it.note,
        })
        .collect();
    build(db, library, id, info.title, items, opts).await
}

/// A timeline of clip ranges that belong to no sequence (`sequence_id` 0, item ids
/// 1, 2, …). Deleted clips are refused.
pub async fn load_ranges(
    db: &Db,
    library: &Library,
    title: &str,
    ranges: &[ClipRange],
    opts: &TimelineOptions,
) -> anyhow::Result<Timeline> {
    anyhow::ensure!(!ranges.is_empty(), "no clips to render");
    let mut items = Vec::new();
    for (i, r) in ranges.iter().enumerate() {
        let live: Option<i64> =
            sqlx::query_scalar("SELECT id FROM clips WHERE id = ?1 AND deleted_at IS NULL")
                .bind(r.clip_id)
                .fetch_optional(db.pool())
                .await?;
        anyhow::ensure!(live.is_some(), "no clip {}", r.clip_id);
        let t0 = r.t0.unwrap_or(0.0).max(0.0);
        if let Some(t1) = r.t1 {
            anyhow::ensure!(t1 > t0, "clip {}: t1 must be after t0", r.clip_id);
        }
        items.push(ItemSpec {
            item_id: i as i64 + 1,
            clip_id: r.clip_id,
            t0,
            t1: r.t1,
            note: None,
        });
    }
    build(db, library, 0, title.to_owned(), items, opts).await
}

async fn build(
    db: &Db,
    library: &Library,
    id: i64,
    title: String,
    items: Vec<ItemSpec>,
    opts: &TimelineOptions,
) -> anyhow::Result<Timeline> {
    let mut clips: Vec<EditClip> = Vec::new();
    let mut index: BTreeMap<i64, usize> = BTreeMap::new();
    for it in &items {
        if let std::collections::btree_map::Entry::Vacant(e) = index.entry(it.clip_id) {
            e.insert(clips.len());
            clips.push(load_clip(db, library, it.clip_id).await?);
        }
    }
    // Open ends run to the end of the clip.
    let items: Vec<ItemSpec> = items
        .into_iter()
        .map(|mut it| {
            let c = &clips[index[&it.clip_id]];
            let end = c.rate.secs(c.frames);
            it.t1 = Some(it.t1.unwrap_or(end).min(end));
            it
        })
        .collect();
    let t1 = |it: &ItemSpec| it.t1.unwrap_or(it.t0);
    // Sequence rate: the one covering most of the running time (first wins a tie).
    let rate = opts.rate.unwrap_or_else(|| {
        let mut by: Vec<(Rate, f64)> = Vec::new();
        for it in &items {
            let r = clips[index[&it.clip_id]].rate;
            match by.iter_mut().find(|(x, _)| *x == r) {
                Some((_, d)) => *d += t1(it) - it.t0,
                None => by.push((r, t1(it) - it.t0)),
            }
        }
        by.iter()
            .fold(None::<(Rate, f64)>, |best, &(r, d)| match best {
                Some((_, bd)) if bd >= d => best,
                _ => Some((r, d)),
            })
            .map(|(r, _)| r)
            .unwrap_or(Rate::new(30000, 1001))
    });
    let drop = opts
        .drop_frame
        .unwrap_or_else(|| clips.iter().filter(|c| c.rate == rate).any(|c| c.tc_drop))
        && rate.drop_frame_capable();
    let fmt = TcFormat::for_rate(rate, drop);
    let start_frame = fmt.parse("01:00:00:00").unwrap_or(0);
    // Frame size: the largest landscape clip, else the first.
    let (width, height) = clips
        .iter()
        .filter(|c| c.width >= c.height)
        .map(|c| (c.width, c.height))
        .max()
        .unwrap_or((clips[0].width, clips[0].height));

    let mut out = Vec::new();
    let mut rec = 0i64;
    for it in &items {
        let ci = index[&it.clip_id];
        let c = &clips[ci];
        let src_in = c.rate.frames_at(it.t0).clamp(0, c.frames - 1);
        let src_out = c
            .rate
            .frames_at(t1(it))
            .clamp(src_in + 1, c.frames.max(src_in + 1));
        let len = if c.rate == rate {
            src_out - src_in
        } else {
            rate.frames_at(c.rate.secs(src_out - src_in)).max(1)
        };
        let mut markers = Vec::new();
        if opts.caption_markers || opts.speech_markers {
            markers = load_markers(
                db,
                it.clip_id,
                c.rate.secs(src_in),
                c.rate.secs(src_out),
                rate,
                opts,
            )
            .await?;
            markers.retain(|m| m.at < len);
            for m in &mut markers {
                m.len = m.len.min(len - m.at).max(1);
            }
        }
        out.push(EditItem {
            item_id: it.item_id,
            clip: ci,
            t0: it.t0,
            t1: t1(it),
            src_in,
            src_out,
            rec_in: rec,
            rec_out: rec + len,
            note: it.note.clone(),
            markers,
        });
        rec += len;
    }
    Ok(Timeline {
        sequence_id: id,
        title,
        rate,
        drop,
        start_frame,
        width,
        height,
        clips,
        items: out,
    })
}

async fn load_markers(
    db: &Db,
    clip: i64,
    a: f64,
    b: f64,
    rate: Rate,
    opts: &TimelineOptions,
) -> anyhow::Result<Vec<Marker>> {
    let mut out = Vec::new();
    let at = |t: f64| rate.frames_at((t - a).max(0.0));
    if opts.caption_markers {
        let rows = sqlx::query(
            "SELECT t0, t1, caption, notable FROM segments
             WHERE clip_id = ?1 AND caption IS NOT NULL AND t1 > ?2 AND t0 < ?3 ORDER BY t0",
        )
        .bind(clip)
        .bind(a)
        .bind(b)
        .fetch_all(db.pool())
        .await?;
        for r in rows {
            let (t0, t1): (f64, f64) = (r.get("t0"), r.get("t1"));
            out.push(Marker {
                at: at(t0),
                len: (rate.frames_at(t1.min(b)) - rate.frames_at(t0.max(a))).max(1),
                kind: "caption",
                text: r.get("caption"),
                notable: r.get::<Option<i64>, _>("notable") == Some(1),
            });
        }
    }
    if opts.speech_markers {
        let rows = sqlx::query(
            "SELECT l.t0, l.t1, l.text, coalesce(p.name, s.local_label) AS who
             FROM transcript_lines l
             LEFT JOIN speaker_tracks s ON s.id = l.speaker_track_id
             LEFT JOIN people p ON p.id = s.person_id
             WHERE l.clip_id = ?1 AND l.t1 > ?2 AND l.t0 < ?3 ORDER BY l.t0",
        )
        .bind(clip)
        .bind(a)
        .bind(b)
        .fetch_all(db.pool())
        .await?;
        for r in rows {
            let (t0, t1): (f64, f64) = (r.get("t0"), r.get("t1"));
            let text: String = r.get("text");
            let who: Option<String> = r.get("who");
            out.push(Marker {
                at: at(t0),
                len: (rate.frames_at(t1.min(b)) - rate.frames_at(t0.max(a))).max(1),
                kind: "speech",
                text: match who {
                    Some(w) => format!("{w}: {text}"),
                    None => text,
                },
                notable: false,
            });
        }
    }
    out.sort_by_key(|m| m.at);
    Ok(out)
}

/// XML text escaping.
pub fn xml_escape(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' => o.push_str("&quot;"),
            '\'' => o.push_str("&apos;"),
            c if (c as u32) < 0x20 && !matches!(c, '\n' | '\t' | '\r') => {}
            c => o.push(c),
        }
    }
    o
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls() {
        assert_eq!(
            file_url(std::path::Path::new(r"C:\Users\me\Dailies Library\a#1.MP4")),
            "file:///C:/Users/me/Dailies%20Library/a%231.MP4"
        );
        assert_eq!(
            file_url(std::path::Path::new("/Volumes/x/b.mp4")),
            "file:///Volumes/x/b.mp4"
        );
    }

    #[test]
    fn start_frames_from_camera_timecode() {
        let r24 = Rate::new(24000, 1001);
        let r30 = Rate::new(30000, 1001);
        let r60 = Rate::new(60000, 1001);
        assert_eq!(
            start_frame(Some("14:32:04:08"), r24, r24),
            ((14 * 3600 + 32 * 60 + 4) * 24 + 8, false)
        );
        let (n, drop) = start_frame(Some("15:12:00;27"), r30, r30);
        assert!(drop);
        assert_eq!(TcFormat::for_rate(r30, true).format(n), "15:12:00;27");
        // Slow motion: 59.94 DF timecode on a 29.97 file.
        let (n, drop) = start_frame(Some("15:10:02;48"), r60, r30);
        assert!(drop);
        assert_eq!(TcFormat::for_rate(r30, true).format(n), "15:10:02;24");
        assert_eq!(start_frame(None, r30, r30), (0, false));
    }
}
