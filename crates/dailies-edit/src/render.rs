//! Quick render (P11-T4): a sequence straight to a shareable MP4 with ffmpeg, no NLE.
//!
//! Two passes, so a long sequence never opens dozens of 4K HEVC decoders at once:
//! 1. each item → a normalised intermediate in `tmp/` (output size and rate, Rec.709: the
//!    DJI LUT on D-Log/D-Log2, HLG tone-mapped, letter/pillar-boxed, stereo 48 kHz audio or
//!    silence for clips without sound such as slow motion);
//! 2. the intermediates joined with cuts (`concat`) or crossfades (`xfade` +
//!    `acrossfade`), an optional music bed (looped, faded, ducked under speech with
//!    `sidechaincompress`) and optional burned-in captions from the transcript (`ass`),
//!    encoded with AMF (`h264_amf`) when this ffmpeg has it and it works, else libx264.
//!
//! `Source::Originals` reads the camera files (rehydrated first if evicted); `Draft` reads
//! the local proxies (1080p, never evicted, D17), which is several times faster.
//!
//! A render can also be loose clip ranges instead of a sequence (the phone's export,
//! P12-T3), keep the clips' own frame size (`native_size`), pick a look and encode HEVC.
//! One item with no music and no captions is encoded in a single pass.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::Instant;

use dailies_media::ffmpeg::{self, Tools};
use serde::Serialize;
use serde_json::{Value, json};
use sqlx::Row;

use crate::editor::{
    Editor, RehydrateSummary, TimelineSource, safe_stem, summary_detail, unique_path,
};
use crate::rate::Rate;
use crate::timeline::{Timeline, TimelineOptions};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    /// The camera originals, full quality (rehydrated from the backup if evicted).
    Originals,
    /// The local 1080p proxies: fast, works on evicted clips without downloading.
    Draft,
}

/// Output video codec. HEVC keeps 4K files phone-sized (tagged `hvc1` for Apple players).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum VideoCodec {
    #[default]
    H264,
    Hevc,
}

#[derive(Debug, Clone)]
pub struct RenderRequest {
    /// A sequence, or loose clip ranges.
    pub target: TimelineSource,
    pub source: Source,
    /// Absolute folder; `None` = the configured export folder.
    pub out_dir: Option<PathBuf>,
    /// Output frame height for landscape (width for portrait) sequences: 1080 default.
    pub height: u32,
    /// Crossfade between items, seconds (0 = straight cuts).
    pub crossfade_s: f64,
    /// A music file to lay under the edit (looped, ducked under speech).
    pub music: Option<PathBuf>,
    /// Music level, dB (default -14).
    pub music_db: f64,
    /// Burn the transcript in as captions.
    pub captions: bool,
    /// Apply the DJI LUT to D-Log / D-Log2 clips (default on).
    pub lut: bool,
    /// Force the frame rate (else the sequence's).
    pub rate: Option<Rate>,
    /// The look for D-Log / D-Log2 clips: `standard`, `vivid` or `off`; `None` = the
    /// configured look (`off` → standard, as for an editor).
    pub look: Option<String>,
    /// Keep the clips' aspect and size (the largest clip, short side at most `height`)
    /// instead of a 16:9 frame of `height`.
    pub native_size: bool,
    pub codec: VideoCodec,
}

impl RenderRequest {
    pub fn new(sequence_id: i64) -> Self {
        Self::of(TimelineSource::Sequence(sequence_id))
    }

    /// Loose clip ranges, named `title`.
    pub fn clips(title: &str, ranges: Vec<crate::timeline::ClipRange>) -> Self {
        Self::of(TimelineSource::Ranges {
            title: title.to_owned(),
            ranges,
        })
    }

    fn of(target: TimelineSource) -> Self {
        Self {
            target,
            source: Source::Originals,
            out_dir: None,
            height: 1080,
            crossfade_s: 0.0,
            music: None,
            music_db: -14.0,
            captions: false,
            lut: true,
            rate: None,
            look: None,
            native_size: false,
            codec: VideoCodec::H264,
        }
    }
}

/// One item's input to pass 1.
#[derive(Debug, Clone)]
pub struct ItemInput {
    pub path: PathBuf,
    pub seek_s: f64,
    pub dur_s: f64,
    pub has_audio: bool,
    pub tonemap: bool,
    /// LUT file name in the work dir (`lut_dlog.cube`), if one applies.
    pub lut: Option<String>,
}

