//! Metadata extraction (P2-T3): ExifTool (`-a -G1 -u -n -j`, **no `-ee`**) and ffprobe
//! per clip, mapped into `clips` columns. The whole ExifTool + ffprobe dump is kept in
//! `clip_raw_metadata`; nothing is thrown away.
//!
//! Tag names are as ExifTool 13.64 prints them with `-G1` (see the dumps in
//! `crates/dailies-ingest/tests/fixtures/pocket4p/exiftool/`). The DJI keys live in group `Keys`:
//! `Keys:DjiCameraColorGammaSxS`, `Keys:DjiCameraCameraSerialNumber`, … (a bare
//! `-ColorGammaSxS` matches nothing; the tag is `DjiCameraColorGammaSxS`).

use std::path::Path;

use chrono::{DateTime, NaiveDateTime, Utc};
use dailies_core::sidecar::exiftool::ExifTool;
use serde::Serialize;
use serde_json::Value;

use crate::djmd::DjmdSample;

/// ExifTool arguments for the container dump (what `clip_raw_metadata` stores).
pub const EXIFTOOL_ARGS: &[&str] = &["-a", "-G1", "-u", "-n", "-j"];

pub mod tag {
    pub const COLOR_GAMMA: &str = "Keys:DjiCameraColorGammaSxS";
    pub const SERIAL: &str = "Keys:DjiCameraCameraSerialNumber";
    pub const MODEL: &str = "Keys:DjiCameraCameraModel";
    pub const WB_KELVIN: &str = "Keys:DjiCameraWhiteBalanceKelvin";
    pub const LENS: &str = "Keys:DjiCameraLensType";
    pub const ISO_ASA: &str = "Keys:DjiCameraExposureIndexAsa";
    pub const ENCODER: &str = "ItemList:Encoder";
    pub const CREATE_DATE: &str = "QuickTime:CreateDate";
    pub const ROTATION: &str = "Composite:Rotation";
    pub const PB_CATEGORY: &str = "Microsoft:Category";
}

/// Everything mapped from one clip's container metadata (before time and color rules).
#[derive(Debug, Clone, PartialEq, Serialize, Default)]
pub struct ClipMeta {
    pub camera_make: Option<String>,
    pub camera_model: Option<String>,
    pub encoder: Option<String>,
    pub serial: Option<String>,
    /// `creation_time` read as UTC (whether or not it really is; see P2-T5).
    pub creation_time: Option<DateTime<Utc>>,
    /// Video stream duration, seconds.
    pub duration_s: Option<f64>,
    pub fps: Option<f64>,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub codec: Option<String>,
    pub bit_depth: Option<i64>,
    pub rotation: Option<i64>,
    pub has_audio: bool,
    pub color_gamma: Option<String>,
    /// Stream `color_transfer` (`bt709`, `arib-std-b67`, `smpte2084`).
    pub color_transfer: Option<String>,
    pub wb_kelvin: Option<i64>,
    pub lens: Option<String>,
    pub iso: Option<i64>,
    pub shutter: Option<String>,
    pub capture_fps: Option<f64>,
    pub slowmo_factor: Option<f64>,
    pub has_djmd: bool,
}

