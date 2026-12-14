//! The `faces` stage (P6-T1): detect, track and embed faces in a clip's **proxy** (D17),
//! with the AI LUT applied (D16: models do badly on flat Log), at `faces.sample_fps`.
//!
//! One ffmpeg run decodes the sampled frames at proxy resolution (1080p) as RGB24 into a
//! pipe; a blocking worker scales each to the detector size (`faces.detect_size` on the
//! long side, 960 by default, which keeps a 32 px proxy face at 16 px), runs SCRFD, aligns
//! every face at least `faces.min_face_px` wide from the full-resolution frame and embeds it
//! with ArcFace, and feeds the tracker ([`super::track`]). Tracks and their detections
//! replace the clip's previous ones; each track's cover crop is written to
//! `frames/<clip>/faces/<track>.jpg` ([`ensure_thumbs`], also used to re-render them).

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Instant;

use anyhow::Context;
use async_trait::async_trait;
use dailies_core::sidecar;
use dailies_core::{ClipId, Config, Db, Library};
use dailies_jobs::{JobCtx, ResourceClass, Stage};
use dailies_media::ffmpeg::Tools;
use dailies_media::keyframes::ai_lut;
use dailies_media::lut::LutFile;
use serde_json::json;
use tokio::io::AsyncReadExt;

use super::model::{self, FaceDetector, FaceEmbedder, RawFace};
use super::track::{Detection, TrackParams, Tracker, summarise};
use super::{FaceModels, encode};

pub const FACES_RECIPE: &str = "face-v1";
/// Long side of a face cover crop.
pub const THUMB_PX: u32 = 128;

/// Proxy facts the stage needs: `(profile, tonemapped, width, height, fps, frames, duration)`.
type ProxyFacts = (String, i64, i64, i64, f64, Option<i64>, Option<f64>);

async fn proxy_facts(db: &Db, clip: ClipId) -> anyhow::Result<ProxyFacts> {
    sqlx::query_as(
        "SELECT c.color_profile, p.tonemapped, p.width, p.height, p.fps, p.frames, p.duration_s
         FROM clips c JOIN proxies p ON p.clip_id = c.id WHERE c.id = ?1",
    )
    .bind(clip)
    .fetch_optional(db.pool())
    .await?
    .with_context(|| format!("clip {clip} has no proxy"))
}

/// The ffmpeg video filter: the selected frames at full size, full range, LUT, RGB24.
fn frame_filter(select: &str, with_lut: bool) -> String {
    let colour = if with_lut {
        "format=rgb48le,lut3d=file=lut.cube:interp=tetrahedral,format=rgb24"
    } else {
        "format=rgb24"
    };
    format!("select={select},scale=w=iw:h=ih:in_range=tv:out_range=pc:flags=bicubic,{colour}")
}

/// Decode the proxy frames picked by `select` (an ffmpeg `select` expression) as RGB24
/// `w × h` and send each to `out` with its frame index (frames come out in order; `index`
/// maps the k-th output to its frame). Stops early when the receiver is gone.
#[allow(clippy::too_many_arguments)]
async fn decode_frames(
    tools: &Tools,
    proxy: &Path,
    work: &Path,
    select: &str,
    lut: Option<&LutFile>,
    w: usize,
    h: usize,
    index: &(dyn Fn(u64) -> u64 + Sync),
    out: tokio::sync::mpsc::Sender<(u64, Vec<u8>)>,
) -> anyhow::Result<u64> {
    std::fs::create_dir_all(work)?;
    if let Some(l) = lut {
        std::fs::copy(&l.path, work.join("lut.cube"))?;
    }
    std::fs::write(work.join("vf.txt"), frame_filter(select, lut.is_some()))?;
    let frame_bytes = w * h * 3;
    let mut last_err = None;
    for hwdec in [cfg!(windows), false] {
        let mut cmd = tokio::process::Command::new(&tools.ffmpeg);
        cmd.args(["-hide_banner", "-nostdin", "-v", "error"]);
        if hwdec {
            cmd.args(["-hwaccel", "d3d11va"]);
        }
        cmd.arg("-i")
            .arg(proxy)
            .args(["-an", "-/vf", "vf.txt", "-fps_mode", "passthrough"])
            .args(["-f", "rawvideo", "-pix_fmt", "rgb24", "pipe:1"])
            .current_dir(work)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        sidecar::no_console_window(&mut cmd);
        let mut child = cmd.spawn().context("starting ffmpeg")?;
        let mut stdout = child.stdout.take().expect("piped");
        let mut stderr = child.stderr.take().expect("piped");
        let err_task = tokio::spawn(async move {
            let mut b = Vec::new();
            let _ = stderr.read_to_end(&mut b).await;
            b
        });
        let mut k = 0u64;
        let mut stopped = false;
        loop {
            let mut buf = vec![0u8; frame_bytes];
            match stdout.read_exact(&mut buf).await {
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
                Err(e) => return Err(e.into()),
            }
            if out.send((index(k), buf)).await.is_err() {
                stopped = true;
                break;
            }
            k += 1;
        }
        if stopped {
            let _ = child.kill().await;
            return Ok(k);
        }
        let status = child.wait().await?;
        let err = err_task.await.unwrap_or_default();
        if status.success() {
            return Ok(k);
        }
        last_err = Some(anyhow::anyhow!(
            "ffmpeg frame decode of {} failed: {}",
            proxy.display(),
            String::from_utf8_lossy(&err).trim()
        ));
        // A hardware decode that produced frames already is not retried (they were used).
        if k > 0 {
            break;
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("not run")))
}