/// Output frame size keeping the clips' own shape: the largest clip, scaled down so its
/// short side is at most `max_short` (never up), even sizes.
pub fn native_frame_size(t: &Timeline, max_short: u32) -> (u32, u32) {
    let (w, h) = t
        .clips
        .iter()
        .map(|c| (c.width.max(2) as f64, c.height.max(2) as f64))
        .fold(
            (0.0f64, 0.0f64),
            |a, b| if b.0 * b.1 > a.0 * a.1 { b } else { a },
        );
    let k = (max_short.max(240) as f64 / w.min(h)).min(1.0);
    let even = |v: f64| ((v * k).round() as u32 / 2 * 2).max(2);
    (even(w), even(h))
}

/// Output frame size: 16:9 landscape (or 9:16 when every clip is portrait), even sizes.
pub fn frame_size(t: &Timeline, height: u32) -> (u32, u32) {
    let h = height.clamp(240, 2160) / 2 * 2;
    let w = (h as f64 * 16.0 / 9.0).round() as u32 / 2 * 2;
    if t.clips.iter().all(|c| c.height > c.width) {
        (h, w)
    } else {
        (w, h)
    }
}

/// Pass-1 filter for one item: trim, constant rate, colour, fit + pad, 4:2:0; audio
/// resampled to stereo 48 kHz or silence. The scaler converts full-range originals (Canon,
/// phones) to limited range (`out_range=tv`; limited-range input is unchanged, D96).
pub fn item_filter(it: &ItemInput, w: u32, h: u32, rate: Rate) -> String {
    let mut v = format!(
        "[0:v:0]trim=duration={d:.6},setpts=PTS-STARTPTS,fps={rate},scale={w}:{h}:force_original_aspect_ratio=decrease:out_range=tv:flags=bicubic",
        d = it.dur_s
    );
    if it.tonemap {
        v.push(',');
        v.push_str(dailies_media::proxy::TONEMAP_HLG);
    }
    if let Some(l) = &it.lut {
        let _ = write!(v, ",format=rgb48le,lut3d=file={l}:interp=tetrahedral");
    }
    let _ = write!(
        v,
        ",pad={w}:{h}:(ow-iw)/2:(oh-ih)/2:color=black,setsar=1,format=yuv420p,setparams=range=tv:colorspace=bt709:color_primaries=bt709:color_trc=bt709[v]"
    );
    let a = if it.has_audio {
        format!(
            "[0:a:0]atrim=duration={d:.6},asetpts=PTS-STARTPTS,aresample=48000,aformat=sample_fmts=fltp:channel_layouts=stereo,apad=whole_dur={d:.6}[a]",
            d = it.dur_s
        )
    } else {
        format!(
            "anullsrc=r=48000:cl=stereo,atrim=duration={d:.6},aformat=sample_fmts=fltp:channel_layouts=stereo[a]",
            d = it.dur_s
        )
    };
    format!("{v};\n{a}")
}

/// Where each item starts on the output timeline (crossfades overlap neighbours).
pub fn starts(durs: &[f64], fade: f64) -> Vec<f64> {
    let mut out = Vec::with_capacity(durs.len());
    let mut t = 0.0;
    for (i, d) in durs.iter().enumerate() {
        out.push(t);
        t += d - if i + 1 < durs.len() { fade } else { 0.0 };
    }
    out
}

/// The crossfade actually used: at most 2 s and under half the shortest item.
pub fn effective_fade(durs: &[f64], want: f64) -> f64 {
    if durs.len() < 2 || want <= 0.0 {
        return 0.0;
    }
    let min = durs.iter().copied().fold(f64::INFINITY, f64::min);
    want.min(2.0).min(min / 2.0 - 0.05).max(0.0)
}

