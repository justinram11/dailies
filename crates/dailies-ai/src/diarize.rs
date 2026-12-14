//! The `diarize` stage (P4-T3): who spoke when, per clip, from the kept audio (D17).
//!
//! - Mono clips (built-in mic, one mic): sherpa-onnx offline diarization (pyannote
//!   segmentation 3.0 + 3D-Speaker or WeSpeaker embeddings, agglomerative clustering at
//!   `audio.cluster_threshold`). Clusters with under 1 s of speech join the biggest one.
//! - Two-mic clips: each channel is gated the same way as for transcription (the mic wearer
//!   dominates their channel) and diarized on its own; a channel only splits into several
//!   speakers when another cluster holds ≥ 3 s and ≥ 20 % of that channel's speech. The
//!   channel is a strong prior: by default one track per mic.
//! - Every track gets an L2-normalised embedding of (up to 30 s of) its own audio. Tracks
//!   whose embeddings have cosine ≥ `audio.merge_similarity` are merged (the same voice on
//!   both mics, or a cluster split by the clustering).
//! - Words take the track whose turns overlap them most (same channel), or the nearest turn
//!   within 1 s; a transcript line spanning a speaker change is split there (each part
//!   keeps ≥ 2 words).
//!
//! `speaker_tracks.person_id` is left for P4-T4/P6 (cross-clip linking, never assigned
//! here). A re-run replaces the clip's tracks, so P4-T4 must carry confirmed person links
//! across by embedding, not by track id.

use std::sync::Arc;
use std::time::Instant;

use anyhow::Context;
use async_trait::async_trait;
use dailies_core::Config;
use dailies_core::sidecar;
use dailies_jobs::{JobCtx, ResourceClass, Stage};
use dailies_media::audio::{self as kept, SAMPLE_RATE};
use sqlx::Row;

use crate::sherpa::{DiarizeParams, Sherpa, Turn, cosine, normalize};
use crate::transcribe::two_mic_gate;

/// v2: tracks carry their speech level (`level_db`, P4-T4).
pub const DIARIZE_RECIPE: &str = "spk-v2";
/// A mono cluster with less speech than this joins the biggest cluster.
const MIN_CLUSTER_S: f64 = 1.0;
/// A second speaker on one mic channel needs this much speech...
const MIN_SECOND_ON_CHANNEL_S: f64 = 3.0;
/// ...and this share of the channel's speech.
const MIN_SECOND_ON_CHANNEL_SHARE: f64 = 0.2;
/// Audio used for a track's embedding.
const EMBED_MAX_S: f64 = 30.0;

/// One speaker track before it is stored (audio time).
#[derive(Debug, Clone)]
pub struct Track {
    /// Channels the track was found on (`None` = mono).
    pub channels: Vec<Option<i64>>,
    pub turns: Vec<(f64, f64, Option<f64>)>,
    pub embedding: Option<Vec<f32>>,
    /// RMS level of the track's speech in the recorded (not normalised) audio, dBFS.
    pub level_db: Option<f64>,
}

impl Track {
    pub fn speech_s(&self) -> f64 {
        self.turns.iter().map(|t| t.1 - t.0).sum()
    }
    fn first(&self) -> f64 {
        self.turns.iter().map(|t| t.0).fold(f64::INFINITY, f64::min)
    }
    fn channel(&self) -> Option<i64> {
        match self.channels.as_slice() {
            [c] => *c,
            _ => None,
        }
    }
}

/// Group diarization turns into clusters (by speaker id), biggest first.
pub fn clusters(turns: &[Turn], channel: Option<i64>) -> Vec<Track> {
    let mut by: std::collections::BTreeMap<i32, Track> = Default::default();
    for t in turns {
        by.entry(t.speaker)
            .or_insert_with(|| Track {
                channels: vec![channel],
                turns: vec![],
                embedding: None,
                level_db: None,
            })
            .turns
            .push((t.start, t.end, t.conf));
    }
    let mut v: Vec<Track> = by.into_values().collect();
    v.sort_by(|a, b| b.speech_s().total_cmp(&a.speech_s()));
    v
}

