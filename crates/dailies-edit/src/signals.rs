//! Editing signals for agents (P11-T5): what a good cut needs to know about a clip.
//!
//! - **Shot quality** per second: sharpness (variance of the Laplacian), exposure (mean
//!   luma after the clip's LUT, clipped highlights, crushed shadows) and camera motion
//!   (global frame-to-frame shift and its jitter), measured on the local proxy at 4 fps and
//!   160 px; shake is also read from the gimbal attitude (`telemetry.gimbal_quat`, P2-T7)
//!   as angular speed and jerk when the clip has it. Works on evicted clips (D17).
//! - **Speech boundaries**: words and the silences between them (`transcript_words`), so
//!   cut points snap to gaps instead of landing mid-word.
//! - **Laughter / applause**: a heuristic on the kept 16 kHz audio (no model download):
//!   applause = sustained broadband noise (high spectral flatness and zero-crossing rate,
//!   impulsive); laughter = loud voiced bursts with a strong 3.5–7 Hz rhythm that the
//!   transcript has no words for, plus transcript tokens like "haha". Measured in
//!   docs/findings/editing-signals.md.
//! - **Notable** scenes (`segments.notable`, from the captioner) and **near duplicates**
//!   (cosine similarity of the scenes' SigLIP image vectors, P5-T4).
//!
//! Quality and audio events are cached in `edit_signals` per clip, keyed by
//! [`SIGNALS_VERSION`] plus the proxy / audio pipeline versions.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Stdio;

use dailies_core::db::now_ms;
use dailies_core::{Db, Library};
use dailies_media::ffmpeg::Tools;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::Row;
use tokio::io::AsyncReadExt;

pub const SIGNALS_VERSION: &str = "sig-v1";
/// Frames per second sampled from the proxy.
pub const SAMPLE_FPS: f64 = 4.0;
/// Width of the analysis frames.
const W: usize = 160;

// ---------------------------------------------------------------------------------------
// Shot quality
// ---------------------------------------------------------------------------------------

/// Per-frame measurements on a small grey frame.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq)]
pub struct FrameStats {
    pub t: f64,
    /// Mean luma 0–255.
    pub luma: f32,
    /// Share of pixels ≥ 250 / ≤ 6.
    pub clip_hi: f32,
    pub clip_lo: f32,
    /// Variance of the 4-neighbour Laplacian.
    pub sharp: f32,
    /// Global shift from the previous frame, pixels at 160 px width.
    pub shift: f32,
}

pub fn frame_stats(g: &[u8], w: usize, h: usize, prev: Option<&[u8]>, t: f64) -> FrameStats {
    let n = (w * h).max(1) as f32;
    let (mut sum, mut hi, mut lo) = (0u64, 0u32, 0u32);
    for &p in g {
        sum += p as u64;
        if p >= 250 {
            hi += 1;
        }
        if p <= 6 {
            lo += 1;
        }
    }
    let (mut ls, mut ls2, mut m) = (0f64, 0f64, 0f64);
    for y in 1..h.saturating_sub(1) {
        for x in 1..w.saturating_sub(1) {
            let c = g[y * w + x] as f64;
            let l = 4.0 * c
                - g[y * w + x - 1] as f64
                - g[y * w + x + 1] as f64
                - g[(y - 1) * w + x] as f64
                - g[(y + 1) * w + x] as f64;
            ls += l;
            ls2 += l * l;
            m += 1.0;
        }
    }
    let sharp = if m > 0.0 {
        (ls2 / m - (ls / m).powi(2)) as f32
    } else {
        0.0
    };
    FrameStats {
        t,
        luma: sum as f32 / n,
        clip_hi: hi as f32 / n,
        clip_lo: lo as f32 / n,
        sharp,
        shift: prev.map_or(0.0, |p| global_shift(p, g, w, h)),
    }
}

/// Magnitude of the best integer shift (±8 px) aligning `a` to `b`, by mean absolute
/// difference over the central region, on a 2× downsampled copy refined at full size.
pub fn global_shift(a: &[u8], b: &[u8], w: usize, h: usize) -> f32 {
    let r = 8i64;
    let sad = |dx: i64, dy: i64| -> f64 {
        let (mut s, mut n) = (0u64, 0u64);
        let m = r as usize + 1;
        for y in (m..h.saturating_sub(m)).step_by(2) {
            for x in (m..w.saturating_sub(m)).step_by(2) {
                let xa = (x as i64 + dx) as usize;
                let ya = (y as i64 + dy) as usize;
                s += (a[ya * w + xa] as i64 - b[y * w + x] as i64).unsigned_abs();
                n += 1;
            }
        }
        if n == 0 { 0.0 } else { s as f64 / n as f64 }
    };
    let mut best = (0i64, 0i64, sad(0, 0));
    for dy in (-r..=r).step_by(2) {
        for dx in (-r..=r).step_by(2) {
            let s = sad(dx, dy);
            if s < best.2 - 1e-9 {
                best = (dx, dy, s);
            }
        }
    }
    let (cx, cy) = (best.0, best.1);
    for dy in (cy - 1).max(-r)..=(cy + 1).min(r) {
        for dx in (cx - 1).max(-r)..=(cx + 1).min(r) {
            let s = sad(dx, dy);
            if s < best.2 - 1e-9 {
                best = (dx, dy, s);
            }
        }
    }
    ((best.0 * best.0 + best.1 * best.1) as f32).sqrt()
}

/// Angular speed (deg/s) between consecutive gimbal quaternions `(t, [w,x,y,z])`.
pub fn gimbal_speed(q: &[(f64, [f32; 4])]) -> Vec<(f64, f32)> {
    q.windows(2)
        .filter_map(|p| {
            let (t0, a) = p[0];
            let (t1, b) = p[1];
            let dt = t1 - t0;
            if dt <= 0.0 {
                return None;
            }
            let na = a.iter().map(|v| v * v).sum::<f32>().sqrt();
            let nb = b.iter().map(|v| v * v).sum::<f32>().sqrt();
            if na < 1e-6 || nb < 1e-6 {
                return None;
            }
            let dot = a.iter().zip(b).map(|(x, y)| x * y).sum::<f32>() / (na * nb);
            let ang = 2.0 * dot.abs().clamp(0.0, 1.0).acos().to_degrees();
            Some(((t0 + t1) / 2.0, (ang as f64 / dt) as f32))
        })
        .collect()
}

