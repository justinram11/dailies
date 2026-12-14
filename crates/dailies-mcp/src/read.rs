//! The read tools (P8-T2): compact JSON views over the library for agents.

use std::collections::BTreeMap;

use dailies_search::{DateRange, Filters, PersonFilter, SearchRequest, Sort};
use serde_json::{Value, json};
use sqlx::Row;
use sqlx::sqlite::SqliteRow;

use crate::fmt::{date, local_hms, local_iso, secs, secs1, timecode};
use crate::{ListClipsArgs, ListDaysArgs, McpContext, SearchArgs, TranscriptArgs};

/// What a tool tells the agent when it can't answer.
#[derive(Debug, thiserror::Error)]
pub enum ToolError {
    /// The id or date doesn't exist.
    #[error("{0}")]
    NotFound(String),
    /// Bad arguments.
    #[error("{0}")]
    Invalid(String),
    /// The data comes with a later version (people, events, day summaries).
    #[error("not available yet: {0}")]
    NotAvailable(String),
    #[error("internal error: {0:#}")]
    Internal(anyhow::Error),
}

impl From<sqlx::Error> for ToolError {
    fn from(e: sqlx::Error) -> Self {
        Self::Internal(e.into())
    }
}

impl From<anyhow::Error> for ToolError {
    fn from(e: anyhow::Error) -> Self {
        Self::Internal(e)
    }
}

type R = Result<Value, ToolError>;

const NOTE_PEOPLE: &str = "No one is named yet. Faces and voices are grouped across clips automatically; the user names a group once in the People page and the name then follows that person everywhere. Until then speakers are labelled per clip (\"Speaker 1\", ...) in get_clip and get_transcript.";

/// Named people's sources and time ranges in one clip: `[{person_id, name, source, ranges}]`
/// where `source` is `seen`, `heard` or `seen + heard` (P6-T3).
async fn clip_people(ctx: &McpContext, clip: i64) -> Result<Vec<Value>, ToolError> {
    let rows: Vec<(i64, Option<String>, String, f64, f64)> = sqlx::query_as(
        "SELECT x.person_id, p.name, x.source, x.t0, x.t1 FROM (
            SELECT person_id, 'seen' AS source, t0, t1 FROM face_tracks WHERE clip_id = ?1 AND person_id IS NOT NULL
            UNION ALL
            SELECT s.person_id, 'heard', t.t0, t.t1 FROM speaker_turns t
              JOIN speaker_tracks s ON s.id = t.speaker_track_id
              WHERE t.clip_id = ?1 AND s.person_id IS NOT NULL) x
         JOIN people p ON p.id = x.person_id ORDER BY x.person_id, x.t0",
    )
    .bind(clip)
    .fetch_all(ctx.db.pool())
    .await?;
    let mut out: Vec<Value> = Vec::new();
    let mut i = 0;
    while i < rows.len() {
        let pid = rows[i].0;
        let mut ranges: Vec<(String, f64, f64)> = Vec::new();
        let (mut seen, mut heard) = (false, false);
        while i < rows.len() && rows[i].0 == pid {
            let (_, _, src, a, b) = &rows[i];
            seen |= src == "seen";
            heard |= src == "heard";
            match ranges.iter_mut().rev().find(|r| &r.0 == src) {
                Some(r) if *a <= r.2 + 1.0 => r.2 = r.2.max(*b),
                _ => ranges.push((src.clone(), *a, *b)),
            }
            i += 1;
        }
        ranges.sort_by(|a, b| a.1.total_cmp(&b.1));
        let name = rows[i - 1].1.clone();
        out.push(json!({
            "person_id": pid,
            "name": name,
            "source": source_label(seen, heard),
            "ranges": ranges.iter().take(20).map(|(src, a, b)| json!({
                "t0": secs(*a), "t1": secs(*b), "timecode": timecode(*a), "source": src,
            })).collect::<Vec<_>>(),
        }));
    }
    Ok(out)
}

fn source_label(seen: bool, heard: bool) -> Option<&'static str> {
    match (seen, heard) {
        (true, true) => Some("seen + heard"),
        (true, false) => Some("seen"),
        (false, true) => Some("heard"),
        _ => None,
    }
}

/// The "nobody named yet" note, with how many face and voice groups wait for a name.
async fn people_note(ctx: &McpContext) -> Result<String, ToolError> {
    let (faces, voices): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM face_clusters WHERE person_id IS NULL AND ignored = 0 AND hidden = 0),
                (SELECT count(*) FROM voice_clusters WHERE person_id IS NULL)",
    )
    .fetch_one(ctx.db.pool())
    .await?;
    Ok(if faces + voices > 0 {
        format!(
            "{NOTE_PEOPLE} Right now {faces} face group(s) and {voices} voice group(s) wait for a name."
        )
    } else {
        NOTE_PEOPLE.to_owned()
    })
}
const NOTE_EVENTS: &str = "Events and day summaries are written once a day's clips are captioned (scenes are described by the local vision model); none exist yet, either because processing is still running or the vision model is not installed. Use get_day for a day's clips.";
/// Scenes listed per clip in get_clip.
const MAX_SCENES: usize = 60;

/// The user's local date (relative dates in `search` and `get_day` resolve against it).
pub(crate) fn today() -> chrono::NaiveDate {
    chrono::Local::now().date_naive()
}

fn today_json() -> Value {
    let t = today();
    json!({"date": t.to_string(), "weekday": t.format("%A").to_string()})
}

/// `YYYY-MM-DD`, or one relative day (`yesterday`, `last saturday`, `Nov 22`).
fn day_arg(d: &str) -> Result<String, ToolError> {
    if let Some(x) = date(d) {
        return Ok(x.to_string());
    }
    let lower = d.trim().to_lowercase();
    let words: Vec<&str> = lower.split_whitespace().collect();
    let bad = || {
        ToolError::Invalid(format!(
            "`date` must be YYYY-MM-DD or one day like `yesterday` / `last saturday`, got {d:?}"
        ))
    };
    match dailies_search::dates::match_date(&words, 0, today()) {
        Some((n, r)) if n == words.len() => match (r.from, r.to) {
            (Some(a), Some(b)) if a == b => Ok(a.to_string()),
            (Some(a), Some(b)) => Err(ToolError::Invalid(format!(
                "{d:?} is {a} to {b}, not one day; use list_days with from/to, or search with date filters"
            ))),
            _ => Err(bad()),
        },
        _ => Err(bad()),
    }
}

fn page(limit: Option<u32>, default: u32, max: u32, offset: Option<u32>) -> (i64, i64) {
    (
        limit.unwrap_or(default).clamp(1, max) as i64,
        offset.unwrap_or(0) as i64,
    )
}

fn next_offset(offset: i64, returned: usize, total: i64) -> Value {
    let next = offset + returned as i64;
    if returned > 0 && next < total {
        json!(next)
    } else {
        Value::Null
    }
}