/// Pass-2 filter over `n` intermediates (inputs 0..n), plus music at input `n` when
/// `music`, captions from `captions.ass` in the working directory.
pub fn join_filter(durs: &[f64], fade: f64, music_db: Option<f64>, captions: bool) -> String {
    let n = durs.len();
    let mut f = String::new();
    let total: f64 = durs.iter().sum::<f64>() - fade * (n.saturating_sub(1)) as f64;
    if fade <= 0.0 || n == 1 {
        for i in 0..n {
            let _ = write!(f, "[{i}:v:0][{i}:a:0]");
        }
        let _ = writeln!(f, "concat=n={n}:v=1:a=1[vc][ac];");
    } else {
        let st = starts(durs, fade);
        let mut vl = "[0:v:0]".to_owned();
        let mut al = "[0:a:0]".to_owned();
        for (i, &off) in st.iter().enumerate().skip(1) {
            let (vo, ao) = if i + 1 == n {
                ("[vc]".to_owned(), "[ac]".to_owned())
            } else {
                (format!("[vx{i}]"), format!("[ax{i}]"))
            };
            let _ = writeln!(
                f,
                "{vl}[{i}:v:0]xfade=transition=fade:duration={fade:.4}:offset={off:.4}{vo};"
            );
            let _ = writeln!(f, "{al}[{i}:a:0]acrossfade=d={fade:.4}:c1=tri:c2=tri{ao};");
            vl = vo;
            al = ao;
        }
    }
    let vout = if captions {
        let _ = writeln!(f, "[vc]ass=captions.ass[vout];");
        "[vout]"
    } else {
        "[vc]"
    };
    match music_db {
        Some(db) => {
            let fade_out = (total - 2.5).max(0.0);
            let _ = writeln!(
                f,
                "[{n}:a:0]atrim=duration={total:.4},asetpts=PTS-STARTPTS,aresample=48000,aformat=sample_fmts=fltp:channel_layouts=stereo,volume={db:.1}dB,afade=t=in:d=1,afade=t=out:st={fade_out:.3}:d=2.5[mus];"
            );
            let _ = writeln!(f, "[ac]asplit=2[am][sc];");
            let _ = writeln!(
                f,
                "[mus][sc]sidechaincompress=threshold=0.02:ratio=6:attack=20:release=600[duck];"
            );
            let _ = write!(
                f,
                "[am][duck]amix=inputs=2:duration=first:normalize=0[aout]"
            );
        }
        None => {
            let _ = write!(f, "[ac]anull[aout]");
        }
    }
    // Rename the video label so callers can always map [vout] / [aout].
    if vout == "[vc]" {
        f = f.replace("[vc]", "[vout]");
    }
    f
}

/// ASS time `H:MM:SS.cc`.
fn ass_time(t: f64) -> String {
    let cs = (t.max(0.0) * 100.0).round() as i64;
    format!(
        "{}:{:02}:{:02}.{:02}",
        cs / 360_000,
        (cs / 6000) % 60,
        (cs / 100) % 60,
        cs % 100
    )
}

/// A caption on the output timeline.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Caption {
    pub t0: f64,
    pub t1: f64,
    pub text: String,
}

