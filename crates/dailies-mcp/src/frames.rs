//! `get_frames`: JPEG stills from the local proxy (or the camera's LRF until the proxy is
//! encoded), with the profile's current look applied like the app shows it (D37), so an
//! agent sees Rec.709 rather than flat Log. Works on evicted clips: proxies stay local (D17).

use base64::Engine;
use dailies_media::{ffmpeg, thumbs};
use rmcp::model::ContentBlock;
use serde_json::json;

use crate::fmt::{secs, timecode};
use crate::read::ToolError;
use crate::{FramesArgs, McpContext};

const MAX_FRAMES: usize = 6;

pub async fn get_frames(ctx: &McpContext, a: FramesArgs) -> Result<Vec<ContentBlock>, ToolError> {
    if a.times.is_empty() || a.times.len() > MAX_FRAMES {
        return Err(ToolError::Invalid(format!(
            "`times` takes 1 to {MAX_FRAMES} values (seconds from clip start)"
        )));
    }
    let width = a.width.unwrap_or(768).clamp(160, 1280);
    let pool = ctx.db.pool();
    let clip: Option<(String, String, Option<f64>)> =
        sqlx::query_as("SELECT original_name, color_profile, duration_s FROM clips WHERE id = ?1 AND deleted_at IS NULL")
            .bind(a.clip_id)
            .fetch_optional(pool)
            .await?;
    let Some((name, profile, duration)) = clip else {
        return Err(ToolError::NotFound(format!("no clip {}", a.clip_id)));
    };
    // The encoded proxy, else the camera's LRF (the instant proxy, P3-T1).
    let proxy: Option<(f64, Option<f64>, bool)> = sqlx::query_as(
        "SELECT p.fps, p.duration_s, p.tonemapped FROM proxies p
         JOIN clip_files f ON f.clip_id = p.clip_id AND f.role = 'proxy' AND f.local_state = 'present'
         WHERE p.clip_id = ?1",
    )
    .bind(a.clip_id)
    .fetch_optional(pool)
    .await?;
    let (source, fps, tonemapped) = match proxy {
        Some((fps, _, tonemapped)) => (ctx.library.proxy_path(a.clip_id), fps, tonemapped),
        None => {
            let lrf: Option<String> = sqlx::query_scalar(
                "SELECT path FROM clip_files WHERE clip_id = ?1 AND role = 'lrf'
                 AND local_state = 'present' LIMIT 1",
            )
            .bind(a.clip_id)
            .fetch_optional(pool)
            .await?;
            match lrf.and_then(|r| ctx.library.join_relative(&r).ok()) {
                Some(p) => (p, 30.0, false),
                None => {
                    return Err(ToolError::NotAvailable(format!(
                        "clip {} has no proxy yet (still being processed, see get_clip)",
                        a.clip_id
                    )));
                }
            }
        }
    };
    if !source.is_file() {
        return Err(ToolError::NotAvailable(format!(
            "the proxy of clip {} is missing on disk",
            a.clip_id
        )));
    }
    let config = ctx.config();
    let tools = ffmpeg::Tools::locate(&config)?;
    let (look, lut) = thumbs::current_look(&ctx.library, &config.looks, &profile, tonemapped);

    let work = ctx.library.tmp_dir().join(format!(
        "mcp-frames-{}",
        dailies_core::fsutil::random_token()
    ));
    std::fs::create_dir_all(&work).map_err(anyhow::Error::from)?;
    let result = render(
        &tools,
        &source,
        &work,
        &a.times,
        duration,
        fps,
        width,
        lut.as_ref(),
    )
    .await;
    let _ = std::fs::remove_dir_all(&work);
    let images = result?;

    let mut out = vec![ContentBlock::text(
        json!({
            "clip_id": a.clip_id,
            "clip": name,
            "look": look,
            "frames": images.iter().map(|(t, _)| json!({"t": secs(*t), "timecode": timecode(*t)})).collect::<Vec<_>>(),
        })
        .to_string(),
    )];
    let b64 = base64::engine::general_purpose::STANDARD;
    out.extend(
        images
            .into_iter()
            .map(|(_, jpg)| ContentBlock::image(b64.encode(jpg), "image/jpeg")),
    );
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
async fn render(
    tools: &ffmpeg::Tools,
    source: &std::path::Path,
    work: &std::path::Path,
    times: &[f64],
    duration: Option<f64>,
    fps: f64,
    width: u32,
    lut: Option<&dailies_media::lut::LutFile>,
) -> Result<Vec<(f64, Vec<u8>)>, ToolError> {
    if let Some(l) = lut {
        std::fs::copy(&l.path, work.join("lut.cube")).map_err(anyhow::Error::from)?;
    }
    let colour = if lut.is_some() {
        ",format=rgb48le,lut3d=file=lut.cube:interp=tetrahedral"
    } else {
        ""
    };
    let last = duration
        .map(|d| (d - 1.0 / fps.max(1.0)).max(0.0))
        .unwrap_or(f64::MAX);
    let mut images = Vec::new();
    for (i, t) in times.iter().enumerate() {
        if !t.is_finite() || *t < 0.0 {
            return Err(ToolError::Invalid(format!("bad time {t}")));
        }
        // Input seeking can land past the last decodable frame near the end (ffmpeg then
        // writes nothing): step back until a frame comes out.
        let want = t.min(last);
        let out = format!("f{i}.jpg");
        let mut got = None;
        for back in [0.0, 0.25, 0.5, 1.0, f64::MAX] {
            let t = (want - back).max(0.0);
            let args: Vec<String> = vec![
                "-y".into(),
                "-ss".into(),
                format!("{t:.3}"),
                "-i".into(),
                source.to_string_lossy().into_owned(),
                "-an".into(),
                "-vf".into(),
                format!(
                    "scale={width}:-2:in_range=tv:out_range=pc:flags=bicubic{colour},format=yuvj420p"
                ),
                "-frames:v".into(),
                "1".into(),
                "-q:v".into(),
                "4".into(),
                out.clone(),
            ];
            ffmpeg::run(tools, &args, Some(work), &|_| {}).await?;
            if let Ok(jpg) = std::fs::read(work.join(&out)) {
                got = Some((t, jpg));
                break;
            }
            if t == 0.0 {
                break;
            }
        }
        images.push(got.ok_or_else(|| {
            ToolError::Internal(anyhow::anyhow!("ffmpeg produced no frame at {want:.3} s"))
        })?);
    }
    Ok(images)
}