fn opt_date(s: &Option<String>, what: &str) -> Result<Option<String>, ToolError> {
    match s.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(None),
        Some(d) => date(d)
            .map(|d| Some(d.to_string()))
            .ok_or_else(|| ToolError::Invalid(format!("`{what}` must be YYYY-MM-DD, got {d:?}"))),
    }
}

/// `true` someone speaks, `false` transcribed and silent, `null` not transcribed yet.
fn speech(lines: i64, transcribed: bool) -> Value {
    if lines > 0 {
        json!(true)
    } else if transcribed {
        json!(false)
    } else {
        Value::Null
    }
}

fn slowmo(f: Option<f64>) -> Value {
    match f {
        Some(f) if f > 1.0 => json!(f),
        _ => Value::Null,
    }
}

fn get<'r, T: sqlx::Decode<'r, sqlx::Sqlite> + sqlx::Type<sqlx::Sqlite>>(
    row: &'r SqliteRow,
    col: &str,
) -> Result<T, ToolError> {
    Ok(row.try_get(col)?)
}

/// Insert `k: v` only when `v` is not null / false / empty, keeping objects compact.
fn put(obj: &mut Value, k: &str, v: Value) {
    let keep = match &v {
        Value::Null | Value::Bool(false) => false,
        Value::Array(a) => !a.is_empty(),
        Value::String(s) => !s.is_empty(),
        _ => true,
    };
    if keep && let Value::Object(m) = obj {
        m.insert(k.to_owned(), v);
    }
}

// ---- search ----

pub async fn search(ctx: &McpContext, a: SearchArgs) -> R {
    let sort = match a.sort.as_deref().map(str::trim) {
        None | Some("") | Some("relevance") => Sort::Relevance,
        Some("newest") => Sort::Newest,
        Some("oldest") => Sort::Oldest,
        Some(o) => {
            return Err(ToolError::Invalid(format!(
                "`sort` is relevance, newest or oldest, got {o:?}"
            )));
        }
    };
    let filters = match a.filters {
        Some(f) => Some(filters(ctx, f).await?),
        None => None,
    };
    let limit = a.limit.unwrap_or(10).clamp(1, 50) as usize;
    let offset = a.offset.unwrap_or(0) as usize;
    let req = SearchRequest {
        query: a.query,
        filters,
        limit: Some(limit),
        offset: Some(offset),
        sort,
        ..Default::default()
    };
    let r = ctx.engine.search(&ctx.db, &req).await?;
    let joined = |parts: &[dailies_search::SnippetPart]| -> String {
        parts
            .iter()
            .map(|p| {
                if p.hit {
                    format!("**{}**", p.text)
                } else {
                    p.text.clone()
                }
            })
            .collect()
    };
    let moments: Vec<Value> = r
        .moments
        .iter()
        .map(|m| {
            let text = joined(&m.snippet);
            let caption = joined(&m.caption);
            let mut o = json!({
                "clip_id": m.clip_id,
                "clip": m.clip.original_name,
                "date": m.clip.local_date,
                "at": local_iso(m.at_utc, m.clip.tz_offset_min),
                "t0": secs(m.t0),
                "t1": secs(m.t1),
                "timecode": m.timecode,
            });
            put(&mut o, "why", json!(m.signals));
            put(&mut o, "text", json!(text));
            put(&mut o, "caption", json!(caption));
            put(&mut o, "speakers", json!(m.speakers));
            put(&mut o, "people", json!(m.people));
            put(&mut o, "partial", json!(m.partial));
            put(&mut o, "low_conf", json!(m.low_conf));
            put(&mut o, "slowmo", slowmo(m.clip.slowmo_factor));
            o
        })
        .collect();
    let words: Vec<String> = r
        .query
        .terms
        .iter()
        .filter(|t| !t.stop || r.query.terms.iter().all(|x| x.stop))
        .map(|t| {
            let s = match t.kind {
                dailies_search::query::TermKind::Phrase => format!("\"{}\"", t.text),
                dailies_search::query::TermKind::Prefix => format!("{}*", t.text),
                dailies_search::query::TermKind::Word => t.text.clone(),
            };
            if t.negated { format!("-{s}") } else { s }
        })
        .collect();
    let chips: Vec<String> = r
        .query
        .chips
        .iter()
        .map(|c| format!("{}: {}", c.kind, c.label))
        .collect();
    let mut read_as = json!({ "mode": r.mode });
    put(&mut read_as, "words", json!(words));
    put(&mut read_as, "filters", json!(chips));
    let mut notes = r.query.notes.clone();
    if !r.warming.is_empty() {
        notes.push(format!(
            "the {} search model is still loading; ask again in a few seconds for scene matches",
            r.warming.join(" and ")
        ));
    }
    put(&mut read_as, "notes", json!(notes));
    let returned = moments.len();
    Ok(json!({
        "read_as": read_as,
        "total": r.total,
        "offset": r.offset,
        "next_offset": next_offset(r.offset as i64, returned, r.total as i64),
        "moments": moments,
    }))
}

async fn filters(ctx: &McpContext, f: crate::SearchFilters) -> Result<Filters, ToolError> {
    let from = opt_date(&f.date_from, "date_from")?.and_then(|d| date(&d));
    let to = opt_date(&f.date_to, "date_to")?.and_then(|d| date(&d));
    for p in &f.profiles {
        if !["dlog", "dlog2", "hlg", "rec709", "unknown"].contains(&p.as_str()) {
            return Err(ToolError::Invalid(format!(
                "unknown profile {p:?}: use dlog, dlog2, hlg, rec709 or unknown"
            )));
        }
    }
    for s in &f.audio_setups {
        if !["none", "builtin", "one_mic", "two_mics"].contains(&s.as_str()) {
            return Err(ToolError::Invalid(format!(
                "unknown audio setup {s:?}: use none, builtin, one_mic or two_mics"
            )));
        }
    }
    let mut people = Vec::new();
    for id in &f.people {
        let name: Option<Option<String>> =
            sqlx::query_scalar("SELECT name FROM people WHERE id = ?1")
                .bind(id)
                .fetch_optional(ctx.db.pool())
                .await?;
        match name {
            Some(n) => people.push(PersonFilter {
                id: *id,
                name: n.unwrap_or_else(|| format!("person {id}")),
            }),
            None => {
                return Err(ToolError::Invalid(format!(
                    "no person {id} (list_people lists them). {NOTE_PEOPLE}"
                )));
            }
        }
    }
    Ok(Filters {
        date: DateRange { from, to },
        profiles: f.profiles,
        slowmo: f.slowmo,
        speech: f.speech,
        audio_setups: f.audio_setups,
        lang: f.lang.filter(|l| !l.trim().is_empty()),
        people,
        min_duration_s: f.min_duration_s,
        max_duration_s: f.max_duration_s,
        file: f.file.filter(|s| !s.trim().is_empty()),
        tags: f
            .tags
            .into_iter()
            .map(|t| t.trim().to_owned())
            .filter(|t| !t.is_empty())
            .collect(),
        min_rating: match f.min_rating {
            Some(r) if !(1..=5).contains(&r) => {
                return Err(ToolError::Invalid(format!(
                    "`min_rating` is 1 to 5 stars, got {r}"
                )));
            }
            r => r,
        },
        collection: f.collection_id,
    })
}

