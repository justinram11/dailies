//! The `thumbs` stage (P3-T2): one WebP sprite per clip, `thumbs/<clip_id>.webp`, holding
//! the filmstrip (one tile per ~second, at most [`MAX_TILES`]) with the poster being one of
//! its tiles. Rendered from the **proxy** (D17) with the profile's selected look applied
//! (log clips get the LUT; VLMs and people do better on Rec.709).
//!
//! Frames are chosen by **index**, not time: tile `i` shows proxy frame
//! `floor((i + 0.5) * frames / count)`. The UI seeks to `(index + 0.5) / fps`, which the
//! browser resolves to that same frame (it shows the frame with PTS ≤ t; ffmpeg `-ss t`
//! would show the next one, P0-T5).

use std::path::Path;
use std::sync::{Arc, RwLock};

use anyhow::Context;
use async_trait::async_trait;
use dailies_core::config::LooksConfig;
use dailies_core::{ClipId, Config, Db, Library};
use dailies_jobs::{JobCtx, ResourceClass, Stage};
use serde::Serialize;

use crate::ffmpeg::{self, Tools};
use crate::lut::{self, LutFile};

pub const THUMBS_RECIPE: &str = "thumbs-v1";
/// Long side of a tile in pixels.
pub const TILE_LONG: u32 = 320;
pub const MAX_TILES: u32 = 60;
pub const MAX_COLS: u32 = 10;

/// Sprite geometry and the proxy frame shown in each tile.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Layout {
    pub tile_w: u32,
    pub tile_h: u32,
    pub cols: u32,
    pub count: u32,
    pub poster_index: u32,
    pub frames: Vec<u64>,
}

/// Plan the sprite for a proxy of `w`×`h`, `frames` frames over `duration_s`.
pub fn layout(w: u32, h: u32, frames: u64, duration_s: f64) -> Layout {
    let (tile_w, tile_h) = if h > w {
        (even(TILE_LONG as f64 * w as f64 / h as f64), TILE_LONG)
    } else {
        (TILE_LONG, even(TILE_LONG as f64 * h as f64 / w as f64))
    };
    let frames = frames.max(1);
    let count = (duration_s.ceil().max(1.0) as u32)
        .min(MAX_TILES)
        .min(frames.min(u32::MAX as u64) as u32)
        .max(1);
    let idx: Vec<u64> = (0..count as u64)
        .map(|i| {
            ((((i as f64) + 0.5) * frames as f64 / count as f64).floor() as u64).min(frames - 1)
        })
        .collect();
    let poster_index = ((count - 1) as f64 * 0.3).round() as u32;
    Layout {
        tile_w,
        tile_h,
        cols: count.min(MAX_COLS),
        count,
        poster_index,
        frames: idx,
    }
}

fn even(x: f64) -> u32 {
    ((x / 2.0).round() as u32 * 2).max(2)
}

/// The ffmpeg arguments: select the frames, scale, convert to full-range RGB, apply the LUT
/// (`lut.cube` in the working directory) the same way as the P0-T3 reference, tile, WebP.
pub fn thumbs_args(
    proxy: &Path,
    l: &Layout,
    with_lut: bool,
    hwdec: bool,
    out: &str,
) -> Vec<String> {
    let select = l
        .frames
        .iter()
        .map(|n| format!("eq(n\\,{n})"))
        .collect::<Vec<_>>()
        .join("+");
    let rows = l.count.div_ceil(l.cols);
    let colour = if with_lut {
        "format=rgb48le,lut3d=file=lut.cube:interp=tetrahedral,format=bgra"
    } else {
        "format=bgra"
    };
    let vf = format!(
        "select={select},scale={}:{}:in_range=tv:out_range=pc:flags=bicubic,{colour},tile={}x{rows}",
        l.tile_w, l.tile_h, l.cols
    );
    let mut a: Vec<String> = vec!["-y".into()];
    if hwdec {
        a.extend(["-hwaccel", "d3d11va"].map(String::from));
    }
    a.extend([
        "-i".into(),
        proxy.to_string_lossy().into_owned(),
        "-an".into(),
        "-vf".into(),
        vf,
        "-fps_mode".into(),
        "passthrough".into(),
        "-frames:v".into(),
        "1".into(),
        "-c:v".into(),
        "libwebp".into(),
        "-quality".into(),
        "80".into(),
        out.into(),
    ]);
    a
}

