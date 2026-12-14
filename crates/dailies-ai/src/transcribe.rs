//! The `transcribe` stage (P4-T2): Whisper large-v3-turbo on the kept 16 kHz audio (D17),
//! on speech regions only, with word timestamps, hallucination guards and FTS-indexed
//! lines.
//!
//! Per channel (one for mono setups, two for two-mic clips):
//! 1. Two-mic clips: **bleed gate** first. Each mic also hears the other speaker faintly;
//!    a channel is muted where the other one is ≥ `audio.two_mic_gate_db` louder (0.2 s
//!    smoothed energy), so a line is not transcribed twice (P4-T1). Stretches both mics
//!    hear about equally (e.g. one talker between the mics, as in 0017) stay on both.
//! 2. Silero VAD (sherpa-onnx) finds speech; regions get `audio.vad_pad_ms` of real audio
//!    on both sides (P0-T4: unpadded VAD lost first/last words) and close regions merge.
//!    A clip without speech never reaches Whisper, so silent b-roll gets no transcript.
//! 3. Each region goes to the whisper server on its own (no Whisper-internal VAD, see
//!    [`crate::whisper`]); token timestamps come from DTW.
//! 4. Guards drop segments with a low mean log-probability, a high no-speech probability,
//!    repeated n-grams, non-speech annotations, or no overlap with the unpadded speech.
//!    Lines with a low mean word probability are kept but flagged `low_conf`.
//! 5. Two-mic clips: lines still duplicated across channels (overlapping in time, mostly
//!    the same words) keep only the more confident copy.
//!
//! Times are stored on the **video** timeline: audio time × `audio_tracks.time_scale`
//! (slow-motion clips are transcribed from the real-time AAC).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context;
use async_trait::async_trait;
use dailies_core::Config;
use dailies_core::sidecar::{self, Sidecar};
use dailies_jobs::{JobCtx, ResourceClass, Stage};
use dailies_media::audio::{self as kept, SAMPLE_RATE};
use tokio::sync::OnceCell;

use crate::sherpa::{Sherpa, VadParams};
use crate::whisper::{ServerOptions, WSegment, WhisperServer, wav_bytes};

/// Code version of the transcription recipe (guards, chunking, word timing). The model
/// file and the main parameters are added to the stage version.
pub const TRANSCRIBE_RECIPE: &str = "stt-v1";
/// DTW token times trail the word onset by ~0.2 s (0016/0017: "mic" DTW 4.38 s, energy
/// burst from 4.0 s). Word starts are moved this much earlier (provisional).
pub const DTW_LEAD_S: f64 = 0.2;
/// Lines whose mean word probability is below this are flagged `low_conf`.
pub const LOW_CONF: f64 = 0.5;
/// Close speech regions merge when the gap is shorter than this.
const MERGE_GAP_S: f64 = 1.0;
/// A merged chunk sent to Whisper is at most this long.
const MAX_CHUNK_S: f64 = 60.0;