/// The detector input for a `w × h` frame: scaled so the long side is `size`, padded to
/// multiples of 32. Returns `(scale, scaled w, scaled h, padded w, padded h)`.
pub fn detector_geometry(w: usize, h: usize, size: u32) -> (f32, usize, usize, usize, usize) {
    let s = (size as f32 / w.max(h) as f32).min(1.0);
    let (sw, sh) = (
        ((w as f32 * s).round() as usize).max(1),
        ((h as f32 * s).round() as usize).max(1),
    );
    (s, sw, sh, sw.div_ceil(32) * 32, sh.div_ceil(32) * 32)
}

/// Per-frame detection: detect, align (faces at least `min_face_px` wide), quality, the
/// screen test. Returns the detections in proxy pixels (no embeddings yet) and the aligned
/// RGB crop of each face big enough to embed.
pub fn detect_frame(
    det: &dyn FaceDetector,
    rgb: &[u8],
    (w, h): (usize, usize),
    t: f64,
    frame: u64,
    cfg: &dailies_core::config::FacesConfig,
) -> anyhow::Result<Vec<(Detection, Option<Vec<u8>>)>> {
    let (s, sw, sh, pw, ph) = detector_geometry(w, h, cfg.detect_size);
    let small = if s < 1.0 {
        model::downscale(rgb, w, h, sw, sh)
    } else {
        rgb.to_vec()
    };
    let mut canvas = vec![0u8; pw * ph * 3];
    for y in 0..sh {
        canvas[y * pw * 3..y * pw * 3 + sw * 3]
            .copy_from_slice(&small[y * sw * 3..(y + 1) * sw * 3]);
    }
    let found: Vec<RawFace> = det.detect(&canvas, pw, ph, cfg.min_score)?;
    if found.is_empty() {
        return Ok(Vec::new());
    }
    let gray = model::luma(&canvas);
    let mut out = Vec::new();
    for f in &found {
        let screen = model::in_frame_rect(&gray, pw, ph, &f.bbox);
        let p = f.scaled(1.0 / s);
        let width = p.width();
        let crop = (width >= cfg.min_face_px as f32).then(|| model::align(rgb, w, h, &p.kps));
        let crop_luma = crop.as_deref().map(model::luma);
        let q = model::quality(width, &p.kps, p.score, crop_luma.as_deref());
        out.push((
            Detection {
                t,
                frame,
                bbox: p.bbox,
                kps: p.kps,
                score: p.score,
                quality: q,
                emb: None,
                crop: crop_luma,
                screen,
                shape: model::landmark_shape(&p.kps),
                mouth: None,
                texture: None,
            },
            crop,
        ));
    }
    Ok(out)
}