/// An ASS subtitle file for `captions` at frame size `w`×`h`.
pub fn ass(captions: &[Caption], w: u32, h: u32) -> String {
    let size = (h.min(w) as f64 * 0.055).round() as u32;
    let margin = (h as f64 * 0.06).round() as u32;
    let mut s = format!(
        "[Script Info]\nScriptType: v4.00+\nPlayResX: {w}\nPlayResY: {h}\nWrapStyle: 0\nScaledBorderAndShadow: yes\n\n\
[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
Style: Default,Arial,{size},&H00FFFFFF,&H000000FF,&H00000000,&H64000000,-1,0,0,0,100,100,0,0,1,{o},1,2,{m},{m},{margin},1\n\n\
[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
        o = (size as f64 / 14.0).max(1.5),
        m = margin
    );
    for c in captions {
        let text = c
            .text
            .replace('\\', "\\\\")
            .replace('{', "(")
            .replace('}', ")")
            .replace('\n', " ");
        let _ = writeln!(
            s,
            "Dialogue: 0,{},{},Default,,0,0,0,,{}",
            ass_time(c.t0),
            ass_time(c.t1),
            text
        );
    }
    s
}

/// Transcript lines of every item, mapped onto the output timeline.
pub async fn captions_for(
    ed: &Editor,
    t: &Timeline,
    durs: &[f64],
    fade: f64,
) -> anyhow::Result<Vec<Caption>> {
    let st = starts(durs, fade);
    let mut out = Vec::new();
    for (i, it) in t.items.iter().enumerate() {
        let c = t.clip(it);
        let (a, b) = (c.rate.secs(it.src_in), c.rate.secs(it.src_out));
        let rows = sqlx::query(
            "SELECT t0, t1, text FROM transcript_lines WHERE clip_id = ?1 AND t1 > ?2 AND t0 < ?3
             AND low_conf = 0 ORDER BY t0",
        )
        .bind(c.clip_id)
        .bind(a)
        .bind(b)
        .fetch_all(ed.db.pool())
        .await?;
        for r in rows {
            let (t0, t1): (f64, f64) = (r.get("t0"), r.get("t1"));
            let o0 = st[i] + (t0.max(a) - a);
            let o1 = st[i] + (t1.min(b) - a);
            if o1 - o0 >= 0.2 {
                out.push(Caption {
                    t0: o0,
                    t1: o1,
                    text: r.get("text"),
                });
            }
        }
    }
    Ok(out)
}

/// Video encoder arguments for `encoder` (`h264_amf`, `libx264`, `hevc_amf`, `libx265`) at
/// a frame of `pixels`; the bitrates scale from 12/20 Mbit/s for 1080p H.264, HEVC at
/// two thirds of that.
pub fn codec_args(encoder: &str, pixels: u64) -> Vec<String> {
    let k = (pixels as f64 / (1920.0 * 1080.0)).max(0.25);
    let mbit = |base: f64| format!("{}M", (base * k).round().max(2.0) as u64);
    let v: Vec<String> = match encoder {
        "h264_amf" if pixels <= 1920 * 1080 => return encoder_args(true),
        "libx264" => return encoder_args(false),
        "h264_amf" => vec![
            "-c:v".into(),
            "h264_amf".into(),
            "-quality".into(),
            "balanced".into(),
            "-rc".into(),
            "vbr_peak".into(),
            "-b:v".into(),
            mbit(12.0),
            "-maxrate".into(),
            mbit(20.0),
        ],
        "hevc_amf" => vec![
            "-c:v".into(),
            "hevc_amf".into(),
            "-quality".into(),
            "balanced".into(),
            "-rc".into(),
            "vbr_peak".into(),
            "-b:v".into(),
            mbit(8.0),
            "-maxrate".into(),
            mbit(14.0),
            "-profile:v".into(),
            "main".into(),
            "-tag:v".into(),
            "hvc1".into(),
        ],
        _ => vec![
            "-c:v".into(),
            "libx265".into(),
            "-preset".into(),
            "fast".into(),
            "-crf".into(),
            "22".into(),
            "-tag:v".into(),
            "hvc1".into(),
            "-x265-params".into(),
            "log-level=error".into(),
        ],
    };
    v
}

/// Encoders to try in order for `codec`: hardware first when allowed and present, then
/// software; HEVC falls back to H.264 when this ffmpeg has no HEVC encoder at all.
pub fn encoder_chain(
    codec: VideoCodec,
    hw_allowed: bool,
    has: &dyn Fn(&str) -> bool,
) -> Vec<&'static str> {
    let mut v = Vec::new();
    if codec == VideoCodec::Hevc {
        if hw_allowed && has("hevc_amf") {
            v.push("hevc_amf");
        }
        if has("libx265") {
            v.push("libx265");
        }
    }
    if v.is_empty() || codec == VideoCodec::H264 {
        if hw_allowed && has("h264_amf") {
            v.push("h264_amf");
        }
        v.push("libx264");
    }
    v
}

/// Video encoder arguments: AMF H.264 or libx264.
pub fn encoder_args(amf: bool) -> Vec<String> {
    let v: &[&str] = if amf {
        &[
            "-c:v", "h264_amf", "-quality", "balanced", "-rc", "vbr_peak", "-b:v", "12M",
            "-maxrate", "20M",
        ]
    } else {
        &["-c:v", "libx264", "-preset", "veryfast", "-crf", "20"]
    };
    v.iter().map(|s| (*s).to_owned()).collect()
}

const TAGS: [&str; 10] = [
    "-colorspace",
    "bt709",
    "-color_primaries",
    "bt709",
    "-color_trc",
    "bt709",
    "-color_range",
    "tv",
    "-movflags",
    "+faststart",
];

impl Editor {
    /// Start a quick render in the background; returns its output id.
    pub async fn start_render(&self, req: RenderRequest) -> anyhow::Result<i64> {
        let id = self.begin_render(&req, json!({})).await?;
        let me = self.clone();
        tokio::spawn(async move {
            let r = me.run_render(id, &req).await;
            me.finish(id, &r).await;
        });
        Ok(id)
    }

