//! Running ffmpeg / ffprobe: probing a video, running an encode with progress and
//! cancellation-safe cleanup, and discovering which hardware paths this build supports.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::Context;
use dailies_core::Config;
use dailies_core::sidecar::{self, Sidecar};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

/// Paths of the two tools.
#[derive(Debug, Clone)]
pub struct Tools {
    pub ffmpeg: PathBuf,
    pub ffprobe: PathBuf,
}

impl Tools {
    pub fn locate(config: &Config) -> anyhow::Result<Self> {
        Ok(Self {
            ffmpeg: sidecar::locate(Sidecar::Ffmpeg, config)?,
            ffprobe: sidecar::locate(Sidecar::Ffprobe, config)?,
        })
    }
}

/// What the proxy and thumbnail stages need to know about a video file.
#[derive(Debug, Clone, PartialEq)]
pub struct VideoInfo {
    pub width: u32,
    pub height: u32,
    /// Frame rate as a rational (`r_frame_rate`).
    pub fps_num: u32,
    pub fps_den: u32,
    pub duration_s: f64,
    pub frames: Option<u64>,
    pub pix_fmt: String,
    pub color_transfer: Option<String>,
    /// Stream `color_range` (`tv` limited, `pc` full), when ffprobe reports one.
    pub color_range: Option<String>,
    pub has_audio: bool,
    pub codec: String,
}

impl VideoInfo {
    pub fn fps(&self) -> f64 {
        self.fps_num as f64 / self.fps_den.max(1) as f64
    }
    /// Full-range video (`pc`, or a deprecated `yuvj*` format): Canon, iPhone and most
    /// phone video. DJI video is limited range (D96).
    pub fn full_range(&self) -> bool {
        self.color_range.as_deref() == Some("pc") || self.pix_fmt.starts_with("yuvj")
    }
    /// Number of frames: the container's count, else duration × fps.
    pub fn frame_count(&self) -> u64 {
        self.frames
            .filter(|n| *n > 0)
            .unwrap_or_else(|| (self.duration_s * self.fps()).round().max(1.0) as u64)
    }
}

fn parse_rational(s: &str) -> Option<(u32, u32)> {
    let (a, b) = s.split_once('/').unwrap_or((s, "1"));
    let (a, b) = (a.trim().parse().ok()?, b.trim().parse().ok()?);
    (a > 0 && b > 0).then_some((a, b))
}

/// Parse `ffprobe -show_streams -show_format -of json` output.
pub fn parse_probe(json: &serde_json::Value) -> anyhow::Result<VideoInfo> {
    let streams = json["streams"].as_array().context("no streams")?;
    let v = streams
        .iter()
        .find(|s| s["codec_type"] == "video" && s["disposition"]["attached_pic"] != 1)
        .context("no video stream")?;
    let (fps_num, fps_den) = v["r_frame_rate"]
        .as_str()
        .and_then(parse_rational)
        .or_else(|| v["avg_frame_rate"].as_str().and_then(parse_rational))
        .unwrap_or((30, 1));
    let num = |x: &serde_json::Value| -> Option<f64> {
        x.as_f64()
            .or_else(|| x.as_str().and_then(|s| s.parse().ok()))
    };
    let duration_s = num(&v["duration"])
        .or_else(|| num(&json["format"]["duration"]))
        .unwrap_or(0.0);
    Ok(VideoInfo {
        width: v["width"].as_u64().context("width")? as u32,
        height: v["height"].as_u64().context("height")? as u32,
        fps_num,
        fps_den,
        duration_s,
        frames: num(&v["nb_frames"]).map(|f| f as u64),
        pix_fmt: v["pix_fmt"].as_str().unwrap_or("").to_owned(),
        color_transfer: v["color_transfer"].as_str().map(str::to_owned),
        color_range: v["color_range"].as_str().map(str::to_owned),
        has_audio: streams.iter().any(|s| s["codec_type"] == "audio"),
        codec: v["codec_name"].as_str().unwrap_or("").to_owned(),
    })
}

pub async fn probe(tools: &Tools, path: &Path) -> anyhow::Result<VideoInfo> {
    let mut cmd = tokio::process::Command::new(&tools.ffprobe);
    cmd.args([
        "-v",
        "error",
        "-show_streams",
        "-show_format",
        "-of",
        "json",
    ])
    .arg(path)
    .stdin(Stdio::null())
    .kill_on_drop(true);
    sidecar::no_console_window(&mut cmd);
    let out = tokio::time::timeout(Duration::from_secs(60), cmd.output())
        .await
        .context("ffprobe timed out")??;
    anyhow::ensure!(
        out.status.success(),
        "ffprobe failed on {}: {}",
        path.display(),
        String::from_utf8_lossy(&out.stderr).trim()
    );
    let json: serde_json::Value = serde_json::from_slice(&out.stdout)?;
    parse_probe(&json)
}