/// Embed the detections `want` marks (in one batch). Returns how many.
pub fn embed_wanted(
    rec: &dyn FaceEmbedder,
    dets: &mut [(Detection, Option<Vec<u8>>)],
    want: &[bool],
) -> anyhow::Result<usize> {
    let idx: Vec<usize> = (0..dets.len())
        .filter(|&i| want[i] && dets[i].1.is_some())
        .collect();
    if idx.is_empty() {
        return Ok(0);
    }
    let crops: Vec<Vec<u8>> = idx.iter().map(|&i| dets[i].1.clone().unwrap()).collect();
    let embs = rec.embed(&crops)?;
    for (i, e) in idx.iter().zip(embs) {
        dets[*i].0.emb = Some(e);
    }
    Ok(idx.len())
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct FacesReport {
    pub frames: u64,
    pub detections: usize,
    pub embedded: usize,
    pub tracks: usize,
    pub small_tracks: usize,
    pub suspect_tracks: usize,
    pub smallest_embedded_px: Option<f32>,
    pub smallest_detected_px: Option<f32>,
    pub detect_s: f64,
    pub seconds: f64,
}

/// Detect, track and embed the faces of one clip and store them (replacing the clip's
/// previous tracks). Shared by the stage and tests.
pub async fn detect_clip(
    models: &FaceModels,
    config: &Config,
    db: &Db,
    library: &Library,
    clip: ClipId,
    work: &Path,
    version: &str,
) -> anyhow::Result<FacesReport> {
    let started = Instant::now();
    let (profile, tonemapped, w, h, fps, _frames, _dur) = proxy_facts(db, clip).await?;
    let proxy = library.proxy_path(clip);
    anyhow::ensure!(proxy.is_file(), "proxy file missing: {}", proxy.display());
    let fps = if fps > 0.0 { fps } else { 30.0 };
    let fc = config.faces.clone();
    let step = ((fps / fc.sample_fps).round() as u64).max(1);
    let lut = ai_lut(library, &config.looks, &profile, tonemapped == 1);
    let (det, rec) = models.load().await?;
    let (w, h) = (w as usize, h as usize);
    let (tx, mut rx) = tokio::sync::mpsc::channel::<(u64, Vec<u8>)>(2);
    let fc2 = fc.clone();
    let worker = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        let mut tracker = Tracker::new(TrackParams::default());
        let mut rep = FacesReport::default();
        // Cover crops of every detection (a few KB each), so the best one of each track
        // can be written without decoding the proxy again.
        let mut thumbs: HashMap<(u64, [i32; 4]), Vec<u8>> = HashMap::new();
        let mut detect = std::time::Duration::ZERO;
        while let Some((n, rgb)) = rx.blocking_recv() {
            let t = n as f64 / fps;
            let t0 = Instant::now();
            let mut found = detect_frame(det.as_ref(), &rgb, (w, h), t, n, &fc2)?;
            for (d, _) in &found {
                let b = d.bbox;
                let xywh = [
                    b[0] as f64,
                    b[1] as f64,
                    (b[2] - b[0]) as f64,
                    (b[3] - b[1]) as f64,
                ];
                if let Ok(j) = crop_thumb(&rgb, w, h, &xywh, THUMB_PX) {
                    thumbs.insert((n, bbox_key(&b)), j);
                }
            }
            let only: Vec<Detection> = found.iter().map(|x| x.0.clone()).collect();
            let want = tracker.wants_embedding(t, &only);
            embed_wanted(rec.as_ref(), &mut found, &want)?;
            detect += t0.elapsed();
            rep.frames += 1;
            rep.detections += found.len();
            let dets: Vec<Detection> = found.into_iter().map(|x| x.0).collect();
            for d in &dets {
                let px = d.width();
                rep.smallest_detected_px = Some(rep.smallest_detected_px.map_or(px, |m| m.min(px)));
                if d.emb.is_some() {
                    rep.embedded += 1;
                    rep.smallest_embedded_px =
                        Some(rep.smallest_embedded_px.map_or(px, |m| m.min(px)));
                }
            }
            tracker.push(t, dets);
        }
        rep.detect_s = detect.as_secs_f64();
        Ok((tracker.finish(), rep, thumbs))
    });
    let tools = Tools::locate(config)?;
    let select = format!("not(mod(n\\,{step}))");
    let decoded = decode_frames(
        &tools,
        &proxy,
        work,
        &select,
        lut.as_ref(),
        w,
        h,
        &|k| k * step,
        tx,
    )
    .await;
    let (tracks, mut rep, thumbs) = worker.await??;
    decoded?;

    // Store: the clip's old tracks go (cascades to detections, candidates, evidence).
    // No file I/O inside the write transaction: it holds the library's write lock, and
    // ingest and the other stages wait on it. Crops are written after the commit.
    let model_id = rec_model_id(models);
    let faces_dir = library.frames_dir(clip).join("faces");
    let mut crops: Vec<(i64, String, &Vec<u8>)> = Vec::new();
    let mut txn = db.pool().begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query("DELETE FROM face_tracks WHERE clip_id = ?1")
        .bind(clip)
        .execute(&mut *txn)
        .await?;
    for dets in &tracks {
        let s = summarise(dets, fc.sample_fps, fc.min_face_px as f32);
        let b = &dets[s.best];
        rep.tracks += 1;
        rep.small_tracks += s.small as usize;
        rep.suspect_tracks += s.suspect.is_some() as usize;
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO face_tracks (clip_id, t0, t1, detections, embedded, max_w, quality, small,
                suspect, motion, mouth, best_t, best_frame, best_bbox, embedding_mean,
                embedding_model, pipeline_version)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)
             RETURNING id",
        )
        .bind(clip)
        .bind(r3(s.t0))
        .bind(r3(s.t1))
        .bind(s.detections as i64)
        .bind(s.embedded as i64)
        .bind(r1(s.max_w as f64))
        .bind(r3(s.quality as f64))
        .bind(s.small as i64)
        .bind(s.suspect)
        .bind(s.motion.map(|v| r3(v as f64)))
        .bind(s.mouth.map(|v| r3(v as f64)))
        .bind(r3(b.t))
        .bind(b.frame as i64)
        .bind(bbox_json(&b.bbox).to_string())
        .bind(s.embedding.as_deref().map(encode))
        .bind(s.embedding.as_ref().map(|_| model_id.clone()))
        .bind(version)
        .fetch_one(&mut *txn)
        .await?;
        if let Some(j) = thumbs.get(&(b.frame, bbox_key(&b.bbox))) {
            crops.push((id, thumb_rel_path(clip, id), j));
        }
        for d in dets {
            sqlx::query(
                "INSERT INTO face_detections (track_id, t, frame, bbox, kps, score, quality, mouth)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )
            .bind(id)
            .bind(r3(d.t))
            .bind(d.frame as i64)
            .bind(bbox_json(&d.bbox).to_string())
            .bind(json!(d.kps.map(|p| [r1(p[0] as f64), r1(p[1] as f64)])).to_string())
            .bind(r3(d.score as f64))
            .bind(r3(d.quality.quality as f64))
            .bind(d.mouth.map(|m| r3(m as f64)))
            .execute(&mut *txn)
            .await?;
        }
    }
    txn.commit().await?;
    // Old cover crops of re-made tracks are stale.
    let _ = std::fs::remove_dir_all(&faces_dir);
    std::fs::create_dir_all(&faces_dir)?;
    let mut written = Vec::with_capacity(crops.len());
    for (id, rel, j) in crops {
        std::fs::write(library.join_relative(&rel)?, j)?;
        written.push((id, rel));
    }
    if !written.is_empty() {
        let mut txn = db.pool().begin_with("BEGIN IMMEDIATE").await?;
        for (id, rel) in &written {
            sqlx::query("UPDATE face_tracks SET best_thumb = ?1 WHERE id = ?2")
                .bind(rel)
                .bind(id)
                .execute(&mut *txn)
                .await?;
        }
        txn.commit().await?;
    }
    // Any crop that couldn't be kept is rendered from the proxy.
    ensure_thumbs(config, db, library, clip).await?;
    rep.seconds = started.elapsed().as_secs_f64();
    Ok(rep)
}