    /// Check a render request and record its `edit_outputs` row (`running`); `extra` is
    /// merged into the row's detail. Run it with [`Editor::run_render`] and record the
    /// result with [`Editor::finish`] (callers that want to cancel hold that task).
    pub async fn begin_render(&self, req: &RenderRequest, extra: Value) -> anyhow::Result<i64> {
        if let TimelineSource::Sequence(seq) = req.target {
            dailies_core::sequences::sequence(&self.db, seq)
                .await?
                .ok_or_else(|| anyhow::anyhow!("no sequence {seq}"))?;
        }
        if let Some(m) = &req.music {
            anyhow::ensure!(m.is_file(), "no music file at {}", m.display());
        }
        if let Some(l) = &req.look {
            anyhow::ensure!(
                matches!(l.as_str(), "standard" | "vivid" | "off"),
                "look must be standard, vivid or off"
            );
        }
        let mut detail = json!({"source": req.source, "crossfade_s": req.crossfade_s,
                "captions": req.captions, "music": req.music});
        if let TimelineSource::Ranges { ranges, .. } = &req.target {
            detail["ranges"] = json!(ranges);
        }
        if let (Value::Object(d), Value::Object(x)) = (&mut detail, extra) {
            d.extend(x);
        }
        self.begin(req.target.sequence_id(), "render", &detail)
            .await
    }

    /// Render now (in the caller's task); returns the finished output row.
    pub async fn render(&self, req: &RenderRequest) -> anyhow::Result<crate::editor::Output> {
        let id = self.begin_render(req, json!({})).await?;
        let r = self.run_render(id, req).await;
        self.finish(id, &r).await;
        self.output(id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("output {id} vanished"))
    }

    /// Run a render whose row [`Editor::begin_render`] created. The work folder is removed
    /// even when the task is aborted (ffmpeg is killed with it).
    pub async fn run_render(
        &self,
        id: i64,
        req: &RenderRequest,
    ) -> anyhow::Result<(PathBuf, Value)> {
        let started = Instant::now();
        let cfg = self.config();
        let tools = Tools::locate(&cfg)?;
        let dir = self.out_dir(req.out_dir.as_deref())?;
        let opts = TimelineOptions {
            rate: req.rate,
            ..Default::default()
        };
        let (t, rehydrated) = match req.source {
            Source::Originals => self.ensure_originals_of(&req.target, &opts).await?,
            Source::Draft => (
                self.timeline_of(&req.target, &opts).await?,
                RehydrateSummary::default(),
            ),
        };
        let (w, h) = if req.native_size {
            native_frame_size(&t, req.height)
        } else {
            frame_size(&t, req.height)
        };
        let work = WorkDir(self.library.tmp_dir().join(format!(
            "render-{id}-{}",
            dailies_core::fsutil::random_token()
        )));
        std::fs::create_dir_all(&work.0)?;
        let r = self
            .render_in(id, req, &cfg, &tools, &t, &work.0, (w, h), &dir)
            .await;
        drop(work);
        let (path, mut detail) = r?;
        let base = summary_detail(&t, "render", &rehydrated);
        if let (Value::Object(d), Value::Object(b)) = (&mut detail, base) {
            for (k, v) in b {
                d.entry(k).or_insert(v);
            }
        }
        detail["render_s"] = json!((started.elapsed().as_secs_f64() * 10.0).round() / 10.0);
        Ok((path, detail))
    }

