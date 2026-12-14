//! The phone app's API (Phase 12): read views (P12-T2) and phone exports (P12-T3),
//! served by [`crate::mobile`] behind the Tailscale identity check.
//!
//! Read only: nothing here changes the library. Shapes are the desktop's
//! (`views::LibraryClip`, `DayView`, `ClipDetail`, `LooksView`, search moments), so the
//! PWA reuses `app/src/api.ts` types.

use std::sync::Arc;

use axum::Router;
use axum::extract::{Path, Query, Request, State};
use axum::http::StatusCode;
use axum::http::{HeaderValue, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde::{Deserialize, Serialize};
use sqlx::Row;

use crate::mobile::MobileState;
use crate::views;

pub fn routes() -> Router<Arc<MobileState>> {
    Router::new()
        .route("/m/api/days", get(days))
        .route("/m/api/day/{date}", get(day))
        .route("/m/api/clips", get(clips))
        .route("/m/api/clip/{id}", get(clip))
        .route("/m/api/looks", get(looks))
        .route("/m/api/search", get(search))
        .route("/m/media/{kind}/{name}", get(media))
        .route("/m/api/exports", post(export_start).get(export_list))
        .route("/m/api/exports/estimate", get(export_estimate))
        .route("/m/api/exports/{id}", get(export_get).delete(export_delete))
        .route("/m/api/exports/{id}/file", get(export_file))
}

/// Media the phone may load: proxies, LRFs, thumbnail sprites and LUTs. Never originals,
/// kept audio or face crops.
pub const PHONE_MEDIA: &[&str] = &["proxies", "lrf", "thumbs", "luts"];

fn json_or_500<T: Serialize>(r: anyhow::Result<T>) -> Response {
    match r {
        Ok(v) => axum::Json(v).into_response(),
        Err(e) => {
            tracing::warn!(error = %format!("{e:#}"), "phone api");
            (StatusCode::INTERNAL_SERVER_ERROR, "server error").into_response()
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DayEntry {
    pub date: String,
    pub clips: i64,
    pub duration_s: f64,
    pub summary: Option<String>,
    /// The day's first clip with a thumbnail sprite, for the list's poster.
    pub cover: Option<views::LibraryClip>,
}

/// `GET /m/api/days`: local dates with clips, newest first.
async fn days(State(st): State<Arc<MobileState>>) -> Response {
    json_or_500(day_list(&st).await)
}

async fn day_list(st: &MobileState) -> anyhow::Result<Vec<DayEntry>> {
    let rows = sqlx::query(
        "SELECT c.local_date AS date, count(*) AS n, coalesce(sum(c.duration_s), 0.0) AS secs,
            d.summary AS summary,
            (SELECT c2.id FROM clips c2 JOIN thumbs t ON t.clip_id = c2.id
             WHERE c2.local_date = c.local_date AND c2.deleted_at IS NULL
               AND c2.source_profile != 'demo'
             ORDER BY c2.start_utc, c2.id LIMIT 1) AS cover
         FROM clips c LEFT JOIN days d ON d.date = c.local_date
         WHERE c.deleted_at IS NULL AND c.source_profile != 'demo' AND c.local_date IS NOT NULL
         GROUP BY c.local_date ORDER BY c.local_date DESC",
    )
    .fetch_all(st.db.pool())
    .await?;
    let covers: Vec<i64> = rows
        .iter()
        .filter_map(|r| r.get::<Option<i64>, _>("cover"))
        .collect();
    let mut by_id: std::collections::HashMap<i64, views::LibraryClip> =
        views::library_clips_by_id(&st.db, &st.remote(), &covers)
            .await?
            .into_iter()
            .map(|c| (c.id, c))
            .collect();
    Ok(rows
        .iter()
        .map(|r| DayEntry {
            date: r.get("date"),
            clips: r.get("n"),
            duration_s: r.get("secs"),
            summary: r.get("summary"),
            cover: r
                .get::<Option<i64>, _>("cover")
                .and_then(|id| by_id.remove(&id)),
        })
        .collect())
}

/// `GET /m/api/day/{date}`: the day view without per-scene rows (the phone has no
/// timeline lanes).
async fn day(State(st): State<Arc<MobileState>>, Path(date): Path<String>) -> Response {
    if chrono::NaiveDate::parse_from_str(&date, "%Y-%m-%d").is_err() {
        return (StatusCode::BAD_REQUEST, "date must be YYYY-MM-DD").into_response();
    }
    json_or_500(views::day(&st.db, &st.remote(), &date).await.map(|mut d| {
        d.segments.clear();
        d
    }))
}

#[derive(Debug, Deserialize)]
pub struct ClipsQuery {
    date: Option<String>,
    /// `dlog`, `dlog2`, `hlg`, `rec709`.
    profile: Option<String>,
    offset: Option<usize>,
    limit: Option<usize>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClipPage {
    pub total: usize,
    pub clips: Vec<views::LibraryClip>,
    pub next_offset: Option<usize>,
}

/// `GET /m/api/clips?date=&profile=&offset=&limit=`: a page of clips, newest first
/// (default 60, at most 200). The phone never loads the whole library.
async fn clips(State(st): State<Arc<MobileState>>, Query(q): Query<ClipsQuery>) -> Response {
    json_or_500(clip_page(&st, q).await)
}

async fn clip_page(st: &MobileState, q: ClipsQuery) -> anyhow::Result<ClipPage> {
    let remote = st.remote();
    let all = match &q.date {
        Some(d) => {
            let mut v = views::day(&st.db, &remote, d).await?.clips;
            v.reverse();
            v
        }
        None => views::library(&st.db, &remote).await?,
    };
    let all: Vec<_> = all
        .into_iter()
        .filter(|c| q.profile.as_ref().is_none_or(|p| &c.color_profile == p))
        .collect();
    let total = all.len();
    let offset = q.offset.unwrap_or(0).min(total);
    let limit = q.limit.unwrap_or(60).clamp(1, 200);
    let clips: Vec<_> = all.into_iter().skip(offset).take(limit).collect();
    let end = offset + clips.len();
    Ok(ClipPage {
        total,
        clips,
        next_offset: (end < total).then_some(end),
    })
}

/// `GET /m/api/clip/{id}`: the grid row plus the detail (transcript, speakers, files).
async fn clip(State(st): State<Arc<MobileState>>, Path(id): Path<i64>) -> Response {
    let remote = st.remote();
    let r = async {
        let Some(row) = views::library_clip(&st.db, &remote, id).await? else {
            return Ok(None);
        };
        let detail = views::clip_detail(&st.db, &remote, id).await?;
        Ok::<_, anyhow::Error>(Some(serde_json::json!({ "clip": row, "detail": detail })))
    }
    .await;
    match r {
        Ok(None) => (StatusCode::NOT_FOUND, "no such clip").into_response(),
        r => json_or_500(r),
    }
}

/// `GET /m/api/looks`: LUT files and which one each profile's look resolves to.
async fn looks(State(st): State<Arc<MobileState>>) -> Response {
    let looks = st.looks.read().unwrap().clone();
    axum::Json(views::looks_view(&st.library, &looks)).into_response()
}

#[derive(Debug, Deserialize)]
pub struct SearchQuery {
    q: String,
    limit: Option<usize>,
    offset: Option<usize>,
}

/// `GET /m/api/search?q=&limit=&offset=`: the desktop's hybrid search (at most 50 a page).
async fn search(State(st): State<Arc<MobileState>>, Query(p): Query<SearchQuery>) -> Response {
    let mut req = dailies_search::SearchRequest::new(p.q);
    req.limit = Some(p.limit.unwrap_or(30).clamp(1, 50));
    req.offset = p.offset;
    json_or_500(st.engine.search(&st.db, &req).await)
}

/// `GET /m/media/{kind}/{name}`: like the desktop's `/media`, without a token (the
/// identity check already ran) and only for [`PHONE_MEDIA`].
async fn media(
    State(st): State<Arc<MobileState>>,
    Path((kind, name)): Path<(String, String)>,
    req: Request,
) -> Response {
    if !PHONE_MEDIA.contains(&kind.as_str()) {
        return (StatusCode::NOT_FOUND, "not served to the phone").into_response();
    }
    match crate::http::media_file(&st.library, &st.db, &kind, &name).await {
        Ok(p) => crate::http::serve_media(p, &kind, req).await,
        Err(r) => r.into_response(),
    }
}

// ---- phone exports (P12-T3, D81, D82) ----

/// `<library>/exports/phone`: where phone exports go (D82).
pub fn exports_dir(library: &dailies_core::Library) -> std::path::PathBuf {
    library.root().join("exports").join("phone")
}

/// Delete files in `dir` last modified more than `days` before `now`; returns how many.
pub fn sweep_exports(dir: &std::path::Path, days: u32, now: std::time::SystemTime) -> usize {
    let max_age = std::time::Duration::from_secs(days as u64 * 86_400);
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .filter(|e| {
            e.metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|m| now.duration_since(m).ok())
                .is_some_and(|age| age > max_age)
        })
        .filter(|e| std::fs::remove_file(e.path()).is_ok())
        .count()
}

/// `proxy` (1080p H.264 from the local proxy, fast) or `original` (native size up to
/// 2160p, HEVC, from the camera file, downloaded from the backup first if evicted).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ExportSource {
    Proxy,
    Original,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportBody {
    clip_id: i64,
    t0: Option<f64>,
    t1: Option<f64>,
    source: ExportSource,
    /// `standard`, `vivid` or `off`; absent = the clip's configured look.
    look: Option<String>,
}

/// The render a phone export asks for.
pub fn export_request(
    dir: std::path::PathBuf,
    title: &str,
    b: &ExportBody,
) -> dailies_edit::RenderRequest {
    use dailies_edit::{ClipRange, RenderRequest, Source, VideoCodec};
    let mut req = RenderRequest::clips(
        title,
        vec![ClipRange {
            clip_id: b.clip_id,
            t0: b.t0,
            t1: b.t1,
        }],
    );
    req.out_dir = Some(dir);
    req.native_size = true;
    req.look = b.look.clone();
    match b.source {
        ExportSource::Proxy => {
            req.source = Source::Draft;
            req.height = 1080;
            req.codec = VideoCodec::H264;
        }
        ExportSource::Original => {
            req.source = Source::Originals;
            req.height = 2160;
            req.codec = VideoCodec::Hevc;
        }
    }
    req
}

/// `POST /m/api/exports {"clipId", "t0"?, "t1"?, "source": "proxy"|"original", "look"?}`
/// → `202 {"exportId"}`. Poll `GET /m/api/exports/{id}`.
async fn export_start(
    State(st): State<Arc<MobileState>>,
    axum::Json(b): axum::Json<ExportBody>,
) -> Response {
    let Ok(Some(clip)) = views::library_clip(&st.db, "", b.clip_id).await else {
        return (StatusCode::NOT_FOUND, "no such clip").into_response();
    };
    let stem = clip
        .original_name
        .rsplit_once('.')
        .map_or(clip.original_name.as_str(), |(s, _)| s);
    let title = match b.source {
        ExportSource::Proxy => format!("{stem} (1080p)"),
        ExportSource::Original => stem.to_owned(),
    };
    let req = export_request(exports_dir(&st.library), &title, &b);
    let id = match st
        .editor
        .begin_render(
            &req,
            serde_json::json!({"phone": true, "phone_source": b.source}),
        )
        .await
    {
        Ok(id) => id,
        Err(e) => return (StatusCode::BAD_REQUEST, format!("{e:#}")).into_response(),
    };
    let ed = st.editor.clone();
    let task = tokio::spawn(async move {
        let r = ed.run_render(id, &req).await;
        ed.finish(id, &r).await;
    });
    st.running.lock().unwrap().insert(id, task.abort_handle());
    let st2 = st.clone();
    tokio::spawn(async move {
        let _ = task.await;
        st2.running.lock().unwrap().remove(&id);
    });
    (
        StatusCode::ACCEPTED,
        axum::Json(serde_json::json!({ "exportId": id })),
    )
        .into_response()
}

/// A phone export as the phone sees it: no absolute paths.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PhoneExport {
    pub export_id: i64,
    pub state: String,
    pub progress: Option<f64>,
    pub error: Option<String>,
    pub file_name: Option<String>,
    /// Whether the file is still there (exports are deleted after the retention, D82).
    pub available: bool,
    pub bytes: Option<u64>,
    pub width: Option<u64>,
    pub height: Option<u64>,
    pub codec: Option<String>,
    pub duration_s: Option<f64>,
    pub source: Option<ExportSource>,
    pub clip_id: Option<i64>,
    pub started_at: i64,
    pub finished_at: Option<i64>,
}

fn is_phone(o: &dailies_edit::Output) -> bool {
    o.kind == "render" && o.detail["phone"] == true
}

fn phone_export(o: &dailies_edit::Output) -> PhoneExport {
    let d = &o.detail;
    let path = o.path.as_deref().map(std::path::Path::new);
    PhoneExport {
        export_id: o.output_id,
        state: o.state.clone(),
        progress: o.progress,
        error: o.error.clone(),
        file_name: path
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned()),
        available: o.state == "done" && path.is_some_and(|p| p.is_file()),
        bytes: d["bytes"].as_u64(),
        width: d["width"].as_u64(),
        height: d["height"].as_u64(),
        codec: d["codec"].as_str().map(str::to_owned),
        duration_s: d["output_duration_s"].as_f64(),
        source: serde_json::from_value(d["phone_source"].clone()).ok(),
        clip_id: d["ranges"][0]["clip_id"].as_i64(),
        started_at: o.started_at,
        finished_at: o.finished_at,
    }
}

async fn phone_output(st: &MobileState, id: i64) -> Option<dailies_edit::Output> {
    st.editor.output(id).await.ok().flatten().filter(is_phone)
}

/// `GET /m/api/exports`: recent phone exports, newest first.
async fn export_list(State(st): State<Arc<MobileState>>) -> Response {
    json_or_500(st.editor.outputs(None, 200).await.map(|v| {
        v.iter()
            .filter(|o| is_phone(o))
            .take(30)
            .map(phone_export)
            .collect::<Vec<_>>()
    }))
}

/// `GET /m/api/exports/{id}`.
async fn export_get(State(st): State<Arc<MobileState>>, Path(id): Path<i64>) -> Response {
    match phone_output(&st, id).await {
        Some(o) => axum::Json(phone_export(&o)).into_response(),
        None => (StatusCode::NOT_FOUND, "no such export").into_response(),
    }
}

/// `DELETE /m/api/exports/{id}`: cancel a running export, or delete a finished one's file.
async fn export_delete(State(st): State<Arc<MobileState>>, Path(id): Path<i64>) -> Response {
    let Some(o) = phone_output(&st, id).await else {
        return (StatusCode::NOT_FOUND, "no such export").into_response();
    };
    let handle = st.running.lock().unwrap().remove(&id);
    if let Some(h) = handle {
        h.abort();
        // Recorded only if the render did not finish in the meantime.
        if st
            .editor
            .output(id)
            .await
            .ok()
            .flatten()
            .is_some_and(|o| o.state == "running")
        {
            st.editor
                .finish(id, &Err(anyhow::anyhow!("cancelled from the phone")))
                .await;
        }
    } else if let Some(p) = o.path.as_deref() {
        let p = std::path::Path::new(p);
        // Only ever files in the phone exports folder.
        if p.parent() == Some(exports_dir(&st.library).as_path()) {
            let _ = std::fs::remove_file(p);
        }
    }
    StatusCode::NO_CONTENT.into_response()
}

/// `GET /m/api/exports/{id}/file`: the MP4 (Range, `Content-Disposition: attachment`).
async fn export_file(
    State(st): State<Arc<MobileState>>,
    Path(id): Path<i64>,
    req: Request,
) -> Response {
    let Some(o) = phone_output(&st, id).await.filter(|o| o.state == "done") else {
        return (StatusCode::NOT_FOUND, "no such export").into_response();
    };
    let Some(path) = o.path.as_deref().map(std::path::PathBuf::from) else {
        return (StatusCode::NOT_FOUND, "no file").into_response();
    };
    if path.parent() != Some(exports_dir(&st.library).as_path()) || !path.is_file() {
        return (StatusCode::GONE, "this export was deleted").into_response();
    }
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "export.mp4".into());
    let mut resp = crate::http::serve_media(path, "exports", req).await;
    let h = resp.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static("video/mp4"));
    let ascii: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_graphic() && c != '"' && c != '\\' || c == ' ' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if let Ok(v) = HeaderValue::from_str(&format!("attachment; filename=\"{ascii}\"")) {
        h.insert(header::CONTENT_DISPOSITION, v);
    }
    resp
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EstimateQuery {
    clip_id: i64,
    t0: Option<f64>,
    t1: Option<f64>,
    source: ExportSource,
}

#[derive(Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Estimate {
    pub duration_s: f64,
    pub width: u32,
    pub height: u32,
    pub codec: &'static str,
    /// Rough output size from the encoder's target bitrate.
    pub bytes: u64,
    /// The original is only in the backup: this many bytes come down first.
    pub download_bytes: u64,
    /// A proxy export needs the proxy, which may not be encoded yet.
    pub ready: bool,
}