fn bbox_key(b: &[f32; 4]) -> [i32; 4] {
    b.map(|v| (v * 4.0).round() as i32)
}

fn rec_model_id(models: &FaceModels) -> String {
    models.recognizer_id()
}

fn bbox_json(b: &[f32; 4]) -> serde_json::Value {
    json!([
        r1(b[0] as f64),
        r1(b[1] as f64),
        r1((b[2] - b[0]) as f64),
        r1((b[3] - b[1]) as f64)
    ])
}

fn r1(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}
fn r3(x: f64) -> f64 {
    (x * 1000.0).round() / 1000.0
}

/// `frames/<clip>/faces/<track>.jpg`.
pub fn thumb_rel_path(clip: ClipId, track: i64) -> String {
    format!("frames/{clip}/faces/{track}.jpg")
}

/// A square crop around `[x, y, w, h]` (1.6× the face), clamped to the frame, scaled to
/// `px` and JPEG-encoded.
pub fn crop_thumb(
    rgb: &[u8],
    w: usize,
    h: usize,
    bbox: &[f64; 4],
    px: u32,
) -> anyhow::Result<Vec<u8>> {
    let side = (bbox[2].max(bbox[3]) * 1.6).max(8.0).min(w.min(h) as f64);
    let cx = bbox[0] + bbox[2] / 2.0;
    let cy = bbox[1] + bbox[3] / 2.0;
    let x0 = (cx - side / 2.0).clamp(0.0, w as f64 - side) as usize;
    let y0 = (cy - side / 2.0).clamp(0.0, h as f64 - side) as usize;
    let s = side as usize;
    let mut sq = Vec::with_capacity(s * s * 3);
    for y in y0..y0 + s {
        sq.extend_from_slice(&rgb[(y * w + x0) * 3..(y * w + x0 + s) * 3]);
    }
    let out = (px as usize).min(s.max(1));
    let small = model::downscale(&sq, s, s, out, out);
    let img = image::RgbImage::from_raw(out as u32, out as u32, small).context("thumb buffer")?;
    let mut bytes = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, 85).encode_image(&img)?;
    Ok(bytes)
}