#[derive(Debug, Clone, PartialEq)]
pub struct Word {
    pub t0: f64,
    pub t1: f64,
    pub text: String,
    pub prob: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Line {
    pub t0: f64,
    pub t1: f64,
    pub text: String,
    pub conf: f64,
    pub low_conf: bool,
    pub lang: Option<String>,
    pub channel: Option<i64>,
    pub avg_logprob: f64,
    pub words: Vec<Word>,
}

/// Pad speech regions by `pad`, clamp to `[0, total]`, merge regions closer than `gap`
/// while the result stays under `max_len`.
pub fn pad_and_merge(
    regions: &[(f64, f64)],
    pad: f64,
    gap: f64,
    max_len: f64,
    total: f64,
) -> Vec<(f64, f64)> {
    let mut out: Vec<(f64, f64)> = Vec::new();
    for &(a, b) in regions {
        let (a, b) = ((a - pad).max(0.0), (b + pad).min(total));
        if b <= a {
            continue;
        }
        if let Some(last) = out.last_mut()
            && a - last.1 < gap
            && b - last.0 <= max_len
        {
            last.1 = last.1.max(b);
            continue;
        }
        out.push((a, b));
    }
    out
}

/// Gain of a muted stretch (−30 dB). Not zero: after a run of digital silence Silero VAD
/// picked up the next speech ~0.9 s late (0017, sherpa-onnx 2.0.3).
pub const MUTED_GAIN: f32 = 0.03;

/// Bleed gate for two-mic clips: per 20 ms frame (0.2 s smoothed energy), a channel is
/// muted (−30 dB) where the other one is ≥ `gate_db` louder, i.e. where it only carries the other
/// speaker's bleed. Stretches both mics hear about equally stay on both (the duplicate
/// lines are dropped after transcription). Kept stretches are widened by 0.1 s so word
/// edges stay. Returns the gated copies of both channels.
pub fn two_mic_gate(l: &[f32], r: &[f32], gate_db: f32) -> (Vec<f32>, Vec<f32>) {
    const FRAME: usize = (SAMPLE_RATE / 50) as usize; // 20 ms
    const SMOOTH: usize = 10; // 0.2 s
    const DILATE: usize = 5; // 0.1 s
    let n = l.len().min(r.len());
    let frames = n.div_ceil(FRAME);
    let energy = |x: &[f32], f: usize| -> f64 {
        let s = &x[f * FRAME..((f + 1) * FRAME).min(n)];
        s.iter().map(|v| (*v as f64).powi(2)).sum::<f64>() / s.len().max(1) as f64
    };
    let el: Vec<f64> = (0..frames).map(|f| energy(l, f)).collect();
    let er: Vec<f64> = (0..frames).map(|f| energy(r, f)).collect();
    let smooth = |e: &[f64]| -> Vec<f64> {
        (0..frames)
            .map(|f| {
                let a = f.saturating_sub(SMOOTH / 2);
                let b = (f + SMOOTH / 2 + 1).min(frames);
                e[a..b].iter().sum::<f64>() / (b - a) as f64
            })
            .collect()
    };
    let (sl, sr) = (smooth(&el), smooth(&er));
    let db = |x: f64| 10.0 * (x + 1e-12).log10();
    let keep_l: Vec<bool> = (0..frames)
        .map(|f| db(sr[f]) - db(sl[f]) < gate_db as f64)
        .collect();
    let keep_r: Vec<bool> = (0..frames)
        .map(|f| db(sl[f]) - db(sr[f]) < gate_db as f64)
        .collect();
    let dilate = |m: &[bool]| -> Vec<bool> {
        (0..frames)
            .map(|f| {
                let a = f.saturating_sub(DILATE);
                let b = (f + DILATE + 1).min(frames);
                m[a..b].iter().any(|x| *x)
            })
            .collect()
    };
    let (ml, mr) = (dilate(&keep_l), dilate(&keep_r));
    let apply = |x: &[f32], m: &[bool]| -> Vec<f32> {
        x[..n]
            .iter()
            .enumerate()
            .map(|(i, v)| if m[i / FRAME] { *v } else { *v * MUTED_GAIN })
            .collect()
    };
    (apply(l, &ml), apply(r, &mr))
}

/// Why a Whisper segment is dropped, if it is.
pub fn guard(seg: &WSegment, min_logprob: f64, max_no_speech: f64) -> Option<&'static str> {
    let text = seg.text.trim();
    if text.is_empty() || !text.chars().any(|c| c.is_alphanumeric()) {
        return Some("empty");
    }
    // Non-speech annotations: "[Music]", "(laughs)", "*Painful Screams*", "♪".
    let bracketed = |o: char, c: char| text.starts_with(o) && text.ends_with(c);
    if bracketed('[', ']') || bracketed('(', ')') || bracketed('*', '*') || text.contains('♪') {
        return Some("annotation");
    }
    if seg.avg_logprob < min_logprob {
        return Some("low_logprob");
    }
    if seg.no_speech_prob > max_no_speech && seg.avg_logprob < -0.5 {
        return Some("no_speech");
    }
    if repeats(text) {
        return Some("repetition");
    }
    None
}

/// A word or an n-gram (n ≤ 4) repeated back to back too often: a decoder loop.
pub fn repeats(text: &str) -> bool {
    let w: Vec<String> = text
        .split_whitespace()
        .map(|s| {
            s.trim_matches(|c: char| !c.is_alphanumeric())
                .to_lowercase()
        })
        .filter(|s| !s.is_empty())
        .collect();
    for n in 1..=4usize {
        let need = if n == 1 { 4 } else { 3 };
        if w.len() < n * need {
            continue;
        }
        for start in 0..=(w.len() - n * need) {
            let gram = &w[start..start + n];
            if (1..need).all(|k| &w[start + k * n..start + (k + 1) * n] == gram) {
                return true;
            }
        }
    }
    false
}

