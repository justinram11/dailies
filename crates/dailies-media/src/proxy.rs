//! The `proxy` stage (P3-T1, D24): a 1080p **Log** proxy per clip, HEVC Main10
//! (H.264 8-bit when `proxy.codec = "h264"`), keyframe every second, stereo AAC when the
//! clip has audio (slow motion has none), HLG tone-mapped to SDR Rec.709.
//!
//! The proxy is always limited range. Full-range sources (Canon, iPhone and other phone
//! video, `color_range = pc`) are converted by the CPU scaler (`out_range=tv`, which reads
//! the input range from the frame and leaves limited-range input bit-identical); they skip
//! the all-GPU plan because `vpp_amf` ignores its range options (D96, P13-T0).
//!
//! Encoder plans, tried in order until one works (P0-T5 measured AMF; this module adds the
//! all-GPU path):
//! 1. `amf`: AMF decode → `vpp_amf` scale on the GPU → `hevc_amf` (~9× real time for 4K24
//!    on Strix Halo, frames never leave the GPU). Not for HLG (needs the CPU tone-map)
//!    nor full-range sources (need the CPU range conversion).
//! 2. `amf-hybrid`: D3D11VA decode → CPU scale (+ `zscale`/`tonemap` for HLG) → `hevc_amf`
//!    (~6× real time, the P0-T5 setup).
//! 3. `videotoolbox` (macOS, untested here).
//! 4. `software`: libx265 / libx264.
//!
//! A plan that fails while a later one succeeds on the same clip is marked broken for the
//! rest of the process, so a machine without a working AMF runtime stops trying it.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Instant;

use anyhow::Context;
use async_trait::async_trait;
use dailies_core::db::now_ms;
use dailies_core::{ClipId, Config, Library};
use dailies_jobs::{JobCtx, ResourceClass, Stage};
use tokio::sync::OnceCell;

use crate::ffmpeg::{self, Capabilities, Tools, VideoInfo};
use crate::hash;

/// Code version of the proxy recipe. Bump to re-encode every proxy.
pub const PROXY_RECIPE: &str = "proxy-v1";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    Hevc10,
    H264,
}