fn s(v: &Value, k: &str) -> Option<String> {
    match v.get(k)? {
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_owned()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn n(v: &Value, k: &str) -> Option<f64> {
    match v.get(k)? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// `30000/1001` → 29.97…
pub fn parse_rate(r: &str) -> Option<f64> {
    let (a, b) = r.split_once('/').unwrap_or((r, "1"));
    let (a, b): (f64, f64) = (a.parse().ok()?, b.parse().ok()?);
    (b != 0.0 && a > 0.0).then(|| a / b)
}

/// ISO-8601 (ffprobe) or `YYYY:MM:DD hh:mm:ss` (ExifTool), read as UTC.
pub fn parse_utc(t: &str) -> Option<DateTime<Utc>> {
    // ffprobe joins duplicate tags with ';' (mvhd + mdta keys): take the first.
    let t = t.split(';').next().unwrap_or(t).trim();
    if let Ok(d) = DateTime::parse_from_rfc3339(t) {
        return Some(d.with_timezone(&Utc));
    }
    let t = t.trim_end_matches('Z');
    for fmt in [
        "%Y:%m:%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y:%m:%d %H:%M:%S",
    ] {
        if let Ok(d) = NaiveDateTime::parse_from_str(t, fmt) {
            return Some(d.and_utc());
        }
    }
    None
}

fn streams<'a>(ff: &'a Value, kind: &'a str) -> impl Iterator<Item = &'a Value> + 'a {
    ff.get("streams")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(move |s| s.get("codec_type").and_then(Value::as_str) == Some(kind))
}

/// The main video stream (not the embedded cover JPEG).
fn video_stream(ff: &Value) -> Option<&Value> {
    streams(ff, "video").find(|s| {
        s.get("disposition")
            .and_then(|d| d.get("attached_pic"))
            .and_then(Value::as_i64)
            != Some(1)
    })
}

/// Stream duration of an audio-only file (the slow-mo `.AAC`).
pub fn audio_duration(ff: &Value) -> Option<f64> {
    streams(ff, "audio")
        .next()
        .and_then(|a| n(a, "duration"))
        .or_else(|| ff.get("format").and_then(|f| n(f, "duration")))
}

fn bit_depth_of(v: &Value) -> Option<i64> {
    if let Some(b) = n(v, "bits_per_raw_sample") {
        return Some(b as i64);
    }
    let pf = v.get("pix_fmt")?.as_str()?;
    Some(if pf.contains("p10") {
        10
    } else if pf.contains("p12") {
        12
    } else {
        8
    })
}

/// Map an ExifTool object (one element of `-j` output) and an ffprobe document.
pub fn map(exif: &Value, ff: &Value) -> ClipMeta {
    let v = video_stream(ff);
    let encoder = s(exif, tag::ENCODER).or_else(|| {
        ff.get("format")
            .and_then(|f| f.get("tags"))
            .and_then(|t| s(t, "encoder"))
    });
    let creation_time = ff
        .get("format")
        .and_then(|f| f.get("tags"))
        .and_then(|t| t.get("creation_time"))
        .and_then(Value::as_str)
        .and_then(parse_utc)
        .or_else(|| s(exif, tag::CREATE_DATE).and_then(|t| parse_utc(&t)));
    let has_djmd = ff
        .get("streams")
        .and_then(Value::as_array)
        .is_some_and(|a| {
            a.iter()
                .any(|s| s.get("codec_tag_string").and_then(Value::as_str) == Some("djmd"))
        });
    ClipMeta {
        camera_make: encoder
            .as_deref()
            .filter(|e| e.starts_with("DJI"))
            .map(|_| "DJI".to_owned()),
        camera_model: s(exif, tag::MODEL),
        encoder,
        serial: s(exif, tag::SERIAL),
        creation_time,
        duration_s: v
            .and_then(|v| n(v, "duration"))
            .or_else(|| ff.get("format").and_then(|f| n(f, "duration"))),
        fps: v
            .and_then(|v| v.get("r_frame_rate"))
            .and_then(Value::as_str)
            .and_then(parse_rate),
        width: v.and_then(|v| n(v, "width")).map(|x| x as i64),
        height: v.and_then(|v| n(v, "height")).map(|x| x as i64),
        codec: v.and_then(|v| s(v, "codec_name")),
        bit_depth: v.and_then(bit_depth_of),
        rotation: n(exif, tag::ROTATION).map(|x| x as i64),
        has_audio: streams(ff, "audio").next().is_some(),
        color_gamma: s(exif, tag::COLOR_GAMMA),
        color_transfer: v.and_then(|v| s(v, "color_transfer")),
        wb_kelvin: n(exif, tag::WB_KELVIN).map(|x| x as i64),
        lens: s(exif, tag::LENS),
        iso: n(exif, tag::ISO_ASA).map(|x| x as i64),
        shutter: None,
        capture_fps: None,
        slowmo_factor: None,
        has_djmd,
    }
}

/// Fill capture rate, slow motion, ISO and shutter from the first `djmd` sample and the
/// sibling `.AAC` (P2-T3):
/// - no audio stream + sibling `.AAC` → slow motion;
/// - `capture_fps` = djmd `2-2-1-5`, `slowmo_factor = capture_fps / fps`;
/// - without djmd, `round(video_dur / aac_dur)` snapped to 2/4/8.
pub fn apply_capture(meta: &mut ClipMeta, first: Option<&DjmdSample>, aac_duration: Option<f64>) {
    if let Some(d) = first {
        // djmd ISO first: the container tag is only populated for D-Log2.
        if let Some(iso) = d.iso {
            meta.iso = Some(iso.round() as i64);
        }
        meta.shutter = d.exposure_s.map(crate::djmd::shutter_display);
        if meta.wb_kelvin.is_none() {
            meta.wb_kelvin = d.wb_kelvin.map(|k| k as i64);
        }
    }
    let slowmo = !meta.has_audio && aac_duration.is_some();
    if !slowmo {
        meta.capture_fps = meta.fps;
        meta.slowmo_factor = meta.fps.map(|_| 1.0);
        return;
    }
    let from_djmd = first
        .and_then(|d| d.capture_fps)
        .zip(meta.fps)
        .and_then(|(c, f)| {
            let r = c / f;
            // A slow-mo clip must capture faster than it plays.
            (r > 1.5).then_some((c, r))
        });
    match from_djmd {
        Some((c, r)) => {
            meta.capture_fps = Some(snap_ntsc(c));
            meta.slowmo_factor = Some(snap_factor(r));
        }
        None => {
            let ratio = meta
                .duration_s
                .zip(aac_duration)
                .filter(|(_, a)| *a > 0.0)
                .map(|(v, a)| v / a);
            let factor = ratio.map(snap_factor);
            meta.slowmo_factor = factor;
            meta.capture_fps = factor.zip(meta.fps).map(|(k, f)| k * f);
        }
    }
}

/// Snap a slow-motion ratio to 2/4/8 when close, else round to 2 decimals.
fn snap_factor(r: f64) -> f64 {
    [2.0, 4.0, 8.0]
        .into_iter()
        .min_by(|a, b| (r - a).abs().total_cmp(&(r - b).abs()))
        .filter(|k| (r - k).abs() / k < 0.15)
        .unwrap_or((r * 100.0).round() / 100.0)
}

/// float32 rates from djmd (239.76001) → 239.76.
fn snap_ntsc(c: f64) -> f64 {
    (c * 1000.0).round() / 1000.0
}

/// Run ExifTool (stay-open) and ffprobe on a file; returns `(exiftool object, ffprobe doc)`.
pub async fn probe(
    exiftool: &ExifTool,
    ffprobe: &Path,
    file: &Path,
) -> anyhow::Result<(Value, Value)> {
    let path = file.to_string_lossy().into_owned();
    let mut args: Vec<&str> = EXIFTOOL_ARGS.to_vec();
    args.push(&path);
    let out = exiftool.execute(&args).await?;
    let mut arr: Value = serde_json::from_str(out.trim())
        .map_err(|e| anyhow::anyhow!("exiftool JSON for {}: {e}", file.display()))?;
    let exif = arr
        .as_array_mut()
        .and_then(|a| a.pop())
        .ok_or_else(|| anyhow::anyhow!("exiftool returned no object for {}", file.display()))?;
    let ff = ffprobe_json(ffprobe, file).await?;
    Ok((exif, ff))
}

pub async fn ffprobe_json(ffprobe: &Path, file: &Path) -> anyhow::Result<Value> {
    let mut cmd = tokio::process::Command::new(ffprobe);
    cmd.args([
        "-v",
        "error",
        "-show_streams",
        "-show_format",
        "-of",
        "json",
    ])
    .arg(file)
    .stdin(std::process::Stdio::null())
    .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let out = tokio::time::timeout(std::time::Duration::from_secs(120), cmd.output())
        .await
        .map_err(|_| anyhow::anyhow!("ffprobe timed out on {}", file.display()))??;
    anyhow::ensure!(
        out.status.success(),
        "ffprobe failed on {}: {}",
        file.display(),
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(serde_json::from_slice(&out.stdout)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rates_and_times() {
        assert!((parse_rate("30000/1001").unwrap() - 29.97003).abs() < 1e-4);
        assert_eq!(parse_rate("0/0"), None);
        assert_eq!(
            parse_utc("2026-11-24T23:52:31.000000Z")
                .unwrap()
                .to_rfc3339(),
            "2026-11-24T23:52:31+00:00"
        );
        assert_eq!(
            parse_utc("2026:11:24 23:53:38").unwrap().to_rfc3339(),
            "2026-11-24T23:53:38+00:00"
        );
    }

    #[test]
    fn factor_snapping() {
        assert_eq!(snap_factor(7.9), 8.0);
        assert_eq!(snap_factor(4.0), 4.0);
        assert_eq!(snap_factor(3.1), 3.1);
    }
}