/// Write the missing cover crops of a clip's face tracks (one decode of the frames they
/// need) and record their paths. Returns how many were written.
pub async fn ensure_thumbs(
    config: &Config,
    db: &Db,
    library: &Library,
    clip: ClipId,
) -> anyhow::Result<usize> {
    let rows: Vec<(i64, i64, String, Option<String>)> = sqlx::query_as(
        "SELECT id, best_frame, best_bbox, best_thumb FROM face_tracks
         WHERE clip_id = ?1 AND best_frame IS NOT NULL AND best_bbox IS NOT NULL ORDER BY id",
    )
    .bind(clip)
    .fetch_all(db.pool())
    .await?;
    let missing: Vec<(i64, u64, [f64; 4])> = rows
        .into_iter()
        .filter(|(id, _, _, p)| {
            let rel = p.clone().unwrap_or_else(|| thumb_rel_path(clip, *id));
            library
                .join_relative(&rel)
                .map(|p| !p.is_file())
                .unwrap_or(true)
        })
        .filter_map(|(id, f, b, _)| {
            let v: Vec<f64> = serde_json::from_str(&b).ok()?;
            (v.len() == 4).then(|| (id, f as u64, [v[0], v[1], v[2], v[3]]))
        })
        .collect();
    if missing.is_empty() {
        return Ok(0);
    }
    let (profile, tonemapped, w, h, ..) = proxy_facts(db, clip).await?;
    let proxy = library.proxy_path(clip);
    anyhow::ensure!(proxy.is_file(), "proxy file missing: {}", proxy.display());
    let lut = ai_lut(library, &config.looks, &profile, tonemapped == 1);
    let mut by_frame: BTreeMap<u64, Vec<(i64, [f64; 4])>> = BTreeMap::new();
    for (id, f, b) in &missing {
        by_frame.entry(*f).or_default().push((*id, *b));
    }
    let frames: Vec<u64> = by_frame.keys().copied().collect();
    let select = frames
        .iter()
        .map(|n| format!("eq(n\\,{n})"))
        .collect::<Vec<_>>()
        .join("+");
    let work = library.tmp_dir().join(format!(
        "facethumbs-{clip}-{}",
        dailies_core::fsutil::random_token()
    ));
    let tools = Tools::locate(config)?;
    let dir = library.frames_dir(clip).join("faces");
    std::fs::create_dir_all(&dir)?;
    let (w, h) = (w as usize, h as usize);
    let mut written: Vec<(i64, String)> = Vec::new();
    let mut err: Option<anyhow::Error> = None;
    let (tx, mut rx) = tokio::sync::mpsc::channel::<(u64, Vec<u8>)>(2);
    let consume = async {
        while let Some((n, rgb)) = rx.recv().await {
            for (id, b) in by_frame.get(&n).into_iter().flatten() {
                let rel = thumb_rel_path(clip, *id);
                let res = crop_thumb(&rgb, w, h, b, THUMB_PX).and_then(|j| {
                    let p: PathBuf = library.join_relative(&rel)?;
                    std::fs::write(&p, j)?;
                    Ok(())
                });
                match res {
                    Ok(()) => written.push((*id, rel)),
                    Err(e) => err = Some(e),
                }
            }
        }
    };
    let index = |k: u64| frames.get(k as usize).copied().unwrap_or(u64::MAX);
    let (r, ()) = tokio::join!(
        decode_frames(
            &tools,
            &proxy,
            &work,
            &select,
            lut.as_ref(),
            w,
            h,
            &index,
            tx,
        ),
        consume
    );
    let _ = std::fs::remove_dir_all(&work);
    r?;
    if let Some(e) = err {
        return Err(e);
    }
    for (id, rel) in &written {
        sqlx::query("UPDATE face_tracks SET best_thumb = ?1 WHERE id = ?2")
            .bind(rel)
            .bind(id)
            .execute(db.pool())
            .await?;
    }
    Ok(written.len())
}

