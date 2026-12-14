//! The `segment` stage (P5-T1): cut every clip into scenes, on the **proxy** (D17).
//!
//! The proxy is decoded at `vision.segment_sample_fps` (every `step`-th frame, by frame
//! index) into 64×36 RGB thumbnails. Each sample becomes a small feature vector (a 16-bin
//! histogram per channel plus an 8×4 luma grid), and:
//!
//! 1. **Hard cuts** are frame-to-frame jumps that are large in absolute terms *and*
//!    several times the local median and twice their neighbours (so a fast pan or a fade
//!    doesn't count). Pocket clips are
//!    single takes, so these are rare; they matter for imported or edited footage.
//! 2. Each shot longer than `segment_max_s`, or containing a content change, is **split
//!    recursively** at the sample that best separates the mean features of the two sides
//!    (binary segmentation; the score is weighted towards the middle, so a static take
//!    becomes even pieces). A shot over the maximum is always split; a shorter one only when
//!    the two sides differ by more than `segment_change`. No piece gets shorter than
//!    `segment_min_s`.
//!
//! Segments are stored by proxy frame index `[f0, f1)` and time (`t = f / fps`), so the
//! keyframe and caption stages and the UI agree on frames (P0-T5).

use std::path::Path;

use anyhow::Context;
use async_trait::async_trait;
use dailies_core::config::VisionConfig;
use dailies_core::{Config, Db};
use dailies_jobs::{JobCtx, ResourceClass, Stage};

use crate::ffmpeg::{self, Tools};

pub const SEGMENT_RECIPE: &str = "seg-v2";
pub const SAMPLE_W: usize = 64;
pub const SAMPLE_H: usize = 36;
const BINS: usize = 16;
const GRID_W: usize = 8;
const GRID_H: usize = 4;
pub const FEATURE_DIM: usize = 3 * BINS + GRID_W * GRID_H;
/// A frame-to-frame distance above this (and above `CUT_RATIO` × the local median) is a
/// hard cut.
const CUT_ABS: f32 = 0.45;
const CUT_RATIO: f32 = 4.0;

/// Feature vector of one `SAMPLE_W`×`SAMPLE_H` RGB24 frame: per-channel histograms (each
/// summing to 1) and the mean luma of an 8×4 grid (0..1).
pub fn features(rgb: &[u8]) -> Vec<f32> {
    let n = SAMPLE_W * SAMPLE_H;
    debug_assert_eq!(rgb.len(), n * 3);
    let mut f = vec![0f32; FEATURE_DIM];
    let mut grid = [0f32; GRID_W * GRID_H];
    let mut count = [0f32; GRID_W * GRID_H];
    for (i, px) in rgb.as_chunks::<3>().0.iter().enumerate().take(n) {
        for c in 0..3 {
            f[c * BINS + px[c] as usize * BINS / 256] += 1.0;
        }
        let (x, y) = (i % SAMPLE_W, i / SAMPLE_W);
        let g = (y * GRID_H / SAMPLE_H) * GRID_W + x * GRID_W / SAMPLE_W;
        grid[g] += (0.299 * px[0] as f32 + 0.587 * px[1] as f32 + 0.114 * px[2] as f32) / 255.0;
        count[g] += 1.0;
    }
    for v in &mut f[..3 * BINS] {
        *v /= n as f32;
    }
    for g in 0..GRID_W * GRID_H {
        f[3 * BINS + g] = grid[g] / count[g].max(1.0);
    }
    f
}