/// One second of a clip, judged.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct QualityWindow {
    pub t0: f64,
    pub t1: f64,
    /// 0–1, higher is better (sharp, well exposed, steady).
    pub score: f32,
    pub sharpness: f32,
    pub luma: f32,
    pub motion_px: f32,
    pub jitter_px: f32,
    /// Gimbal angular speed, deg/s (when telemetry exists).
    pub gimbal_dps: Option<f32>,
    /// Problems: `blurry`, `shaky`, `fast_pan`, `overexposed`, `underexposed`.
    pub flags: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Quality {
    pub clip_id: i64,
    pub source: String,
    pub windows: Vec<QualityWindow>,
    /// Median sharpness of the clip (what "blurry" is relative to).
    pub median_sharpness: f32,
    pub telemetry: bool,
}

fn median(v: &mut [f32]) -> f32 {
    if v.is_empty() {
        return 0.0;
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    v[v.len() / 2]
}

/// Judge per-second windows from frame stats and gimbal speeds.
pub fn judge(clip_id: i64, frames: &[FrameStats], gimbal: &[(f64, f32)], dur: f64) -> Quality {
    let mut sharps: Vec<f32> = frames.iter().map(|f| f.sharp).collect();
    let med = median(&mut sharps).max(1.0);
    let n = dur.ceil().max(1.0) as usize;
    let mut windows = Vec::new();
    for i in 0..n {
        let (a, b) = (i as f64, ((i + 1) as f64).min(dur.max(0.001)));
        if b <= a {
            break;
        }
        let fs: Vec<&FrameStats> = frames.iter().filter(|f| f.t >= a && f.t < b).collect();
        if fs.is_empty() {
            continue;
        }
        let k = fs.len() as f32;
        let sharp = fs.iter().map(|f| f.sharp).sum::<f32>() / k;
        let luma = fs.iter().map(|f| f.luma).sum::<f32>() / k;
        let hi = fs.iter().map(|f| f.clip_hi).sum::<f32>() / k;
        let lo = fs.iter().map(|f| f.clip_lo).sum::<f32>() / k;
        let shifts: Vec<f32> = fs
            .iter()
            .skip(usize::from(i == 0))
            .map(|f| f.shift)
            .collect();
        let motion = if shifts.is_empty() {
            0.0
        } else {
            shifts.iter().sum::<f32>() / shifts.len() as f32
        };
        let jitter = if shifts.len() < 2 {
            0.0
        } else {
            let d: Vec<f32> = shifts.windows(2).map(|w| (w[1] - w[0]).abs()).collect();
            d.iter().sum::<f32>() / d.len() as f32
        };
        let g: Vec<f32> = gimbal
            .iter()
            .filter(|(t, _)| *t >= a - 0.25 && *t < b + 0.25)
            .map(|(_, s)| *s)
            .collect();
        let gdps = (!g.is_empty()).then(|| g.iter().sum::<f32>() / g.len() as f32);
        let gjerk = if g.len() >= 2 {
            g.windows(2)
                .map(|w| (w[1] - w[0]).abs())
                .fold(0.0, f32::max)
        } else {
            0.0
        };
        let mut flags = Vec::new();
        let rel = sharp / med;
        let mut score = 1.0f32;
        if rel < 0.45 || sharp < 8.0 {
            flags.push("blurry".to_owned());
            score -= 0.4;
        }
        if jitter > 1.6 || gjerk > 25.0 {
            flags.push("shaky".to_owned());
            score -= 0.35;
        }
        if motion > 5.5 || gdps.is_some_and(|d| d > 60.0) {
            flags.push("fast_pan".to_owned());
            score -= 0.2;
        }
        if hi > 0.12 || luma > 215.0 {
            flags.push("overexposed".to_owned());
            score -= 0.25;
        }
        if lo > 0.35 || luma < 28.0 {
            flags.push("underexposed".to_owned());
            score -= 0.25;
        }
        windows.push(QualityWindow {
            t0: a,
            t1: b,
            score: score.clamp(0.0, 1.0),
            sharpness: (rel * 100.0).round() / 100.0,
            luma: luma.round(),
            motion_px: (motion * 10.0).round() / 10.0,
            jitter_px: (jitter * 10.0).round() / 10.0,
            gimbal_dps: gdps.map(|d| (d * 10.0).round() / 10.0),
            flags,
        });
    }
    Quality {
        clip_id,
        source: "proxy".into(),
        windows,
        median_sharpness: med,
        telemetry: !gimbal.is_empty(),
    }
}

/// Decode `video` at [`SAMPLE_FPS`] to 160 px grey frames (with `lut` in `cwd` applied)
/// and measure each.
pub async fn measure_video(
    tools: &Tools,
    video: &Path,
    lut_in_cwd: Option<&str>,
    cwd: &Path,
) -> anyhow::Result<Vec<FrameStats>> {
    let mut vf = format!("fps={SAMPLE_FPS},scale={W}:-2:flags=area");
    if let Some(l) = lut_in_cwd {
        vf.push_str(&format!(",format=rgb48le,lut3d=file={l}"));
    }
    vf.push_str(",format=gray");
    let probe = dailies_media::ffmpeg::probe(tools, video).await?;
    let h = ((probe.height as f64 * W as f64 / probe.width.max(1) as f64 / 2.0).round() as usize
        * 2)
    .max(2);
    let mut cmd = tokio::process::Command::new(&tools.ffmpeg);
    cmd.args(["-hide_banner", "-nostdin", "-v", "error", "-i"])
        .arg(video)
        .args(["-an", "-vf", &vf, "-f", "rawvideo", "pipe:1"])
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    dailies_core::sidecar::no_console_window(&mut cmd);
    let mut child = cmd.spawn()?;
    let mut out = child.stdout.take().expect("piped");
    let size = W * h;
    let mut buf = vec![0u8; size];
    let mut prev: Option<Vec<u8>> = None;
    let mut stats = Vec::new();
    let mut i = 0usize;
    loop {
        match out.read_exact(&mut buf).await {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e.into()),
        }
        let t = i as f64 / SAMPLE_FPS;
        stats.push(frame_stats(&buf, W, h, prev.as_deref(), t));
        prev = Some(buf.clone());
        i += 1;
    }
    let o = child.wait_with_output().await?;
    anyhow::ensure!(
        o.status.success(),
        "ffmpeg failed measuring {}: {}",
        video.display(),
        String::from_utf8_lossy(&o.stderr).trim()
    );
    Ok(stats)
}