// ---- days and clips ----

pub async fn list_days(ctx: &McpContext, a: ListDaysArgs) -> R {
    let from = opt_date(&a.from, "from")?;
    let to = opt_date(&a.to, "to")?;
    let (limit, offset) = page(a.limit, 30, 366, a.offset);
    const WHERE: &str =
        "c.source_profile != 'demo' AND c.deleted_at IS NULL AND c.local_date IS NOT NULL
        AND (?1 IS NULL OR c.local_date >= ?1) AND (?2 IS NULL OR c.local_date <= ?2)";
    let total: i64 = sqlx::query_scalar(&format!(
        "SELECT count(DISTINCT c.local_date) FROM clips c WHERE {WHERE}"
    ))
    .bind(&from)
    .bind(&to)
    .fetch_one(ctx.db.pool())
    .await?;
    let rows = sqlx::query(&format!(
        "SELECT c.local_date AS date, count(*) AS clips, coalesce(sum(c.duration_s), 0.0) AS dur,
                min(c.start_utc) AS first_ms,
                max(c.start_utc + CAST(coalesce(c.duration_s, 0) * 1000 AS INTEGER)) AS last_ms,
                min(c.tz_offset_min) AS tz,
                sum(EXISTS (SELECT 1 FROM transcript_lines l WHERE l.clip_id = c.id)) AS speech_clips,
                sum((SELECT count(*) FROM transcript_lines l WHERE l.clip_id = c.id)) AS lines,
                sum(coalesce(c.slowmo_factor, 1) > 1) AS slowmo_clips,
                group_concat(DISTINCT c.color_profile) AS profiles,
                EXISTS (SELECT 1 FROM days d WHERE d.date = c.local_date AND d.summary IS NOT NULL) AS has_summary
         FROM clips c WHERE {WHERE}
         GROUP BY c.local_date ORDER BY c.local_date DESC LIMIT ?3 OFFSET ?4"
    ))
    .bind(&from)
    .bind(&to)
    .bind(limit)
    .bind(offset)
    .fetch_all(ctx.db.pool())
    .await?;
    let mut days = Vec::new();
    for r in &rows {
        let tz: Option<i64> = get(r, "tz")?;
        let profiles: Option<String> = get(r, "profiles")?;
        let mut profiles: Vec<&str> = profiles.as_deref().unwrap_or("").split(',').collect();
        profiles.sort_unstable();
        let date_s: String = get(r, "date")?;
        let weekday = date(&date_s).map(|d| d.format("%A").to_string());
        let mut o = json!({
            "date": date_s,
            "weekday": weekday,
            "clips": get::<i64>(r, "clips")?,
            "footage_s": secs1(get(r, "dur")?),
            "first": local_hms(get(r, "first_ms")?, tz),
            "last": local_hms(get(r, "last_ms")?, tz),
            "speech_clips": get::<i64>(r, "speech_clips")?,
            "lines": get::<i64>(r, "lines")?,
        });
        put(
            &mut o,
            "slowmo_clips",
            json!(get::<i64>(r, "slowmo_clips")?),
        );
        put(&mut o, "profiles", json!(profiles));
        put(&mut o, "has_summary", json!(get::<bool>(r, "has_summary")?));
        if o["slowmo_clips"] == json!(0) {
            o.as_object_mut().unwrap().remove("slowmo_clips");
        }
        days.push(o);
    }
    let returned = days.len();
    Ok(json!({
        "today": today_json(),
        "total": total,
        "offset": offset,
        "next_offset": next_offset(offset, returned, total),
        "days": days,
    }))
}

const CLIP_LIST_SELECT: &str = "SELECT c.id, c.original_name, c.local_date, c.start_utc, c.tz_offset_min,
        c.duration_s, c.color_profile, c.slowmo_factor, c.audio_setup, c.width, c.height,
        (SELECT count(*) FROM transcript_lines l WHERE l.clip_id = c.id) AS lines,
        EXISTS (SELECT 1 FROM transcripts t WHERE t.clip_id = c.id) AS transcribed,
        (SELECT count(*) FROM speaker_tracks s WHERE s.clip_id = c.id) AS speakers,
        (SELECT text FROM transcript_lines l WHERE l.clip_id = c.id ORDER BY l.t0 LIMIT 1) AS first_line
     FROM clips c";

/// One clip in a list: what an agent needs to pick it.
fn clip_item(r: &SqliteRow, with_date: bool) -> R {
    let tz: Option<i64> = get(r, "tz_offset_min")?;
    let lines: i64 = get(r, "lines")?;
    let w: Option<i64> = get(r, "width")?;
    let h: Option<i64> = get(r, "height")?;
    let mut o = json!({
        "clip_id": get::<i64>(r, "id")?,
        "clip": get::<String>(r, "original_name")?,
    });
    if with_date {
        put(
            &mut o,
            "date",
            json!(get::<Option<String>>(r, "local_date")?),
        );
    }
    put(&mut o, "at", json!(local_iso(get(r, "start_utc")?, tz)));
    put(
        &mut o,
        "duration_s",
        json!(get::<Option<f64>>(r, "duration_s")?.map(secs1)),
    );
    put(&mut o, "profile", json!(get::<String>(r, "color_profile")?));
    put(&mut o, "slowmo", slowmo(get(r, "slowmo_factor")?));
    if let (Some(w), Some(h)) = (w, h)
        && h > w
    {
        put(&mut o, "portrait", json!(true));
    }
    put(&mut o, "audio", json!(get::<String>(r, "audio_setup")?));
    o["speech"] = speech(lines, get(r, "transcribed")?);
    put(&mut o, "lines", json!(lines));
    let speakers: i64 = get(r, "speakers")?;
    if speakers > 0 {
        put(&mut o, "speakers", json!(speakers));
    }
    put(
        &mut o,
        "first_line",
        json!(get::<Option<String>>(r, "first_line")?),
    );
    if o["lines"] == json!(0) {
        o.as_object_mut().unwrap().remove("lines");
    }
    Ok(o)
}

