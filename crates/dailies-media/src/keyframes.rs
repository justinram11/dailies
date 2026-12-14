//! The `keyframes` stage (P5-T2): 1–3 keyframes per scene, from the **proxy** (D17), with
//! the colour profile's LUT applied (D16: VLMs and image embedders do much worse on flat
//! Log), `vision.keyframe_px` on the long side, as JPEGs under `frames/<clip>/` (purgeable:
//! [`ensure_files`] re-renders missing ones from the stored frame indices).
//!
//! A scene gets one keyframe under 8 s, two under 16 s, else three (`vision.max_keyframes`
//! caps it). The scene is split into that many equal slots; in each slot three candidate
//! frames (at 25/50/75 %) are rendered and the **sharpest** (variance of the Laplacian of
//! the luma) is kept, so a motion-blurred frame of a handheld pan loses to a steady one.
//! All candidates of a clip come out of one ffmpeg run (frames picked **by index**; the
//! `select` expression goes in a file so long clips don't overflow the command line).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::Context;
use async_trait::async_trait;
use dailies_core::config::LooksConfig;
use dailies_core::{ClipId, Config, Db, Library};
use dailies_jobs::{JobCtx, ResourceClass, Stage};
use serde::{Deserialize, Serialize};

use crate::ffmpeg::{self, Tools};
use crate::lut::{self, LutFile};

pub const KEYFRAMES_RECIPE: &str = "kf-v1";

/// One keyframe of a scene, as stored in `segments.keyframes_json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Keyframe {
    /// Proxy frame index.
    pub frame: u64,
    /// Seconds on the video timeline: `(frame + 0.5) / fps`, which the browser resolves
    /// to exactly this frame (P0-T5).
    pub t: f64,
    /// Relative to the library root (`frames/<clip>/s<idx>_<k>.jpg`).
    pub path: String,
    pub sharpness: f32,
}

/// Keyframes for a scene of `len_s` seconds.
pub fn keyframe_count(len_s: f64, max: u32) -> usize {
    let n = if len_s < 8.0 {
        1
    } else if len_s < 16.0 {
        2
    } else {
        3
    };
    n.min(max.max(1) as usize)
}

/// Candidate frames per slot for a scene of frames `[f0, f1)` split into `n` slots.
pub fn candidates(f0: u64, f1: u64, n: usize) -> Vec<Vec<u64>> {
    let len = f1.saturating_sub(f0).max(1);
    (0..n)
        .map(|s| {
            let a = f0 as f64 + len as f64 * s as f64 / n as f64;
            let w = len as f64 / n as f64;
            let mut v: Vec<u64> = [0.25, 0.5, 0.75]
                .iter()
                .map(|q| ((a + w * q).floor() as u64).clamp(f0, f0 + len - 1))
                .collect();
            v.dedup();
            v
        })
        .collect()
}

/// Variance of the 3×3 Laplacian of the luma: higher = sharper.
pub fn sharpness(luma: &[u8], w: usize, h: usize) -> f32 {
    if w < 3 || h < 3 {
        return 0.0;
    }
    let (mut sum, mut sq, mut n) = (0f64, 0f64, 0f64);
    for y in 1..h - 1 {
        for x in 1..w - 1 {
            let c = luma[y * w + x] as f64;
            let l = luma[y * w + x - 1] as f64
                + luma[y * w + x + 1] as f64
                + luma[(y - 1) * w + x] as f64
                + luma[(y + 1) * w + x] as f64
                - 4.0 * c;
            sum += l;
            sq += l * l;
            n += 1.0;
        }
    }
    let mean = sum / n;
    (sq / n - mean * mean) as f32
}

/// Sharpness of a JPEG file.
pub fn jpeg_sharpness(path: &Path) -> anyhow::Result<f32> {
    let img = image::open(path)
        .with_context(|| format!("decoding {}", path.display()))?
        .to_luma8();
    Ok(sharpness(
        img.as_raw(),
        img.width() as usize,
        img.height() as usize,
    ))
}

/// The LUT the AI stages see for a clip: the profile's selected look, or the standard
/// one when the user turned the look off for viewing (D16: never flat Log for a model).
pub fn ai_lut(
    library: &Library,
    looks: &LooksConfig,
    profile: &str,
    tonemapped: bool,
) -> Option<LutFile> {
    if tonemapped {
        return None;
    }
    let look = match looks.look_for(profile)? {
        "off" => "standard",
        l => l,
    };
    let luts = lut::scan(&library.luts_dir());
    lut::resolve(&luts, looks, profile, look).cloned()
}