// ---------------------------------------------------------------------------------------
// Speech boundaries
// ---------------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Word {
    pub t0: f64,
    pub t1: f64,
    pub word: String,
}

/// A silence between words (or before the first / after the last), seconds.
#[derive(Debug, Clone, Copy, Serialize, PartialEq)]
pub struct Gap {
    pub t0: f64,
    pub t1: f64,
}

pub async fn words(db: &Db, clip: i64) -> anyhow::Result<Vec<Word>> {
    let rows: Vec<(f64, f64, String)> =
        sqlx::query_as("SELECT t0, t1, word FROM transcript_words WHERE clip_id = ?1 ORDER BY t0")
            .bind(clip)
            .fetch_all(db.pool())
            .await?;
    Ok(rows
        .into_iter()
        .map(|(t0, t1, word)| Word { t0, t1, word })
        .collect())
}

/// Silences of at least `min` seconds in `[0, dur]` around `words`.
pub fn gaps(words: &[Word], dur: f64, min: f64) -> Vec<Gap> {
    let mut out = Vec::new();
    let mut at = 0.0;
    for w in words {
        if w.t0 - at >= min {
            out.push(Gap { t0: at, t1: w.t0 });
        }
        at = at.max(w.t1);
    }
    if dur - at >= min {
        out.push(Gap { t0: at, t1: dur });
    }
    out
}

/// Whether `t` falls inside a word (with `pad` seconds around each word).
pub fn inside_word(words: &[Word], t: f64, pad: f64) -> Option<&Word> {
    words.iter().find(|w| t > w.t0 - pad && t < w.t1 + pad)
}

/// Move a cut point to the nearest place that is not inside a word: the closest silence
/// (its middle for short gaps, else `pad` from the neighbouring word), within `reach` s.
pub fn snap(words: &[Word], dur: f64, t: f64, reach: f64, is_in: bool) -> (f64, Option<String>) {
    let pad = 0.12;
    if inside_word(words, t, 0.04).is_none() {
        return (t, None);
    }
    let g = gaps(words, dur, 0.08);
    let mut best: Option<(f64, f64)> = None;
    for gp in &g {
        // Inside this gap, the point nearest t (keeping `pad` from words when possible).
        let (lo, hi) = if gp.t1 - gp.t0 > 2.0 * pad {
            (
                gp.t0 + if gp.t0 > 0.0 { pad } else { 0.0 },
                gp.t1 - if gp.t1 < dur { pad } else { 0.0 },
            )
        } else {
            let m = (gp.t0 + gp.t1) / 2.0;
            (m, m)
        };
        let c = t.clamp(lo, hi);
        let d = (c - t).abs();
        if d <= reach && best.is_none_or(|(_, bd)| d < bd) {
            best = Some((c, d));
        }
    }
    match best {
        Some((c, _)) => (
            (c * 1000.0).round() / 1000.0,
            Some(format!(
                "moved {} {:.2} s to a pause between words",
                if c < t { "back" } else { "forward" },
                (c - t).abs()
            )),
        ),
        None => {
            // No gap in reach: the word edge on the side that keeps the word whole.
            let w = inside_word(words, t, 0.04).expect("inside");
            let c = if is_in { w.t0 - 0.05 } else { w.t1 + 0.05 }.clamp(0.0, dur);
            (
                (c * 1000.0).round() / 1000.0,
                Some(format!("no pause within {reach} s; cut at the word edge")),
            )
        }
    }
}

// ---------------------------------------------------------------------------------------
// Laughter and applause
// ---------------------------------------------------------------------------------------

/// A detected sound event on the clip's video timeline.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SoundEvent {
    pub kind: String,
    pub t0: f64,
    pub t1: f64,
    /// 0–1.
    pub confidence: f32,
    /// `audio` (the heuristic) or `transcript` (a "haha" token).
    pub source: String,
}

/// In-place radix-2 FFT (`re`, `im` of length 2^k).
fn fft(re: &mut [f32], im: &mut [f32]) {
    let n = re.len();
    let mut j = 0;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j |= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let mut len = 2;
    while len <= n {
        let ang = -2.0 * std::f32::consts::PI / len as f32;
        for i in (0..n).step_by(len) {
            for k in 0..len / 2 {
                let (s, c) = (ang * k as f32).sin_cos();
                let (ur, ui) = (re[i + k], im[i + k]);
                let (vr, vi) = (
                    re[i + k + len / 2] * c - im[i + k + len / 2] * s,
                    re[i + k + len / 2] * s + im[i + k + len / 2] * c,
                );
                re[i + k] = ur + vr;
                im[i + k] = ui + vi;
                re[i + k + len / 2] = ur - vr;
                im[i + k + len / 2] = ui - vi;
            }
        }
        len <<= 1;
    }
}

/// Short-time features at a 20 ms hop: `(rms dB, zero-crossing rate, spectral flatness,
/// crest factor)`.
pub fn features(x: &[f32], sr: u32) -> Vec<[f32; 4]> {
    let hop = (sr as usize) / 50;
    let win = 512usize;
    let mut out = Vec::new();
    let hann: Vec<f32> = (0..win)
        .map(|i| 0.5 - 0.5 * (2.0 * std::f32::consts::PI * i as f32 / win as f32).cos())
        .collect();
    let mut i = 0;
    while i + win <= x.len() {
        let f = &x[i..i + win];
        let e = f.iter().map(|v| v * v).sum::<f32>() / win as f32;
        let db = 10.0 * (e + 1e-10).log10();
        let zc = f
            .windows(2)
            .filter(|p| (p[0] >= 0.0) != (p[1] >= 0.0))
            .count() as f32
            / win as f32;
        let peak = f.iter().fold(0f32, |m, v| m.max(v.abs()));
        let crest = peak / e.sqrt().max(1e-6);
        let mut re: Vec<f32> = f.iter().zip(&hann).map(|(a, b)| a * b).collect();
        let mut im = vec![0f32; win];
        fft(&mut re, &mut im);
        let p: Vec<f32> = (4..win / 2)
            .map(|k| re[k] * re[k] + im[k] * im[k] + 1e-12)
            .collect();
        let gm = (p.iter().map(|v| v.ln()).sum::<f32>() / p.len() as f32).exp();
        let am = p.iter().sum::<f32>() / p.len() as f32;
        out.push([db, zc, gm / am, crest]);
        i += hop;
    }
    out
}