/// Run ffmpeg with `args` (no `-progress`/`-nostats` needed; added here). `progress` gets
/// the output time in seconds as it advances. Returns the last lines of stderr on failure.
pub async fn run(
    tools: &Tools,
    args: &[String],
    cwd: Option<&Path>,
    progress: &(dyn Fn(f64) + Send + Sync),
) -> anyhow::Result<()> {
    let mut cmd = tokio::process::Command::new(&tools.ffmpeg);
    cmd.args([
        "-hide_banner",
        "-nostdin",
        "-nostats",
        "-progress",
        "pipe:1",
    ])
    .args(args)
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true);
    if let Some(d) = cwd {
        cmd.current_dir(d);
    }
    sidecar::no_console_window(&mut cmd);
    let mut child = cmd.spawn().context("starting ffmpeg")?;
    let stdout = child.stdout.take().expect("piped");
    let mut stderr = child.stderr.take().expect("piped");
    let err_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        let _ = stderr.read_to_end(&mut buf).await;
        buf
    });
    let mut lines = BufReader::new(stdout).lines();
    while let Some(line) = lines.next_line().await? {
        if let Some(us) = line.strip_prefix("out_time_us=")
            && let Ok(us) = us.trim().parse::<i64>()
            && us >= 0
        {
            progress(us as f64 / 1e6);
        }
    }
    let status = child.wait().await?;
    let err = err_task.await.unwrap_or_default();
    if !status.success() {
        let text = String::from_utf8_lossy(&err);
        let tail: Vec<&str> = text.lines().rev().take(6).collect();
        let tail: Vec<&str> = tail.into_iter().rev().collect();
        anyhow::bail!("ffmpeg failed ({status}): {}", tail.join(" | "));
    }
    Ok(())
}

/// Which encoders, filters and hwaccels this ffmpeg build lists.
#[derive(Debug, Clone, Default)]
pub struct Capabilities {
    pub encoders: Vec<String>,
    pub filters: Vec<String>,
    pub hwaccels: Vec<String>,
}

impl Capabilities {
    pub fn has_encoder(&self, n: &str) -> bool {
        self.encoders.iter().any(|e| e == n)
    }
    pub fn has_filter(&self, n: &str) -> bool {
        self.filters.iter().any(|e| e == n)
    }
    pub fn has_hwaccel(&self, n: &str) -> bool {
        self.hwaccels.iter().any(|e| e == n)
    }
}

async fn list(tools: &Tools, flag: &str) -> anyhow::Result<String> {
    let mut cmd = tokio::process::Command::new(&tools.ffmpeg);
    cmd.args(["-hide_banner", flag])
        .stdin(Stdio::null())
        .kill_on_drop(true);
    sidecar::no_console_window(&mut cmd);
    let out = tokio::time::timeout(Duration::from_secs(20), cmd.output())
        .await
        .context("ffmpeg list timed out")??;
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Second column of `-encoders` / `-filters` listings (`" V....D hevc_amf  ..."`).
pub fn parse_listing(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            let flags = it.next()?;
            let name = it.next()?;
            let looks_like_flags = flags.len() >= 2
                && flags.chars().all(|c| {
                    c == '.' || c.is_ascii_uppercase() || c == '|' || c == '>' || c == '-'
                });
            (looks_like_flags && !name.starts_with('=')).then(|| name.to_owned())
        })
        .collect()
}

pub async fn capabilities(tools: &Tools) -> anyhow::Result<Capabilities> {
    let hw = list(tools, "-hwaccels").await?;
    Ok(Capabilities {
        encoders: parse_listing(&list(tools, "-encoders").await?),
        filters: parse_listing(&list(tools, "-filters").await?),
        hwaccels: hw
            .lines()
            .skip_while(|l| !l.starts_with("Hardware acceleration methods"))
            .skip(1)
            .map(|l| l.trim().to_owned())
            .filter(|l| !l.is_empty())
            .collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_listings() {
        let enc = " V....D hevc_amf             AMD AMF HEVC encoder (codec hevc)\n V....D libx265  x\n ------\n";
        assert_eq!(parse_listing(enc), vec!["hevc_amf", "libx265"]);
        let filt = " .. vpp_amf           V->V       AMF video scaling\n TS lut3d             V->V       Adjust colors";
        assert_eq!(parse_listing(filt), vec!["vpp_amf", "lut3d"]);
    }

    #[test]
    fn parses_probe_json() {
        let j = serde_json::json!({
            "streams": [
                {"codec_type": "video", "codec_name": "hevc", "width": 3840, "height": 2160,
                 "r_frame_rate": "24000/1001", "duration": "19.602917", "nb_frames": "470",
                 "pix_fmt": "yuv420p10le", "color_transfer": "bt709", "disposition": {"attached_pic": 0}},
                {"codec_type": "audio"},
                {"codec_type": "video", "codec_name": "mjpeg", "width": 960, "height": 540,
                 "disposition": {"attached_pic": 1}}
            ],
            "format": {"duration": "19.6"}
        });
        let v = parse_probe(&j).unwrap();
        assert_eq!(
            (v.width, v.height, v.fps_num, v.fps_den),
            (3840, 2160, 24000, 1001)
        );
        assert!(v.has_audio);
        assert_eq!(v.frame_count(), 470);
        assert!((v.fps() - 23.976).abs() < 0.001);
        assert!(!v.full_range());
        // Canon EOS M6 II MP4 (P13-T0): full-range H.264.
        let canon = serde_json::json!({"streams": [
            {"codec_type": "video", "codec_name": "h264", "width": 1920, "height": 1080,
             "r_frame_rate": "30000/1001", "pix_fmt": "yuvj420p", "color_range": "pc"}]});
        let c = parse_probe(&canon).unwrap();
        assert_eq!(c.color_range.as_deref(), Some("pc"));
        assert!(c.full_range());
    }
}