/// ffmpeg arguments that write proxy frames `frames` (sorted, unique) as `c%05d.jpg`
/// (1-based, in the same order), `px` on the long side, LUT (`lut.cube` in the working
/// directory) applied. The filter is read from `vf.txt`, which [`write_filter`] writes.
pub fn render_args(proxy: &Path, hwdec: bool) -> Vec<String> {
    let mut a: Vec<String> = vec!["-y".into()];
    if hwdec {
        a.extend(["-hwaccel", "d3d11va"].map(String::from));
    }
    a.extend([
        "-i".into(),
        proxy.to_string_lossy().into_owned(),
        "-an".into(),
        "-/vf".into(),
        "vf.txt".into(),
        "-fps_mode".into(),
        "passthrough".into(),
        "-q:v".into(),
        "3".into(),
        "c%05d.jpg".into(),
    ]);
    a
}

/// The filter for [`render_args`].
pub fn filter(frames: &[u64], portrait: bool, px: u32, with_lut: bool) -> String {
    let select = frames
        .iter()
        .map(|n| format!("eq(n\\,{n})"))
        .collect::<Vec<_>>()
        .join("+");
    let scale = if portrait {
        format!("-2:{px}")
    } else {
        format!("{px}:-2")
    };
    let colour = if with_lut {
        "format=rgb48le,lut3d=file=lut.cube:interp=tetrahedral,format=yuvj444p"
    } else {
        "format=yuvj444p"
    };
    format!("select={select},scale={scale}:in_range=tv:out_range=pc:flags=bicubic,{colour}")
}

/// Render proxy `frames` into `work` (`c00001.jpg`, … in sorted order). Returns the file
/// of each frame.
pub async fn render(
    tools: &Tools,
    proxy: &Path,
    work: &Path,
    frames: &[u64],
    portrait: bool,
    px: u32,
    lut: Option<&LutFile>,
) -> anyhow::Result<BTreeMap<u64, PathBuf>> {
    let mut sorted: Vec<u64> = frames.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    std::fs::create_dir_all(work)?;
    if let Some(l) = lut {
        std::fs::copy(&l.path, work.join("lut.cube"))?;
    }
    std::fs::write(
        work.join("vf.txt"),
        filter(&sorted, portrait, px, lut.is_some()),
    )?;
    let mut result = Err(anyhow::anyhow!("not run"));
    for hwdec in [cfg!(windows), false] {
        result = ffmpeg::run(tools, &render_args(proxy, hwdec), Some(work), &|_| {}).await;
        if result.is_ok() || !hwdec {
            break;
        }
    }
    result?;
    let mut out = BTreeMap::new();
    for (i, f) in sorted.iter().enumerate() {
        let p = work.join(format!("c{:05}.jpg", i + 1));
        anyhow::ensure!(p.is_file(), "ffmpeg wrote no frame {f} ({})", p.display());
        out.insert(*f, p);
    }
    Ok(out)
}

/// `(profile, tonemapped, width, height, fps)` of a clip's proxy.
type ClipRow = (String, i64, i64, i64, f64);
/// `(id, idx, f0, f1)` of a segment.
type SegRow = (i64, i64, i64, i64);

async fn clip_row(db: &Db, clip: ClipId) -> anyhow::Result<ClipRow> {
    sqlx::query_as(
        "SELECT c.color_profile, p.tonemapped, p.width, p.height, p.fps
         FROM clips c JOIN proxies p ON p.clip_id = c.id WHERE c.id = ?1",
    )
    .bind(clip)
    .fetch_optional(db.pool())
    .await?
    .with_context(|| format!("clip {clip} has no proxy"))
}

pub struct KeyframesStage {
    config: Config,
}

impl KeyframesStage {
    pub fn new(config: &Config) -> Self {
        Self {
            config: config.clone(),
        }
    }
}