/// `(clip, look, lut_hash, tonemapped, profile)`.
type StaleRow = (i64, Option<String>, Option<String>, Option<i64>, String);
/// `(width, height, fps, frames, duration, tonemapped, profile)` of a proxy.
type ProxyMeta = (i64, i64, f64, Option<i64>, Option<f64>, i64, String);

/// Looks shared with the UI: changed at runtime by the "look" setting.
pub type SharedLooks = Arc<RwLock<LooksConfig>>;

pub struct ThumbsStage {
    config: Config,
    looks: SharedLooks,
}

impl ThumbsStage {
    pub fn new(config: &Config, looks: SharedLooks) -> Self {
        Self {
            config: config.clone(),
            looks,
        }
    }
}

/// The look and LUT the thumbnails of a clip with `profile` should use now.
pub fn current_look(
    library: &Library,
    looks: &LooksConfig,
    profile: &str,
    tonemapped: bool,
) -> (String, Option<LutFile>) {
    if tonemapped {
        return ("none".into(), None);
    }
    let luts = lut::scan(&library.luts_dir());
    let (look, f) = lut::resolve_selected(&luts, looks, profile);
    (look, f.cloned())
}

#[async_trait]
impl Stage for ThumbsStage {
    fn name(&self) -> &'static str {
        dailies_core::stage_names::THUMBS
    }
    fn version(&self) -> String {
        THUMBS_RECIPE.into()
    }
    fn deps(&self) -> &'static [&'static str] {
        &[dailies_core::stage_names::PROXY]
    }
    fn resource_class(&self) -> ResourceClass {
        ResourceClass::Cpu
    }
    async fn run(&self, ctx: &JobCtx) -> anyhow::Result<()> {
        let (w, h, fps, frames, dur, tonemapped, profile): ProxyMeta = sqlx::query_as(
            "SELECT p.width, p.height, p.fps, p.frames, p.duration_s, p.tonemapped, c.color_profile
                 FROM proxies p JOIN clips c ON c.id = p.clip_id WHERE p.clip_id = ?1",
        )
        .bind(ctx.clip_id)
        .fetch_optional(ctx.db.pool())
        .await?
        .with_context(|| format!("clip {} has no proxy", ctx.clip_id))?;
        let proxy = ctx.library.proxy_path(ctx.clip_id);
        anyhow::ensure!(proxy.is_file(), "proxy file missing: {}", proxy.display());
        let dur = dur.unwrap_or(0.0);
        let frames = frames.unwrap_or(0).max((dur * fps).round() as i64).max(1) as u64;
        let l = layout(w as u32, h as u32, frames, dur);
        let looks = self.looks.read().unwrap().clone();
        let (look, lut_file) = current_look(&ctx.library, &looks, &profile, tonemapped == 1);

        let work = ctx.temp_path("thumbs");
        std::fs::create_dir_all(&work)?;
        if let Some(f) = &lut_file {
            std::fs::copy(&f.path, work.join("lut.cube"))?;
        }
        let tools = Tools::locate(&self.config)?;
        let mut result = Err(anyhow::anyhow!("not run"));
        for hwdec in [cfg!(windows), false] {
            let args = thumbs_args(&proxy, &l, lut_file.is_some(), hwdec, "sprite.webp");
            result = ffmpeg::run(&tools, &args, Some(&work), &|_| {}).await;
            if result.is_ok() || !hwdec {
                break;
            }
        }
        result?;
        crate::proxy::replace_file(
            &work.join("sprite.webp"),
            &ctx.library.thumb_path(ctx.clip_id),
        )
        .await?;
        let _ = std::fs::remove_dir_all(&work);
        sqlx::query(
            "INSERT OR REPLACE INTO thumbs (clip_id, tile_w, tile_h, cols, count, poster_index, fps,
                frames_json, look, lut_hash, pipeline_version)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        )
        .bind(ctx.clip_id)
        .bind(l.tile_w as i64)
        .bind(l.tile_h as i64)
        .bind(l.cols as i64)
        .bind(l.count as i64)
        .bind(l.poster_index as i64)
        .bind(fps)
        .bind(serde_json::to_string(&l.frames)?)
        .bind(&look)
        .bind(lut_file.as_ref().map(|f| f.hash.clone()))
        .bind(&ctx.pipeline_version)
        .execute(ctx.db.pool())
        .await?;
        Ok(())
    }
}