/// Turn Whisper's tokens into words: a token starting with a space (or the first token)
/// starts a word; others (`'ve`, `,`) attach to the previous one. Times in seconds of the
/// chunk; DTW times when present (moved [`DTW_LEAD_S`] earlier), Whisper's otherwise.
pub fn words_of(seg: &WSegment) -> Vec<Word> {
    struct Acc {
        text: String,
        t: f64,
        end: f64,
        probs: Vec<f64>,
    }
    let mut acc: Vec<Acc> = Vec::new();
    for tok in &seg.words {
        if tok.word.starts_with("[_") || tok.word.starts_with("<|") {
            continue;
        }
        let dtw = (tok.t_dtw >= 0.0).then(|| tok.t_dtw / 100.0);
        let starts_word = tok.word.starts_with(' ') || acc.is_empty();
        let alnum = tok.word.chars().any(|c| c.is_alphanumeric());
        if starts_word && alnum {
            acc.push(Acc {
                text: tok.word.trim().to_owned(),
                t: dtw.map(|t| t - DTW_LEAD_S).unwrap_or(tok.start),
                end: tok.end,
                probs: vec![tok.probability],
            });
        } else if let Some(a) = acc.last_mut() {
            a.text.push_str(tok.word.trim_end());
            if alnum {
                a.probs.push(tok.probability);
            }
            a.end = a.end.max(tok.end);
        } else if alnum {
            acc.push(Acc {
                text: tok.word.trim().to_owned(),
                t: dtw.unwrap_or(tok.start),
                end: tok.end,
                probs: vec![tok.probability],
            });
        }
    }
    let n = acc.len();
    let mut out: Vec<Word> = Vec::with_capacity(n);
    for i in 0..n {
        let lo = out
            .last()
            .map(|w: &Word| w.t0)
            .unwrap_or(seg.start.min(acc[i].t));
        let t0 = acc[i].t.max(lo).max(0.0);
        let next = if i + 1 < n {
            acc[i + 1].t
        } else {
            seg.end.max(acc[i].end)
        };
        let t1 = next.max(t0 + 0.05).min(t0 + 2.0);
        let prob = acc[i].probs.iter().sum::<f64>() / acc[i].probs.len().max(1) as f64;
        out.push(Word {
            t0,
            t1,
            text: acc[i].text.clone(),
            prob,
        });
    }
    out
}

/// Seconds of overlap between `[a0, a1]` and the regions.
fn overlap_with(regions: &[(f64, f64)], a0: f64, a1: f64) -> f64 {
    regions
        .iter()
        .map(|(b0, b1)| (a1.min(*b1) - a0.max(*b0)).max(0.0))
        .sum()
}

fn word_set(t: &str) -> std::collections::HashSet<String> {
    t.split_whitespace()
        .map(|s| {
            s.trim_matches(|c: char| !c.is_alphanumeric())
                .to_lowercase()
        })
        .filter(|s| !s.is_empty())
        .collect()
}

/// Whether two lines say mostly the same thing: word Jaccard ≥ 0.5, or ≥ 50 % of the
/// shorter line's character trigrams (spaces and punctuation removed) occur in the longer
/// one. The trigram test catches a copy Whisper misheard on the quieter mic ("All right,
/// we've no God." vs "Alright, we've now got potentially another microphone.", 0017).
pub fn same_words(a: &str, b: &str) -> bool {
    let (sa, sb) = (word_set(a), word_set(b));
    let inter = sa.intersection(&sb).count() as f64;
    let union = sa.union(&sb).count().max(1) as f64;
    if inter / union >= 0.5 {
        return true;
    }
    let squash = |t: &str| -> Vec<char> {
        t.to_lowercase()
            .chars()
            .filter(|c| c.is_alphanumeric())
            .collect()
    };
    let (ca, cb) = (squash(a), squash(b));
    let (short, long) = if ca.len() <= cb.len() {
        (ca, cb)
    } else {
        (cb, ca)
    };
    if short.len() < 6 {
        return false;
    }
    let grams = |v: &[char]| -> std::collections::HashSet<String> {
        v.windows(3).map(|w| w.iter().collect()).collect()
    };
    let (gs, gl) = (grams(&short), grams(&long));
    gs.intersection(&gl).count() as f64 / gs.len().max(1) as f64 >= 0.5
}