#[async_trait]
impl Stage for KeyframesStage {
    fn name(&self) -> &'static str {
        dailies_core::stage_names::KEYFRAMES
    }
    fn version(&self) -> String {
        let v = &self.config.vision;
        format!(
            "{KEYFRAMES_RECIPE}+{}px+max{}",
            v.keyframe_px, v.max_keyframes
        )
    }
    fn deps(&self) -> &'static [&'static str] {
        &[dailies_core::stage_names::SEGMENT]
    }
    fn resource_class(&self) -> ResourceClass {
        ResourceClass::Cpu
    }
    fn applies_to(&self, _source_profile: &str) -> bool {
        self.config.vision.enabled
    }
    async fn run(&self, ctx: &JobCtx) -> anyhow::Result<()> {
        let started = std::time::Instant::now();
        let (profile, tonemapped, w, h, fps) = clip_row(&ctx.db, ctx.clip_id).await?;
        let proxy = ctx.library.proxy_path(ctx.clip_id);
        anyhow::ensure!(proxy.is_file(), "proxy file missing: {}", proxy.display());
        let segs: Vec<SegRow> = sqlx::query_as(
            "SELECT id, idx, coalesce(f0, 0), coalesce(f1, 1) FROM segments WHERE clip_id = ?1 ORDER BY idx",
        )
        .bind(ctx.clip_id)
        .fetch_all(ctx.db.pool())
        .await?;
        let v = &self.config.vision;
        let plan: Vec<Vec<Vec<u64>>> = segs
            .iter()
            .map(|(_, _, f0, f1)| {
                let len_s = (f1 - f0) as f64 / fps.max(1.0);
                candidates(
                    *f0 as u64,
                    *f1 as u64,
                    keyframe_count(len_s, v.max_keyframes),
                )
            })
            .collect();
        let all: Vec<u64> = plan.iter().flatten().flatten().copied().collect();
        let lut = ai_lut(&ctx.library, &self.config.looks, &profile, tonemapped == 1);
        let work = ctx.temp_path("keyframes");
        let _ = std::fs::remove_dir_all(&work);
        let tools = Tools::locate(&self.config)?;
        let files = if all.is_empty() {
            BTreeMap::new()
        } else {
            render(
                &tools,
                &proxy,
                &work,
                &all,
                h > w,
                v.keyframe_px,
                lut.as_ref(),
            )
            .await?
        };
        // Pick the sharpest candidate per slot and move it into frames/<clip>/ (new files
        // in a fresh folder, then swapped in, so a killed job leaves the old set intact).
        let out_dir = ctx.library.frames_dir(ctx.clip_id);
        let staged = work.join("out");
        std::fs::create_dir_all(&staged)?;
        let mut rows: Vec<(i64, Vec<Keyframe>)> = Vec::new();
        for ((id, idx, _, _), slots) in segs.iter().zip(&plan) {
            let mut kfs = Vec::new();
            for (k, cands) in slots.iter().enumerate() {
                let mut best: Option<(u64, f32)> = None;
                for f in cands {
                    let s = jpeg_sharpness(&files[f])?;
                    if best.is_none_or(|(_, b)| s > b) {
                        best = Some((*f, s));
                    }
                }
                let (frame, sharp) = best.context("a slot without candidates")?;
                let name = format!("s{idx}_{k}.jpg");
                std::fs::copy(&files[&frame], staged.join(&name))?;
                kfs.push(Keyframe {
                    frame,
                    t: (frame as f64 + 0.5) / fps.max(1.0),
                    path: format!("frames/{}/{name}", ctx.clip_id),
                    sharpness: sharp,
                });
            }
            rows.push((*id, kfs));
        }
        if out_dir.exists() {
            std::fs::remove_dir_all(&out_dir)
                .with_context(|| format!("clearing {}", out_dir.display()))?;
        }
        std::fs::create_dir_all(out_dir.parent().unwrap())?;
        std::fs::rename(&staged, &out_dir)
            .or_else(|_| copy_dir(&staged, &out_dir))
            .with_context(|| format!("writing {}", out_dir.display()))?;
        let _ = std::fs::remove_dir_all(&work);

        let mut tx = ctx.db.pool().begin_with("BEGIN IMMEDIATE").await?;
        for (id, kfs) in &rows {
            sqlx::query(
                "UPDATE segments SET keyframes_json = ?1, keyframe_path = ?2, keyframes_version = ?3
                 WHERE id = ?4",
            )
            .bind(serde_json::to_string(kfs)?)
            .bind(kfs.first().map(|k| k.path.clone()))
            .bind(&ctx.pipeline_version)
            .bind(id)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        tracing::info!(
            clip = ctx.clip_id,
            segments = rows.len(),
            keyframes = rows.iter().map(|r| r.1.len()).sum::<usize>(),
            candidates = all.len(),
            seconds = started.elapsed().as_secs_f64(),
            "keyframes"
        );
        Ok(())
    }
}