/// Strength of a 3.5–7 Hz rhythm in an energy envelope sampled at 50 Hz: the share of the
/// 1–12 Hz modulation power in that band, and the modulation depth (std / mean).
pub fn rhythm(env_lin: &[f32]) -> (f32, f32) {
    let n = env_lin.len();
    if n < 16 {
        return (0.0, 0.0);
    }
    let mean = env_lin.iter().sum::<f32>() / n as f32;
    let sd = (env_lin.iter().map(|v| (v - mean).powi(2)).sum::<f32>() / n as f32).sqrt();
    let fs = 50.0f32;
    let mut band = 0f32;
    let mut all = 0f32;
    let mut f = 1.0f32;
    while f <= 12.0 {
        let (mut re, mut im) = (0f32, 0f32);
        for (k, v) in env_lin.iter().enumerate() {
            let a = 2.0 * std::f32::consts::PI * f * k as f32 / fs;
            re += (v - mean) * a.cos();
            im += (v - mean) * a.sin();
        }
        let p = re * re + im * im;
        all += p;
        if (3.5..=7.0).contains(&f) {
            band += p;
        }
        f += 0.5;
    }
    (
        if all > 0.0 { band / all } else { 0.0 },
        sd / mean.max(1e-9),
    )
}

/// Laughter / applause events in mono audio `x` at `sr`, excluding spans covered by
/// transcript `words` (seconds on the audio timeline).
pub fn detect_events(x: &[f32], sr: u32, words: &[Word]) -> Vec<SoundEvent> {
    let feats = features(x, sr);
    if feats.len() < 25 {
        return Vec::new();
    }
    let hop_s = 0.02f64;
    // Noise floor: 10th percentile of frame energy.
    let mut dbs: Vec<f32> = feats.iter().map(|f| f[0]).collect();
    dbs.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let floor = dbs[dbs.len() / 10].max(-70.0);
    let in_words = |t: f64| words.iter().any(|w| t >= w.t0 - 0.1 && t <= w.t1 + 0.1);
    let mut events = Vec::new();
    // Applause: per 1 s window (50 frames, step 0.5 s).
    let win = 50usize;
    let mut step_marks: Vec<(f64, f64, f32)> = Vec::new();
    let mut i = 0;
    while i + win <= feats.len() {
        let w = &feats[i..i + win];
        let loud = w
            .iter()
            .filter(|f| f[0] > floor + 15.0 && f[0] > -45.0)
            .count() as f32
            / win as f32;
        let flat = w.iter().map(|f| f[2]).sum::<f32>() / win as f32;
        let zcr = w.iter().map(|f| f[1]).sum::<f32>() / win as f32;
        let crest = w.iter().map(|f| f[3]).sum::<f32>() / win as f32;
        if loud > 0.8 && flat > 0.28 && zcr > 0.18 && crest > 3.2 {
            let conf = ((flat - 0.28) * 2.0 + (loud - 0.8) + 0.5).clamp(0.3, 0.95);
            step_marks.push((i as f64 * hop_s, (i + win) as f64 * hop_s, conf));
        }
        i += win / 2;
    }
    events.extend(merge(&step_marks, "applause", 1.0));
    // Laughter: 1.28 s windows of the linear energy envelope.
    let env: Vec<f32> = feats.iter().map(|f| 10f32.powf(f[0] / 10.0)).collect();
    let win = 64usize;
    let mut marks = Vec::new();
    let mut i = 0;
    while i + win <= feats.len() {
        let w = &feats[i..i + win];
        let (t0, t1) = (i as f64 * hop_s, (i + win) as f64 * hop_s);
        let mid = (t0 + t1) / 2.0;
        let loud = w
            .iter()
            .filter(|f| f[0] > floor + 12.0 && f[0] > -50.0)
            .count() as f32
            / win as f32;
        let flat = w.iter().map(|f| f[2]).sum::<f32>() / win as f32;
        let (share, depth) = rhythm(&env[i..i + win]);
        let applause = events
            .iter()
            .any(|e| e.kind == "applause" && mid >= e.t0 && mid <= e.t1);
        if !applause && !in_words(mid) && loud > 0.35 && share > 0.45 && depth > 0.9 && flat < 0.35
        {
            let conf = ((share - 0.45) * 1.5 + (depth - 0.9) * 0.3 + 0.4).clamp(0.3, 0.9);
            marks.push((t0, t1, conf));
        }
        i += win / 4;
    }
    events.extend(merge(&marks, "laughter", 0.6));
    events
}

/// Merge overlapping marks into events at least `min_len` long.
fn merge(marks: &[(f64, f64, f32)], kind: &str, min_len: f64) -> Vec<SoundEvent> {
    let mut out: Vec<SoundEvent> = Vec::new();
    for &(a, b, c) in marks {
        match out.last_mut() {
            Some(e) if a <= e.t1 + 0.1 => {
                e.t1 = e.t1.max(b);
                e.confidence = e.confidence.max(c);
            }
            _ => out.push(SoundEvent {
                kind: kind.into(),
                t0: a,
                t1: b,
                confidence: c,
                source: "audio".into(),
            }),
        }
    }
    out.retain(|e| e.t1 - e.t0 >= min_len);
    for e in &mut out {
        e.t0 = (e.t0 * 100.0).round() / 100.0;
        e.t1 = (e.t1 * 100.0).round() / 100.0;
    }
    out
}

/// Laughter from transcript tokens ("haha", "hehe", "(laughs)"…).
pub fn laughter_words(words: &[Word]) -> Vec<SoundEvent> {
    let is_laugh = |w: &str| {
        let w = w
            .trim_matches(|c: char| !c.is_alphanumeric())
            .to_lowercase();
        (w.len() >= 4 && (w.starts_with("haha") || w.starts_with("hehe") || w.starts_with("hihi")))
            || matches!(
                w.as_str(),
                "lol" | "laughs" | "laughing" | "laughter" | "哈哈" | "哈哈哈"
            )
    };
    let marks: Vec<(f64, f64, f32)> = words
        .iter()
        .filter(|w| is_laugh(&w.word))
        .map(|w| (w.t0, w.t1.max(w.t0 + 0.4), 0.9))
        .collect();
    merge(&marks, "laughter", 0.0)
        .into_iter()
        .map(|mut e| {
            e.source = "transcript".into();
            e
        })
        .collect()
}