/// Two-mic clips: drop a line when the other channel has a line overlapping it in time
/// (≥ 50 % of the shorter one) that says mostly the same ([`same_words`]); the more
/// confident copy stays (the longer one when confidences are within 0.1). Returns how many
/// were dropped.
pub fn dedupe_channels(lines: &mut Vec<Line>) -> usize {
    let mut drop = vec![false; lines.len()];
    for i in 0..lines.len() {
        for j in (i + 1)..lines.len() {
            let (a, b) = (&lines[i], &lines[j]);
            if a.channel == b.channel || drop[i] || drop[j] {
                continue;
            }
            let ov = (a.t1.min(b.t1) - a.t0.max(b.t0)).max(0.0);
            let shorter = (a.t1 - a.t0).min(b.t1 - b.t0).max(0.01);
            if ov / shorter < 0.5 {
                continue;
            }
            if same_words(&a.text, &b.text) {
                let a_better = if (a.conf - b.conf).abs() < 0.1 {
                    a.words.len().max(a.text.len() / 8) >= b.words.len().max(b.text.len() / 8)
                } else {
                    a.conf > b.conf
                };
                let worse = if a_better { j } else { i };
                drop[worse] = true;
            }
        }
    }
    let before = lines.len();
    let mut k = 0;
    lines.retain(|_| {
        let keep = !drop[k];
        k += 1;
        keep
    });
    before - lines.len()
}

/// Everything one transcription produced.
#[derive(Debug, Default)]
pub struct Transcript {
    pub lines: Vec<Line>,
    pub speech_s: f64,
    pub dropped: usize,
    pub language: Option<String>,
}

/// What the stage needs at run time.
pub struct Engines {
    pub sherpa: Arc<Sherpa>,
    pub whisper: Arc<WhisperServer>,
    pub vad_model: PathBuf,
}

pub struct Params {
    pub language: String,
    pub vad: VadParams,
    pub pad_s: f64,
    pub min_logprob: f64,
    pub max_no_speech: f64,
}

/// Transcribe one channel of mono samples (audio time, seconds).
pub async fn transcribe_channel(
    e: &Engines,
    p: &Params,
    samples: Arc<Vec<f32>>,
    channel: Option<i64>,
    progress: &(dyn Fn(f64) + Send + Sync),
) -> anyhow::Result<Transcript> {
    let total = samples.len() as f64 / SAMPLE_RATE as f64;
    let (sh, vm, vp, s2) = (
        e.sherpa.clone(),
        e.vad_model.clone(),
        p.vad.clone(),
        samples.clone(),
    );
    let speech = tokio::task::spawn_blocking(move || sh.vad(&vm, &vp, &s2)).await??;
    let mut t = Transcript {
        speech_s: speech.iter().map(|(a, b)| b - a).sum(),
        ..Default::default()
    };
    let chunks = pad_and_merge(&speech, p.pad_s, MERGE_GAP_S, MAX_CHUNK_S, total);
    let chunk_total: f64 = chunks.iter().map(|(a, b)| b - a).sum::<f64>().max(0.001);
    let mut done = 0.0;
    for (c0, c1) in chunks {
        let i0 = (c0 * SAMPLE_RATE as f64) as usize;
        let i1 = ((c1 * SAMPLE_RATE as f64) as usize).min(samples.len());
        let wav = wav_bytes(&samples[i0..i1], SAMPLE_RATE);
        let res = e.whisper.transcribe(wav, &p.language).await?;
        let lang = res.language.clone().or(res.detected_language.clone());
        for seg in &res.segments {
            if let Some(why) = guard(seg, p.min_logprob, p.max_no_speech) {
                tracing::debug!(text = %seg.text, why, "segment dropped");
                t.dropped += 1;
                continue;
            }
            let mut words = words_of(seg);
            for w in &mut words {
                w.t0 += c0;
                w.t1 += c0;
            }
            let (s0, s1) = (seg.start + c0, seg.end + c0);
            // Hallucinated into the padding only: no real speech under it.
            if overlap_with(&speech, s0, s1) < 0.2 {
                t.dropped += 1;
                continue;
            }
            let conf = if words.is_empty() {
                0.0
            } else {
                words.iter().map(|w| w.prob).sum::<f64>() / words.len() as f64
            };
            t.lines.push(Line {
                t0: words.first().map(|w| w.t0).unwrap_or(s0),
                t1: words.last().map(|w| w.t1).unwrap_or(s1),
                text: seg.text.trim().to_owned(),
                conf,
                low_conf: conf < LOW_CONF || seg.avg_logprob < -0.7,
                lang: lang.clone(),
                channel,
                avg_logprob: seg.avg_logprob,
                words,
            });
        }
        done += c1 - c0;
        progress(done / chunk_total);
    }
    Ok(t)
}

