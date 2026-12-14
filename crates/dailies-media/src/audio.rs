//! The `audio` stage (P4-T1, D11, D17): find a clip's audio, tell the mic setup apart from
//! the channels alone, and keep a 16 kHz FLAC at `audio/<clip_id>.flac` that every later
//! audio stage (transcription, diarization, voice embeddings) reads instead of the original.
//!
//! Source: the MP4's audio track, or for slow motion (no audio track) the real-time `.AAC`
//! sidecar; then `audio_tracks.time_scale` = the slow-mo factor maps audio time onto video
//! time.
//!
//! Setup rule (measured on clips 0014–0018, docs/findings/footage.md):
//! - L ≡ R (bit-identical, or correlation > 0.999 with no level offset) → **one mic**,
//!   mono: keep the left channel.
//! - Highly correlated with a steady 3–12 dB offset → one mic in **safety-track** mode
//!   (not seen yet): keep the louder channel.
//! - Per-0.5 s L−R level spread (p95 − p5 over active windows) ≥ 15 dB → **two mics**,
//!   one per channel: keep both channels. (Built-in stereo stays within ~5 dB; 0017 spans
//!   40 dB. Windowed correlation is recorded but not needed for the decision.)
//! - Otherwise → **built-in** stereo: downmix to mono.
//! - No audio track and no sidecar → `none` (no file).

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::Context;
use async_trait::async_trait;
use dailies_core::db::now_ms;
use dailies_core::sidecar;
use dailies_core::{ClipId, Config, Db, Library};
use dailies_jobs::{JobCtx, ResourceClass, Stage};
use serde::Serialize;
use tokio::io::AsyncReadExt;

use crate::ffmpeg::{self, Tools};
use crate::hash;

/// Code version of the audio recipe (rule + encode). Bump to redo every clip.
pub const AUDIO_RECIPE: &str = "audio-v1";
pub const SAMPLE_RATE: u32 = 16_000;
/// Analysis window: 0.5 s, as in footage.md.
const WINDOW: usize = (SAMPLE_RATE / 2) as usize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Setup {
    None,
    Builtin,
    OneMic,
    TwoMics,
}

impl Setup {
    pub fn as_str(self) -> &'static str {
        match self {
            Setup::None => "none",
            Setup::Builtin => "builtin",
            Setup::OneMic => "one_mic",
            Setup::TwoMics => "two_mics",
        }
    }
}

/// Which channels go into the kept file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kept {
    None,
    Mix,
    Left,
    Right,
    Both,
}

impl Kept {
    pub fn as_str(self) -> &'static str {
        match self {
            Kept::None => "none",
            Kept::Mix => "mix",
            Kept::Left => "left",
            Kept::Right => "right",
            Kept::Both => "both",
        }
    }
    pub fn channels(self) -> u32 {
        match self {
            Kept::None => 0,
            Kept::Both => 2,
            _ => 1,
        }
    }
    /// ffmpeg output options selecting the channels.
    fn ffmpeg_args(self) -> Vec<String> {
        match self {
            Kept::Mix => vec!["-ac".into(), "1".into()],
            Kept::Left => vec!["-af".into(), "pan=mono|c0=c0".into()],
            Kept::Right => vec!["-af".into(), "pan=mono|c0=c1".into()],
            Kept::Both | Kept::None => vec!["-ac".into(), "2".into()],
        }
    }
}

/// Channel statistics behind the decision (stored as `audio_tracks.metrics_json`).
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Metrics {
    pub seconds: f64,
    /// Overall level, dBFS (mean square of both channels).
    pub level_db: f64,
    /// 90th percentile of the 0.5 s window level (loudest channel), dBFS.
    pub level_p90_db: f64,
    /// Whole-clip L/R correlation.
    pub corr: f64,
    /// Median per-window L/R correlation.
    pub window_corr: f64,
    /// Per-window L−R level difference (dB) over active windows: 5th, 50th, 95th pct.
    pub lr_p5: f64,
    pub lr_p50: f64,
    pub lr_p95: f64,
    /// L and R are the same samples.
    pub identical: bool,
    /// The source had a single channel.
    pub mono_source: bool,
}