/// Fold small clusters into the biggest: `min_s` absolute, `min_share` of the total.
pub fn fold_small(v: Vec<Track>, min_s: f64, min_share: f64) -> Vec<Track> {
    if v.len() <= 1 {
        return v;
    }
    let total: f64 = v.iter().map(Track::speech_s).sum();
    let mut keep: Vec<Track> = Vec::new();
    let mut small: Vec<Track> = Vec::new();
    for (i, t) in v.into_iter().enumerate() {
        if i == 0 || (t.speech_s() >= min_s && t.speech_s() >= min_share * total) {
            keep.push(t);
        } else {
            small.push(t);
        }
    }
    for s in small {
        keep[0].turns.extend(s.turns);
    }
    keep[0].turns.sort_by(|a, b| a.0.total_cmp(&b.0));
    keep
}

/// Merge tracks whose embeddings are at least `min_cos` similar (greedy, most similar pair
/// first). The merged embedding is the normalised speech-weighted mean.
pub fn merge_similar(mut v: Vec<Track>, min_cos: f32) -> Vec<Track> {
    loop {
        let mut best: Option<(usize, usize, f32)> = None;
        for i in 0..v.len() {
            for j in (i + 1)..v.len() {
                if let (Some(a), Some(b)) = (&v[i].embedding, &v[j].embedding) {
                    let c = cosine(a, b);
                    if c >= min_cos && best.is_none_or(|x| c > x.2) {
                        best = Some((i, j, c));
                    }
                }
            }
        }
        let Some((i, j, _)) = best else { return v };
        let b = v.remove(j);
        let a = &mut v[i];
        let (wa, wb) = (a.speech_s() as f32, b.speech_s() as f32);
        if let (Some(ea), Some(eb)) = (&a.embedding, &b.embedding) {
            a.embedding = Some(normalize(
                ea.iter().zip(eb).map(|(x, y)| x * wa + y * wb).collect(),
            ));
        }
        // Power mean of the two levels, weighted by speech.
        a.level_db = match (a.level_db, b.level_db) {
            (Some(x), Some(y)) => {
                let p = (wa as f64 * 10f64.powf(x / 10.0) + wb as f64 * 10f64.powf(y / 10.0))
                    / (wa + wb).max(1e-6) as f64;
                Some((100.0 * p.max(1e-12).log10()).round() / 10.0)
            }
            (x, y) => x.or(y),
        };
        a.turns.extend(b.turns);
        a.turns.sort_by(|x, y| x.0.total_cmp(&y.0));
        for c in b.channels {
            if !a.channels.contains(&c) {
                a.channels.push(c);
            }
        }
    }
}

/// The track a word `[t0, t1]` on `channel` belongs to (index into `tracks`): most overlap
/// with a track's turns, else the nearest turn within 1 s, else the channel's only track.
pub fn track_for(tracks: &[Track], channel: Option<i64>, t0: f64, t1: f64) -> Option<usize> {
    let mut best: Option<(usize, f64)> = None;
    let mut near: Option<(usize, f64)> = None;
    for (i, tr) in tracks.iter().enumerate() {
        if !tr.channels.contains(&channel) {
            continue;
        }
        let mut ov = 0.0;
        for &(a, b, _) in &tr.turns {
            ov += (t1.min(b) - t0.max(a)).max(0.0);
            let d = if t1 < a {
                a - t1
            } else if t0 > b {
                t0 - b
            } else {
                0.0
            };
            if near.is_none_or(|n| d < n.1) {
                near = Some((i, d));
            }
        }
        if ov > 0.0 && best.is_none_or(|b| ov > b.1) {
            best = Some((i, ov));
        }
    }
    let mine: Vec<usize> = (0..tracks.len())
        .filter(|i| tracks[*i].channels.contains(&channel))
        .collect();
    best.map(|b| b.0)
        .or_else(|| near.filter(|n| n.1 <= 1.0).map(|n| n.0))
        // The only speaker on this channel (or of a single-speaker clip).
        .or_else(|| (mine.len() == 1).then(|| mine[0]))
}