// ---------------------------------------------------------------------------------------
// The signals of a clip
// ---------------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct NearDuplicate {
    pub clip_id: i64,
    pub t0: f64,
    pub t1: f64,
    /// Cosine similarity of the closest scene pair, 0–1.
    pub similarity: f32,
    /// The scene of this clip that matched.
    pub own_t0: f64,
    pub own_t1: f64,
}

/// SigLIP image-vector tables (`vec.segment_image_vec__*`).
async fn image_tables(db: &Db) -> anyhow::Result<Vec<String>> {
    Ok(
        sqlx::query_scalar("SELECT name FROM vec.vec_tables WHERE kind = 'segment_image'")
            .fetch_all(db.pool())
            .await
            .unwrap_or_default(),
    )
}

/// Scenes of other clips that look like this clip's scenes (cosine ≥ `min_sim`), best
/// match per other clip.
pub async fn near_duplicates(
    db: &Db,
    clip: i64,
    min_sim: f32,
) -> anyhow::Result<Vec<NearDuplicate>> {
    let mut best: BTreeMap<i64, NearDuplicate> = BTreeMap::new();
    for table in image_tables(db).await? {
        let own: Vec<(i64, f64, f64, Vec<u8>)> = sqlx::query_as(&format!(
            "SELECT s.id, s.t0, s.t1, v.embedding FROM segments s JOIN vec.{table} v ON v.rowid = s.id
             WHERE s.clip_id = ?1"
        ))
        .bind(clip)
        .fetch_all(db.pool())
        .await?;
        for (_, a0, a1, emb) in own {
            let rows: Vec<(i64, f64)> = sqlx::query_as(&format!(
                "SELECT rowid, distance FROM vec.{table} WHERE embedding MATCH ?1 AND k = 24"
            ))
            .bind(&emb)
            .fetch_all(db.pool())
            .await?;
            for (sid, dist) in rows {
                let sim = (1.0 - dist) as f32;
                if sim < min_sim {
                    continue;
                }
                let r: Option<(i64, f64, f64)> =
                    sqlx::query_as("SELECT clip_id, t0, t1 FROM segments WHERE id = ?1")
                        .bind(sid)
                        .fetch_optional(db.pool())
                        .await?;
                let Some((c, t0, t1)) = r else { continue };
                if c == clip {
                    continue;
                }
                if best.get(&c).is_none_or(|b| sim > b.similarity) {
                    best.insert(
                        c,
                        NearDuplicate {
                            clip_id: c,
                            t0,
                            t1,
                            similarity: (sim * 1000.0).round() / 1000.0,
                            own_t0: a0,
                            own_t1: a1,
                        },
                    );
                }
            }
        }
    }
    let mut v: Vec<NearDuplicate> = best.into_values().collect();
    v.sort_by(|a, b| {
        b.similarity
            .partial_cmp(&a.similarity)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    Ok(v)
}

/// Group clips (optionally of one date range) whose scenes look alike, by the strongest
/// scene-pair similarity (single linkage at `min_sim`).
pub async fn duplicate_groups(
    db: &Db,
    clips: &[i64],
    min_sim: f32,
) -> anyhow::Result<Vec<Vec<(i64, f32)>>> {
    let set: BTreeSet<i64> = clips.iter().copied().collect();
    let mut parent: BTreeMap<i64, i64> = set.iter().map(|c| (*c, *c)).collect();
    fn find(p: &mut BTreeMap<i64, i64>, x: i64) -> i64 {
        let mut r = x;
        while p[&r] != r {
            r = p[&r];
        }
        p.insert(x, r);
        r
    }
    let mut sims: BTreeMap<i64, f32> = BTreeMap::new();
    for &c in &set {
        for d in near_duplicates(db, c, min_sim).await? {
            if !set.contains(&d.clip_id) {
                continue;
            }
            let (a, b) = (find(&mut parent, c), find(&mut parent, d.clip_id));
            if a != b {
                parent.insert(a, b);
            }
            for x in [c, d.clip_id] {
                let s = sims.entry(x).or_insert(0.0);
                *s = s.max(d.similarity);
            }
        }
    }
    let mut groups: BTreeMap<i64, Vec<(i64, f32)>> = BTreeMap::new();
    for &c in &set {
        let r = find(&mut parent, c);
        groups
            .entry(r)
            .or_default()
            .push((c, sims.get(&c).copied().unwrap_or(0.0)));
    }
    Ok(groups.into_values().filter(|g| g.len() > 1).collect())
}

async fn cached<T: for<'de> Deserialize<'de>>(
    db: &Db,
    clip: i64,
    kind: &str,
    version: &str,
) -> Option<T> {
    let r: Option<(String, String)> =
        sqlx::query_as("SELECT version, json FROM edit_signals WHERE clip_id = ?1 AND kind = ?2")
            .bind(clip)
            .bind(kind)
            .fetch_optional(db.pool())
            .await
            .ok()
            .flatten();
    r.filter(|(v, _)| v == version)
        .and_then(|(_, j)| serde_json::from_str(&j).ok())
}

async fn store<T: Serialize>(
    db: &Db,
    clip: i64,
    kind: &str,
    version: &str,
    v: &T,
) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT OR REPLACE INTO edit_signals (clip_id, kind, version, json, computed_at) VALUES (?1, ?2, ?3, ?4, ?5)",
    )
    .bind(clip)
    .bind(kind)
    .bind(version)
    .bind(serde_json::to_string(v)?)
    .bind(now_ms())
    .execute(db.pool())
    .await?;
    Ok(())
}

/// Names, sizes and mtimes of the `.cube` files plus the look settings, hashed (FNV-1a).
fn lut_fingerprint(dir: &Path, looks: &dailies_core::config::LooksConfig) -> String {
    let mut parts: Vec<String> = std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| {
                    let m = e.metadata().ok()?;
                    let t = m
                        .modified()
                        .ok()?
                        .duration_since(std::time::UNIX_EPOCH)
                        .ok()?
                        .as_millis();
                    Some(format!(
                        "{}:{}:{t}",
                        e.file_name().to_string_lossy(),
                        m.len()
                    ))
                })
                .collect()
        })
        .unwrap_or_default();
    parts.sort();
    parts.push(serde_json::to_string(looks).unwrap_or_default());
    let mut h: u64 = 0xcbf29ce484222325;
    for b in parts.join("|").bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