/// Output size and rough file size of an export, before starting it.
pub fn estimate(
    src: ExportSource,
    (w, h): (i64, i64),
    duration_s: f64,
) -> (u32, u32, &'static str, u64) {
    let (cap, codec, base) = match src {
        ExportSource::Proxy => (1080.0, "h264", 12.0),
        ExportSource::Original => (2160.0, "hevc", 8.0),
    };
    let (w, h) = (w.max(2) as f64, h.max(2) as f64);
    let k = (cap / w.min(h)).min(1.0);
    let (ow, oh) = (((w * k) as u32) / 2 * 2, ((h * k) as u32) / 2 * 2);
    let px = (ow as f64 * oh as f64 / (1920.0 * 1080.0)).max(0.25);
    let mbit = base * px + 0.192;
    (ow, oh, codec, (mbit * 1e6 / 8.0 * duration_s) as u64)
}

/// `GET /m/api/exports/estimate?clipId=&t0=&t1=&source=`: what the export sheet shows
/// before you start (size, codec, a download from the backup first).
async fn export_estimate(
    State(st): State<Arc<MobileState>>,
    Query(q): Query<EstimateQuery>,
) -> Response {
    let Ok(Some(c)) = views::library_clip(&st.db, "", q.clip_id).await else {
        return (StatusCode::NOT_FOUND, "no such clip").into_response();
    };
    let full = c.duration_s.unwrap_or(0.0);
    let t0 = q.t0.unwrap_or(0.0).clamp(0.0, full);
    let t1 = q.t1.unwrap_or(full).clamp(t0, full);
    let dims = match q.source {
        ExportSource::Proxy => (
            c.proxy_w.or(c.width).unwrap_or(1920),
            c.proxy_h.or(c.height).unwrap_or(1080),
        ),
        ExportSource::Original => (c.width.unwrap_or(1920), c.height.unwrap_or(1080)),
    };
    let (width, height, codec, bytes) = estimate(q.source, dims, t1 - t0);
    let download_bytes = if q.source == ExportSource::Original {
        sqlx::query_scalar::<_, i64>(
            "SELECT coalesce(sum(size), 0) FROM clip_files
             WHERE clip_id = ?1 AND role = 'original' AND local_state != 'present'",
        )
        .bind(q.clip_id)
        .fetch_one(st.db.pool())
        .await
        .unwrap_or(0) as u64
    } else {
        0
    };
    axum::Json(Estimate {
        duration_s: t1 - t0,
        width,
        height,
        codec,
        bytes,
        download_bytes,
        ready: q.source == ExportSource::Original || c.playable == "proxy",
    })
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estimates() {
        // 4K landscape original → 3840x2160 HEVC; proxy of it → 1920x1080 H.264.
        let (w, h, c, b) = estimate(ExportSource::Original, (3840, 2160), 10.0);
        assert_eq!((w, h, c), (3840, 2160, "hevc"));
        assert!((35_000_000..50_000_000).contains(&b), "{b}");
        let (w, h, c, _) = estimate(ExportSource::Proxy, (1920, 1080), 10.0);
        assert_eq!((w, h, c), (1920, 1080, "h264"));
        // Portrait keeps its shape; never upscaled.
        assert_eq!(
            estimate(ExportSource::Original, (2160, 3840), 1.0).0
                ..=estimate(ExportSource::Original, (2160, 3840), 1.0).1,
            2160..=3840
        );
        assert_eq!(estimate(ExportSource::Original, (1280, 720), 1.0).0, 1280);
    }

    #[test]
    fn sweep_deletes_only_old_files() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("old.mp4");
        let new = dir.path().join("new.mp4");
        std::fs::write(&old, b"x").unwrap();
        std::fs::write(&new, b"x").unwrap();
        let eight_days = std::time::Duration::from_secs(8 * 86_400);
        let f = std::fs::File::options().write(true).open(&old).unwrap();
        f.set_modified(std::time::SystemTime::now() - eight_days)
            .unwrap();
        drop(f);
        assert_eq!(
            sweep_exports(dir.path(), 7, std::time::SystemTime::now()),
            1
        );
        assert!(!old.exists() && new.exists());
        assert_eq!(
            sweep_exports(&dir.path().join("none"), 7, std::time::SystemTime::now()),
            0
        );
    }
}