/// Distance between two feature vectors (or means of them), 0..2: half the histogram L1
/// averaged over channels, plus the mean absolute luma-grid difference.
pub fn distance(a: &[f32], b: &[f32]) -> f32 {
    let hist: f32 = a[..3 * BINS]
        .iter()
        .zip(&b[..3 * BINS])
        .map(|(x, y)| (x - y).abs())
        .sum::<f32>()
        / 6.0;
    let grid: f32 = a[3 * BINS..]
        .iter()
        .zip(&b[3 * BINS..])
        .map(|(x, y)| (x - y).abs())
        .sum::<f32>()
        / (GRID_W * GRID_H) as f32;
    hist + grid
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Params {
    pub max_s: f64,
    pub min_s: f64,
    pub change: f32,
}

impl Params {
    pub fn from_config(v: &VisionConfig) -> Self {
        Self {
            max_s: v.segment_max_s,
            min_s: v.segment_min_s,
            change: v.segment_change,
        }
    }
}

/// One planned segment: proxy frames `[f0, f1)`.
#[derive(Debug, Clone, PartialEq)]
pub struct Planned {
    pub f0: u64,
    pub f1: u64,
    /// `shot` (a whole shot) or `scene` (part of a longer shot).
    pub kind: &'static str,
    /// Why it starts where it does: `start`, `cut`, `change` or `max`.
    pub boundary: &'static str,
}

/// Plan segments for a clip of `frames` frames at `fps`, from features sampled at frames
/// `0, step, 2·step, …` (`feats[k]` is frame `k·step`).
pub fn plan(feats: &[Vec<f32>], step: u64, frames: u64, fps: f64, p: &Params) -> Vec<Planned> {
    let frames = frames.max(1);
    if feats.len() < 2 {
        return vec![Planned {
            f0: 0,
            f1: frames,
            kind: "shot",
            boundary: "start",
        }];
    }
    let n = feats.len();
    // Frame of sample k, and the frame where a boundary *before* sample k falls.
    let frame_of = |k: usize| (k as u64 * step).min(frames);
    let secs = |k0: usize, k1: usize| (frame_of(k1) - frame_of(k0)) as f64 / fps;
    let min_samples = ((p.min_s * fps / step as f64).ceil() as usize).max(1);

    // 1. Hard cuts.
    let diffs: Vec<f32> = (1..n).map(|k| distance(&feats[k - 1], &feats[k])).collect();
    let half = ((2.0 * fps / step as f64).round() as usize).max(2);
    let mut cuts = vec![0usize];
    for k in 1..n {
        let d = diffs[k - 1];
        if d < CUT_ABS {
            continue;
        }
        let lo = k.saturating_sub(half).max(1);
        let hi = (k + half).min(n - 1);
        let mut around: Vec<f32> = (lo..=hi)
            .filter(|&j| j != k)
            .map(|j| diffs[j - 1])
            .collect();
        around.sort_by(f32::total_cmp);
        let median = around.get(around.len() / 2).copied().unwrap_or(0.0);
        // A cut is one isolated jump; a fast pan or a fade changes several samples in a row.
        let prev = if k >= 2 { diffs[k - 2] } else { 0.0 };
        let next = diffs.get(k).copied().unwrap_or(0.0);
        let neighbours = prev.max(next);
        if d >= CUT_RATIO * median.max(0.02) && d >= 2.0 * neighbours {
            cuts.push(k);
        }
    }
    cuts.push(n);

    // Prefix sums of the features for O(dim) means.
    let dim = feats[0].len();
    let mut prefix = vec![vec![0f32; dim]; n + 1];
    for k in 0..n {
        for d in 0..dim {
            prefix[k + 1][d] = prefix[k][d] + feats[k][d];
        }
    }
    let mean = |a: usize, b: usize| -> Vec<f32> {
        let len = (b - a).max(1) as f32;
        (0..dim)
            .map(|d| (prefix[b][d] - prefix[a][d]) / len)
            .collect()
    };

    // 2. Recursive split of each shot: boundaries as sample indices with a reason.
    fn split(
        a: usize,
        b: usize,
        out: &mut Vec<(usize, &'static str)>,
        ctx: &dyn Fn(usize, usize) -> Option<(usize, &'static str)>,
    ) {
        if let Some((k, why)) = ctx(a, b) {
            split(a, k, out, ctx);
            out.push((k, why));
            split(k, b, out, ctx);
        }
    }
    let best_split = |a: usize, b: usize| -> Option<(usize, &'static str)> {
        let len = secs(a, b);
        if b - a < 2 * min_samples {
            return None;
        }
        let forced = len > p.max_s;
        let mut best: Option<(usize, f32)> = None;
        for k in a + min_samples..=b - min_samples {
            // The distance between the two sides' means, weighted by 2·sqrt(fL·fR): the
            // mean of a few frames next to an edge differs by chance alone, which would
            // otherwise cut minimum-length slivers off every long take (measured on
            // 0011/0012/0013 before the weight: 4 s pieces at the ends).
            let f = (k - a) as f32 / (b - a) as f32;
            let score = distance(&mean(a, k), &mean(k, b)) * 2.0 * (f * (1.0 - f)).sqrt();
            if best.is_none_or(|(_, s)| score > s) {
                best = Some((k, score));
            }
        }
        let (k, score) = best?;
        if score > p.change {
            Some((k, "change"))
        } else if forced {
            Some((k, "max"))
        } else {
            None
        }
    };
    let mut out = Vec::new();
    for w in cuts.windows(2) {
        let (a, b) = (w[0], w[1]);
        let mut inner = Vec::new();
        split(a, b, &mut inner, &best_split);
        let shot_kind = if inner.is_empty() { "shot" } else { "scene" };
        let mut starts = vec![(a, if a == 0 { "start" } else { "cut" })];
        starts.extend(inner);
        for (i, (k, why)) in starts.iter().enumerate() {
            let end = starts.get(i + 1).map(|s| s.0).unwrap_or(b);
            out.push(Planned {
                f0: frame_of(*k),
                f1: if end == n { frames } else { frame_of(end) },
                kind: shot_kind,
                boundary: why,
            });
        }
    }
    out.retain(|s| s.f1 > s.f0);
    out
}

/// Sample the proxy: every `step`-th frame as 64×36 RGB24, written to `out` (raw).
pub fn sample_args(proxy: &Path, step: u64, hwdec: bool, out: &str) -> Vec<String> {
    let mut a: Vec<String> = vec!["-y".into()];
    if hwdec {
        a.extend(["-hwaccel", "d3d11va"].map(String::from));
    }
    a.extend([
        "-i".into(),
        proxy.to_string_lossy().into_owned(),
        "-an".into(),
        "-vf".into(),
        format!(
            "select=not(mod(n\\,{step})),scale={SAMPLE_W}:{SAMPLE_H}:in_range=tv:out_range=pc:flags=area,format=rgb24"
        ),
        "-fps_mode".into(),
        "passthrough".into(),
        "-f".into(),
        "rawvideo".into(),
        out.into(),
    ]);
    a
}

/// `(width, height, fps, frames, duration)` of a clip's proxy.
type ProxyRow = (i64, i64, f64, Option<i64>, Option<f64>);

pub struct SegmentStage {
    config: Config,
}

impl SegmentStage {
    pub fn new(config: &Config) -> Self {
        Self {
            config: config.clone(),
        }
    }
}

/// Delete a clip's segments and every vector stored for them (vectors use the segment id
/// as rowid, in `vec.*` tables of kind `segment_text`/`segment_image`).
pub async fn delete_segments(db: &Db, clip: i64) -> anyhow::Result<()> {
    replace_segments(db, clip, &[], 30.0, "").await
}

/// Replace a clip's segments with `planned`, dropping the old ones' vectors, in one write
/// transaction. `BEGIN IMMEDIATE` takes the write lock up front: a deferred transaction
/// that first reads (the `IN (SELECT ...)` below) and then writes has to upgrade its lock,
/// and SQLite fails that upgrade with SQLITE_BUSY at once instead of waiting out the busy
/// timeout when another connection (ingest, another stage) is writing.
pub async fn replace_segments(
    db: &Db,
    clip: i64,
    planned: &[Planned],
    fps: f64,
    pipeline_version: &str,
) -> anyhow::Result<()> {
    let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM vec.vec_tables WHERE kind IN ('segment_text', 'segment_image')",
    )
    .fetch_all(&mut *tx)
    .await?;
    for t in tables {
        // Names come from `vec_table_name` ([a-z0-9_] only).
        sqlx::query(&format!(
            "DELETE FROM vec.{t} WHERE rowid IN (SELECT id FROM segments WHERE clip_id = ?1)"
        ))
        .bind(clip)
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query("DELETE FROM segments WHERE clip_id = ?1")
        .bind(clip)
        .execute(&mut *tx)
        .await?;
    for (i, s) in planned.iter().enumerate() {
        sqlx::query(
            "INSERT INTO segments (clip_id, idx, t0, t1, f0, f1, kind, boundary, pipeline_version)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        )
        .bind(clip)
        .bind(i as i64)
        .bind(s.f0 as f64 / fps)
        .bind(s.f1 as f64 / fps)
        .bind(s.f0 as i64)
        .bind(s.f1 as i64)
        .bind(s.kind)
        .bind(s.boundary)
        .bind(pipeline_version)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

#[async_trait]
impl Stage for SegmentStage {
    fn name(&self) -> &'static str {
        dailies_core::stage_names::SEGMENT
    }
    fn version(&self) -> String {
        let v = &self.config.vision;
        format!(
            "{SEGMENT_RECIPE}+max{}min{}fps{}ch{}",
            v.segment_max_s, v.segment_min_s, v.segment_sample_fps, v.segment_change
        )
    }
    fn deps(&self) -> &'static [&'static str] {
        &[dailies_core::stage_names::PROXY]
    }
    fn resource_class(&self) -> ResourceClass {
        ResourceClass::Cpu
    }
    fn applies_to(&self, _source_profile: &str) -> bool {
        self.config.vision.enabled
    }
    async fn run(&self, ctx: &JobCtx) -> anyhow::Result<()> {
        let started = std::time::Instant::now();
        let (_w, _h, fps, frames, dur): ProxyRow = sqlx::query_as(
            "SELECT width, height, fps, frames, duration_s FROM proxies WHERE clip_id = ?1",
        )
        .bind(ctx.clip_id)
        .fetch_optional(ctx.db.pool())
        .await?
        .with_context(|| format!("clip {} has no proxy", ctx.clip_id))?;
        let proxy = ctx.library.proxy_path(ctx.clip_id);
        anyhow::ensure!(proxy.is_file(), "proxy file missing: {}", proxy.display());
        let fps = if fps > 0.0 { fps } else { 30.0 };
        let dur = dur.unwrap_or(0.0);
        let frames = frames.unwrap_or(0).max((dur * fps).round() as i64).max(1) as u64;
        let step = ((fps / self.config.vision.segment_sample_fps).round() as u64).max(1);

        let work = ctx.temp_path("segment");
        std::fs::create_dir_all(&work)?;
        let tools = Tools::locate(&self.config)?;
        let mut result = Err(anyhow::anyhow!("not run"));
        for hwdec in [cfg!(windows), false] {
            let args = sample_args(&proxy, step, hwdec, "samples.rgb");
            result = ffmpeg::run(&tools, &args, Some(&work), &|_| {}).await;
            if result.is_ok() || !hwdec {
                break;
            }
        }
        result?;
        let raw = std::fs::read(work.join("samples.rgb"))?;
        let _ = std::fs::remove_dir_all(&work);
        let feats: Vec<Vec<f32>> = raw
            .as_chunks::<{ SAMPLE_W * SAMPLE_H * 3 }>()
            .0
            .iter()
            .map(|c| features(c))
            .collect();
        let params = Params::from_config(&self.config.vision);
        let planned = plan(&feats, step, frames, fps, &params);

        replace_segments(&ctx.db, ctx.clip_id, &planned, fps, &ctx.pipeline_version).await?;
        tracing::info!(
            clip = ctx.clip_id,
            samples = feats.len(),
            segments = planned.len(),
            seconds = started.elapsed().as_secs_f64(),
            "segmented"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A flat frame of one colour.
    fn flat(r: u8, g: u8, b: u8) -> Vec<f32> {
        let px: Vec<u8> = std::iter::repeat_n([r, g, b], SAMPLE_W * SAMPLE_H)
            .flatten()
            .collect();
        features(&px)
    }

    /// A frame with a slowly drifting brightness and a little noise.
    fn drift(k: usize) -> Vec<f32> {
        let base = 100 + (k % 7) as u8;
        flat(base, base, base)
    }

    const P: Params = Params {
        max_s: 20.0,
        min_s: 4.0,
        change: 0.3,
    };

    #[test]
    fn features_and_distance() {
        let a = flat(0, 0, 0);
        let b = flat(255, 255, 255);
        assert_eq!(a.len(), FEATURE_DIM);
        assert!((distance(&a, &a)).abs() < 1e-6);
        // Histograms fully disjoint (1.0) + luma grid 0 vs 1 (1.0).
        assert!(
            (distance(&a, &b) - 2.0).abs() < 1e-3,
            "{}",
            distance(&a, &b)
        );
    }

    #[test]
    fn short_static_clip_is_one_shot() {
        // 10 s at 30 fps, sampled every 8 frames.
        let feats: Vec<_> = (0..38).map(drift).collect();
        let p = plan(&feats, 8, 300, 30.0, &P);
        assert_eq!(
            p,
            vec![Planned {
                f0: 0,
                f1: 300,
                kind: "shot",
                boundary: "start"
            }]
        );
    }

    #[test]
    fn long_static_take_is_cut_evenly_under_the_maximum() {
        // 70 s static take at 25 fps, step 6 → ~292 samples.
        let frames = 1750u64;
        let feats: Vec<_> = (0..frames.div_ceil(6) as usize).map(drift).collect();
        let p = plan(&feats, 6, frames, 25.0, &P);
        assert!(p.len() >= 4, "{p:?}");
        for s in &p {
            let len = (s.f1 - s.f0) as f64 / 25.0;
            assert!((4.0..=20.3).contains(&len), "{len} in {p:?}");
            assert_eq!(s.kind, "scene");
        }
        assert_eq!(p[0].f0, 0);
        assert_eq!(p.last().unwrap().f1, frames);
        assert!(p.windows(2).all(|w| w[0].f1 == w[1].f0));
    }

    #[test]
    fn content_change_and_hard_cut() {
        // 16 s: 6 s grey, then a hard cut to red (a new shot), which after 5 s slowly
        // turns blue (one long shot whose two halves differ: a "change" split).
        let fps = 25.0;
        let step = 5u64;
        let n = (16.0 * fps / step as f64) as usize; // 80 samples
        let feats: Vec<_> = (0..n)
            .map(|k| {
                let t = k as f64 * step as f64 / fps;
                if t < 6.0 {
                    drift(k)
                } else if t < 11.0 {
                    flat(220, 30, 30)
                } else {
                    let x = ((t - 11.0) / 1.0).min(1.0);
                    flat((220.0 * (1.0 - x)) as u8, 30, (30.0 + 190.0 * x) as u8)
                }
            })
            .collect();
        let p = plan(&feats, step, 400, fps, &P);
        assert_eq!(p.len(), 3, "{p:?}");
        assert_eq!((p[0].f0, p[0].f1, p[0].kind), (0, 150, "shot"));
        assert_eq!((p[1].f0, p[1].boundary), (150, "cut"));
        assert_eq!(p[2].boundary, "change");
        let change_t = p[2].f0 as f64 / fps;
        assert!((10.5..=12.5).contains(&change_t), "{change_t}");
    }

    #[test]
    fn tiny_clip() {
        assert_eq!(plan(&[], 1, 3, 30.0, &P).len(), 1);
        assert_eq!(plan(&[drift(0)], 1, 3, 30.0, &P)[0].f1, 3);
    }

    #[test]
    fn sample_args_select_by_index() {
        let a = sample_args(Path::new("p.mp4"), 6, false, "s.rgb").join(" ");
        assert!(a.contains("select=not(mod(n\\,6))"), "{a}");
        assert!(a.contains("scale=64:36"), "{a}");
        assert!(a.contains("-f rawvideo s.rgb"), "{a}");
    }
}