/// Shot quality of a clip (cached). Needs the proxy.
pub async fn quality(
    db: &Db,
    library: &Library,
    config: &dailies_core::Config,
    clip: i64,
) -> anyhow::Result<Quality> {
    let r = sqlx::query(
        "SELECT c.color_profile, c.duration_s, p.tonemapped, p.pipeline_version
         FROM clips c LEFT JOIN proxies p ON p.clip_id = c.id WHERE c.id = ?1",
    )
    .bind(clip)
    .fetch_optional(db.pool())
    .await?
    .ok_or_else(|| anyhow::anyhow!("no clip {clip}"))?;
    let pv: Option<String> = r.get("pipeline_version");
    let pv = pv.ok_or_else(|| anyhow::anyhow!("clip {clip} has no proxy yet"))?;
    let proxy = library.proxy_path(clip);
    anyhow::ensure!(proxy.is_file(), "the proxy of clip {clip} is missing");
    let profile: String = r.get("color_profile");
    let tonemapped = r.get::<i64, _>("tonemapped") == 1;
    // Cheap cache key: the proxy version, the look settings and the LUT folder's listing
    // (hashing the .cube files themselves only happens on a miss).
    let version = format!(
        "{SIGNALS_VERSION}:{pv}:{}:{}",
        if tonemapped { "tm" } else { profile.as_str() },
        lut_fingerprint(&library.luts_dir(), &config.looks)
    );
    if let Some(q) = cached::<Quality>(db, clip, "quality", &version).await {
        return Ok(q);
    }
    let lut = dailies_media::keyframes::ai_lut(library, &config.looks, &profile, tonemapped);
    let tools = Tools::locate(config)?;
    let work = library.tmp_dir().join(format!(
        "signals-{clip}-{}",
        dailies_core::fsutil::random_token()
    ));
    std::fs::create_dir_all(&work)?;
    let r2 = async {
        let lut_name = match &lut {
            Some(l) => {
                std::fs::copy(&l.path, work.join("lut.cube"))?;
                Some("lut.cube")
            }
            None => None,
        };
        measure_video(&tools, &proxy, lut_name, &work).await
    }
    .await;
    let _ = std::fs::remove_dir_all(&work);
    let frames = r2?;
    let quats: Vec<(f64, Option<String>)> =
        sqlx::query_as("SELECT t, gimbal_quat FROM telemetry WHERE clip_id = ?1 ORDER BY t")
            .bind(clip)
            .fetch_all(db.pool())
            .await?;
    let q: Vec<(f64, [f32; 4])> = quats
        .into_iter()
        .filter_map(|(t, j)| Some((t, serde_json::from_str::<[f32; 4]>(&j?).ok()?)))
        .collect();
    let dur: Option<f64> = r.get("duration_s");
    let dur = dur.unwrap_or(frames.len() as f64 / SAMPLE_FPS);
    let quality = judge(clip, &frames, &gimbal_speed(&q), dur);
    store(db, clip, "quality", &version, &quality).await?;
    Ok(quality)
}

/// Laughter / applause events of a clip on its video timeline (cached).
pub async fn sound_events(
    db: &Db,
    library: &Library,
    config: &dailies_core::Config,
    clip: i64,
) -> anyhow::Result<Vec<SoundEvent>> {
    let ws = words(db, clip).await?;
    let mut out = laughter_words(&ws);
    let av: Option<String> =
        sqlx::query_scalar("SELECT pipeline_version FROM audio_tracks WHERE clip_id = ?1")
            .bind(clip)
            .fetch_optional(db.pool())
            .await?;
    let Some(av) = av else {
        clamp_to_clip(db, clip, &mut out).await?;
        return Ok(out);
    };
    let Some(kept) = dailies_media::audio::kept_audio(db, library, clip).await? else {
        clamp_to_clip(db, clip, &mut out).await?;
        return Ok(out);
    };
    let tv: Option<String> =
        sqlx::query_scalar("SELECT pipeline_version FROM transcripts WHERE clip_id = ?1")
            .bind(clip)
            .fetch_optional(db.pool())
            .await?;
    let version = format!("{SIGNALS_VERSION}:{av}:{}", tv.unwrap_or_default());
    let audio_events = match cached::<Vec<SoundEvent>>(db, clip, "sound", &version).await {
        Some(v) => v,
        None => {
            let tools = Tools::locate(config)?;
            let x = dailies_media::audio::decode_all(&tools, &kept.path, kept.channels).await?;
            let mono: Vec<f32> = if kept.channels == 2 {
                x.as_chunks::<2>()
                    .0
                    .iter()
                    .map(|f| (f[0] + f[1]) * 0.5)
                    .collect()
            } else {
                x
            };
            // Words are on the video timeline; the kept audio runs at real time.
            let scale = kept.time_scale.max(1e-6);
            let aw: Vec<Word> = ws
                .iter()
                .map(|w| Word {
                    t0: w.t0 / scale,
                    t1: w.t1 / scale,
                    word: w.word.clone(),
                })
                .collect();
            let mut ev = detect_events(&mono, dailies_media::audio::SAMPLE_RATE, &aw);
            for e in &mut ev {
                e.t0 = (e.t0 * scale * 100.0).round() / 100.0;
                e.t1 = (e.t1 * scale * 100.0).round() / 100.0;
            }
            store(db, clip, "sound", &version, &ev).await?;
            ev
        }
    };
    out.extend(audio_events);
    clamp_to_clip(db, clip, &mut out).await?;
    Ok(out)
}

/// Events sorted and kept inside the clip (a transcript word can end past the last frame).
async fn clamp_to_clip(db: &Db, clip: i64, ev: &mut [SoundEvent]) -> anyhow::Result<()> {
    let dur: Option<f64> = sqlx::query_scalar("SELECT duration_s FROM clips WHERE id = ?1")
        .bind(clip)
        .fetch_optional(db.pool())
        .await?
        .flatten();
    if let Some(d) = dur {
        for e in ev.iter_mut() {
            e.t1 = e.t1.min(d);
            e.t0 = e.t0.min(e.t1);
        }
    }
    ev.sort_by(|a, b| a.t0.partial_cmp(&b.t0).unwrap_or(std::cmp::Ordering::Equal));
    Ok(())
}

/// A suggested cut.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct CutSuggestion {
    pub t0: f64,
    pub t1: f64,
    /// Mean quality score of the range, 0–1.
    pub quality: f32,
    pub reasons: Vec<String>,
}