/// Split a line's words (each with its speaker) at speaker changes. Groups of fewer than
/// two words join the previous group (or the next one, at the start). Returns
/// `(speaker, word index range)` per resulting line.
pub fn split_by_speaker(
    speakers: &[Option<usize>],
) -> Vec<(Option<usize>, std::ops::Range<usize>)> {
    let mut groups: Vec<(Option<usize>, std::ops::Range<usize>)> = Vec::new();
    for (i, s) in speakers.iter().enumerate() {
        match groups.last_mut() {
            Some(g) if g.0 == *s || s.is_none() => g.1.end = i + 1,
            _ => groups.push((*s, i..i + 1)),
        }
    }
    // Fold short groups into a neighbour.
    let mut i = 0;
    while groups.len() > 1 && i < groups.len() {
        if groups[i].1.len() < 2 {
            let g = groups.remove(i);
            if i > 0 {
                groups[i - 1].1.end = g.1.end;
            } else {
                groups[0].1.start = g.1.start;
            }
            // Merge neighbours that now share a speaker.
            let mut k = 1;
            while k < groups.len() {
                if groups[k].0 == groups[k - 1].0 {
                    let g = groups.remove(k);
                    groups[k - 1].1.end = g.1.end;
                } else {
                    k += 1;
                }
            }
            i = 0;
        } else {
            i += 1;
        }
    }
    // A leading None group (no speaker) takes the next speaker.
    if groups.len() > 1 && groups[0].0.is_none() {
        let g = groups.remove(0);
        groups[0].1.start = g.1.start;
    }
    groups
}

pub struct DiarizeStage {
    config: Config,
    sherpa: tokio::sync::OnceCell<Arc<Sherpa>>,
    available: bool,
}

impl DiarizeStage {
    /// Like transcription, the stage applies to no clip until its models and sherpa-onnx
    /// are installed (it also waits for `transcribe`, which needs the same runtime).
    pub fn new(config: &Config) -> Self {
        let a = &config.audio;
        let available = [&a.segmentation_model, &a.embedding_model]
            .iter()
            .all(|m| config.model_path(m).is_file())
            && sidecar::locate_sherpa_onnx(config).is_ok();
        if !available {
            tracing::warn!("diarization is off: its models or sherpa-onnx are not installed");
        }
        Self {
            config: config.clone(),
            sherpa: tokio::sync::OnceCell::new(),
            available,
        }
    }

    /// Whether the models and sherpa-onnx are installed (the stage applies at all).
    pub fn available(&self) -> bool {
        self.available
    }

    fn params(&self) -> anyhow::Result<DiarizeParams> {
        let a = &self.config.audio;
        let p = DiarizeParams {
            segmentation_model: self.config.model_path(&a.segmentation_model),
            embedding_model: self.config.model_path(&a.embedding_model),
            threshold: a.cluster_threshold,
            num_speakers: None,
            threads: 4,
        };
        for m in [&p.segmentation_model, &p.embedding_model] {
            anyhow::ensure!(m.is_file(), "diarization model {} not found", m.display());
        }
        Ok(p)
    }

    fn embedding_model_name(&self) -> String {
        self.config
            .audio
            .embedding_model
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default()
    }
}

/// Scale quiet audio up so its loud parts (95th percentile of 0.1 s RMS) sit near −20 dBFS
/// (gain 1–30×, clipped). The segmentation model missed most of 0017 (−42 dBFS) and the
/// quiet last word of 0016 at the recorded level.
pub fn normalize_level(samples: &[f32]) -> Vec<f32> {
    const W: usize = (SAMPLE_RATE / 10) as usize;
    let mut rms: Vec<f32> = samples
        .chunks(W)
        .map(|c| (c.iter().map(|v| v * v).sum::<f32>() / c.len().max(1) as f32).sqrt())
        .collect();
    if rms.is_empty() {
        return Vec::new();
    }
    rms.sort_by(f32::total_cmp);
    let p95 = rms[((rms.len() - 1) as f32 * 0.95) as usize];
    let gain = (0.1 / p95.max(1e-6)).clamp(1.0, 30.0);
    samples
        .iter()
        .map(|v| (v * gain).clamp(-1.0, 1.0))
        .collect()
}

fn slice(samples: &[f32], t0: f64, t1: f64) -> &[f32] {
    let a = ((t0 * SAMPLE_RATE as f64) as usize).min(samples.len());
    let b = ((t1 * SAMPLE_RATE as f64) as usize).clamp(a, samples.len());
    &samples[a..b]
}