    #[allow(clippy::too_many_arguments)]
    async fn render_in(
        &self,
        id: i64,
        req: &RenderRequest,
        cfg: &dailies_core::Config,
        tools: &Tools,
        t: &Timeline,
        work: &Path,
        (w, h): (u32, u32),
        dir: &Path,
    ) -> anyhow::Result<(PathBuf, Value)> {
        // LUTs into the work dir, so filter strings carry no Windows paths.
        let mut lut_files = std::collections::BTreeMap::new();
        let use_lut = req.lut && req.look.as_deref() != Some("off");
        if use_lut {
            for (p, f) in self.luts_for_look(req.look.as_deref()) {
                let name = format!("lut_{p}.cube");
                std::fs::copy(&f, work.join(&name))?;
                lut_files.insert(p, name);
            }
        }
        let mut inputs = Vec::new();
        let mut warnings = Vec::new();
        for it in &t.items {
            let c = t.clip(it);
            let (path, has_audio, tonemap) = match req.source {
                Source::Originals => (c.path.clone(), c.has_audio, c.profile == "hlg"),
                Source::Draft => {
                    let p: Option<(i64, i64)> = sqlx::query_as(
                        "SELECT p.has_audio, p.tonemapped FROM proxies p JOIN clip_files f
                         ON f.clip_id = p.clip_id AND f.role = 'proxy' AND f.local_state = 'present'
                         WHERE p.clip_id = ?1",
                    )
                    .bind(c.clip_id)
                    .fetch_optional(self.db.pool())
                    .await?;
                    let Some((a, tm)) = p else {
                        anyhow::bail!(
                            "clip {} has no proxy yet; render from the originals instead",
                            c.clip_id
                        );
                    };
                    (
                        self.library.proxy_path(c.clip_id),
                        a == 1,
                        c.profile == "hlg" && tm == 0,
                    )
                }
            };
            let lut = if c.is_log() {
                let l = lut_files.get(&c.profile).cloned();
                if l.is_none() && use_lut {
                    warnings.push(format!(
                        "no DJI LUT for {} in the LUT folder; clip {} stays flat",
                        c.profile_label(),
                        c.clip_id
                    ));
                }
                l
            } else {
                None
            };
            inputs.push(ItemInput {
                path,
                seek_s: c.rate.secs(it.src_in),
                dur_s: c.rate.secs(it.src_out - it.src_in),
                has_audio,
                tonemap,
                lut,
            });
        }
        let caps = ffmpeg::capabilities(tools).await.unwrap_or_default();
        let chain = encoder_chain(req.codec, cfg.edit.render_encoder != "software", &|e| {
            caps.has_encoder(e)
        });
        if req.codec == VideoCodec::Hevc && !chain[0].starts_with("hevc") && chain[0] != "libx265" {
            warnings.push("this ffmpeg has no HEVC encoder; rendered H.264".into());
        }
        let pixels = w as u64 * h as u64;
        let n = inputs.len();
        let durs: Vec<f64> = inputs.iter().map(|i| i.dur_s).collect();
        let fade = effective_fade(&durs, req.crossfade_s);
        let total: f64 = durs.iter().sum::<f64>() - fade * (n.saturating_sub(1)) as f64;
        let out = unique_path(dir, &safe_stem(&t.title), "mp4");
        if n == 1 && req.music.is_none() && !req.captions {
            let encoder = self
                .render_single(
                    id,
                    tools,
                    &inputs[0],
                    (w, h),
                    t.rate,
                    &chain,
                    work,
                    &mut warnings,
                )
                .await?;
            return self.place_output(work, &out, req, (w, h), encoder, fade, 0, total, warnings);
        }
        // Pass 1: one intermediate per item (70% of the progress).
        for (i, inp) in inputs.iter().enumerate() {
            let filter = item_filter(inp, w, h, t.rate);
            let fname = format!("f{i:04}.txt");
            std::fs::write(work.join(&fname), &filter)?;
            let mut args: Vec<String> = vec!["-y".into()];
            if inp.seek_s > 0.0 {
                args.extend(["-ss".into(), format!("{:.6}", inp.seek_s)]);
            }
            args.extend([
                "-t".into(),
                format!("{:.6}", inp.dur_s + 0.5),
                "-i".into(),
                inp.path.to_string_lossy().into_owned(),
                "-/filter_complex".into(),
                fname,
                "-map".into(),
                "[v]".into(),
                "-map".into(),
                "[a]".into(),
                "-c:v".into(),
                "libx264".into(),
                "-preset".into(),
                "ultrafast".into(),
                "-qp".into(),
                "12".into(),
                "-c:a".into(),
                "pcm_s16le".into(),
                format!("i{i:04}.mkv"),
            ]);
            let (base, span) = (i as f64 / n as f64 * 0.7, 0.7 / n as f64);
            let me = self.clone();
            let d = inp.dur_s;
            let last = std::sync::Mutex::new(Instant::now());
            ffmpeg::run(tools, &args, Some(work), &move |s| {
                let mut l = last.lock().unwrap();
                if l.elapsed().as_millis() > 500 {
                    *l = Instant::now();
                    let me = me.clone();
                    let p = base + span * (s / d).min(1.0);
                    tokio::spawn(async move { me.progress(id, p).await });
                }
            })
            .await
            .map_err(|e| anyhow::anyhow!("item {} ({}): {e:#}", i + 1, inp.path.display()))?;
        }
        self.progress(id, 0.7).await;
        // Captions and music.
        let mut n_captions = 0;
        if req.captions {
            let caps_list = captions_for(self, t, &durs, fade).await?;
            n_captions = caps_list.len();
            std::fs::write(work.join("captions.ass"), ass(&caps_list, w, h))?;
        }
        let filter = join_filter(
            &durs,
            fade,
            req.music.as_ref().map(|_| req.music_db),
            req.captions,
        );
        std::fs::write(work.join("join.txt"), &filter)?;
        let mut encoders = chain.iter().copied();
        let mut encoder = encoders.next().unwrap_or("libx264");
        loop {
            let mut args: Vec<String> = vec!["-y".into()];
            for i in 0..n {
                args.extend(["-i".into(), format!("i{i:04}.mkv")]);
            }
            if let Some(m) = &req.music {
                args.extend([
                    "-stream_loop".into(),
                    "-1".into(),
                    "-i".into(),
                    m.to_string_lossy().into_owned(),
                ]);
            }
            args.extend([
                "-/filter_complex".into(),
                "join.txt".into(),
                "-map".into(),
                "[vout]".into(),
                "-map".into(),
                "[aout]".into(),
                "-r".into(),
                t.rate.to_string(),
                "-pix_fmt".into(),
                "yuv420p".into(),
            ]);
            args.extend(codec_args(encoder, pixels));
            args.extend(TAGS.iter().map(|s| (*s).to_owned()));
            args.extend([
                "-c:a".into(),
                "aac".into(),
                "-b:a".into(),
                "192k".into(),
                "-t".into(),
                format!("{total:.4}"),
                "out.mp4".into(),
            ]);
            let me = self.clone();
            let last = std::sync::Mutex::new(Instant::now());
            let r = ffmpeg::run(tools, &args, Some(work), &move |s| {
                let mut l = last.lock().unwrap();
                if l.elapsed().as_millis() > 500 {
                    *l = Instant::now();
                    let me = me.clone();
                    let p = 0.7 + 0.29 * (s / total.max(0.1)).min(1.0);
                    tokio::spawn(async move { me.progress(id, p).await });
                }
            })
            .await;
            match (r, encoders.next()) {
                (Ok(()), _) => break,
                (Err(e), Some(next)) => {
                    tracing::warn!(error = %format!("{e:#}"), "{encoder} encode failed; retrying with {next}");
                    warnings.push(format!("{encoder} encode failed; used {next}"));
                    encoder = next;
                }
                (Err(e), None) => return Err(e),
            }
        }
        self.place_output(
            work,
            &out,
            req,
            (w, h),
            encoder,
            fade,
            n_captions,
            total,
            warnings,
        )
    }