/// The ffmpeg reference for the viewer's colour check (P3-T3 "done when"): proxy frame
/// `frame` at full size, `scale=in_range=tv:out_range=pc` then `lut3d` tetrahedral (the
/// P0-T3/P0-T5 reference recipe), as raw `rgb24` bytes at `out` (raw, so no PNG colour
/// chunk can make the browser colour-manage it).
pub async fn render_reference(
    tools: &Tools,
    proxy: &Path,
    frame: u64,
    lut: Option<&Path>,
    out: &Path,
) -> anyhow::Result<()> {
    let work = out.with_extension("work");
    std::fs::create_dir_all(&work)?;
    if let Some(l) = lut {
        std::fs::copy(l, work.join("lut.cube"))?;
    }
    let colour = if lut.is_some() {
        "format=rgb48le,lut3d=file=lut.cube:interp=tetrahedral,format=rgb24"
    } else {
        "format=rgb24"
    };
    let args: Vec<String> = vec![
        "-y".into(),
        "-i".into(),
        proxy.to_string_lossy().into_owned(),
        "-an".into(),
        "-vf".into(),
        format!("select=eq(n\\,{frame}),scale=in_range=tv:out_range=pc,{colour}"),
        "-fps_mode".into(),
        "passthrough".into(),
        "-frames:v".into(),
        "1".into(),
        "-f".into(),
        "rawvideo".into(),
        "-pix_fmt".into(),
        "rgb24".into(),
        "ref.rgb".into(),
    ];
    let r = ffmpeg::run(tools, &args, Some(&work), &|_| {}).await;
    if r.is_ok() {
        std::fs::rename(work.join("ref.rgb"), out)?;
    }
    let _ = std::fs::remove_dir_all(&work);
    r
}

/// Apply `lut` with ffmpeg (`lut3d` tetrahedral) to raw `rgb24` pixels, writing raw
/// `rgb24` to `out`. The viewer self-test feeds it the browser's own 8-bit frame, so the
/// comparison isolates the shader from the webview's decode path.
pub async fn apply_lut_raw(
    tools: &Tools,
    rgb: &[u8],
    width: u32,
    height: u32,
    lut: &Path,
    out: &Path,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        rgb.len() == (width * height * 3) as usize,
        "expected {width}x{height} rgb24"
    );
    let work = out.with_extension("work");
    std::fs::create_dir_all(&work)?;
    std::fs::copy(lut, work.join("lut.cube"))?;
    std::fs::write(work.join("in.rgb"), rgb)?;
    let args: Vec<String> = [
        "-y",
        "-f",
        "rawvideo",
        "-pix_fmt",
        "rgb24",
        "-s",
        &format!("{width}x{height}"),
        "-i",
        "in.rgb",
        "-vf",
        "format=rgb48le,lut3d=file=lut.cube:interp=tetrahedral,format=rgb24",
        "-frames:v",
        "1",
        "-f",
        "rawvideo",
        "out.rgb",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let r = ffmpeg::run(tools, &args, Some(&work), &|_| {}).await;
    if r.is_ok() {
        std::fs::rename(work.join("out.rgb"), out)?;
    }
    let _ = std::fs::remove_dir_all(&work);
    r
}