/// Most common language over lines (by word count).
fn main_language(lines: &[Line]) -> Option<String> {
    let mut by: HashMap<&str, usize> = HashMap::new();
    for l in lines {
        if let Some(g) = &l.lang {
            *by.entry(g.as_str()).or_default() += l.words.len().max(1);
        }
    }
    by.into_iter()
        .max_by_key(|(_, n)| *n)
        .map(|(g, _)| g.to_owned())
}

pub struct TranscribeStage {
    config: Config,
    engines: OnceCell<Arc<Engines>>,
    /// Why transcription can't run on this machine (a model or runtime is missing).
    missing: Option<String>,
}

/// What transcription needs that isn't installed, if anything: the Whisper and VAD models,
/// the `whisper-server` sidecar and the sherpa-onnx library.
pub fn missing_runtime(config: &Config) -> Option<String> {
    let a = &config.audio;
    for m in [&a.whisper_model, &a.vad_model] {
        let p = config.model_path(m);
        if !p.is_file() {
            return Some(format!("model {} not found", p.display()));
        }
    }
    if let Err(e) = sidecar::locate(Sidecar::WhisperServer, config) {
        return Some(e.to_string());
    }
    sidecar::locate_sherpa_onnx(config)
        .err()
        .map(|e| e.to_string())
}

impl TranscribeStage {
    /// Without its models and runtimes the stage applies to no clip (no jobs, nothing
    /// failing); installing them and restarting the app queues every clip.
    pub fn new(config: &Config) -> Self {
        let missing = missing_runtime(config);
        if let Some(m) = &missing {
            tracing::warn!(reason = %m, "transcription is off until it is installed");
        }
        Self {
            config: config.clone(),
            engines: OnceCell::new(),
            missing,
        }
    }

    /// `None` when transcription can run here, else why not.
    pub fn unavailable(&self) -> Option<&str> {
        self.missing.as_deref()
    }

    fn whisper_model(&self) -> PathBuf {
        self.config.model_path(&self.config.audio.whisper_model)
    }

    /// The whisper server, once started (tests and the service stop it at shutdown).
    pub fn whisper(&self) -> Option<Arc<WhisperServer>> {
        self.engines.get().map(|e| e.whisper.clone())
    }

    async fn engines(&self, ctx: &JobCtx) -> anyhow::Result<Arc<Engines>> {
        self.engines
            .get_or_try_init(|| async {
                let a = &self.config.audio;
                let model = self.whisper_model();
                anyhow::ensure!(
                    model.is_file(),
                    "Whisper model {} not found",
                    model.display()
                );
                let vad_model = self.config.model_path(&a.vad_model);
                anyhow::ensure!(
                    vad_model.is_file(),
                    "VAD model {} not found",
                    vad_model.display()
                );
                let program = sidecar::locate(Sidecar::WhisperServer, &self.config)?;
                let sherpa = Sherpa::load(&sidecar::locate_sherpa_onnx(&self.config)?)?;
                let threads = std::thread::available_parallelism()
                    .map(|n| (n.get() / 2).clamp(4, 8) as u32)
                    .unwrap_or(4);
                let whisper = WhisperServer::new(ServerOptions {
                    program,
                    model,
                    gpu: a.whisper_gpu,
                    threads,
                    idle_timeout: Some(Duration::from_secs(a.whisper_idle_timeout_secs.max(10))),
                    log_file: Some(ctx.library.logs_dir().join("whisper-server.log")),
                });
                Ok(Arc::new(Engines {
                    sherpa,
                    whisper,
                    vad_model,
                }))
            })
            .await
            .cloned()
    }

    fn params(&self) -> Params {
        let a = &self.config.audio;
        Params {
            language: a.language.clone(),
            vad: VadParams {
                threshold: a.vad_threshold,
                ..Default::default()
            },
            pad_s: a.vad_pad_ms as f64 / 1000.0,
            min_logprob: a.min_avg_logprob as f64,
            max_no_speech: a.max_no_speech_prob as f64,
        }
    }
}