/// Diarize one channel (audio time) into tracks with embeddings.
pub fn diarize_channel(
    sherpa: &Sherpa,
    p: &DiarizeParams,
    samples: &[f32],
    channel: Option<i64>,
    two_mic: bool,
    word_spans: &[(f64, f64)],
) -> anyhow::Result<Vec<Track>> {
    let raw = samples;
    let samples = &normalize_level(samples);
    let turns = sherpa.diarize(p, samples)?;
    let cl = clusters(&turns, channel);
    let mut tracks = if two_mic {
        fold_small(cl, MIN_SECOND_ON_CHANNEL_S, MIN_SECOND_ON_CHANNEL_SHARE)
    } else {
        fold_small(cl, MIN_CLUSTER_S, 0.0)
    };
    // A mic channel with words but no diarized speech (quiet talker): the mic wearer is
    // its speaker, over the spans of its words.
    if two_mic && tracks.is_empty() && !word_spans.is_empty() {
        let mut turns: Vec<(f64, f64, Option<f64>)> = Vec::new();
        for &(a, b) in word_spans {
            match turns.last_mut() {
                Some(t) if a - t.1 < 0.5 => t.1 = t.1.max(b),
                _ => turns.push((a, b, None)),
            }
        }
        tracks.push(Track {
            channels: vec![channel],
            turns,
            embedding: None,
            level_db: None,
        });
    }
    for t in &mut tracks {
        let mut audio: Vec<f32> = Vec::new();
        for &(a, b, _) in &t.turns {
            if audio.len() as f64 >= EMBED_MAX_S * SAMPLE_RATE as f64 {
                break;
            }
            audio.extend_from_slice(slice(samples, a, b));
        }
        t.embedding = sherpa.embed(&p.embedding_model, &audio)?;
        t.level_db = speech_level_db(raw, &t.turns);
    }
    Ok(tracks)
}

/// The level of a track's speech in `raw` (the recorded audio): the 75th percentile of the
/// 0.1 s RMS windows inside its turns, in dBFS (pauses inside turns don't pull it down).
pub fn speech_level_db(raw: &[f32], turns: &[(f64, f64, Option<f64>)]) -> Option<f64> {
    const W: usize = (SAMPLE_RATE / 10) as usize;
    let mut rms: Vec<f32> = Vec::new();
    for &(a, b, _) in turns {
        for c in slice(raw, a, b).chunks(W) {
            if c.len() == W {
                rms.push((c.iter().map(|v| v * v).sum::<f32>() / W as f32).sqrt());
            }
        }
    }
    if rms.is_empty() {
        return None;
    }
    rms.sort_by(f32::total_cmp);
    let p75 = rms[((rms.len() - 1) as f32 * 0.75) as usize].max(1e-7);
    Some((20.0 * p75.log10() as f64 * 10.0).round() / 10.0)
}