/// Turn a wished-for range into a clean one: in/out snapped to pauses between words,
/// nudged off blurry/shaky seconds at the edges, and (with `target_s`) the best-scoring
/// window of that length inside the range.
pub fn suggest(
    q: Option<&Quality>,
    words: &[Word],
    dur: f64,
    t0: f64,
    t1: f64,
    target_s: Option<f64>,
) -> CutSuggestion {
    let mut reasons = Vec::new();
    let (mut a, mut b) = (t0.clamp(0.0, dur), t1.clamp(0.0, dur));
    if b <= a {
        b = (a + target_s.unwrap_or(3.0)).min(dur);
    }
    let score_at = |t: f64| -> f32 {
        q.and_then(|q| q.windows.iter().find(|w| t >= w.t0 && t < w.t1))
            .map_or(1.0, |w| w.score)
    };
    if let Some(len) = target_s.filter(|l| *l > 0.0 && *l < b - a) {
        // Best window of `len` by quality, minus words it would cut, step 0.25 s.
        let mut best = (a, f32::MIN);
        let mut s = a;
        while s + len <= b + 1e-9 {
            let n = (len / 0.5).ceil() as usize;
            let mut qsum = 0.0;
            for k in 0..n {
                qsum += score_at(s + k as f64 * 0.5);
            }
            let mut v = qsum / n as f32;
            if inside_word(words, s, 0.0).is_some() {
                v -= 0.3;
            }
            if inside_word(words, s + len, 0.0).is_some() {
                v -= 0.3;
            }
            if v > best.1 + 1e-6 {
                best = (s, v);
            }
            s += 0.25;
        }
        reasons.push(format!("best {len:.1} s window of {:.1}–{:.1} s", a, b));
        a = best.0;
        b = best.0 + len;
    }
    // Edges off bad seconds (up to 1 s inward).
    if let Some(q) = q {
        let bad = |t: f64| {
            q.windows
                .iter()
                .find(|w| t >= w.t0 && t < w.t1)
                .is_some_and(|w| w.score < 0.6)
        };
        let mut na = a;
        while bad(na) && na < a + 1.0 && na + 0.5 < b {
            na += 0.25;
        }
        if na > a {
            reasons.push(format!("in moved {:.2} s past a weak shot", na - a));
            a = na;
        }
        let mut nb = b;
        while bad(nb - 0.01) && nb > b - 1.0 && nb - 0.5 > a {
            nb -= 0.25;
        }
        if nb < b {
            reasons.push(format!("out moved {:.2} s before a weak shot", b - nb));
            b = nb;
        }
    }
    let (sa, ra) = snap(words, dur, a, 0.75, true);
    let (sb, rb) = snap(words, dur, b, 0.75, false);
    if let Some(r) = ra {
        reasons.push(format!("in {r}"));
    }
    if let Some(r) = rb {
        reasons.push(format!("out {r}"));
    }
    let (a, b) = if sb > sa { (sa, sb) } else { (a, b) };
    let n = (((b - a) / 0.5).ceil() as usize).max(1);
    let qual = (0..n).map(|k| score_at(a + k as f64 * 0.5)).sum::<f32>() / n as f32;
    CutSuggestion {
        t0: (a * 1000.0).round() / 1000.0,
        t1: (b * 1000.0).round() / 1000.0,
        quality: (qual * 100.0).round() / 100.0,
        reasons,
    }
}