/// Streaming accumulator over interleaved stereo f32 samples.
#[derive(Default)]
pub struct Analyzer {
    frames: u64,
    sum_ll: f64,
    sum_rr: f64,
    sum_lr: f64,
    max_diff: f32,
    // current window
    w_n: usize,
    w_ll: f64,
    w_rr: f64,
    w_lr: f64,
    /// (mean square L, mean square R, L·R) per finished window.
    windows: Vec<(f64, f64, f64)>,
}

fn db(ms: f64) -> f64 {
    10.0 * (ms + 1e-12).log10()
}

fn percentile(v: &[f64], p: f64) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    let mut s = v.to_vec();
    s.sort_by(f64::total_cmp);
    let i = ((s.len() - 1) as f64 * p).round() as usize;
    s[i.min(s.len() - 1)]
}

impl Analyzer {
    pub fn push(&mut self, interleaved: &[f32]) {
        for fr in interleaved.as_chunks::<2>().0 {
            let [l, r] = *fr;
            let (lf, rf) = (l as f64, r as f64);
            self.sum_ll += lf * lf;
            self.sum_rr += rf * rf;
            self.sum_lr += lf * rf;
            self.w_ll += lf * lf;
            self.w_rr += rf * rf;
            self.w_lr += lf * rf;
            self.max_diff = self.max_diff.max((l - r).abs());
            self.frames += 1;
            self.w_n += 1;
            if self.w_n == WINDOW {
                let n = WINDOW as f64;
                self.windows
                    .push((self.w_ll / n, self.w_rr / n, self.w_lr / n));
                self.w_n = 0;
                self.w_ll = 0.0;
                self.w_rr = 0.0;
                self.w_lr = 0.0;
            }
        }
    }

    pub fn finish(mut self, mono_source: bool) -> Metrics {
        if self.w_n > WINDOW / 4 {
            let n = self.w_n as f64;
            self.windows
                .push((self.w_ll / n, self.w_rr / n, self.w_lr / n));
        }
        let n = self.frames.max(1) as f64;
        let corr = self.sum_lr / (self.sum_ll * self.sum_rr).sqrt().max(1e-20);
        let levels: Vec<f64> = self.windows.iter().map(|w| db(w.0.max(w.1))).collect();
        // Active windows: above the 30th percentile and not digital silence.
        let floor = percentile(&levels, 0.3).max(-90.0);
        let active: Vec<&(f64, f64, f64)> = self
            .windows
            .iter()
            .zip(&levels)
            .filter(|(_, l)| **l >= floor && **l > -90.0)
            .map(|(w, _)| w)
            .collect();
        let lr: Vec<f64> = active.iter().map(|w| db(w.0) - db(w.1)).collect();
        let wc: Vec<f64> = active
            .iter()
            .map(|w| {
                let d = (w.0 * w.1).sqrt();
                if d > 0.0 { w.2 / d } else { 1.0 }
            })
            .collect();
        Metrics {
            seconds: self.frames as f64 / SAMPLE_RATE as f64,
            level_db: db((self.sum_ll + self.sum_rr) / (2.0 * n)),
            level_p90_db: percentile(&levels, 0.9),
            corr: if self.sum_ll == 0.0 && self.sum_rr == 0.0 {
                1.0
            } else {
                corr
            },
            window_corr: percentile(&wc, 0.5),
            lr_p5: percentile(&lr, 0.05),
            lr_p50: percentile(&lr, 0.5),
            lr_p95: percentile(&lr, 0.95),
            identical: self.max_diff < 1e-4,
            mono_source,
        }
    }
}

/// The P4-T1 decision rule (see the module docs).
pub fn decide(m: &Metrics) -> (Setup, Kept) {
    if m.mono_source {
        return (Setup::Builtin, Kept::Mix);
    }
    if m.identical || (m.corr > 0.999 && m.lr_p50.abs() < 0.5) {
        return (Setup::OneMic, Kept::Left);
    }
    let spread = m.lr_p95 - m.lr_p5;
    if m.window_corr > 0.95 && spread < 2.0 && (3.0..=12.0).contains(&m.lr_p50.abs()) {
        let kept = if m.lr_p50 > 0.0 {
            Kept::Left
        } else {
            Kept::Right
        };
        return (Setup::OneMic, kept);
    }
    if spread >= 15.0 {
        return (Setup::TwoMics, Kept::Both);
    }
    (Setup::Builtin, Kept::Mix)
}