/// The `faces` stage.
pub struct FacesStage {
    config: Config,
    models: Arc<FaceModels>,
}

impl FacesStage {
    pub fn new(config: &Config, models: Arc<FaceModels>) -> Self {
        Self {
            config: config.clone(),
            models,
        }
    }
}

#[async_trait]
impl Stage for FacesStage {
    fn name(&self) -> &'static str {
        dailies_core::stage_names::FACES
    }
    fn version(&self) -> String {
        let f = &self.config.faces;
        format!(
            "{FACES_RECIPE}+det:{}+rec:{}+fps{}+sz{}+min{}+sc{}",
            self.models.detector_id(),
            self.models.recognizer_id(),
            f.sample_fps,
            f.detect_size,
            f.min_face_px,
            f.min_score
        )
    }
    fn deps(&self) -> &'static [&'static str] {
        &[dailies_core::stage_names::PROXY]
    }
    fn resource_class(&self) -> ResourceClass {
        ResourceClass::Cpu
    }
    fn applies_to(&self, _source_profile: &str) -> bool {
        self.models.available()
    }
    fn max_attempts(&self) -> i64 {
        3
    }
    async fn run(&self, ctx: &JobCtx) -> anyhow::Result<()> {
        let work = ctx.temp_path("faces");
        let _ = std::fs::remove_dir_all(&work);
        let r = detect_clip(
            &self.models,
            &self.config,
            &ctx.db,
            &ctx.library,
            ctx.clip_id,
            &work,
            &ctx.pipeline_version,
        )
        .await;
        let _ = std::fs::remove_dir_all(&work);
        let r = r?;
        tracing::info!(
            clip = ctx.clip_id,
            frames = r.frames,
            detections = r.detections,
            embedded = r.embedded,
            tracks = r.tracks,
            small = r.small_tracks,
            suspect = r.suspect_tracks,
            detect_s = r.detect_s,
            seconds = r.seconds,
            "faces"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detector_input_keeps_the_aspect() {
        assert_eq!(
            detector_geometry(1920, 1080, 960),
            (0.5, 960, 540, 960, 544)
        );
        assert_eq!(
            detector_geometry(1080, 1920, 960),
            (0.5, 540, 960, 544, 960)
        );
        // Never upscaled.
        assert_eq!(detector_geometry(640, 360, 960), (1.0, 640, 360, 640, 384));
    }

    #[test]
    fn filter_text() {
        assert_eq!(
            frame_filter("not(mod(n\\,10))", true),
            "select=not(mod(n\\,10)),scale=w=iw:h=ih:in_range=tv:out_range=pc:flags=bicubic,format=rgb48le,lut3d=file=lut.cube:interp=tetrahedral,format=rgb24"
        );
    }

    #[test]
    fn thumbs_are_square_and_inside() {
        let (w, h) = (200usize, 100usize);
        let rgb = vec![128u8; w * h * 3];
        let j = crop_thumb(&rgb, w, h, &[180.0, 80.0, 30.0, 30.0], 64).unwrap();
        let img = image::load_from_memory(&j).unwrap();
        assert_eq!((img.width(), img.height()), (48, 48));
    }
}