fn copy_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        std::fs::copy(e.path(), to.join(e.file_name()))?;
    }
    Ok(())
}

/// The keyframes of a clip's segments, `(segment id, keyframes)` in scene order.
pub async fn load(db: &Db, clip: ClipId) -> anyhow::Result<Vec<(i64, Vec<Keyframe>)>> {
    let rows: Vec<(i64, Option<String>)> =
        sqlx::query_as("SELECT id, keyframes_json FROM segments WHERE clip_id = ?1 ORDER BY idx")
            .bind(clip)
            .fetch_all(db.pool())
            .await?;
    rows.into_iter()
        .map(|(id, j)| {
            let k: Vec<Keyframe> = match j {
                Some(j) => serde_json::from_str(&j)?,
                None => Vec::new(),
            };
            Ok((id, k))
        })
        .collect()
}

/// Re-render any keyframe file of `clip` that is missing on disk (`frames/` is purgeable
/// and not backed up), from the stored frame indices. Returns how many were rendered.
pub async fn ensure_files(
    config: &Config,
    db: &Db,
    library: &Library,
    clip: ClipId,
) -> anyhow::Result<usize> {
    let segs = load(db, clip).await?;
    let missing: Vec<&Keyframe> = segs
        .iter()
        .flat_map(|(_, k)| k)
        .filter(|k| {
            library
                .join_relative(&k.path)
                .map(|p| !p.is_file())
                .unwrap_or(true)
        })
        .collect();
    if missing.is_empty() {
        return Ok(0);
    }
    let (profile, tonemapped, w, h, _) = clip_row(db, clip).await?;
    let proxy = library.proxy_path(clip);
    anyhow::ensure!(proxy.is_file(), "proxy file missing: {}", proxy.display());
    let lut = ai_lut(library, &config.looks, &profile, tonemapped == 1);
    let work = library.tmp_dir().join(format!(
        "kf-{clip}-{}",
        dailies_core::fsutil::random_token()
    ));
    let frames: Vec<u64> = missing.iter().map(|k| k.frame).collect();
    let tools = Tools::locate(config)?;
    let r = render(
        &tools,
        &proxy,
        &work,
        &frames,
        h > w,
        config.vision.keyframe_px,
        lut.as_ref(),
    )
    .await;
    let files = match r {
        Ok(f) => f,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&work);
            return Err(e);
        }
    };
    std::fs::create_dir_all(library.frames_dir(clip))?;
    for k in &missing {
        let to = library.join_relative(&k.path)?;
        std::fs::copy(&files[&k.frame], &to)?;
    }
    let _ = std::fs::remove_dir_all(&work);
    Ok(missing.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_and_slots() {
        assert_eq!(keyframe_count(3.0, 3), 1);
        assert_eq!(keyframe_count(10.0, 3), 2);
        assert_eq!(keyframe_count(19.0, 3), 3);
        assert_eq!(keyframe_count(19.0, 2), 2);
        let c = candidates(100, 400, 3);
        assert_eq!(c.len(), 3);
        assert_eq!(c[0], vec![125, 150, 175]);
        assert_eq!(c[2], vec![325, 350, 375]);
        // A one-frame scene still gets a candidate.
        assert_eq!(candidates(5, 6, 1), vec![vec![5]]);
    }

    #[test]
    fn sharper_image_scores_higher() {
        let (w, h) = (32, 32);
        let flat = vec![128u8; w * h];
        let checker: Vec<u8> = (0..w * h)
            .map(|i| if (i % w + i / w) % 2 == 0 { 0 } else { 255 })
            .collect();
        let soft: Vec<u8> = (0..w * h).map(|i| ((i % w) * 8) as u8).collect();
        let (a, b, c) = (
            sharpness(&flat, w, h),
            sharpness(&soft, w, h),
            sharpness(&checker, w, h),
        );
        assert!(a < 1e-6 && b < c, "{a} {b} {c}");
    }

    #[test]
    fn filter_text() {
        let f = filter(&[3, 10], false, 768, true);
        assert!(
            f.starts_with("select=eq(n\\,3)+eq(n\\,10),scale=768:-2"),
            "{f}"
        );
        assert!(f.contains("lut3d=file=lut.cube"), "{f}");
        assert!(filter(&[1], true, 640, false).contains("scale=-2:640"));
    }
}