/// Audio stream facts from ffprobe.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioInfo {
    pub channels: u32,
    pub duration_s: Option<f64>,
}

/// The first audio stream of `path`, if any.
pub async fn probe_audio(tools: &Tools, path: &Path) -> anyhow::Result<Option<AudioInfo>> {
    let mut cmd = tokio::process::Command::new(&tools.ffprobe);
    cmd.args([
        "-v",
        "error",
        "-select_streams",
        "a:0",
        "-show_entries",
        "stream=channels,duration:format=duration",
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
    let j: serde_json::Value = serde_json::from_slice(&out.stdout)?;
    let Some(s) = j["streams"].as_array().and_then(|a| a.first()) else {
        return Ok(None);
    };
    let num = |x: &serde_json::Value| {
        x.as_f64()
            .or_else(|| x.as_str().and_then(|s| s.parse().ok()))
    };
    Ok(Some(AudioInfo {
        channels: s["channels"].as_u64().unwrap_or(2) as u32,
        duration_s: num(&s["duration"]).or_else(|| num(&j["format"]["duration"])),
    }))
}

/// Decode the first audio stream of `input` to interleaved f32 at 16 kHz with `channels`
/// channels, feeding `sink` in chunks (constant memory for long clips). `extra` goes before
/// `-f` (e.g. `-ss`/`-t` to cut).
pub async fn decode_stream(
    tools: &Tools,
    input: &Path,
    channels: u32,
    extra: &[String],
    sink: &mut (dyn FnMut(&[f32]) + Send),
) -> anyhow::Result<u64> {
    let mut cmd = tokio::process::Command::new(&tools.ffmpeg);
    cmd.args(["-hide_banner", "-nostdin", "-v", "error", "-i"])
        .arg(input)
        .args(["-map", "0:a:0", "-vn", "-ac"])
        .arg(channels.to_string())
        .args(["-ar", &SAMPLE_RATE.to_string()])
        .args(extra)
        .args(["-f", "f32le", "-acodec", "pcm_f32le", "pipe:1"])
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
    let mut buf = vec![0u8; 1 << 16];
    let mut carry: Vec<u8> = Vec::new();
    let mut floats: Vec<f32> = Vec::with_capacity(1 << 14);
    let mut total = 0u64;
    loop {
        let n = stdout.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        carry.extend_from_slice(&buf[..n]);
        let whole = carry.len() / 4 * 4;
        floats.clear();
        floats.extend(
            carry[..whole]
                .as_chunks::<4>()
                .0
                .iter()
                .map(|b| f32::from_le_bytes(*b)),
        );
        carry.drain(..whole);
        total += floats.len() as u64;
        sink(&floats);
    }
    let status = child.wait().await?;
    let err = err_task.await.unwrap_or_default();
    anyhow::ensure!(
        status.success(),
        "ffmpeg decode of {} failed: {}",
        input.display(),
        String::from_utf8_lossy(&err).trim()
    );
    Ok(total)
}

/// Decode a whole file into memory (interleaved, `channels` channels, 16 kHz).
pub async fn decode_all(tools: &Tools, input: &Path, channels: u32) -> anyhow::Result<Vec<f32>> {
    let mut v = Vec::new();
    decode_stream(tools, input, channels, &[], &mut |c| v.extend_from_slice(c)).await?;
    Ok(v)
}

/// Split interleaved stereo into (left, right).
pub fn deinterleave(stereo: &[f32]) -> (Vec<f32>, Vec<f32>) {
    let mut l = Vec::with_capacity(stereo.len() / 2);
    let mut r = Vec::with_capacity(stereo.len() / 2);
    for fr in stereo.as_chunks::<2>().0 {
        l.push(fr[0]);
        r.push(fr[1]);
    }
    (l, r)
}

/// The audio of a clip as the later stages see it (from `audio_tracks`).
#[derive(Debug, Clone)]
pub struct KeptAudio {
    pub path: PathBuf,
    pub setup: String,
    pub channels: u32,
    pub time_scale: f64,
}

/// The kept audio of `clip`, if it has any (`None` = no audio at all, or not made yet).
pub async fn kept_audio(
    db: &Db,
    library: &Library,
    clip: ClipId,
) -> anyhow::Result<Option<KeptAudio>> {
    let row: Option<(String, i64, f64)> =
        sqlx::query_as("SELECT setup, channels, time_scale FROM audio_tracks WHERE clip_id = ?1")
            .bind(clip)
            .fetch_optional(db.pool())
            .await?;
    let Some((setup, channels, time_scale)) = row else {
        return Ok(None);
    };
    if channels == 0 {
        return Ok(None);
    }
    let path = library.audio_path(clip);
    anyhow::ensure!(
        path.is_file(),
        "kept audio {} is missing (the audio stage remakes it)",
        path.display()
    );
    Ok(Some(KeptAudio {
        path,
        setup,
        channels: channels as u32,
        time_scale,
    }))
}

pub fn audio_rel_path(clip: ClipId) -> String {
    format!("audio/{clip}.flac")
}

/// Record the kept audio file in `clip_files` (role `audio`) with its hashes.
pub async fn record_audio_file(db: &Db, library: &Library, clip: ClipId) -> anyhow::Result<()> {
    let path = library.audio_path(clip);
    let p2 = path.clone();
    let (xxh3, md5, size) = tokio::task::spawn_blocking(move || hash::xxh3_md5(&p2)).await??;
    let mtime = hash::mtime_ms(&path);
    sqlx::query(
        "INSERT INTO clip_files (clip_id, role, name, path, size, mtime, xxh3, md5, local_state, ingested_at)
         VALUES (?1, 'audio', ?2, ?3, ?4, ?5, ?6, ?7, 'present', ?8)
         ON CONFLICT(path) DO UPDATE SET clip_id = excluded.clip_id, size = excluded.size,
             mtime = excluded.mtime, xxh3 = excluded.xxh3, md5 = excluded.md5,
             local_state = 'present', ingested_at = excluded.ingested_at",
    )
    .bind(clip)
    .bind(format!("{clip}.flac"))
    .bind(audio_rel_path(clip))
    .bind(size as i64)
    .bind(mtime)
    .bind(xxh3)
    .bind(md5)
    .bind(now_ms())
    .execute(db.pool())
    .await?;
    Ok(())
}

/// The ffmpeg arguments that write the kept FLAC (16 kHz, s16).
pub fn flac_args(input: &Path, kept: Kept, output: &Path) -> Vec<String> {
    let mut a: Vec<String> = vec![
        "-y".into(),
        "-i".into(),
        input.to_string_lossy().into_owned(),
        "-map".into(),
        "0:a:0".into(),
        "-vn".into(),
    ];
    a.extend(kept.ffmpeg_args());
    a.extend(
        [
            "-ar",
            "16000",
            "-sample_fmt",
            "s16",
            "-c:a",
            "flac",
            "-map_metadata",
            "-1",
            "-f",
            "flac",
        ]
        .map(String::from),
    );
    a.push(output.to_string_lossy().into_owned());
    a
}

pub struct AudioStage {
    config: Config,
}

impl AudioStage {
    pub fn new(config: &Config) -> Self {
        Self {
            config: config.clone(),
        }
    }
}

#[async_trait]
impl Stage for AudioStage {
    fn name(&self) -> &'static str {
        dailies_core::stage_names::AUDIO
    }
    fn version(&self) -> String {
        AUDIO_RECIPE.into()
    }
    fn resource_class(&self) -> ResourceClass {
        ResourceClass::Cpu
    }
    fn max_attempts(&self) -> i64 {
        3
    }
    async fn run(&self, ctx: &JobCtx) -> anyhow::Result<()> {
        let files: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT role, path, local_state FROM clip_files
             WHERE clip_id = ?1 AND role IN ('original', 'aac') ORDER BY role DESC",
        )
        .bind(ctx.clip_id)
        .fetch_all(ctx.db.pool())
        .await?;
        let (slowmo, video_dur): (Option<f64>, Option<f64>) =
            sqlx::query_as("SELECT slowmo_factor, duration_s FROM clips WHERE id = ?1")
                .bind(ctx.clip_id)
                .fetch_one(ctx.db.pool())
                .await?;
        let tools = Tools::locate(&self.config)?;
        // The MP4's own track first; the real-time AAC sidecar for slow motion.
        let mut source: Option<(&'static str, PathBuf, AudioInfo)> = None;
        for (role, rel, state) in &files {
            anyhow::ensure!(
                state == "present",
                "{rel} is not on this disk ({state}); the audio is kept after it is rehydrated"
            );
            let p = ctx.library.join_relative(rel)?;
            if let Some(info) = probe_audio(&tools, &p).await? {
                let kind = if role == "original" { "mp4" } else { "aac" };
                source = Some((kind, p, info));
                break;
            }
        }
        let dest = ctx.library.audio_path(ctx.clip_id);
        let Some((kind, input, info)) = source else {
            // No audio at all: nothing to keep.
            let _ = std::fs::remove_file(&dest);
            store(
                ctx,
                "none",
                Setup::None,
                Kept::None,
                None,
                1.0,
                &Metrics::default(),
            )
            .await?;
            sqlx::query("DELETE FROM clip_files WHERE clip_id = ?1 AND role = 'audio'")
                .bind(ctx.clip_id)
                .execute(ctx.db.pool())
                .await?;
            return Ok(());
        };
        let mut an = Analyzer::default();
        decode_stream(&tools, &input, 2, &[], &mut |c| an.push(c)).await?;
        let metrics = an.finish(info.channels == 1);
        ctx.progress(0.5).await;
        let (setup, kept) = decide(&metrics);
        let tmp = ctx.temp_path("audio.flac");
        ffmpeg::run(&tools, &flac_args(&input, kept, &tmp), None, &|_| {}).await?;
        crate::proxy::replace_file(&tmp, &dest).await?;
        record_audio_file(&ctx.db, &ctx.library, ctx.clip_id).await?;
        let time_scale = if kind == "aac" {
            slowmo
                .filter(|f| *f > 1.0)
                .or_else(|| {
                    Some(video_dur? / info.duration_s.or(Some(metrics.seconds))?)
                        .filter(|f| *f > 1.0)
                })
                .unwrap_or(1.0)
        } else {
            1.0
        };
        store(
            ctx,
            kind,
            setup,
            kept,
            Some(metrics.seconds),
            time_scale,
            &metrics,
        )
        .await?;
        tracing::info!(
            clip = ctx.clip_id,
            source = kind,
            setup = setup.as_str(),
            kept = kept.as_str(),
            corr = metrics.corr,
            lr_spread = metrics.lr_p95 - metrics.lr_p5,
            "audio kept"
        );
        Ok(())
    }
}

async fn store(
    ctx: &JobCtx,
    source: &str,
    setup: Setup,
    kept: Kept,
    duration_s: Option<f64>,
    time_scale: f64,
    m: &Metrics,
) -> anyhow::Result<()> {
    let mut tx = ctx.db.pool().begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query(
        "INSERT OR REPLACE INTO audio_tracks (clip_id, source, setup, channels, kept, sample_rate,
            duration_s, time_scale, metrics_json, pipeline_version)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
    )
    .bind(ctx.clip_id)
    .bind(source)
    .bind(setup.as_str())
    .bind(kept.channels() as i64)
    .bind(kept.as_str())
    .bind(SAMPLE_RATE as i64)
    .bind(duration_s.map(|d| (d * 1000.0).round() / 1000.0))
    .bind(time_scale)
    .bind(serde_json::to_string(m)?)
    .bind(&ctx.pipeline_version)
    .execute(&mut *tx)
    .await?;
    sqlx::query("UPDATE clips SET audio_setup = ?1 WHERE id = ?2")
        .bind(setup.as_str())
        .bind(ctx.clip_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metrics(f: impl Fn(usize) -> (f32, f32), secs: usize) -> Metrics {
        let mut a = Analyzer::default();
        let n = secs * SAMPLE_RATE as usize;
        let mut v = Vec::with_capacity(n * 2);
        for i in 0..n {
            let (l, r) = f(i);
            v.push(l);
            v.push(r);
        }
        for c in v.chunks(4096) {
            a.push(c);
        }
        a.finish(false)
    }

    fn noise(i: usize, seed: u32) -> f32 {
        // Deterministic pseudo-noise.
        let x = (i as u32)
            .wrapping_mul(2654435761)
            .wrapping_add(seed.wrapping_mul(40503));
        let x = x ^ (x >> 13);
        let x = x.wrapping_mul(1274126177);
        ((x >> 8) as f32 / (1u32 << 24) as f32) - 0.5
    }

    #[test]
    fn identical_channels_are_one_mic() {
        let m = metrics(
            |i| {
                let s = 0.2 * (i as f32 * 0.05).sin();
                (s, s)
            },
            4,
        );
        assert!(m.identical);
        assert_eq!(decide(&m), (Setup::OneMic, Kept::Left));
    }

    #[test]
    fn correlated_stereo_is_builtin() {
        // Shared source plus a little independent noise per mic capsule.
        let m = metrics(
            |i| {
                let s = 0.1 * noise(i, 1);
                (s + 0.03 * noise(i, 2), 0.9 * s + 0.03 * noise(i, 3))
            },
            6,
        );
        assert!(!m.identical);
        assert!((m.lr_p95 - m.lr_p5) < 6.0, "{m:?}");
        assert_eq!(decide(&m), (Setup::Builtin, Kept::Mix));
    }

    #[test]
    fn alternating_talkers_on_split_channels_are_two_mics() {
        // Speaker A loud on L (faint bleed on R) for 2 s, then speaker B on R.
        let m = metrics(
            |i| {
                let a = 0.2 * noise(i, 7);
                let b = 0.2 * noise(i, 9);
                if (i / (2 * SAMPLE_RATE as usize)).is_multiple_of(2) {
                    (a, 0.02 * a + 0.002 * b)
                } else {
                    (0.002 * a + 0.02 * b, b)
                }
            },
            8,
        );
        assert!(m.lr_p95 - m.lr_p5 > 30.0, "{m:?}");
        assert_eq!(decide(&m), (Setup::TwoMics, Kept::Both));
    }

    #[test]
    fn safety_track_keeps_the_louder_channel() {
        let m = metrics(
            |i| {
                let s = 0.2 * noise(i, 4);
                (s * 0.5, s) // R is 6 dB louder
            },
            4,
        );
        assert!(m.corr > 0.999 && (m.lr_p50 + 6.0).abs() < 0.2, "{m:?}");
        assert_eq!(decide(&m), (Setup::OneMic, Kept::Right));
    }

    #[test]
    fn real_card_values_decide_as_in_footage_md() {
        // Measured on the fixture card (P4-T1).
        let m = |corr, wc, p5, p50, p95| Metrics {
            corr,
            window_corr: wc,
            lr_p5: p5,
            lr_p50: p50,
            lr_p95: p95,
            ..Default::default()
        };
        assert_eq!(decide(&m(0.396, 0.82, -3.5, 1.7, 2.6)).0, Setup::Builtin); // 0014
        assert_eq!(decide(&m(0.915, 0.92, 0.4, 1.2, 2.0)).0, Setup::Builtin); // 0018
        assert_eq!(decide(&m(0.275, 0.49, -20.5, -1.4, 21.8)).0, Setup::TwoMics); // 0017
        let mut one = m(1.0, 1.0, 0.0, 0.0, 0.0);
        one.identical = true;
        assert_eq!(decide(&one).0, Setup::OneMic); // 0016
        let mut mono = m(1.0, 1.0, 0.0, 0.0, 0.0);
        mono.mono_source = true;
        assert_eq!(decide(&mono), (Setup::Builtin, Kept::Mix));
    }

    #[test]
    fn flac_args_select_channels() {
        let a = flac_args(Path::new("in.mp4"), Kept::Right, Path::new("o.flac")).join(" ");
        assert!(
            a.contains("pan=mono|c0=c1") && a.contains("-ar 16000") && a.contains("-c:a flac"),
            "{a}"
        );
        let a = flac_args(Path::new("in.mp4"), Kept::Both, Path::new("o.flac")).join(" ");
        assert!(a.contains("-ac 2"), "{a}");
    }
}