/// Named people seen or heard in these clips `(clip_id, start_utc, tz)`, most clips first:
/// `{person_id, name, source, seen_clips, heard_clips, clips: [{clip_id, at, ranges}]}` where
/// each range has `t0`/`t1` seconds, `timecode` and wall-clock `at`.
async fn people_in(
    ctx: &McpContext,
    clips: &[(i64, Option<i64>, Option<i64>)],
) -> Result<Vec<Value>, ToolError> {
    // name, seen, heard, seen clips, heard clips, appearances
    type Acc = (Value, bool, bool, i64, i64, Vec<Value>);
    let mut by: BTreeMap<i64, Acc> = BTreeMap::new();
    for &(clip, start, tz) in clips {
        for p in clip_people(ctx, clip).await? {
            let Some(pid) = p["person_id"].as_i64() else {
                continue;
            };
            let src = p["source"].as_str().unwrap_or("");
            let e = by
                .entry(pid)
                .or_insert_with(|| (p["name"].clone(), false, false, 0, 0, Vec::new()));
            if src.contains("seen") {
                e.1 = true;
                e.3 += 1;
            }
            if src.contains("heard") {
                e.2 = true;
                e.4 += 1;
            }
            let ranges: Vec<Value> = p["ranges"]
                .as_array()
                .into_iter()
                .flatten()
                .take(5)
                .map(|r| {
                    let mut r = r.clone();
                    let t0 = r["t0"].as_f64().unwrap_or(0.0);
                    r["at"] = json!(local_iso(start.map(|s| s + (t0 * 1000.0) as i64), tz));
                    r
                })
                .collect();
            if e.5.len() < 30 {
                e.5.push(json!({"clip_id": clip, "at": local_iso(start, tz), "source": p["source"], "ranges": ranges}));
            }
        }
    }
    let mut out: Vec<Value> = by
        .into_iter()
        .map(|(pid, (name, seen, heard, sc, hc, clips))| {
            json!({
                "person_id": pid,
                "name": name,
                "source": source_label(seen, heard),
                "seen_clips": sc,
                "heard_clips": hc,
                "clips": clips,
            })
        })
        .collect();
    out.sort_by_key(|p| -(p["clips"].as_array().map_or(0, Vec::len) as i64));
    Ok(out)
}

pub async fn get_day(ctx: &McpContext, d: &str) -> R {
    let d = day_arg(d)?;
    let rows = sqlx::query(&format!(
        "{CLIP_LIST_SELECT} WHERE c.source_profile != 'demo' AND c.deleted_at IS NULL AND c.local_date = ?1
         ORDER BY c.start_utc, c.id"
    ))
    .bind(&d)
    .fetch_all(ctx.db.pool())
    .await?;
    if rows.is_empty() {
        return Err(ToolError::NotFound(format!(
            "no clips on {d}; list_days lists the days that have footage"
        )));
    }
    let clips = rows
        .iter()
        .map(|r| clip_item(r, false))
        .collect::<Result<Vec<_>, _>>()?;
    let footage: f64 = clips.iter().filter_map(|c| c["duration_s"].as_f64()).sum();
    let day: Option<(Option<String>, Option<String>)> =
        sqlx::query_as("SELECT summary, highlights_json FROM days WHERE date = ?1")
            .bind(&d)
            .fetch_optional(ctx.db.pool())
            .await?;
    let (summary, highlights_json) = day.unwrap_or_default();
    let events = sqlx::query(
        "SELECT DISTINCT e.id, e.title, e.summary, e.t_start_utc, e.t_end_utc FROM events e
         JOIN event_clips ec ON ec.event_id = e.id JOIN clips c ON c.id = ec.clip_id
         WHERE c.local_date = ?1 AND c.deleted_at IS NULL ORDER BY e.t_start_utc",
    )
    .bind(&d)
    .fetch_all(ctx.db.pool())
    .await?;
    let tz: Option<i64> = rows
        .first()
        .map(|r| get(r, "tz_offset_min"))
        .transpose()?
        .flatten();
    let events = events
        .iter()
        .map(|r| -> R {
            Ok(json!({
                "event_id": get::<i64>(r, "id")?,
                "title": get::<Option<String>>(r, "title")?,
                "summary": get::<Option<String>>(r, "summary")?,
                "start": local_iso(get(r, "t_start_utc")?, tz),
                "end": local_iso(get(r, "t_end_utc")?, tz),
            }))
        })
        .collect::<Result<Vec<_>, _>>()?;
    // Highlights (P5-T5): the day's notable scenes, as moments (of clips still here).
    let live: std::collections::HashSet<i64> = rows
        .iter()
        .filter_map(|r| get::<i64>(r, "id").ok())
        .collect();
    let highlights: Vec<Value> = highlights_json
        .and_then(|j| serde_json::from_str::<Vec<Value>>(&j).ok())
        .unwrap_or_default()
        .into_iter()
        .filter(|h| h["clip_id"].as_i64().is_some_and(|c| live.contains(&c)))
        .map(|h| {
            let t0 = h["t0"].as_f64().unwrap_or(0.0);
            json!({
                "clip_id": h["clip_id"],
                "t0": secs(t0),
                "t1": h["t1"].as_f64().map(secs),
                "timecode": timecode(t0),
                "caption": h["caption"],
            })
        })
        .collect();
    let weekday = date(&d).map(|d| d.format("%A").to_string());
    // People of the day (P6): named, seen or heard, with the clips and times (P8-T4).
    let day_clips: Vec<(i64, Option<i64>, Option<i64>)> = rows
        .iter()
        .map(|r| {
            Ok((
                get(r, "id")?,
                get(r, "start_utc")?,
                get(r, "tz_offset_min")?,
            ))
        })
        .collect::<Result<_, ToolError>>()?;
    let people = people_in(ctx, &day_clips).await?;
    let mut o = json!({
        "date": d,
        "weekday": weekday,
        "clips_total": clips.len(),
        "footage_s": secs1(footage),
        "summary": summary,
        "events": events,
        "highlights": highlights,
        "people": people,
        "clips": clips,
    });
    if o["summary"].is_null() && events.is_empty() {
        o["note"] = json!(NOTE_EVENTS);
    }
    if o["people"].as_array().is_some_and(Vec::is_empty) {
        o["people_note"] = json!(
            "nobody named is seen or heard this day (people appear once the user names their face or voice in the People page)"
        );
    }
    Ok(o)
}

pub async fn list_clips(ctx: &McpContext, a: ListClipsArgs) -> R {
    let from = opt_date(&a.from, "from")?;
    let to = opt_date(&a.to, "to")?;
    let (limit, offset) = page(a.limit, 50, 500, a.offset);
    const WHERE: &str = "c.source_profile != 'demo' AND c.deleted_at IS NULL
        AND (?1 IS NULL OR c.local_date >= ?1) AND (?2 IS NULL OR c.local_date <= ?2)";
    let total: i64 = sqlx::query_scalar(&format!("SELECT count(*) FROM clips c WHERE {WHERE}"))
        .bind(&from)
        .bind(&to)
        .fetch_one(ctx.db.pool())
        .await?;
    let rows = sqlx::query(&format!(
        "{CLIP_LIST_SELECT} WHERE {WHERE} ORDER BY c.start_utc DESC, c.id DESC LIMIT ?3 OFFSET ?4"
    ))
    .bind(&from)
    .bind(&to)
    .bind(limit)
    .bind(offset)
    .fetch_all(ctx.db.pool())
    .await?;
    let clips = rows
        .iter()
        .map(|r| clip_item(r, true))
        .collect::<Result<Vec<_>, _>>()?;
    let returned = clips.len();
    Ok(json!({
        "total": total,
        "offset": offset,
        "next_offset": next_offset(offset, returned, total),
        "clips": clips,
    }))
}