    /// One item straight to the final file (no intermediate), trying `chain` in order.
    #[allow(clippy::too_many_arguments)]
    async fn render_single(
        &self,
        id: i64,
        tools: &Tools,
        inp: &ItemInput,
        (w, h): (u32, u32),
        rate: Rate,
        chain: &[&'static str],
        work: &Path,
        warnings: &mut Vec<String>,
    ) -> anyhow::Result<&'static str> {
        std::fs::write(work.join("f0000.txt"), item_filter(inp, w, h, rate))?;
        let pixels = w as u64 * h as u64;
        let mut last_err = None;
        for (k, &encoder) in chain.iter().enumerate() {
            if let Some(e) = last_err.take() {
                tracing::warn!(error = %format!("{e:#}"), "{} encode failed; retrying with {encoder}", chain[k - 1]);
                warnings.push(format!("{} encode failed; used {encoder}", chain[k - 1]));
            }
            let mut args: Vec<String> = vec!["-y".into()];
            if inp.seek_s > 0.0 {
                args.extend(["-ss".into(), format!("{:.6}", inp.seek_s)]);
            }
            args.extend([
                "-t".into(),
                format!("{:.6}", inp.dur_s + 0.5),
                "-i".into(),
                inp.path.to_string_lossy().into_owned(),
                "-/filter_complex".into(),
                "f0000.txt".into(),
                "-map".into(),
                "[v]".into(),
                "-map".into(),
                "[a]".into(),
                "-r".into(),
                rate.to_string(),
            ]);
            args.extend(codec_args(encoder, pixels));
            args.extend(TAGS.iter().map(|s| (*s).to_owned()));
            args.extend([
                "-c:a".into(),
                "aac".into(),
                "-b:a".into(),
                "192k".into(),
                "-t".into(),
                format!("{:.6}", inp.dur_s),
                "out.mp4".into(),
            ]);
            let me = self.clone();
            let d = inp.dur_s;
            let last = std::sync::Mutex::new(Instant::now());
            let r = ffmpeg::run(tools, &args, Some(work), &move |s| {
                let mut l = last.lock().unwrap();
                if l.elapsed().as_millis() > 500 {
                    *l = Instant::now();
                    let me = me.clone();
                    let p = 0.99 * (s / d.max(0.1)).min(1.0);
                    tokio::spawn(async move { me.progress(id, p).await });
                }
            })
            .await;
            match r {
                Ok(()) => return Ok(encoder),
                Err(e) => last_err = Some(e),
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("no video encoder")))
    }