/// Clips whose thumbnails are stale: the sprite file is gone (deleted, or a restored
/// library, D12) or was rendered with another look/LUT than the current one. Their
/// `thumbs` output is dropped so the reconciler renders them again. Returns the clip ids.
pub async fn invalidate_stale(
    db: &Db,
    library: &Library,
    looks: &LooksConfig,
) -> anyhow::Result<Vec<ClipId>> {
    let rows: Vec<StaleRow> = sqlx::query_as(
        "SELECT s.clip_id, t.look, t.lut_hash, p.tonemapped, c.color_profile
         FROM stage_outputs s JOIN clips c ON c.id = s.clip_id
         LEFT JOIN thumbs t ON t.clip_id = s.clip_id
         LEFT JOIN proxies p ON p.clip_id = s.clip_id
         WHERE s.stage = ?1",
    )
    .bind(dailies_core::stage_names::THUMBS)
    .fetch_all(db.pool())
    .await?;
    let luts = lut::scan(&library.luts_dir());
    let mut stale = Vec::new();
    for (clip, look, hash, tonemapped, profile) in rows {
        let (want_look, want) = if tonemapped == Some(1) {
            ("none".to_owned(), None)
        } else {
            lut::resolve_selected(&luts, looks, &profile)
        };
        let ok = library.thumb_path(clip).is_file()
            && look.as_deref() == Some(want_look.as_str())
            && hash.as_deref() == want.map(|f| f.hash.as_str());
        if !ok {
            dailies_jobs::queue::invalidate_stages(db, clip, &[dailies_core::stage_names::THUMBS])
                .await?;
            stale.push(clip);
        }
    }
    Ok(stale)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_by_frame_index() {
        // 19.6 s 23.976p landscape: 20 tiles of 320x180, 10 per row.
        let l = layout(1920, 1080, 470, 19.6);
        assert_eq!((l.tile_w, l.tile_h, l.cols, l.count), (320, 180, 10, 20));
        assert_eq!(l.frames.len(), 20);
        assert_eq!(l.frames[0], 11); // floor(0.5 * 470 / 20)
        assert_eq!(*l.frames.last().unwrap(), 458);
        assert!(l.frames.windows(2).all(|w| w[0] < w[1]));
        assert_eq!(l.poster_index, 6);
        // Portrait.
        let p = layout(1080, 1920, 300, 10.0);
        assert_eq!((p.tile_w, p.tile_h), (180, 320));
        // Long clip: capped at 60 tiles; very short clip: at most one tile per frame.
        assert_eq!(layout(1920, 1080, 100_000, 3600.0).count, MAX_TILES);
        let s = layout(1920, 1080, 3, 0.1);
        assert_eq!((s.count, s.frames.clone()), (1, vec![1]));
    }

    #[test]
    fn args_select_and_tile() {
        let l = layout(1920, 1080, 48, 2.0);
        let a = thumbs_args(Path::new("p.mp4"), &l, true, false, "o.webp").join(" ");
        assert!(a.contains("select=eq(n\\,12)+eq(n\\,36)"), "{a}");
        assert!(a.contains("lut3d=file=lut.cube:interp=tetrahedral"), "{a}");
        assert!(a.contains("in_range=tv:out_range=pc"), "{a}");
        assert!(a.contains("tile=2x1"), "{a}");
        let a = thumbs_args(Path::new("p.mp4"), &l, false, true, "o.webp").join(" ");
        assert!(
            !a.contains("lut3d") && a.contains("-hwaccel d3d11va"),
            "{a}"
        );
    }
}