/// Transcribe a clip's kept audio and store it. Returns the transcript (video time).
pub async fn transcribe_clip(
    e: &Engines,
    p: &Params,
    config: &Config,
    ctx: &JobCtx,
) -> anyhow::Result<Transcript> {
    let audio = kept::kept_audio(&ctx.db, &ctx.library, ctx.clip_id).await?;
    let mut t = Transcript::default();
    if let Some(a) = &audio {
        let tools = dailies_media::ffmpeg::Tools::locate(config)?;
        let pcm = kept::decode_all(&tools, &a.path, a.channels).await?;
        let channels: Vec<(Option<i64>, Vec<f32>)> = if a.channels == 2 {
            let (l, r) = kept::deinterleave(&pcm);
            let (gl, gr) = two_mic_gate(&l, &r, config.audio.two_mic_gate_db);
            vec![(Some(0), gl), (Some(1), gr)]
        } else {
            vec![(None, pcm)]
        };
        let n = channels.len() as f64;
        for (k, (ch, samples)) in channels.into_iter().enumerate() {
            let pc = ctx.clone();
            let part = transcribe_channel(e, p, Arc::new(samples), ch, &move |f| {
                let c = pc.clone();
                let v = (k as f64 + f) / n * 0.95;
                tokio::spawn(async move { c.progress(v).await });
            })
            .await?;
            t.speech_s += part.speech_s;
            t.dropped += part.dropped;
            t.lines.extend(part.lines);
        }
        if a.channels == 2 {
            t.dropped += dedupe_channels(&mut t.lines);
        }
        // Audio time → video time.
        let s = a.time_scale;
        for l in &mut t.lines {
            l.t0 *= s;
            l.t1 *= s;
            for w in &mut l.words {
                w.t0 *= s;
                w.t1 *= s;
            }
        }
        t.lines.sort_by(|a, b| a.t0.total_cmp(&b.t0));
        t.language = main_language(&t.lines);
    }
    Ok(t)
}