    /// Move `work/out.mp4` into place (never overwriting) and describe it.
    #[allow(clippy::too_many_arguments)]
    fn place_output(
        &self,
        work: &Path,
        out: &Path,
        req: &RenderRequest,
        (w, h): (u32, u32),
        encoder: &str,
        fade: f64,
        n_captions: usize,
        total: f64,
        warnings: Vec<String>,
    ) -> anyhow::Result<(PathBuf, Value)> {
        let part = work.join("out.mp4");
        if std::fs::rename(&part, out).is_err() {
            std::fs::copy(&part, out)?;
        }
        let size = std::fs::metadata(out).map(|m| m.len()).unwrap_or(0);
        Ok((
            out.to_owned(),
            json!({
                "source": req.source,
                "width": w,
                "height": h,
                "encoder": encoder,
                "codec": if encoder.starts_with("hevc") || encoder == "libx265" { "hevc" } else { "h264" },
                "look": req.look,
                "crossfade_s": fade,
                "captions": n_captions,
                "music": req.music,
                "output_duration_s": (total * 1000.0).round() / 1000.0,
                "bytes": size,
                "warnings": warnings,
            }),
        ))
    }
}

/// A render's work folder, removed when dropped (also when the render task is aborted).
struct WorkDir(PathBuf);

impl Drop for WorkDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fades_and_starts() {
        assert_eq!(effective_fade(&[5.0], 1.0), 0.0);
        assert_eq!(effective_fade(&[5.0, 4.0], 1.0), 1.0);
        assert!((effective_fade(&[5.0, 1.0], 1.0) - 0.45).abs() < 1e-9);
        assert_eq!(effective_fade(&[5.0, 5.0], 9.0), 2.0);
        assert_eq!(starts(&[5.0, 4.0, 3.0], 1.0), vec![0.0, 4.0, 7.0]);
        assert_eq!(starts(&[5.0, 4.0], 0.0), vec![0.0, 5.0]);
    }

    #[test]
    fn filters() {
        let f = join_filter(&[2.0, 3.0], 0.0, None, false);
        assert!(f.contains("concat=n=2:v=1:a=1[vout][ac]"), "{f}");
        assert!(f.ends_with("[ac]anull[aout]"));
        let f = join_filter(&[2.0, 3.0, 4.0], 0.5, Some(-14.0), true);
        assert!(
            f.contains("xfade=transition=fade:duration=0.5000:offset=1.5000[vx1]"),
            "{f}"
        );
        assert!(f.contains("offset=4.0000[vc]"), "{f}");
        assert!(f.contains("[vc]ass=captions.ass[vout]"));
        assert!(
            f.contains("[2:v:0]") && f.contains("[3:a:0]atrim=duration=8.0000"),
            "{f}"
        );
        assert!(f.contains("sidechaincompress"));
        let it = ItemInput {
            path: "x".into(),
            seek_s: 1.0,
            dur_s: 2.0,
            has_audio: false,
            tonemap: false,
            lut: Some("lut_dlog.cube".into()),
        };
        let f = item_filter(&it, 1920, 1080, Rate::new(24000, 1001));
        assert!(f.contains("fps=24000/1001"));
        assert!(f.contains("lut3d=file=lut_dlog.cube"));
        assert!(f.contains("anullsrc"));
    }

    #[test]
    fn ass_file() {
        let a = ass(
            &[Caption {
                t0: 61.5,
                t1: 63.25,
                text: "Hi {there}".into(),
            }],
            1920,
            1080,
        );
        assert!(a.contains("Dialogue: 0,0:01:01.50,0:01:03.25,Default,,0,0,0,,Hi (there)"));
        assert!(a.contains("PlayResX: 1920"));
    }
}