pub async fn get_event(ctx: &McpContext, id: i64) -> R {
    let row =
        sqlx::query("SELECT id, title, summary, t_start_utc, t_end_utc FROM events WHERE id = ?1")
            .bind(id)
            .fetch_optional(ctx.db.pool())
            .await?;
    let Some(r) = row else {
        let any: i64 = sqlx::query_scalar("SELECT count(*) FROM events")
            .fetch_one(ctx.db.pool())
            .await?;
        return Err(if any == 0 {
            ToolError::NotAvailable(NOTE_EVENTS.into())
        } else {
            ToolError::NotFound(format!("no event {id}; get_day lists a day's events"))
        });
    };
    let clips = sqlx::query(&format!(
        "{CLIP_LIST_SELECT} JOIN event_clips ec ON ec.clip_id = c.id WHERE ec.event_id = ?1
           AND c.deleted_at IS NULL ORDER BY c.start_utc, c.id"
    ))
    .bind(id)
    .fetch_all(ctx.db.pool())
    .await?;
    let tz: Option<i64> = clips
        .first()
        .map(|r| get(r, "tz_offset_min"))
        .transpose()?
        .flatten();
    let ev_clips: Vec<(i64, Option<i64>, Option<i64>)> = clips
        .iter()
        .map(|r| {
            Ok((
                get(r, "id")?,
                get(r, "start_utc")?,
                get(r, "tz_offset_min")?,
            ))
        })
        .collect::<Result<_, ToolError>>()?;
    let people = people_in(ctx, &ev_clips).await?;
    let clips = clips
        .iter()
        .map(|r| clip_item(r, true))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(json!({
        "event_id": id,
        "people": people,
        "title": get::<Option<String>>(&r, "title")?,
        "summary": get::<Option<String>>(&r, "summary")?,
        "start": local_iso(get(&r, "t_start_utc")?, tz),
        "end": local_iso(get(&r, "t_end_utc")?, tz),
        "clips": clips,
    }))
}

// ---- one clip ----