/// Replace a clip's transcript rows (lines feed `transcript_fts` through triggers).
pub async fn store(ctx: &JobCtx, t: &Transcript, model: &str, wall_s: f64) -> anyhow::Result<()> {
    let r3 = |x: f64| (x * 1000.0).round() / 1000.0;
    let mut tx = ctx.db.pool().begin_with("BEGIN IMMEDIATE").await?;
    for sql in [
        "DELETE FROM transcript_words WHERE clip_id = ?1",
        "DELETE FROM transcript_lines WHERE clip_id = ?1",
    ] {
        sqlx::query(sql).bind(ctx.clip_id).execute(&mut *tx).await?;
    }
    let mut n_words = 0i64;
    for l in &t.lines {
        sqlx::query(
            "INSERT INTO transcript_lines (clip_id, t0, t1, text, channel, conf, low_conf, lang, pipeline_version)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        )
        .bind(ctx.clip_id)
        .bind(r3(l.t0))
        .bind(r3(l.t1))
        .bind(&l.text)
        .bind(l.channel)
        .bind(r3(l.conf))
        .bind(l.low_conf as i64)
        .bind(&l.lang)
        .bind(&ctx.pipeline_version)
        .execute(&mut *tx)
        .await?;
        for w in &l.words {
            sqlx::query(
                "INSERT INTO transcript_words (clip_id, t0, t1, word, conf, channel, pipeline_version)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )
            .bind(ctx.clip_id)
            .bind(r3(w.t0))
            .bind(r3(w.t1))
            .bind(&w.text)
            .bind(r3(w.prob))
            .bind(l.channel)
            .bind(&ctx.pipeline_version)
            .execute(&mut *tx)
            .await?;
            n_words += 1;
        }
    }
    sqlx::query(
        "INSERT OR REPLACE INTO transcripts (clip_id, language, speech_s, lines, words, dropped, model,
            transcribe_s, pipeline_version)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
    )
    .bind(ctx.clip_id)
    .bind(&t.language)
    .bind(r3(t.speech_s))
    .bind(t.lines.len() as i64)
    .bind(n_words)
    .bind(t.dropped as i64)
    .bind(model)
    .bind((wall_s * 100.0).round() / 100.0)
    .bind(&ctx.pipeline_version)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

#[async_trait]
impl Stage for TranscribeStage {
    fn name(&self) -> &'static str {
        dailies_core::stage_names::TRANSCRIBE
    }
    fn version(&self) -> String {
        let a = &self.config.audio;
        let model = self
            .whisper_model()
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        format!(
            "{TRANSCRIBE_RECIPE}+{model}+{}+vad{}p{}+lp{}ns{}g{}",
            a.language,
            a.vad_threshold,
            a.vad_pad_ms,
            a.min_avg_logprob,
            a.max_no_speech_prob,
            a.two_mic_gate_db
        )
    }
    fn deps(&self) -> &'static [&'static str] {
        &[dailies_core::stage_names::AUDIO]
    }
    fn resource_class(&self) -> ResourceClass {
        ResourceClass::GpuLight
    }
    fn applies_to(&self, _source_profile: &str) -> bool {
        self.missing.is_none()
    }
    fn max_attempts(&self) -> i64 {
        3
    }
    async fn run(&self, ctx: &JobCtx) -> anyhow::Result<()> {
        let started = Instant::now();
        // No kept audio = nothing to transcribe; don't start Whisper for it.
        let has_audio = kept::kept_audio(&ctx.db, &ctx.library, ctx.clip_id)
            .await?
            .is_some();
        let t = if has_audio {
            let e = self.engines(ctx).await.context("transcription engines")?;
            transcribe_clip(&e, &self.params(), &self.config, ctx).await?
        } else {
            Transcript::default()
        };
        let model = self
            .whisper_model()
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let wall = started.elapsed().as_secs_f64();
        store(ctx, &t, &model, wall).await?;
        tracing::info!(
            clip = ctx.clip_id,
            lines = t.lines.len(),
            speech_s = t.speech_s,
            dropped = t.dropped,
            seconds = wall,
            "transcribed"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::whisper::WToken;

    fn tok(w: &str, s: f64, e: f64, dtw: f64, p: f64) -> WToken {
        WToken {
            word: w.into(),
            start: s,
            end: e,
            t_dtw: dtw,
            probability: p,
        }
    }

    #[test]
    fn regions_pad_merge_and_clamp() {
        let r = pad_and_merge(
            &[(0.1, 1.0), (1.5, 2.0), (10.0, 11.0)],
            0.4,
            1.0,
            60.0,
            10.8,
        );
        assert_eq!(r, vec![(0.0, 2.4), (9.6, 10.8)]);
        // Never longer than max_len.
        let r = pad_and_merge(&[(0.0, 5.0), (5.5, 9.0)], 0.0, 1.0, 6.0, 100.0);
        assert_eq!(r.len(), 2);
    }

    #[test]
    fn tokens_become_words_with_dtw_times() {
        let seg = WSegment {
            start: 0.0,
            end: 5.9,
            text: " Alright, we've now got".into(),
            words: vec![
                tok(" Alright", 0.47, 2.0, 138.0, 0.9),
                tok(",", 2.0, 2.15, 192.0, 0.8),
                tok(" we", 2.15, 2.31, 216.0, 0.99),
                tok("'ve", 2.31, 2.53, 230.0, 0.98),
                tok(" now", 2.53, 2.78, 248.0, 0.95),
                tok(" got", 2.78, 2.99, 292.0, 0.97),
            ],
            avg_logprob: -0.2,
            no_speech_prob: 0.0,
        };
        let w = words_of(&seg);
        let texts: Vec<&str> = w.iter().map(|w| w.text.as_str()).collect();
        assert_eq!(texts, ["Alright,", "we've", "now", "got"]);
        assert!((w[0].t0 - 1.18).abs() < 1e-9, "{w:?}");
        assert!((w[1].t0 - 1.96).abs() < 1e-9);
        assert!(
            (w[0].t1 - w[1].t0).abs() < 1e-9,
            "a word ends where the next starts"
        );
        assert!(w.windows(2).all(|p| p[0].t0 <= p[1].t0));
        assert!(
            (w[1].prob - 0.985).abs() < 1e-9,
            "'ve is averaged in, punctuation is not"
        );
        // Without DTW, Whisper's own times are used.
        let mut nodtw = seg.clone();
        for t in &mut nodtw.words {
            t.t_dtw = -1.0;
        }
        assert_eq!(words_of(&nodtw)[0].t0, 0.47);
    }

    #[test]
    fn guards_catch_hallucinations() {
        let seg = |t: &str, lp: f64, ns: f64| WSegment {
            start: 0.0,
            end: 1.0,
            text: t.into(),
            words: vec![],
            avg_logprob: lp,
            no_speech_prob: ns,
        };
        assert_eq!(
            guard(&seg(" [Music]", -0.1, 0.0), -1.0, 0.6),
            Some("annotation")
        );
        assert_eq!(
            guard(&seg(" *Painful Screams*", -0.1, 0.0), -1.0, 0.6),
            Some("annotation")
        );
        assert_eq!(
            guard(&seg(" Thank you.", -1.3, 0.1), -1.0, 0.6),
            Some("low_logprob")
        );
        assert_eq!(
            guard(&seg(" Thank you.", -0.8, 0.9), -1.0, 0.6),
            Some("no_speech")
        );
        assert_eq!(
            guard(&seg(" la la la la la", -0.3, 0.0), -1.0, 0.6),
            Some("repetition")
        );
        assert_eq!(
            guard(
                &seg(" go to the go to the go to the shop", -0.3, 0.0),
                -1.0,
                0.6
            ),
            Some("repetition")
        );
        assert_eq!(guard(&seg(" ...", -0.1, 0.0), -1.0, 0.6), Some("empty"));
        assert_eq!(
            guard(
                &seg(" This is a test using the mic mini", -0.12, 0.0),
                -1.0,
                0.6
            ),
            None
        );
        assert!(!repeats("we had a very very good day"));
    }

    fn line(t0: f64, t1: f64, text: &str, ch: i64, conf: f64) -> Line {
        Line {
            t0,
            t1,
            text: text.into(),
            conf,
            low_conf: false,
            lang: None,
            channel: Some(ch),
            avg_logprob: -0.2,
            words: vec![],
        }
    }

    #[test]
    fn bleed_duplicates_are_dropped_once() {
        let mut v = vec![
            line(
                0.0,
                5.0,
                "Alright, we've now got potentially another microphone.",
                0,
                0.9,
            ),
            line(
                0.2,
                4.8,
                "All right we've now got potentially another",
                1,
                0.6,
            ),
            line(7.9, 10.0, "And the other microphone.", 1, 0.9),
            line(12.0, 13.0, "Something else", 0, 0.9),
        ];
        assert_eq!(dedupe_channels(&mut v), 1);
        assert_eq!(v.len(), 3);
        assert_eq!(v[0].channel, Some(0));
        assert!(v.iter().any(|l| l.text.starts_with("And the other")));
    }

    #[test]
    fn misheard_copies_count_as_the_same_words() {
        assert!(same_words(
            "All right, we've no God.",
            "Alright, we've now got potentially another microphone."
        ));
        assert!(!same_words(
            "Did you pack the tent?",
            "Yes, the cooler is in the car."
        ));
    }

    #[test]
    fn gate_keeps_each_stretch_on_its_louder_channel() {
        let sr = SAMPLE_RATE as usize;
        let n = 4 * sr;
        let sig = |i: usize| ((i as f32) * 0.07).sin() * 0.3;
        // 0–2 s: talker on L (bleed on R at −26 dB); 2–4 s: talker on R.
        let l: Vec<f32> = (0..n)
            .map(|i| if i < 2 * sr { sig(i) } else { 0.015 * sig(i) })
            .collect();
        let r: Vec<f32> = (0..n)
            .map(|i| if i < 2 * sr { 0.015 * sig(i) } else { sig(i) })
            .collect();
        let (gl, gr) = two_mic_gate(&l, &r, 6.0);
        let e = |x: &[f32]| x.iter().map(|v| v * v).sum::<f32>();
        let (a, b) = (sr / 2..3 * sr / 2, 5 * sr / 2..7 * sr / 2);
        // Kept stretches untouched, muted ones at −30 dB.
        assert_eq!(e(&gl[a.clone()]), e(&l[a.clone()]));
        assert!((e(&gl[b.clone()]) / e(&l[b.clone()]) - MUTED_GAIN * MUTED_GAIN).abs() < 1e-6);
        assert_eq!(e(&gr[b.clone()]), e(&r[b.clone()]));
        assert!((e(&gr[a.clone()]) / e(&r[a]) - MUTED_GAIN * MUTED_GAIN).abs() < 1e-6);
    }
}