impl Codec {
    pub fn from_config(s: &str) -> Self {
        if s == "h264" {
            Codec::H264
        } else {
            Codec::Hevc10
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Codec::Hevc10 => "hevc",
            Codec::H264 => "h264",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Plan {
    AmfGpu,
    AmfHybrid,
    VideoToolbox,
    Software,
}

impl Plan {
    pub const ALL: [Plan; 4] = [
        Plan::AmfGpu,
        Plan::AmfHybrid,
        Plan::VideoToolbox,
        Plan::Software,
    ];
    pub fn as_str(self) -> &'static str {
        match self {
            Plan::AmfGpu => "amf",
            Plan::AmfHybrid => "amf-hybrid",
            Plan::VideoToolbox => "videotoolbox",
            Plan::Software => "software",
        }
    }
    fn index(self) -> usize {
        Plan::ALL.iter().position(|p| *p == self).unwrap()
    }
}

/// Failures of a plan on clips a later plan then encoded fine. At [`BROKEN_AFTER`] the plan
/// is skipped for the rest of the run (one odd clip doesn't disable the GPU path).
static FAILURES: [AtomicU32; 4] = [
    AtomicU32::new(0),
    AtomicU32::new(0),
    AtomicU32::new(0),
    AtomicU32::new(0),
];
const BROKEN_AFTER: u32 = 3;

/// Candidate plans for this ffmpeg build, best first.
pub fn plans(
    caps: &Capabilities,
    codec: Codec,
    software_only: bool,
    tonemap: bool,
    full_range: bool,
) -> Vec<Plan> {
    let mut v = Vec::new();
    let (amf, vt, sw) = match codec {
        Codec::Hevc10 => ("hevc_amf", "hevc_videotoolbox", "libx265"),
        Codec::H264 => ("h264_amf", "h264_videotoolbox", "libx264"),
    };
    if !software_only {
        if caps.has_encoder(amf) {
            if !tonemap && !full_range && caps.has_hwaccel("amf") && caps.has_filter("vpp_amf") {
                v.push(Plan::AmfGpu);
            }
            v.push(Plan::AmfHybrid);
        }
        if caps.has_encoder(vt) {
            v.push(Plan::VideoToolbox);
        }
    }
    if caps.has_encoder(sw) {
        v.push(Plan::Software);
    }
    v
}

/// Proxy size: fit inside 1920×1080 (1080×1920 for portrait), keep the aspect ratio, even
/// dimensions, never upscale.
pub fn proxy_dims(w: u32, h: u32) -> (u32, u32) {
    let (max_w, max_h) = if h > w { (1080, 1920) } else { (1920, 1080) };
    let s = (max_w as f64 / w as f64)
        .min(max_h as f64 / h as f64)
        .min(1.0);
    let even = |x: f64| ((x / 2.0).round() as u32 * 2).max(2);
    (even(w as f64 * s), even(h as f64 * s))
}

/// HLG (BT.2020, ARIB STD-B67) → SDR BT.709, limited range, on the CPU.
pub const TONEMAP_HLG: &str = "zscale=tin=arib-std-b67:min=bt2020nc:pin=bt2020:rin=tv:t=linear:npl=100:p=bt2020:m=bt2020nc,format=gbrpf32le,zscale=p=bt709,tonemap=tonemap=hable:desat=0,zscale=t=bt709:m=bt709:r=tv";

const SET_BT709: &str = "setparams=range=tv:colorspace=bt709:color_primaries=bt709:color_trc=bt709";

/// The full ffmpeg argument list (after the global flags `ffmpeg::run` adds).
pub fn proxy_args(
    plan: Plan,
    codec: Codec,
    input: &Path,
    info: &VideoInfo,
    tonemap: bool,
    output: &Path,
) -> Vec<String> {
    let (w, h) = proxy_dims(info.width, info.height);
    let gop = info.fps().round().max(1.0) as u32;
    let ten = codec == Codec::Hevc10;
    let mut a: Vec<String> = vec!["-y".into()];
    match plan {
        Plan::AmfGpu => {
            a.extend(["-hwaccel", "amf", "-hwaccel_output_format", "amf"].map(String::from))
        }
        Plan::AmfHybrid => a.extend(["-hwaccel", "d3d11va"].map(String::from)),
        Plan::VideoToolbox => a.extend(["-hwaccel", "videotoolbox"].map(String::from)),
        Plan::Software => {}
    }
    a.push("-i".into());
    a.push(input.to_string_lossy().into_owned());
    a.extend(["-map", "0:v:0"].map(String::from));
    if info.has_audio {
        a.extend(["-map", "0:a:0", "-c:a", "aac", "-b:a", "128k", "-ac", "2"].map(String::from));
    } else {
        a.push("-an".into());
    }
    let sw_fmt = if ten { "p010le" } else { "nv12" };
    let vf = match plan {
        Plan::AmfGpu => format!(
            "vpp_amf=w={w}:h={h}:format={}",
            if ten { "p010" } else { "nv12" }
        ),
        Plan::Software => {
            let fmt = if ten { "yuv420p10le" } else { "yuv420p" };
            if tonemap {
                format!("scale={w}:{h}:out_range=tv,{TONEMAP_HLG},format={fmt}")
            } else {
                format!("scale={w}:{h}:out_range=tv,format={fmt}")
            }
        }
        _ => {
            if tonemap {
                format!("scale={w}:{h}:out_range=tv,{TONEMAP_HLG},format={sw_fmt}")
            } else {
                format!("scale={w}:{h}:out_range=tv,format={sw_fmt}")
            }
        }
    };
    // Frame properties win over the `-color_*` output options in ffmpeg 7+, so tag the
    // frames too: the browser converts YUV->RGB by these tags (limited range, BT.709).
    let vf = format!("{vf},{SET_BT709}");
    a.extend(["-vf".into(), vf]);
    let enc: &[&str] = match (plan, codec) {
        (Plan::AmfGpu | Plan::AmfHybrid, Codec::Hevc10) => &[
            "-c:v",
            "hevc_amf",
            "-quality",
            "quality",
            "-rc",
            "vbr_peak",
            "-b:v",
            "10M",
            "-maxrate",
            "14M",
            "-profile:v",
            "main10",
            "-tag:v",
            "hvc1",
        ],
        (Plan::AmfGpu | Plan::AmfHybrid, Codec::H264) => &[
            "-c:v", "h264_amf", "-quality", "quality", "-rc", "vbr_peak", "-b:v", "12M",
            "-maxrate", "16M",
        ],
        (Plan::VideoToolbox, Codec::Hevc10) => &[
            "-c:v",
            "hevc_videotoolbox",
            "-b:v",
            "10M",
            "-profile:v",
            "main10",
            "-tag:v",
            "hvc1",
        ],
        (Plan::VideoToolbox, Codec::H264) => &["-c:v", "h264_videotoolbox", "-b:v", "12M"],
        (Plan::Software, Codec::Hevc10) => &[
            "-c:v",
            "libx265",
            "-preset",
            "fast",
            "-crf",
            "22",
            "-profile:v",
            "main10",
            "-tag:v",
            "hvc1",
        ],
        (Plan::Software, Codec::H264) => &["-c:v", "libx264", "-preset", "veryfast", "-crf", "20"],
    };
    a.extend(enc.iter().map(|s| s.to_string()));
    if plan == Plan::Software && codec == Codec::Hevc10 {
        a.extend([
            "-x265-params".into(),
            format!("keyint={gop}:min-keyint={gop}:log-level=error"),
        ]);
    } else {
        a.extend(["-g".into(), gop.to_string()]);
        if plan == Plan::Software {
            a.extend(["-keyint_min".into(), gop.to_string()]);
        }
    }
    a.extend(
        [
            "-color_range",
            "tv",
            "-colorspace",
            "bt709",
            "-color_primaries",
            "bt709",
            "-color_trc",
            "bt709",
            "-fps_mode",
            "passthrough",
            "-map_metadata",
            "-1",
            "-map_chapters",
            "-1",
            "-movflags",
            "+faststart",
        ]
        .map(String::from),
    );
    a.push(output.to_string_lossy().into_owned());
    a
}

/// What a finished encode looked like.
#[derive(Debug, Clone)]
pub struct Encoded {
    pub plan: Plan,
    pub info: VideoInfo,
    pub seconds: f64,
    pub tonemapped: bool,
}

/// Encode `input` → `output` trying each plan. `progress` gets 0..1.
pub async fn encode(
    tools: &Tools,
    caps: &Capabilities,
    codec: Codec,
    software_only: bool,
    input: &Path,
    info: &VideoInfo,
    tonemap: bool,
    output: &Path,
    progress: &(dyn Fn(f64) + Send + Sync),
) -> anyhow::Result<Encoded> {
    let tonemap = tonemap && caps.has_filter("zscale") && caps.has_filter("tonemap");
    let candidates: Vec<Plan> = plans(caps, codec, software_only, tonemap, info.full_range());
    anyhow::ensure!(
        !candidates.is_empty(),
        "this ffmpeg has no {} encoder",
        codec.as_str()
    );
    let mut failed: Vec<(Plan, String)> = Vec::new();
    for plan in candidates {
        if FAILURES[plan.index()].load(Ordering::Relaxed) >= BROKEN_AFTER {
            continue;
        }
        let t0 = Instant::now();
        let dur = info.duration_s.max(0.001);
        let args = proxy_args(plan, codec, input, info, tonemap, output);
        // Hardware sessions occasionally fail to open while another GPU job starts
        // (seen once on the real card); one retry before falling back.
        let tries = if plan == Plan::Software { 1 } else { 2 };
        let mut r = Err(anyhow::anyhow!("not run"));
        for attempt in 0..tries {
            if attempt > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
            let _ = std::fs::remove_file(output);
            r = ffmpeg::run(tools, &args, None, &|t| progress((t / dur).min(1.0))).await;
            if r.is_ok() {
                break;
            }
        }
        match r {
            Ok(()) => {
                let out = ffmpeg::probe(tools, output).await?;
                for (p, e) in &failed {
                    let n = FAILURES[p.index()].fetch_add(1, Ordering::Relaxed) + 1;
                    tracing::warn!(plan = p.as_str(), failures = n, error = %e, "proxy encoder plan failed where a fallback worked");
                }
                return Ok(Encoded {
                    plan,
                    info: out,
                    seconds: t0.elapsed().as_secs_f64(),
                    tonemapped: tonemap,
                });
            }
            Err(e) => {
                tracing::info!(plan = plan.as_str(), error = %e, "proxy plan failed, trying the next");
                failed.push((plan, format!("{e:#}")));
            }
        }
    }
    let _ = std::fs::remove_file(output);
    anyhow::bail!(
        "every encoder failed: {}",
        failed
            .iter()
            .map(|(p, e)| format!("{}: {e}", p.as_str()))
            .collect::<Vec<_>>()
            .join("; ")
    )
}

/// The proxy stage. Reads the original (the only stage besides telemetry that does).
pub struct ProxyStage {
    config: Config,
    codec: Codec,
    caps: OnceCell<Capabilities>,
}

impl ProxyStage {
    pub fn new(config: &Config) -> Self {
        Self {
            config: config.clone(),
            codec: Codec::from_config(&config.proxy.codec),
            caps: OnceCell::new(),
        }
    }
}

pub fn proxy_rel_path(clip: ClipId) -> String {
    format!("proxies/{clip}.mp4")
}

/// Record a proxy file in `clip_files` (role `proxy`) with its hashes.
pub async fn record_proxy_file(
    db: &dailies_core::Db,
    library: &Library,
    clip: ClipId,
) -> anyhow::Result<()> {
    let path = library.proxy_path(clip);
    let p2 = path.clone();
    let (xxh3, md5, size) = tokio::task::spawn_blocking(move || hash::xxh3_md5(&p2)).await??;
    let mtime = hash::mtime_ms(&path);
    sqlx::query(
        "INSERT INTO clip_files (clip_id, role, name, path, size, mtime, xxh3, md5, local_state, ingested_at)
         VALUES (?1, 'proxy', ?2, ?3, ?4, ?5, ?6, ?7, 'present', ?8)
         ON CONFLICT(path) DO UPDATE SET clip_id = excluded.clip_id, size = excluded.size,
             mtime = excluded.mtime, xxh3 = excluded.xxh3, md5 = excluded.md5,
             local_state = 'present', ingested_at = excluded.ingested_at",
    )
    .bind(clip)
    .bind(format!("{clip}.mp4"))
    .bind(proxy_rel_path(clip))
    .bind(size as i64)
    .bind(mtime)
    .bind(xxh3)
    .bind(md5)
    .bind(now_ms())
    .execute(db.pool())
    .await?;
    Ok(())
}

/// Move `from` over `to`, retrying briefly: on Windows the old proxy may be open in the
/// player for a moment.
pub async fn replace_file(from: &Path, to: &Path) -> anyhow::Result<()> {
    let mut last = None;
    for _ in 0..20 {
        match std::fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(e) => last = Some(e),
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    Err(last.unwrap()).with_context(|| format!("replacing {}", to.display()))
}

#[async_trait]
impl Stage for ProxyStage {
    fn name(&self) -> &'static str {
        dailies_core::stage_names::PROXY
    }
    fn version(&self) -> String {
        format!("{PROXY_RECIPE}-{}", self.codec.as_str())
    }
    fn resource_class(&self) -> ResourceClass {
        ResourceClass::Media
    }
    fn max_attempts(&self) -> i64 {
        3
    }
    async fn run(&self, ctx: &JobCtx) -> anyhow::Result<()> {
        let (rel, state, profile): (String, String, String) = sqlx::query_as(
            "SELECT f.path, f.local_state, c.color_profile FROM clip_files f JOIN clips c ON c.id = f.clip_id
             WHERE f.clip_id = ?1 AND f.role = 'original' LIMIT 1",
        )
        .bind(ctx.clip_id)
        .fetch_optional(ctx.db.pool())
        .await?
        .with_context(|| format!("clip {} has no original file", ctx.clip_id))?;
        let tonemap = profile == "hlg";
        let dest = ctx.library.proxy_path(ctx.clip_id);

        // Re-run after a colour override: the proxy only changes if tone-mapping does. A
        // proxy without a recorded source range predates D96 (migration 0014 leaves only
        // full-range sources' proxies NULL) and is re-encoded.
        let existing: Option<(String, i64, String, Option<String>)> = sqlx::query_as(
            "SELECT pipeline_version, tonemapped, codec, source_range FROM proxies WHERE clip_id = ?1",
        )
        .bind(ctx.clip_id)
        .fetch_optional(ctx.db.pool())
        .await?;
        if let Some((v, tm, codec, range)) = existing
            && v == ctx.pipeline_version
            && (tm == 1) == tonemap
            && codec == self.codec.as_str()
            && range.is_some()
            && dest.is_file()
        {
            tracing::debug!(clip = ctx.clip_id, "proxy still valid; kept");
            return Ok(());
        }

        anyhow::ensure!(
            state == "present",
            "original is not on this disk ({state}); the proxy is made after it is rehydrated"
        );
        let input = ctx.library.join_relative(&rel)?;
        let tools = Tools::locate(&self.config)?;
        let caps = self
            .caps
            .get_or_try_init(|| ffmpeg::capabilities(&tools))
            .await?;
        let info = ffmpeg::probe(&tools, &input).await?;
        let tmp: PathBuf = ctx.temp_path("proxy.mp4");
        let progress_ctx = ctx.clone();
        let last = std::sync::Mutex::new(0.0f64);
        let enc = encode(
            &tools,
            caps,
            self.codec,
            self.config.proxy.encoder == "software",
            &input,
            &info,
            tonemap,
            &tmp,
            &|f| {
                // Throttle progress events to ~2% steps.
                let mut l = last.lock().unwrap();
                if f - *l >= 0.02 {
                    *l = f;
                    let c = progress_ctx.clone();
                    tokio::spawn(async move { c.progress(f * 0.95).await });
                }
            },
        )
        .await?;
        let out = &enc.info;
        let src_frames = info.frame_count() as i64;
        let got = out.frame_count() as i64;
        anyhow::ensure!(
            (got - src_frames).abs() <= 2,
            "proxy has {got} frames, the original {src_frames}"
        );
        replace_file(&tmp, &dest).await?;
        record_proxy_file(&ctx.db, &ctx.library, ctx.clip_id).await?;
        sqlx::query(
            "INSERT OR REPLACE INTO proxies (clip_id, codec, width, height, fps, frames, duration_s,
                has_audio, tonemapped, encoder, encode_s, pipeline_version, source_range)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
        )
        .bind(ctx.clip_id)
        .bind(self.codec.as_str())
        .bind(out.width as i64)
        .bind(out.height as i64)
        .bind(out.fps())
        .bind(got)
        .bind(out.duration_s)
        .bind(out.has_audio as i64)
        .bind(enc.tonemapped as i64)
        .bind(enc.plan.as_str())
        .bind((enc.seconds * 100.0).round() / 100.0)
        .bind(&ctx.pipeline_version)
        .bind(if info.full_range() { "pc" } else { "tv" })
        .execute(ctx.db.pool())
        .await?;
        tracing::info!(
            clip = ctx.clip_id,
            encoder = enc.plan.as_str(),
            full_range = info.full_range(),
            seconds = enc.seconds,
            speed = info.duration_s / enc.seconds.max(0.001),
            "proxy encoded"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dims_fit_1080p_box() {
        assert_eq!(proxy_dims(3840, 2160), (1920, 1080));
        assert_eq!(proxy_dims(1920, 1080), (1920, 1080));
        assert_eq!(proxy_dims(1728, 3072), (1080, 1920));
        assert_eq!(proxy_dims(1280, 720), (1280, 720));
        assert_eq!(proxy_dims(4096, 2160), (1920, 1012));
        assert_eq!(proxy_dims(320, 240), (320, 240));
    }

    fn caps(enc: &[&str], filt: &[&str], hw: &[&str]) -> Capabilities {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect();
        Capabilities {
            encoders: s(enc),
            filters: s(filt),
            hwaccels: s(hw),
        }
    }

    #[test]
    fn plan_order() {
        let c = caps(
            &["hevc_amf", "libx265", "h264_amf", "libx264"],
            &["vpp_amf"],
            &["amf", "d3d11va"],
        );
        assert_eq!(
            plans(&c, Codec::Hevc10, false, false, false),
            vec![Plan::AmfGpu, Plan::AmfHybrid, Plan::Software]
        );
        // HLG needs the CPU tone-map.
        assert_eq!(
            plans(&c, Codec::Hevc10, false, true, false),
            vec![Plan::AmfHybrid, Plan::Software]
        );
        // Full-range sources need the CPU range conversion (vpp_amf ignores its range options).
        assert_eq!(
            plans(&c, Codec::Hevc10, false, false, true),
            vec![Plan::AmfHybrid, Plan::Software]
        );
        assert_eq!(
            plans(&c, Codec::H264, true, false, false),
            vec![Plan::Software]
        );
        let mac = caps(&["hevc_videotoolbox", "libx265"], &[], &["videotoolbox"]);
        assert_eq!(
            plans(&mac, Codec::Hevc10, false, false, false),
            vec![Plan::VideoToolbox, Plan::Software]
        );
    }

    #[test]
    fn args_carry_the_d24_recipe() {
        let info = VideoInfo {
            width: 3840,
            height: 2160,
            fps_num: 24000,
            fps_den: 1001,
            duration_s: 10.0,
            frames: Some(240),
            pix_fmt: "yuv420p10le".into(),
            color_transfer: Some("bt709".into()),
            color_range: Some("tv".into()),
            has_audio: false,
            codec: "hevc".into(),
        };
        assert!(!info.full_range());
        let a = proxy_args(
            Plan::AmfGpu,
            Codec::Hevc10,
            Path::new("in.mp4"),
            &info,
            false,
            Path::new("o.mp4"),
        )
        .join(" ");
        assert!(a.contains("-hwaccel amf"), "{a}");
        assert!(a.contains("vpp_amf=w=1920:h=1080:format=p010"), "{a}");
        assert!(
            a.contains("-profile:v main10") && a.contains("-tag:v hvc1"),
            "{a}"
        );
        assert!(a.contains("-g 24") && a.contains("-an"), "{a}");
        assert!(
            a.contains("-color_range tv") && a.contains("-colorspace bt709"),
            "{a}"
        );
        let mut hlg = info.clone();
        hlg.has_audio = true;
        let a = proxy_args(
            Plan::AmfHybrid,
            Codec::Hevc10,
            Path::new("in.mp4"),
            &hlg,
            true,
            Path::new("o.mp4"),
        )
        .join(" ");
        assert!(
            a.contains("tonemap=tonemap=hable") && a.contains("format=p010le"),
            "{a}"
        );
        assert!(a.contains("-c:a aac") && a.contains("-ac 2"), "{a}");
        let a = proxy_args(
            Plan::Software,
            Codec::Hevc10,
            Path::new("in.mp4"),
            &info,
            false,
            Path::new("o.mp4"),
        )
        .join(" ");
        assert!(a.contains("keyint=24:min-keyint=24"), "{a}");
        // Every CPU path converts to limited range (a no-op for limited-range input) and
        // still tags the frames limited range for the browser (D96).
        assert!(a.contains("scale=1920:1080:out_range=tv,"), "{a}");
        assert!(a.contains("setparams=range=tv"), "{a}");
        let mut canon = info.clone();
        canon.pix_fmt = "yuvj420p".into();
        canon.color_range = Some("pc".into());
        assert!(canon.full_range());
        let a = proxy_args(
            Plan::AmfHybrid,
            Codec::Hevc10,
            Path::new("in.mp4"),
            &canon,
            false,
            Path::new("o.mp4"),
        )
        .join(" ");
        assert!(
            a.contains("scale=1920:1080:out_range=tv,format=p010le"),
            "{a}"
        );
    }
}