pub async fn get_clip(ctx: &McpContext, id: i64) -> R {
    let pool = ctx.db.pool();
    let Some(c) = sqlx::query(
        "SELECT c.*, cd.volume_label AS card_label FROM clips c
         LEFT JOIN cards cd ON cd.id = c.card_id WHERE c.id = ?1 AND c.deleted_at IS NULL",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?
    else {
        return Err(ToolError::NotFound(format!(
            "no clip {id}; search, get_day or list_clips give clip ids"
        )));
    };
    let tz: Option<i64> = get(&c, "tz_offset_min")?;
    let start: Option<i64> = get(&c, "start_utc")?;
    let dur: Option<f64> = get(&c, "duration_s")?;
    let remote = ctx.config().backup.rclone_remote;

    let mut clip = json!({
        "clip_id": id,
        "clip": get::<String>(&c, "original_name")?,
        "date": get::<Option<String>>(&c, "local_date")?,
        "at": local_iso(start, tz),
        "end": local_iso(start.zip(dur).map(|(s, d)| s + (d * 1000.0) as i64), tz),
        "tz_offset_min": tz,
        "time_source": get::<String>(&c, "time_source")?,
        "duration_s": dur.map(secs),
    });
    put(
        &mut clip,
        "time_flag",
        json!(get::<Option<String>>(&c, "time_flag")?),
    );
    put(&mut clip, "fps", json!(get::<Option<f64>>(&c, "fps")?));
    put(
        &mut clip,
        "capture_fps",
        json!(get::<Option<f64>>(&c, "capture_fps")?),
    );
    put(&mut clip, "slowmo", slowmo(get(&c, "slowmo_factor")?));
    let (w, h): (Option<i64>, Option<i64>) = (get(&c, "width")?, get(&c, "height")?);
    if let (Some(w), Some(h)) = (w, h) {
        clip["resolution"] = json!(format!("{w}x{h}"));
        put(&mut clip, "portrait", json!(h > w));
    }
    put(
        &mut clip,
        "codec",
        json!(get::<Option<String>>(&c, "codec")?),
    );
    put(
        &mut clip,
        "bit_depth",
        json!(get::<Option<i64>>(&c, "bit_depth")?),
    );
    put(
        &mut clip,
        "camera",
        json!(get::<Option<String>>(&c, "camera_model")?),
    );
    put(
        &mut clip,
        "card",
        json!(get::<Option<String>>(&c, "card_label")?),
    );
    clip["color_profile"] = json!(get::<String>(&c, "color_profile")?);
    clip["color_profile_source"] = json!(get::<String>(&c, "color_profile_source")?);
    put(&mut clip, "iso", json!(get::<Option<i64>>(&c, "iso")?));
    put(
        &mut clip,
        "shutter",
        json!(get::<Option<String>>(&c, "shutter")?),
    );
    put(&mut clip, "wb", json!(get::<Option<i64>>(&c, "wb")?));
    put(&mut clip, "lens", json!(get::<Option<String>>(&c, "lens")?));
    clip["audio_setup"] = json!(get::<String>(&c, "audio_setup")?);

    // Transcript and speakers (Phase 4).
    let tr = sqlx::query(
        "SELECT language, speech_s, lines, words, model FROM transcripts WHERE clip_id = ?1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    clip["transcript"] = match &tr {
        Some(t) => json!({
            "language": get::<Option<String>>(t, "language")?,
            "speech_s": secs1(get(t, "speech_s")?),
            "lines": get::<i64>(t, "lines")?,
            "words": get::<i64>(t, "words")?,
        }),
        None => json!("not transcribed yet"),
    };
    let speakers = sqlx::query(
        "SELECT s.id, s.local_label, p.id AS person_id, p.name AS person, s.channel, s.speech_s,
            (SELECT count(*) FROM transcript_lines l WHERE l.speaker_track_id = s.id) AS lines
         FROM speaker_tracks s LEFT JOIN people p ON p.id = s.person_id
         WHERE s.clip_id = ?1 ORDER BY s.id",
    )
    .bind(id)
    .fetch_all(pool)
    .await?;
    let speakers = speakers
        .iter()
        .map(|r| -> R {
            let mut o = json!({
                "speaker": get::<String>(r, "local_label")?,
                "lines": get::<i64>(r, "lines")?,
            });
            put(
                &mut o,
                "speech_s",
                json!(get::<Option<f64>>(r, "speech_s")?.map(secs1)),
            );
            put(
                &mut o,
                "mic_channel",
                json!(get::<Option<i64>>(r, "channel")?),
            );
            put(
                &mut o,
                "person_id",
                json!(get::<Option<i64>>(r, "person_id")?),
            );
            put(&mut o, "person", json!(get::<Option<String>>(r, "person")?));
            Ok(o)
        })
        .collect::<Result<Vec<_>, _>>()?;
    put(&mut clip, "speakers", json!(speakers));
    let scenes = sqlx::query(
        "SELECT t0, t1, caption, tags_json, notable FROM segments WHERE clip_id = ?1 ORDER BY t0",
    )
    .bind(id)
    .fetch_all(pool)
    .await?;
    if !scenes.is_empty() {
        // Scenes with their captions (P5): what is visible, for search and agents.
        let total = scenes.len();
        let list = scenes
            .iter()
            .take(MAX_SCENES)
            .map(|r| -> R {
                let t0: f64 = get(r, "t0")?;
                let mut o = json!({
                    "t0": secs(t0),
                    "t1": secs(get(r, "t1")?),
                    "timecode": timecode(t0),
                });
                put(
                    &mut o,
                    "caption",
                    json!(get::<Option<String>>(r, "caption")?),
                );
                let tags: Option<Vec<String>> = get::<Option<String>>(r, "tags_json")?
                    .and_then(|j| serde_json::from_str(&j).ok());
                put(&mut o, "tags", json!(tags));
                if get::<Option<i64>>(r, "notable")? == Some(1) {
                    o["notable"] = json!(true);
                }
                Ok(o)
            })
            .collect::<Result<Vec<_>, _>>()?;
        clip["scenes"] = json!(list);
        if total > MAX_SCENES {
            clip["scenes_total"] = json!(total);
        }
    }
    let people = clip_people(ctx, id).await?;
    put(&mut clip, "people", json!(people));
    let cur = dailies_core::curation::clip_curation(&ctx.db, id).await?;
    put(&mut clip, "rating", json!(cur.rating));
    put(&mut clip, "tags", json!(cur.tags));
    put(
        &mut clip,
        "collections",
        json!(
            cur.collections
                .iter()
                .map(|(i, n)| json!({"collection_id": i, "name": n}))
                .collect::<Vec<_>>()
        ),
    );

    // Processing: what is done, what is waiting or failed.
    let done: Vec<String> =
        sqlx::query_scalar("SELECT stage FROM stage_outputs WHERE clip_id = ?1 ORDER BY stage")
            .bind(id)
            .fetch_all(pool)
            .await?;
    let pending = sqlx::query(
        "SELECT kind, state, attempts, last_error FROM jobs
         WHERE clip_id = ?1 AND state != 'done' ORDER BY id",
    )
    .bind(id)
    .fetch_all(pool)
    .await?;
    let pending = pending
        .iter()
        .map(|r| -> R {
            let mut o = json!({
                "stage": get::<String>(r, "kind")?,
                "state": get::<String>(r, "state")?,
            });
            if get::<String>(r, "state")? == "failed" {
                put(&mut o, "attempts", json!(get::<i64>(r, "attempts")?));
                put(
                    &mut o,
                    "error",
                    json!(get::<Option<String>>(r, "last_error")?),
                );
            }
            Ok(o)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut processing = json!({ "done": done });
    put(&mut processing, "pending", json!(pending));
    clip["processing"] = processing;

    // Files: backup and storage state, absolute paths.
    let files = sqlx::query(
        "SELECT f.role, f.path, f.size, f.local_state,
                EXISTS (SELECT 1 FROM backups b WHERE b.file_id = f.id AND b.remote = ?2
                        AND b.verified_at IS NOT NULL) AS verified
         FROM clip_files f WHERE f.clip_id = ?1 ORDER BY f.role, f.path",
    )
    .bind(id)
    .bind(&remote)
    .fetch_all(pool)
    .await?;
    let card_roles = ["original", "lrf", "aac", "thm", "scr", "other"];
    let (mut card_files, mut card_verified, mut bytes) = (0, 0, 0i64);
    let mut original_state = Value::Null;
    let mut out_files = Vec::new();
    for f in &files {
        let role: String = get(f, "role")?;
        let rel: String = get(f, "path")?;
        let state: String = get(f, "local_state")?;
        let size: i64 = get(f, "size")?;
        let verified: bool = get(f, "verified")?;
        bytes += size;
        let card = card_roles.contains(&role.as_str());
        if card {
            card_files += 1;
            card_verified += verified as i64;
        }
        if role == "original" {
            original_state = json!(state);
        }
        let path = ctx
            .library
            .join_relative(&rel)
            .map(|p| p.display().to_string())
            .unwrap_or(rel);
        let mut o = json!({ "role": role, "path": path, "size": size, "state": state });
        if card && !remote.is_empty() {
            o["backed_up"] = json!(verified);
        }
        out_files.push(o);
    }
    let backup = if remote.is_empty() {
        "off"
    } else if card_files > 0 && card_verified >= card_files {
        "backed_up"
    } else if card_verified > 0 {
        "partial"
    } else {
        "pending"
    };
    clip["storage"] = json!({
        "original": original_state,
        "backup": backup,
        "bytes": bytes,
    });
    clip["files"] = json!(out_files);
    Ok(clip)
}

pub async fn get_transcript(ctx: &McpContext, a: TranscriptArgs) -> R {
    let pool = ctx.db.pool();
    let clip: Option<String> =
        sqlx::query_scalar("SELECT original_name FROM clips WHERE id = ?1 AND deleted_at IS NULL")
            .bind(a.clip_id)
            .fetch_optional(pool)
            .await?;
    let Some(clip) = clip else {
        return Err(ToolError::NotFound(format!("no clip {}", a.clip_id)));
    };
    let (limit, offset) = page(a.limit, 200, 1000, a.offset);
    let (t0, t1) = (a.t0.unwrap_or(0.0), a.t1.unwrap_or(f64::MAX));
    if t1 < t0 {
        return Err(ToolError::Invalid("`t1` is before `t0`".into()));
    }
    let lang: Option<Option<String>> =
        sqlx::query_scalar("SELECT language FROM transcripts WHERE clip_id = ?1")
            .bind(a.clip_id)
            .fetch_optional(pool)
            .await?;
    const WHERE: &str = "l.clip_id = ?1 AND l.t1 > ?2 AND l.t0 < ?3";
    let total: i64 = sqlx::query_scalar(&format!(
        "SELECT count(*) FROM transcript_lines l WHERE {WHERE}"
    ))
    .bind(a.clip_id)
    .bind(t0)
    .bind(t1)
    .fetch_one(pool)
    .await?;
    let rows = sqlx::query(&format!(
        "SELECT l.t0, l.t1, l.text, l.channel, l.low_conf, l.lang,
                coalesce(p.name, s.local_label) AS speaker
         FROM transcript_lines l
         LEFT JOIN speaker_tracks s ON s.id = l.speaker_track_id
         LEFT JOIN people p ON p.id = s.person_id
         WHERE {WHERE} ORDER BY l.t0, l.id LIMIT ?4 OFFSET ?5"
    ))
    .bind(a.clip_id)
    .bind(t0)
    .bind(t1)
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await?;
    let mut lines = Vec::new();
    let mut span: Option<(f64, f64)> = None;
    for r in &rows {
        let (l0, l1): (f64, f64) = (get(r, "t0")?, get(r, "t1")?);
        span = Some(span.map_or((l0, l1), |(a, b)| (a.min(l0), b.max(l1))));
        let mut o = json!({
            "t0": secs(l0),
            "t1": secs(l1),
            "timecode": timecode(l0),
        });
        put(
            &mut o,
            "speaker",
            json!(get::<Option<String>>(r, "speaker")?),
        );
        o["text"] = json!(get::<String>(r, "text")?);
        put(&mut o, "low_conf", json!(get::<bool>(r, "low_conf")?));
        put(
            &mut o,
            "mic_channel",
            json!(get::<Option<i64>>(r, "channel")?),
        );
        lines.push(o);
    }
    let returned = lines.len();
    let mut out = json!({
        "clip_id": a.clip_id,
        "clip": clip,
        "language": lang.clone().flatten(),
        "total": total,
        "offset": offset,
        "next_offset": next_offset(offset, returned, total),
        "lines": lines,
    });
    if lang.is_none() {
        out["note"] = json!(
            "this clip is not transcribed yet (no speech model installed, or still queued: see get_clip processing)"
        );
    } else if total == 0 && a.t0.is_none() && a.t1.is_none() {
        out["note"] = json!("transcribed: nobody speaks in this clip");
    }
    if a.words
        && let Some((w0, w1)) = span
    {
        let words = sqlx::query(
            "SELECT w.t0, w.t1, w.word, coalesce(p.name, s.local_label) AS speaker
             FROM transcript_words w
             LEFT JOIN speaker_tracks s ON s.id = w.speaker_track_id
             LEFT JOIN people p ON p.id = s.person_id
             WHERE w.clip_id = ?1 AND w.t0 >= ?2 - 0.01 AND w.t0 <= ?3 ORDER BY w.t0, w.id",
        )
        .bind(a.clip_id)
        .bind(w0)
        .bind(w1)
        .fetch_all(pool)
        .await?;
        out["words"] = json!(
            words
                .iter()
                .map(|r| -> R {
                    let mut o = json!({
                        "t0": secs(get(r, "t0")?),
                        "t1": secs(get(r, "t1")?),
                        "w": get::<String>(r, "word")?,
                    });
                    put(
                        &mut o,
                        "speaker",
                        json!(get::<Option<String>>(r, "speaker")?),
                    );
                    Ok(o)
                })
                .collect::<Result<Vec<_>, _>>()?
        );
    }
    Ok(out)
}

// ---- people ----

pub async fn list_people(ctx: &McpContext) -> R {
    let rows = sqlx::query(
        "WITH ft AS (SELECT clip_id, person_id FROM face_tracks
                    WHERE clip_id IN (SELECT id FROM clips WHERE deleted_at IS NULL)),
              st AS (SELECT clip_id, person_id FROM speaker_tracks
                    WHERE clip_id IN (SELECT id FROM clips WHERE deleted_at IS NULL))
         SELECT p.id, p.name, p.is_operator,
            (SELECT count(DISTINCT clip_id) FROM ft WHERE person_id = p.id) AS seen,
            (SELECT count(DISTINCT clip_id) FROM st WHERE person_id = p.id) AS heard,
            (SELECT count(DISTINCT clip_id) FROM (
                SELECT clip_id FROM ft WHERE person_id = p.id
                UNION SELECT clip_id FROM st WHERE person_id = p.id)) AS clips,
            (SELECT min(c.local_date) FROM clips c WHERE c.id IN (
                SELECT clip_id FROM ft WHERE person_id = p.id
                UNION SELECT clip_id FROM st WHERE person_id = p.id)) AS first_seen,
            (SELECT max(c.local_date) FROM clips c WHERE c.id IN (
                SELECT clip_id FROM ft WHERE person_id = p.id
                UNION SELECT clip_id FROM st WHERE person_id = p.id)) AS last_seen
         FROM people p ORDER BY clips DESC, p.id",
    )
    .fetch_all(ctx.db.pool())
    .await?;
    let people = rows
        .iter()
        .map(|r| -> R {
            let mut o = json!({
                "person_id": get::<i64>(r, "id")?,
                "name": get::<Option<String>>(r, "name")?,
                "clips": get::<i64>(r, "clips")?,
            });
            put(
                &mut o,
                "first_seen",
                json!(get::<Option<String>>(r, "first_seen")?),
            );
            put(
                &mut o,
                "last_seen",
                json!(get::<Option<String>>(r, "last_seen")?),
            );
            put(&mut o, "operator", json!(get::<bool>(r, "is_operator")?));
            let (seen, heard): (i64, i64) = (get(r, "seen")?, get(r, "heard")?);
            o["seen_clips"] = json!(seen);
            o["heard_clips"] = json!(heard);
            put(&mut o, "source", json!(source_label(seen > 0, heard > 0)));
            Ok(o)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut out = json!({ "people": people });
    if rows.is_empty() {
        out["note"] = json!(people_note(ctx).await?);
    }
    Ok(out)
}

pub async fn get_person(ctx: &McpContext, id: i64) -> R {
    let pool = ctx.db.pool();
    let row = sqlx::query("SELECT id, name, is_operator, notes FROM people WHERE id = ?1")
        .bind(id)
        .fetch_optional(pool)
        .await?;
    let Some(p) = row else {
        let any: i64 = sqlx::query_scalar("SELECT count(*) FROM people")
            .fetch_one(pool)
            .await?;
        return Err(if any == 0 {
            ToolError::NotAvailable(people_note(ctx).await?)
        } else {
            ToolError::NotFound(format!("no person {id}; list_people lists them"))
        });
    };
    const CLIPS: &str = "SELECT clip_id FROM face_tracks WHERE person_id = ?1
          AND clip_id IN (SELECT id FROM clips WHERE deleted_at IS NULL)
        UNION SELECT clip_id FROM speaker_tracks WHERE person_id = ?1
          AND clip_id IN (SELECT id FROM clips WHERE deleted_at IS NULL)";
    let by_day: Vec<(Option<String>, i64)> = sqlx::query_as(&format!(
        "SELECT c.local_date, count(*) FROM clips c WHERE c.id IN ({CLIPS})
         GROUP BY c.local_date ORDER BY c.local_date DESC LIMIT 100"
    ))
    .bind(id)
    .fetch_all(pool)
    .await?;
    let with: Vec<(i64, Option<String>, i64)> = sqlx::query_as(&format!(
        "SELECT p.id, p.name, count(DISTINCT x.clip_id) AS n FROM (
            SELECT clip_id, person_id FROM face_tracks WHERE person_id IS NOT NULL
            UNION SELECT clip_id, person_id FROM speaker_tracks WHERE person_id IS NOT NULL) x
         JOIN people p ON p.id = x.person_id
         WHERE x.clip_id IN ({CLIPS}) AND x.person_id != ?1
         GROUP BY p.id ORDER BY n DESC LIMIT 20"
    ))
    .bind(id)
    .fetch_all(pool)
    .await?;
    let mut o = json!({
        "person_id": id,
        "name": get::<Option<String>>(&p, "name")?,
        "clips": by_day.iter().map(|(_, n)| n).sum::<i64>(),
        "days": by_day.iter().map(|(d, n)| json!({"date": d, "clips": n})).collect::<Vec<_>>(),
        "appears_with": with.iter().map(|(i, n, c)| json!({"person_id": i, "name": n, "clips": c})).collect::<Vec<_>>(),
    });
    put(&mut o, "operator", json!(get::<bool>(&p, "is_operator")?));
    put(&mut o, "notes", json!(get::<Option<String>>(&p, "notes")?));
    // Where they are seen or heard (newest 30 clips), with time ranges.
    let clips: Vec<(i64, Option<i64>, Option<i64>)> = sqlx::query_as(&format!(
        "SELECT c.id, c.start_utc, c.tz_offset_min FROM clips c WHERE c.id IN ({CLIPS})
         ORDER BY c.start_utc DESC, c.id DESC LIMIT 30"
    ))
    .bind(id)
    .fetch_all(pool)
    .await?;
    let (mut seen, mut heard) = (false, false);
    let mut appearances = Vec::new();
    for (clip, start, tz) in clips {
        let Some(me) = clip_people(ctx, clip)
            .await?
            .into_iter()
            .find(|p| p["person_id"].as_i64() == Some(id))
        else {
            continue;
        };
        let src = me["source"].as_str().unwrap_or("");
        seen |= src.contains("seen");
        heard |= src.contains("heard");
        appearances.push(json!({
            "clip_id": clip,
            "at": local_iso(start, tz),
            "source": me["source"],
            "ranges": me["ranges"],
        }));
    }
    o["appearances"] = json!(appearances);
    put(&mut o, "source", json!(source_label(seen, heard)));
    Ok(o)
}

// ---- library ----

async fn scalar(ctx: &McpContext, sql: &str) -> Result<i64, ToolError> {
    Ok(sqlx::query_scalar::<_, Option<i64>>(sql)
        .fetch_one(ctx.db.pool())
        .await?
        .unwrap_or(0))
}

pub async fn library_stats(ctx: &McpContext) -> R {
    let pool = ctx.db.pool();
    const REAL: &str = "source_profile != 'demo' AND deleted_at IS NULL";
    let clips = scalar(ctx, &format!("SELECT count(*) FROM clips WHERE {REAL}")).await?;
    let days = scalar(
        ctx,
        &format!("SELECT count(DISTINCT local_date) FROM clips WHERE {REAL}"),
    )
    .await?;
    let (first, last): (Option<String>, Option<String>) = sqlx::query_as(&format!(
        "SELECT min(local_date), max(local_date) FROM clips WHERE {REAL}"
    ))
    .fetch_one(pool)
    .await?;
    let footage: Option<f64> =
        sqlx::query_scalar(&format!("SELECT sum(duration_s) FROM clips WHERE {REAL}"))
            .fetch_one(pool)
            .await?;
    let profiles: Vec<(String, i64)> = sqlx::query_as(&format!(
        "SELECT color_profile, count(*) FROM clips WHERE {REAL} GROUP BY 1 ORDER BY 2 DESC"
    ))
    .fetch_all(pool)
    .await?;
    let slowmo = scalar(
        ctx,
        &format!("SELECT count(*) FROM clips WHERE {REAL} AND slowmo_factor > 1"),
    )
    .await?;
    let storage: Vec<(String, String, i64, i64)> = sqlx::query_as(
        "SELECT role, local_state, count(*), coalesce(sum(size), 0) FROM clip_files
         GROUP BY role, local_state ORDER BY role",
    )
    .fetch_all(pool)
    .await?;
    let mut by_role: BTreeMap<String, Value> = BTreeMap::new();
    for (role, state, n, bytes) in storage {
        let e = by_role
            .entry(role)
            .or_insert_with(|| json!({"files": 0, "bytes": 0}));
        e["files"] = json!(e["files"].as_i64().unwrap_or(0) + n);
        e["bytes"] = json!(e["bytes"].as_i64().unwrap_or(0) + bytes);
        if state != "present" {
            e[state.as_str()] = json!(n);
        }
    }
    let transcribed = scalar(ctx, "SELECT count(*) FROM transcripts WHERE clip_id IN (SELECT id FROM clips WHERE deleted_at IS NULL)").await?;
    let speech_clips = scalar(ctx, "SELECT count(DISTINCT clip_id) FROM transcript_lines WHERE clip_id IN (SELECT id FROM clips WHERE deleted_at IS NULL)").await?;
    let lines = scalar(ctx, "SELECT count(*) FROM transcript_lines WHERE clip_id IN (SELECT id FROM clips WHERE deleted_at IS NULL)").await?;
    let words = scalar(ctx, "SELECT count(*) FROM transcript_words WHERE clip_id IN (SELECT id FROM clips WHERE deleted_at IS NULL)").await?;
    let speakers = scalar(ctx, "SELECT count(*) FROM speaker_tracks WHERE clip_id IN (SELECT id FROM clips WHERE deleted_at IS NULL)").await?;
    let people = scalar(ctx, "SELECT count(*) FROM people").await?;
    let events = scalar(ctx, "SELECT count(*) FROM events").await?;
    let jobs: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT kind, state, count(*) FROM jobs WHERE state != 'done' AND kind != 'demo'
         GROUP BY kind, state ORDER BY kind",
    )
    .fetch_all(pool)
    .await?;
    let mut backlog: BTreeMap<String, Value> = BTreeMap::new();
    for (kind, state, n) in jobs {
        backlog.entry(kind).or_insert_with(|| json!({}))[state.as_str()] = json!(n);
    }
    let remote = ctx.config().backup.rclone_remote;
    let backup = if remote.is_empty() {
        json!("off (no backup target connected)")
    } else {
        let (files, verified): (i64, i64) = sqlx::query_as(&format!(
            "SELECT count(*), coalesce(sum(EXISTS (SELECT 1 FROM backups b WHERE b.file_id = f.id
                     AND b.remote = ?1 AND b.verified_at IS NOT NULL)), 0)
             FROM clip_files f WHERE f.role IN {}",
            dailies_backup::verify::CARD_ROLES_SQL
        ))
        .bind(&remote)
        .fetch_one(pool)
        .await?;
        json!({ "remote": remote, "card_files": files, "verified": verified })
    };
    let tags: i64 = scalar(ctx, "SELECT count(*) FROM tags").await?;
    let collections: i64 = scalar(ctx, "SELECT count(*) FROM collections").await?;
    let rated: i64 = scalar(
        ctx,
        "SELECT count(*) FROM clips WHERE rating IS NOT NULL AND deleted_at IS NULL",
    )
    .await?;
    Ok(json!({
        "today": today_json(),
        "library": ctx.library.root().display().to_string(),
        "tags": tags,
        "collections": collections,
        "rated_clips": rated,
        "clips": clips,
        "days": days,
        "first_date": first,
        "last_date": last,
        "footage_h": (footage.unwrap_or(0.0) / 36.0).round() / 100.0,
        "profiles": profiles.into_iter().collect::<BTreeMap<_, _>>(),
        "slowmo_clips": slowmo,
        "storage": by_role,
        "transcribed_clips": transcribed,
        "clips_with_speech": speech_clips,
        "transcript_lines": lines,
        "transcript_words": words,
        "speaker_tracks": speakers,
        "people": people,
        "events": events,
        "backlog": backlog,
        "backup": backup,
    }))
}