/// Everything about one clip at once (MCP `get_edit_signals`).
pub async fn clip_signals(
    db: &Db,
    library: &Library,
    config: &dailies_core::Config,
    clip: i64,
    dup_sim: f32,
) -> anyhow::Result<serde_json::Value> {
    let dur: Option<Option<f64>> = sqlx::query_scalar("SELECT duration_s FROM clips WHERE id = ?1")
        .bind(clip)
        .fetch_optional(db.pool())
        .await?;
    let dur = dur
        .ok_or_else(|| anyhow::anyhow!("no clip {clip}"))?
        .unwrap_or(0.0);
    let quality = match quality(db, library, config, clip).await {
        Ok(q) => json!(q),
        Err(e) => json!({"error": format!("{e:#}")}),
    };
    let ws = words(db, clip).await?;
    let sound = match sound_events(db, library, config, clip).await {
        Ok(v) => json!(v),
        Err(e) => json!({"error": format!("{e:#}")}),
    };
    let notable: Vec<(f64, f64, Option<String>)> = sqlx::query_as(
        "SELECT t0, t1, caption FROM segments WHERE clip_id = ?1 AND notable = 1 ORDER BY t0",
    )
    .bind(clip)
    .fetch_all(db.pool())
    .await?;
    let dups = near_duplicates(db, clip, dup_sim).await.unwrap_or_default();
    Ok(json!({
        "clip_id": clip,
        "duration_s": dur,
        "quality": quality,
        "speech": {
            "words": ws.len(),
            "pauses": gaps(&ws, dur, 0.3).iter().map(|g| json!({"t0": (g.t0 * 1000.0).round() / 1000.0, "t1": (g.t1 * 1000.0).round() / 1000.0})).collect::<Vec<_>>(),
        },
        "sound_events": sound,
        "notable": notable.iter().map(|(a, b, c)| json!({"t0": a, "t1": b, "caption": c})).collect::<Vec<_>>(),
        "near_duplicates": dups,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(t0: f64, t1: f64) -> Word {
        Word {
            t0,
            t1,
            word: "x".into(),
        }
    }

    #[test]
    fn snapping() {
        let ws = [w(1.0, 1.4), w(1.5, 2.0), w(3.0, 3.5)];
        assert_eq!(
            gaps(&ws, 5.0, 0.3),
            [
                Gap { t0: 0.0, t1: 1.0 },
                Gap { t0: 2.0, t1: 3.0 },
                Gap { t0: 3.5, t1: 5.0 }
            ]
        );
        // Outside a word: unchanged.
        assert_eq!(snap(&ws, 5.0, 2.5, 0.75, true).0, 2.5);
        // Mid-word: to the closest pause (keeping 0.12 s from the word).
        assert_eq!(snap(&ws, 5.0, 3.2, 0.75, true).0, 2.88);
        assert_eq!(snap(&ws, 5.0, 1.8, 0.75, false).0, 2.12);
        // A short gap between two words is the nearest pause: its middle.
        assert_eq!(snap(&ws, 5.0, 1.3, 0.75, true).0, 1.45);
        // Nothing within reach: the word edge that keeps the word whole.
        let long = [w(1.0, 4.0)];
        assert_eq!(snap(&long, 5.0, 2.5, 0.5, true).0, 0.95);
        assert_eq!(snap(&long, 5.0, 2.5, 0.5, false).0, 4.05);
    }

    #[test]
    fn suggestions_avoid_words_and_bad_shots() {
        let ws = [w(1.0, 1.4), w(1.5, 2.0), w(3.0, 3.5)];
        let q = Quality {
            clip_id: 1,
            source: "proxy".into(),
            median_sharpness: 100.0,
            telemetry: false,
            windows: (0..6)
                .map(|i| QualityWindow {
                    t0: i as f64,
                    t1: i as f64 + 1.0,
                    score: if i == 0 { 0.3 } else { 1.0 },
                    sharpness: 1.0,
                    luma: 120.0,
                    motion_px: 0.0,
                    jitter_px: 0.0,
                    gimbal_dps: None,
                    flags: vec![],
                })
                .collect(),
        };
        let s = suggest(Some(&q), &ws, 6.0, 0.0, 3.2, None);
        assert!(s.t0 >= 0.85 && s.t0 <= 1.0, "{s:?}");
        assert!((s.t1 - 2.88).abs() < 1e-9, "{s:?}");
        let s = suggest(Some(&q), &ws, 6.0, 0.0, 6.0, Some(2.0));
        assert!(s.t0 >= 0.85 && (s.t1 - s.t0 - 2.0).abs() < 0.3, "{s:?}");
        assert!(inside_word(&ws, s.t0, 0.0).is_none() && inside_word(&ws, s.t1, 0.0).is_none());
    }

    #[test]
    fn gimbal_speeds() {
        // 10° about Z in 0.5 s = 20 deg/s.
        let h = (5f32).to_radians();
        let q = [
            (0.0, [1.0, 0.0, 0.0, 0.0]),
            (0.5, [h.cos(), 0.0, 0.0, h.sin()]),
        ];
        let s = gimbal_speed(&q);
        assert!((s[0].1 - 20.0).abs() < 0.1, "{s:?}");
    }

    #[test]
    fn shift_estimate() {
        let (w, h) = (160usize, 90usize);
        let img = |off: usize| -> Vec<u8> {
            (0..w * h)
                .map(|i| {
                    let (x, y) = (i % w + off, i / w);
                    (((x * 7) ^ (y * 13)) % 251) as u8
                })
                .collect()
        };
        let (a, b) = (img(0), img(3));
        assert!((global_shift(&a, &b, w, h) - 3.0).abs() < 0.01);
        assert_eq!(global_shift(&a, &a, w, h), 0.0);
    }

    /// Synthetic sounds: applause (random clap bursts on noise), laughter (voiced "ha"
    /// bursts at 5 Hz), and things that must not trigger (a tone, silence, steady noise).
    pub fn synth(kind: &str, secs: f64, sr: u32) -> Vec<f32> {
        let n = (secs * sr as f64) as usize;
        let mut seed = 12345u64;
        let mut rnd = move || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((seed >> 33) as f32 / (1u64 << 31) as f32) * 2.0 - 1.0
        };
        let sr_f = sr as f32;
        match kind {
            "applause" => {
                let mut x: Vec<f32> = (0..n).map(|_| rnd() * 0.02).collect();
                let mut t = 0usize;
                while t < n {
                    let len = (0.012 * sr_f) as usize;
                    for k in 0..len.min(n - t) {
                        x[t + k] += rnd() * 0.5 * (-(k as f32) / (len as f32 / 4.0)).exp();
                    }
                    t += ((0.04 + (rnd().abs() * 0.06)) * sr_f) as usize;
                }
                x
            }
            "laughter" => (0..n)
                .map(|i| {
                    let t = i as f32 / sr_f;
                    let ph = (t * 5.0).fract();
                    let gate = if ph < 0.45 {
                        (ph / 0.45 * std::f32::consts::PI).sin()
                    } else {
                        0.0
                    };
                    let f0 = 260.0 + 30.0 * (t * 1.3).sin();
                    let v: f32 = (1..6)
                        .map(|h| (2.0 * std::f32::consts::PI * f0 * h as f32 * t).sin() / h as f32)
                        .sum();
                    gate * (0.3 * v + 0.05 * rnd()) + 0.003 * rnd()
                })
                .collect(),
            "tone" => (0..n)
                .map(|i| 0.3 * (2.0 * std::f32::consts::PI * 440.0 * i as f32 / sr_f).sin())
                .collect(),
            "noise" => (0..n).map(|_| rnd() * 0.1).collect(),
            _ => vec![0.0; n],
        }
    }

    #[test]
    fn detects_synthetic_applause_and_laughter() {
        let sr = 16000;
        let quiet = synth("silence", 2.0, sr);
        let mut x = quiet.clone();
        x.extend(synth("applause", 3.0, sr));
        x.extend(quiet.clone());
        x.extend(synth("laughter", 2.5, sr));
        x.extend(quiet.clone());
        let ev = detect_events(&x, sr, &[]);
        let applause: Vec<_> = ev.iter().filter(|e| e.kind == "applause").collect();
        let laughter: Vec<_> = ev.iter().filter(|e| e.kind == "laughter").collect();
        assert_eq!(applause.len(), 1, "{ev:?}");
        assert!(applause[0].t0 >= 1.5 && applause[0].t1 <= 5.5, "{ev:?}");
        assert_eq!(laughter.len(), 1, "{ev:?}");
        assert!(laughter[0].t0 >= 6.5 && laughter[0].t1 <= 10.0, "{ev:?}");
        // Words over the laughter: it's speech, not laughter.
        let ws = [w(7.0, 9.4)];
        let ev = detect_events(&x, sr, &ws);
        assert!(ev.iter().all(|e| e.kind != "laughter"), "{ev:?}");
        for k in ["tone", "noise", "silence"] {
            let mut y = quiet.clone();
            y.extend(synth(k, 4.0, sr));
            let ev = detect_events(&y, sr, &[]);
            assert!(ev.is_empty(), "{k}: {ev:?}");
        }
    }

    #[test]
    fn transcript_laughter() {
        let ws = [
            Word {
                t0: 1.0,
                t1: 1.3,
                word: "Hahaha!".into(),
            },
            Word {
                t0: 1.3,
                t1: 1.6,
                word: "haha".into(),
            },
            Word {
                t0: 5.0,
                t1: 5.2,
                word: "Ha".into(),
            },
        ];
        let e = laughter_words(&ws);
        assert_eq!(e.len(), 1);
        assert_eq!((e[0].t0, e[0].source.as_str()), (1.0, "transcript"));
    }
}