#[async_trait]
impl Stage for DiarizeStage {
    fn name(&self) -> &'static str {
        dailies_core::stage_names::DIARIZE
    }
    fn version(&self) -> String {
        let a = &self.config.audio;
        format!(
            "{DIARIZE_RECIPE}+{}+c{}+m{}",
            self.embedding_model_name(),
            a.cluster_threshold,
            a.merge_similarity
        )
    }
    fn deps(&self) -> &'static [&'static str] {
        // Words are assigned to speakers, so a new transcript means a new assignment.
        &[
            dailies_core::stage_names::AUDIO,
            dailies_core::stage_names::TRANSCRIBE,
        ]
    }
    fn resource_class(&self) -> ResourceClass {
        ResourceClass::Cpu
    }
    fn applies_to(&self, _source_profile: &str) -> bool {
        self.available
    }
    fn max_attempts(&self) -> i64 {
        3
    }
    async fn run(&self, ctx: &JobCtx) -> anyhow::Result<()> {
        let started = Instant::now();
        let mut audio = kept::kept_audio(&ctx.db, &ctx.library, ctx.clip_id).await?;
        // Where the VAD heard no speech at all, segmentation only finds noise (street,
        // wind: 0004 and 0014 on the fixture card got a "speaker" without a word).
        let speech: Option<f64> =
            sqlx::query_scalar("SELECT speech_s FROM transcripts WHERE clip_id = ?1")
                .bind(ctx.clip_id)
                .fetch_optional(ctx.db.pool())
                .await?;
        if speech == Some(0.0) {
            audio = None;
        }
        let mut tracks: Vec<Track> = Vec::new();
        let mut scale = 1.0;
        if let Some(a) = &audio {
            scale = a.time_scale;
            let p = self.params()?;
            let sherpa = self
                .sherpa
                .get_or_try_init(|| async {
                    Sherpa::load(&sidecar::locate_sherpa_onnx(&self.config)?)
                })
                .await?
                .clone();
            let tools = dailies_media::ffmpeg::Tools::locate(&self.config)?;
            let pcm = kept::decode_all(&tools, &a.path, a.channels).await?;
            // Word spans per channel, in audio time (the fallback for a quiet mic channel).
            let mut spans: [Vec<(f64, f64)>; 2] = [Vec::new(), Vec::new()];
            if a.channels == 2 {
                let ws: Vec<(f64, f64, i64)> = sqlx::query_as(
                    "SELECT t0, t1, channel FROM transcript_words WHERE clip_id = ?1 AND channel IS NOT NULL ORDER BY t0",
                )
                .bind(ctx.clip_id)
                .fetch_all(ctx.db.pool())
                .await?;
                for (t0, t1, ch) in ws {
                    if let Some(v) = spans.get_mut(ch as usize) {
                        v.push((t0 / scale, t1 / scale));
                    }
                }
            }
            let gate = self.config.audio.two_mic_gate_db;
            let two = a.channels == 2;
            let merge = self.config.audio.merge_similarity;
            tracks = tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<Track>> {
                let mut all = Vec::new();
                if two {
                    let (l, r) = kept::deinterleave(&pcm);
                    let (gl, gr) = two_mic_gate(&l, &r, gate);
                    all.extend(diarize_channel(&sherpa, &p, &gl, Some(0), true, &spans[0])?);
                    all.extend(diarize_channel(&sherpa, &p, &gr, Some(1), true, &spans[1])?);
                } else {
                    all.extend(diarize_channel(&sherpa, &p, &pcm, None, false, &[])?);
                }
                Ok(merge_similar(all, merge))
            })
            .await?
            .context("diarization")?;
        }
        // Audio time → video time; order by first appearance.
        for t in &mut tracks {
            for turn in &mut t.turns {
                turn.0 *= scale;
                turn.1 *= scale;
            }
        }
        tracks.retain(|t| !t.turns.is_empty());
        tracks.sort_by(|a, b| a.first().total_cmp(&b.first()));
        store(ctx, &tracks, &self.embedding_model_name()).await?;
        tracing::info!(
            clip = ctx.clip_id,
            speakers = tracks.len(),
            seconds = started.elapsed().as_secs_f64(),
            "diarized"
        );
        Ok(())
    }
}

/// Replace the clip's tracks and turns, assign words, split lines at speaker changes.
async fn store(ctx: &JobCtx, tracks: &[Track], model: &str) -> anyhow::Result<()> {
    let r3 = |x: f64| (x * 1000.0).round() / 1000.0;
    let mut tx = ctx.db.pool().begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query("UPDATE transcript_words SET speaker_track_id = NULL WHERE clip_id = ?1")
        .bind(ctx.clip_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE transcript_lines SET speaker_track_id = NULL WHERE clip_id = ?1")
        .bind(ctx.clip_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM speaker_turns WHERE clip_id = ?1")
        .bind(ctx.clip_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM speaker_tracks WHERE clip_id = ?1")
        .bind(ctx.clip_id)
        .execute(&mut *tx)
        .await?;
    let mut ids = Vec::with_capacity(tracks.len());
    for (k, t) in tracks.iter().enumerate() {
        let confs: Vec<f64> = t.turns.iter().filter_map(|x| x.2).collect();
        let conf = (!confs.is_empty()).then(|| confs.iter().sum::<f64>() / confs.len() as f64);
        let blob: Option<Vec<u8>> = t
            .embedding
            .as_ref()
            .map(|e| e.iter().flat_map(|x| x.to_le_bytes()).collect());
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO speaker_tracks (clip_id, local_label, embedding, conf, channel, speech_s,
                embedding_model, pipeline_version, level_db)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9) RETURNING id",
        )
        .bind(ctx.clip_id)
        .bind(format!("Speaker {}", k + 1))
        .bind(blob)
        .bind(conf.map(r3))
        .bind(t.channel())
        .bind(r3(t.speech_s()))
        .bind(model)
        .bind(&ctx.pipeline_version)
        .bind(t.level_db)
        .fetch_one(&mut *tx)
        .await?;
        for &(a, b, c) in &t.turns {
            sqlx::query(
                "INSERT INTO speaker_turns (clip_id, speaker_track_id, t0, t1, conf) VALUES (?1, ?2, ?3, ?4, ?5)",
            )
            .bind(ctx.clip_id)
            .bind(id)
            .bind(r3(a))
            .bind(r3(b))
            .bind(c.map(r3))
            .execute(&mut *tx)
            .await?;
        }
        ids.push(id);
    }

    // Words → tracks.
    let words = sqlx::query(
        "SELECT id, t0, t1, word, conf, channel FROM transcript_words WHERE clip_id = ?1 ORDER BY t0, id",
    )
    .bind(ctx.clip_id)
    .fetch_all(&mut *tx)
    .await?;
    struct W {
        t0: f64,
        t1: f64,
        word: String,
        conf: Option<f64>,
        channel: Option<i64>,
        track: Option<usize>,
    }
    let mut ws: Vec<W> = Vec::with_capacity(words.len());
    for r in &words {
        let (t0, t1, channel): (f64, f64, Option<i64>) =
            (r.get("t0"), r.get("t1"), r.get("channel"));
        let track = track_for(tracks, channel, t0, t1);
        if let Some(k) = track {
            sqlx::query("UPDATE transcript_words SET speaker_track_id = ?1 WHERE id = ?2")
                .bind(ids[k])
                .bind(r.get::<i64, _>("id"))
                .execute(&mut *tx)
                .await?;
        }
        ws.push(W {
            t0,
            t1,
            word: r.get("word"),
            conf: r.get("conf"),
            channel,
            track,
        });
    }

    // Lines: speaker of their words; split at speaker changes.
    let lines = sqlx::query(
        "SELECT id, t0, t1, text, channel, conf, low_conf, lang, pipeline_version
         FROM transcript_lines WHERE clip_id = ?1 ORDER BY t0, id",
    )
    .bind(ctx.clip_id)
    .fetch_all(&mut *tx)
    .await?;
    for l in &lines {
        let (id, t0, t1, channel): (i64, f64, f64, Option<i64>) =
            (l.get("id"), l.get("t0"), l.get("t1"), l.get("channel"));
        let mine: Vec<&W> = ws
            .iter()
            .filter(|w| w.channel == channel && w.t0 >= t0 - 0.001 && w.t0 < t1 + 0.001)
            .collect();
        let groups = split_by_speaker(&mine.iter().map(|w| w.track).collect::<Vec<_>>());
        if groups.len() <= 1 {
            let sp = groups.first().and_then(|g| g.0);
            if let Some(k) = sp {
                sqlx::query("UPDATE transcript_lines SET speaker_track_id = ?1 WHERE id = ?2")
                    .bind(ids[k])
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
            }
            continue;
        }
        sqlx::query("DELETE FROM transcript_lines WHERE id = ?1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        for (sp, range) in groups {
            let part = &mine[range];
            let text = part
                .iter()
                .map(|w| w.word.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            let cs: Vec<f64> = part.iter().filter_map(|w| w.conf).collect();
            let conf = (!cs.is_empty()).then(|| cs.iter().sum::<f64>() / cs.len() as f64);
            let low: i64 = l.get("low_conf");
            sqlx::query(
                "INSERT INTO transcript_lines (clip_id, t0, t1, text, speaker_track_id, channel, conf,
                    low_conf, lang, pipeline_version)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            )
            .bind(ctx.clip_id)
            .bind(part.first().map(|w| w.t0).unwrap_or(t0))
            .bind(part.last().map(|w| w.t1).unwrap_or(t1))
            .bind(text)
            .bind(sp.map(|k| ids[k]))
            .bind(channel)
            .bind(conf.map(r3))
            .bind(if conf.is_some_and(|c| c < crate::transcribe::LOW_CONF) { 1 } else { low })
            .bind(l.get::<Option<String>, _>("lang"))
            .bind(l.get::<String, _>("pipeline_version"))
            .execute(&mut *tx)
            .await?;
        }
    }
    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn turn(s: f64, e: f64, k: i32) -> Turn {
        Turn {
            start: s,
            end: e,
            speaker: k,
            conf: Some(0.5),
        }
    }

    #[test]
    fn small_clusters_fold_into_the_biggest() {
        let t = vec![turn(0.0, 5.0, 0), turn(5.0, 5.5, 1), turn(6.0, 12.0, 2)];
        let v = fold_small(clusters(&t, None), 1.0, 0.0);
        assert_eq!(v.len(), 2);
        assert!((v[0].speech_s() - 6.5).abs() < 1e-9);
        // On a mic channel a second speaker needs ≥ 3 s and ≥ 20 %.
        let t = vec![turn(0.0, 20.0, 0), turn(20.0, 22.5, 1)];
        assert_eq!(fold_small(clusters(&t, Some(0)), 3.0, 0.2).len(), 1);
        let t = vec![turn(0.0, 10.0, 0), turn(10.0, 16.0, 1)];
        assert_eq!(fold_small(clusters(&t, Some(0)), 3.0, 0.2).len(), 2);
    }

    #[test]
    fn similar_tracks_merge_across_channels() {
        let tr = |ch, s: f64, e: Vec<f32>| Track {
            channels: vec![Some(ch)],
            turns: vec![(s, s + 2.0, None)],
            embedding: Some(normalize(e)),
            level_db: None,
        };
        let v = merge_similar(
            vec![
                tr(0, 0.0, vec![1.0, 0.1, 0.0]),
                tr(1, 3.0, vec![0.95, 0.2, 0.0]),
                tr(1, 6.0, vec![0.0, 0.0, 1.0]),
            ],
            0.7,
        );
        assert_eq!(v.len(), 2);
        assert_eq!(v[0].channels, vec![Some(0), Some(1)]);
        assert_eq!(v[0].channel(), None);
        assert_eq!(v[1].channel(), Some(1));
    }

    #[test]
    fn words_go_to_the_overlapping_or_nearest_track_on_their_channel() {
        let tracks = vec![
            Track {
                channels: vec![Some(0)],
                turns: vec![(0.0, 2.0, None)],
                embedding: None,
                level_db: None,
            },
            Track {
                channels: vec![Some(1)],
                turns: vec![(1.5, 4.0, None)],
                embedding: None,
                level_db: None,
            },
        ];
        assert_eq!(track_for(&tracks, Some(0), 1.6, 1.9), Some(0));
        assert_eq!(track_for(&tracks, Some(1), 1.6, 1.9), Some(1));
        assert_eq!(
            track_for(&tracks, Some(0), 2.5, 2.7),
            Some(0),
            "nearest within 1 s"
        );
        assert_eq!(
            track_for(&tracks, Some(0), 5.0, 5.2),
            Some(0),
            "the channel's only track"
        );
        assert_eq!(
            track_for(&tracks, None, 1.0, 1.2),
            None,
            "mono words need mono tracks"
        );
    }

    #[test]
    fn lines_split_at_speaker_changes_but_not_for_one_word() {
        let s = |v: &[Option<usize>]| {
            split_by_speaker(v)
                .into_iter()
                .map(|(k, r)| (k, r.start, r.end))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            s(&[Some(0), Some(0), Some(1), Some(1)]),
            vec![(Some(0), 0, 2), (Some(1), 2, 4)]
        );
        assert_eq!(
            s(&[Some(0), Some(0), Some(1), Some(0)]),
            vec![(Some(0), 0, 4)]
        );
        assert_eq!(
            s(&[Some(1), Some(0), Some(0), Some(0)]),
            vec![(Some(0), 0, 4)]
        );
        assert_eq!(s(&[None, Some(0), None, Some(0)]), vec![(Some(0), 0, 4)]);
        assert_eq!(s(&[]), vec![]);
    }
}
