//! P4-T4 cross-clip voice linking, end to end on synthetic voices.
//!
//! - `voice_model_matrix` (`DAILIES_VOICE_MATRIX=1`, `--nocapture`): embeds every
//!   utterance of `tests/fixtures/voices` (scripts/make-tts-voices.ps1) with both
//!   diarization embedding models, clean and as heard from further away on the built-in
//!   mic, and prints same-voice vs different-voice cosine statistics (the evidence for the
//!   model pick and thresholds, docs/findings/models.md).
//! - `synthetic_voices_across_clips`: those voices laid out on 11 fake clips (built-in mic
//!   with the operator near and others further away, one DJI Mic, two DJI Mics with
//!   bleed) over two cards a year apart, through transcribe → diarize → voices: cluster
//!   purity, the operator suggestion and enrolment, naming two clusters, the second card
//!   matched incrementally (no false names on the unnamed voice and the stranger), undo.
//! - `real_fixture_card_voices` (`DAILIES_FIXTURES`): the real card through the real
//!   stages; prints the tracks, cross-clip cosines and clusters.
//!
//! Each skips when the models or runtimes are absent; `voice_links.rs` covers the logic
//! without models. `DAILIES_VOICE_EMBEDDING=sherpa/wespeaker_….onnx` runs them with the
//! other embedding model.

#![allow(clippy::type_complexity)] // wide test rows

use std::path::{Path, PathBuf};

use dailies_ai::sherpa::{Sherpa, cosine};
use dailies_core::Config;
use dailies_core::sidecar;

fn fixtures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn models_dir() -> Option<PathBuf> {
    let d = directories::UserDirs::new()?
        .home_dir()
        .join("DailiesLibrary/models");
    d.is_dir().then_some(d)
}

#[derive(Debug, Clone, serde::Deserialize)]
struct Utt {
    voice: String,
    n: usize,
    file: String,
    duration: f64,
}

fn index() -> Vec<Utt> {
    let s = std::fs::read_to_string(fixtures().join("voices/voices.json")).unwrap();
    serde_json::from_str(s.trim_start_matches('\u{feff}')).unwrap()
}

async fn read_flac(cfg: &Config, p: &Path) -> Vec<f32> {
    let tools = dailies_media::ffmpeg::Tools::locate(cfg).unwrap();
    dailies_media::audio::decode_all(&tools, p, 1)
        .await
        .unwrap()
}

/// Deterministic noise in [-0.5, 0.5).
fn noise(i: usize) -> f32 {
    ((i as u32).wrapping_mul(2654435761) >> 16) as f32 / 65536.0 - 0.5
}

/// How a voice a few metres from the camera sounds on its built-in mic: quieter, room
/// reflections, duller, over a noise floor.
fn far(x: &[f32]) -> Vec<f32> {
    let mut y = vec![0.0f32; x.len()];
    for (i, v) in y.iter_mut().enumerate() {
        let at = |d: usize| if i >= d { x[i - d] } else { 0.0 };
        *v = 0.25 * (x[i] + 0.5 * at(480) + 0.3 * at(1120) + 0.15 * at(1900));
    }
    let mut lp = 0.0;
    for (i, v) in y.iter_mut().enumerate() {
        lp = 0.55 * lp + 0.45 * *v;
        *v = lp + 0.004 * noise(i);
    }
    y
}

#[tokio::test(flavor = "multi_thread")]
async fn voice_model_matrix() {
    if std::env::var_os("DAILIES_VOICE_MATRIX").is_none() {
        eprintln!("DAILIES_VOICE_MATRIX not set; skipping");
        return;
    }
    let Some(models) = models_dir() else { return };
    let mut cfg = Config::default();
    cfg.models.dir = Some(models);
    let Ok(lib) = sidecar::locate_sherpa_onnx(&cfg) else {
        return;
    };
    let sherpa = Sherpa::load(&lib).unwrap();
    let utts = index();
    let mut audio = Vec::new();
    for u in &utts {
        audio.push(read_flac(&cfg, &fixtures().join("voices").join(&u.file)).await);
    }
    for model in [
        "sherpa/3dspeaker_speech_eres2net_base_sv_zh-cn_3dspeaker_16k.onnx",
        "sherpa/wespeaker_en_voxceleb_resnet34_LM.onnx",
    ] {
        let mp = cfg.model_path(Path::new(model));
        // (voice, n, far?, embedding)
        let mut e: Vec<(String, usize, bool, Vec<f32>)> = Vec::new();
        for (u, a) in utts.iter().zip(&audio) {
            for f in [false, true] {
                let s = if f { far(a) } else { a.clone() };
                let s = dailies_ai::diarize::normalize_level(&s);
                if let Some(v) = sherpa.embed(&mp, &s).unwrap() {
                    e.push((u.voice.clone(), u.n, f, v));
                }
            }
        }
        // Pairs of different utterances.
        let mut stats: std::collections::BTreeMap<String, Vec<f32>> = Default::default();
        for i in 0..e.len() {
            for j in (i + 1)..e.len() {
                if e[i].0 == e[j].0 && e[i].1 == e[j].1 {
                    continue;
                }
                let c = cosine(&e[i].3, &e[j].3);
                let same = e[i].0 == e[j].0;
                let cond = match (e[i].2, e[j].2) {
                    (false, false) => "clean-clean",
                    (true, true) => "far-far",
                    _ => "clean-far",
                };
                let key = if same {
                    format!("same {cond}")
                } else {
                    format!(
                        "diff {cond} {}|{}",
                        e[i].0.clone().min(e[j].0.clone()),
                        e[i].0.clone().max(e[j].0.clone())
                    )
                };
                stats.entry(key).or_default().push(c);
                stats
                    .entry(format!(
                        "{} {cond} (all)",
                        if same { "SAME" } else { "DIFF" }
                    ))
                    .or_default()
                    .push(c);
            }
        }
        eprintln!("\n=== {model}");
        for (k, v) in &stats {
            let mut v = v.clone();
            v.sort_by(f32::total_cmp);
            let mean = v.iter().sum::<f32>() / v.len() as f32;
            eprintln!(
                "{k:<40} n {:>4} min {:.3} p10 {:.3} mean {:.3} p90 {:.3} max {:.3}",
                v.len(),
                v[0],
                v[v.len() / 10],
                mean,
                v[v.len() * 9 / 10],
                v[v.len() - 1]
            );
        }
    }
    let _ = utts.iter().map(|u| u.duration).sum::<f64>();
}

// ---------------------------------------------------------------------------------------
// End to end: synthetic voices laid out on fake clips, through transcribe → diarize →
// voices, then naming, a second card and undo.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use dailies_ai::voices::{Actor, EnrolSource, PersonTarget, SharedVoices, Voices};
use dailies_ai::{DiarizeStage, TranscribeStage, VoicesStage};
use dailies_core::{Db, Library};
use dailies_jobs::{JobCtx, Registry, ResourceClass, Scheduler, SchedulerConfig, Stage};

fn ai_config(root: &Path) -> Option<Config> {
    let mut cfg = Config {
        library_root: root.to_owned(),
        ..Default::default()
    };
    // Measuring the other embedding model: DAILIES_VOICE_EMBEDDING=sherpa/wespeaker_….onnx
    if let Some(m) = std::env::var_os("DAILIES_VOICE_EMBEDDING") {
        cfg.audio.embedding_model = m.into();
    }
    let m = models_dir()?;
    let a = &cfg.audio;
    if ![
        &a.whisper_model,
        &a.vad_model,
        &a.segmentation_model,
        &a.embedding_model,
    ]
    .iter()
    .all(|p| m.join(p).is_file())
    {
        return None;
    }
    cfg.models.dir = Some(m);
    sidecar::locate(sidecar::Sidecar::WhisperServer, &cfg).ok()?;
    sidecar::locate_sherpa_onnx(&cfg).ok()?;
    sidecar::locate(sidecar::Sidecar::Ffmpeg, &cfg).ok()?;
    Some(cfg)
}

struct PlantedAudio;
#[async_trait]
impl Stage for PlantedAudio {
    fn name(&self) -> &'static str {
        "audio"
    }
    fn version(&self) -> String {
        "planted".into()
    }
    fn resource_class(&self) -> ResourceClass {
        ResourceClass::Cpu
    }
    async fn run(&self, _ctx: &JobCtx) -> anyhow::Result<()> {
        Ok(())
    }
}

async fn run_stages(db: &Db, lib: &Library, cfg: &Config, voices: &SharedVoices) {
    let tr = Arc::new(TranscribeStage::new(cfg));
    let di = Arc::new(DiarizeStage::new(cfg));
    let vo = Arc::new(VoicesStage::new(cfg, voices.clone(), di.available()));
    let stages: Vec<Arc<dyn Stage>> = vec![Arc::new(PlantedAudio), tr.clone(), di, vo];
    let sched = Scheduler::start(
        db.clone(),
        lib.clone(),
        Registry::new(stages).unwrap(),
        SchedulerConfig {
            poll: Duration::from_millis(100),
            ..Default::default()
        },
        dailies_jobs::power::system(),
    )
    .await
    .unwrap();
    sched.wait_idle(Duration::from_secs(1800)).await.unwrap();
    sched.shutdown().await;
    if let Some(w) = tr.whisper() {
        w.stop().await;
    }
    let failed: Vec<(i64, String, Option<String>)> =
        sqlx::query_as("SELECT clip_id, kind, last_error FROM jobs WHERE state = 'failed'")
            .fetch_all(db.pool())
            .await
            .unwrap();
    assert!(failed.is_empty(), "stage jobs failed: {failed:?}");
}

/// How a voice is picked up in a clip.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Mic {
    /// The operator, right behind the built-in mic.
    Near,
    /// Someone a few metres away, on the built-in mic.
    Far,
    /// A DJI Mic on this channel (two-mic clip), or the only mic (one-mic clip).
    Lav(usize),
}

struct ClipSpec {
    name: &'static str,
    setup: &'static str,
    day: i64,
    segs: Vec<(&'static str, usize, Mic)>,
}

/// (voice, t0, t1) on the clip's timeline.
type Truth = Vec<(String, f64, f64)>;

async fn build_clip(
    cfg: &Config,
    lib: &Library,
    db: &Db,
    spec: &ClipSpec,
    utt: &BTreeMap<(String, usize), Vec<f32>>,
) -> (i64, Truth) {
    const SR: f64 = 16_000.0;
    let mut t = 1.0;
    let mut placed: Vec<(usize, &Vec<f32>, Mic, String)> = Vec::new();
    let mut truth = Vec::new();
    for (v, n, mic) in &spec.segs {
        let a = &utt[&(v.to_string(), *n)];
        let start = (t * SR) as usize;
        let dur = a.len() as f64 / SR;
        truth.push((v.to_string(), t, t + dur));
        placed.push((start, a, *mic, v.to_string()));
        t += dur + 0.7;
    }
    let len = ((t + 0.5) * SR) as usize;
    let two = spec.setup == "two_mics";
    let mut ch = [vec![0.0f32; len], vec![0.0f32; len]];
    for (start, a, mic, _) in &placed {
        let sig: Vec<f32> = match mic {
            Mic::Near => a.iter().map(|x| 0.8 * x).collect(),
            Mic::Far => far(a),
            Mic::Lav(_) => a.iter().map(|x| 0.7 * x).collect(),
        };
        let (own, other) = match mic {
            Mic::Lav(1) => (1, 0),
            _ => (0, 1),
        };
        for (i, x) in sig.iter().enumerate() {
            if start + i < len {
                ch[own][start + i] += x;
                if two && start + i + 64 < len {
                    // The other mic hears it faintly (−26 dB), 4 ms late.
                    ch[other][start + i + 64] += 0.05 * x;
                }
            }
        }
    }
    for c in &mut ch {
        for (i, x) in c.iter_mut().enumerate() {
            *x += 0.001 * noise(i + 7);
        }
    }
    let channels = if two { 2 } else { 1 };
    let pcm: Vec<f32> = if two {
        (0..len).flat_map(|i| [ch[0][i], ch[1][i]]).collect()
    } else {
        ch[0].clone()
    };
    let start_utc = 1_763_000_000_000i64 + spec.day * 86_400_000;
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO clips (original_name, start_utc, audio_setup, duration_s, ingested_at)
         VALUES (?1, ?2, ?3, ?4, 0) RETURNING id",
    )
    .bind(spec.name)
    .bind(start_utc)
    .bind(spec.setup)
    .bind(len as f64 / SR)
    .fetch_one(db.pool())
    .await
    .unwrap();
    let raw = lib.tmp_dir().join(format!("{id}.f32"));
    std::fs::write(
        &raw,
        pcm.iter()
            .flat_map(|x| x.to_le_bytes())
            .collect::<Vec<u8>>(),
    )
    .unwrap();
    let tools = dailies_media::ffmpeg::Tools::locate(cfg).unwrap();
    let st = std::process::Command::new(&tools.ffmpeg)
        .args(["-v", "error", "-y", "-f", "f32le", "-ar", "16000", "-ac"])
        .arg(channels.to_string())
        .arg("-i")
        .arg(&raw)
        .args(["-sample_fmt", "s16", "-c:a", "flac"])
        .arg(lib.audio_path(id))
        .status()
        .unwrap();
    assert!(st.success());
    std::fs::remove_file(raw).unwrap();
    sqlx::query(
        "INSERT INTO audio_tracks (clip_id, source, setup, channels, kept, sample_rate, duration_s, time_scale, pipeline_version)
         VALUES (?1, 'mp4', ?2, ?3, ?4, 16000, ?5, 1, 'planted')",
    )
    .bind(id)
    .bind(spec.setup)
    .bind(channels as i64)
    .bind(if two { "both" } else { "mix" })
    .bind(len as f64 / SR)
    .execute(db.pool())
    .await
    .unwrap();
    (id, truth)
}

#[derive(Debug, Clone)]
struct TrackOut {
    id: i64,
    clip: i64,
    label: String,
    channel: Option<i64>,
    speech: f64,
    level: Option<f64>,
    cluster: Option<i64>,
    sim: Option<f64>,
    person: Option<i64>,
    conf: Option<f64>,
    /// True voice (most overlap) and the share of the track's turns it covers.
    voice: String,
    purity: f64,
}

async fn tracks_with_truth(db: &Db, truth: &BTreeMap<i64, Truth>) -> Vec<TrackOut> {
    let rows: Vec<(i64, i64, String, Option<i64>, Option<f64>, Option<f64>, Option<i64>, Option<f64>, Option<i64>, Option<f64>)> =
        sqlx::query_as(
            "SELECT id, clip_id, local_label, channel, speech_s, level_db, voice_cluster_id, cluster_sim, person_id, person_conf
             FROM speaker_tracks ORDER BY clip_id, id",
        )
        .fetch_all(db.pool())
        .await
        .unwrap();
    let mut out = Vec::new();
    for r in rows {
        let turns: Vec<(f64, f64)> =
            sqlx::query_as("SELECT t0, t1 FROM speaker_turns WHERE speaker_track_id = ?1")
                .bind(r.0)
                .fetch_all(db.pool())
                .await
                .unwrap();
        let mut by: BTreeMap<String, f64> = BTreeMap::new();
        let mut total = 0.0;
        for (a, b) in &turns {
            total += b - a;
            for (v, t0, t1) in truth.get(&r.1).map(|t| t.as_slice()).unwrap_or(&[]) {
                let ov = (b.min(*t1) - a.max(*t0)).max(0.0);
                *by.entry(v.clone()).or_default() += ov;
            }
        }
        let (voice, ov) = by
            .into_iter()
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .unwrap_or(("?".into(), 0.0));
        out.push(TrackOut {
            id: r.0,
            clip: r.1,
            label: r.2,
            channel: r.3,
            speech: r.4.unwrap_or(0.0),
            level: r.5,
            cluster: r.6,
            sim: r.7,
            person: r.8,
            conf: r.9,
            voice,
            purity: if total > 0.0 { ov / total } else { 0.0 },
        });
    }
    out
}

fn print_tracks(
    title: &str,
    ts: &[TrackOut],
    names: &BTreeMap<i64, String>,
    clip_names: &BTreeMap<i64, &str>,
) {
    eprintln!("\n== {title}");
    for t in ts {
        eprintln!(
            "  {:<10} {:<10} ch{:<4} {:>5.1}s {:>6} dB  true {:<6} ({:>3.0}%)  cluster {:<4} sim {:<5}  person {:<6} conf {}",
            clip_names.get(&t.clip).copied().unwrap_or("?"),
            t.label,
            t.channel.map(|c| c.to_string()).unwrap_or("-".into()),
            t.speech,
            t.level.map(|l| format!("{l:.1}")).unwrap_or("-".into()),
            t.voice,
            t.purity * 100.0,
            t.cluster.map(|c| c.to_string()).unwrap_or("-".into()),
            t.sim.map(|s| format!("{s:.2}")).unwrap_or("-".into()),
            t.person
                .and_then(|p| names.get(&p).cloned())
                .unwrap_or("-".into()),
            t.conf.map(|c| format!("{c:.2}")).unwrap_or("-".into()),
        );
    }
}

/// Per cluster: speech by true voice. Returns (cluster purity by speech, voices split
/// over several clusters, clusters).
fn cluster_stats(ts: &[TrackOut]) -> (f64, Vec<String>, BTreeMap<i64, BTreeMap<String, f64>>) {
    let mut by: BTreeMap<i64, BTreeMap<String, f64>> = BTreeMap::new();
    for t in ts {
        if let Some(c) = t.cluster {
            *by.entry(c).or_default().entry(t.voice.clone()).or_default() += t.speech;
        }
    }
    let (mut major, mut total) = (0.0, 0.0);
    for m in by.values() {
        major += m.values().cloned().fold(0.0, f64::max);
        total += m.values().sum::<f64>();
    }
    let mut homes: BTreeMap<String, BTreeSet<i64>> = BTreeMap::new();
    for (c, m) in &by {
        let top = m
            .iter()
            .max_by(|a, b| a.1.total_cmp(b.1))
            .unwrap()
            .0
            .clone();
        homes.entry(top).or_default().insert(*c);
    }
    let split = homes
        .into_iter()
        .filter(|(_, cs)| cs.len() > 1)
        .map(|(v, _)| v)
        .collect();
    (if total > 0.0 { major / total } else { 0.0 }, split, by)
}

fn main_cluster(ts: &[TrackOut], voice: &str) -> i64 {
    let mut by: BTreeMap<i64, f64> = BTreeMap::new();
    for t in ts.iter().filter(|t| t.voice == voice) {
        if let Some(c) = t.cluster {
            *by.entry(c).or_default() += t.speech;
        }
    }
    by.into_iter().max_by(|a, b| a.1.total_cmp(&b.1)).unwrap().0
}

#[tokio::test(flavor = "multi_thread")]
async fn synthetic_voices_across_clips() {
    let dir = tempfile::tempdir().unwrap();
    let Some(cfg) = ai_config(&dir.path().join("lib")) else {
        eprintln!("whisper-server / sherpa-onnx / models not found; skipping");
        return;
    };
    let lib = Library::new(dir.path().join("lib"));
    lib.create_tree().unwrap();
    let db = Db::open(&lib).await.unwrap();
    let mut utt = BTreeMap::new();
    for u in index() {
        let a = read_flac(&cfg, &fixtures().join("voices").join(&u.file)).await;
        utt.insert((u.voice.clone(), u.n), a);
    }
    use Mic::*;
    // Card 1 (days 0–2): david is the operator (near the built-in mic in most clips).
    let card1 = vec![
        ClipSpec {
            name: "c01",
            setup: "builtin",
            day: 0,
            segs: vec![
                ("david", 0, Near),
                ("zira", 0, Far),
                ("david", 1, Near),
                ("zira", 1, Far),
            ],
        },
        ClipSpec {
            name: "c02",
            setup: "builtin",
            day: 0,
            segs: vec![("kid", 0, Far), ("david", 2, Near), ("kid", 1, Far)],
        },
        ClipSpec {
            name: "c03",
            setup: "two_mics",
            day: 1,
            segs: vec![
                ("zira", 2, Lav(0)),
                ("mark", 0, Lav(1)),
                ("zira", 3, Lav(0)),
                ("mark", 1, Lav(1)),
            ],
        },
        ClipSpec {
            name: "c04",
            setup: "one_mic",
            day: 1,
            segs: vec![("mark", 2, Lav(0)), ("mark", 3, Lav(0))],
        },
        ClipSpec {
            name: "c05",
            setup: "builtin",
            day: 1,
            segs: vec![("david", 3, Near), ("david", 4, Near)],
        },
        ClipSpec {
            name: "c06",
            setup: "builtin",
            day: 2,
            segs: vec![("zira", 4, Far), ("kid", 2, Far), ("zira", 5, Far)],
        },
        ClipSpec {
            name: "c07",
            setup: "builtin",
            day: 2,
            segs: vec![("deep", 0, Far), ("david", 5, Near), ("deep", 1, Far)],
        },
        ClipSpec {
            name: "c08",
            setup: "builtin",
            day: 2,
            segs: vec![("mark", 4, Far), ("kid", 3, Far), ("mark", 5, Far)],
        },
    ];
    // Card 2, a year later.
    let card2 = vec![
        ClipSpec {
            name: "d01",
            setup: "builtin",
            day: 370,
            segs: vec![("david", 6, Near), ("zira", 6, Far)],
        },
        ClipSpec {
            name: "d02",
            setup: "builtin",
            day: 370,
            segs: vec![("kid", 4, Far), ("mark", 6, Far), ("kid", 5, Far)],
        },
        ClipSpec {
            name: "d03",
            setup: "two_mics",
            day: 371,
            segs: vec![("kid", 6, Lav(0)), ("deep", 2, Lav(1)), ("deep", 3, Lav(1))],
        },
    ];
    let mut truth: BTreeMap<i64, Truth> = BTreeMap::new();
    let mut clip_names: BTreeMap<i64, &str> = BTreeMap::new();
    for s in &card1 {
        let (id, t) = build_clip(&cfg, &lib, &db, s, &utt).await;
        truth.insert(id, t);
        clip_names.insert(id, s.name);
    }
    let voices = Voices::new(&cfg.voices);
    let t = Instant::now();
    run_stages(&db, &lib, &cfg, &voices).await;
    eprintln!("card 1: stages {:.1} s", t.elapsed().as_secs_f64());
    let ts = tracks_with_truth(&db, &truth).await;
    let none = BTreeMap::new();
    print_tracks("card 1 after clustering", &ts, &none, &clip_names);
    let (purity, split, by) = cluster_stats(&ts);
    eprintln!(
        "clusters {}: {by:?}\npurity {:.1}%, split voices {split:?}",
        by.len(),
        purity * 100.0
    );
    for c in voices.clusters(&db, 1).await.unwrap() {
        eprintln!(
            "  cluster {} tracks {} clips {} speech {:.1} close-mic {:.2} operator {:?}",
            c.cluster_id, c.tracks, c.clips, c.speech_s, c.close_mic_share, c.operator
        );
    }
    // Diarization within the clips should be right before linking is judged.
    let bad: Vec<&TrackOut> = ts.iter().filter(|t| t.purity < 0.8).collect();
    assert!(bad.len() <= 1, "impure tracks {bad:?}");
    assert!(purity >= 0.9, "cluster purity {purity}");
    assert!(split.is_empty(), "voices split over clusters: {split:?}");
    for v in ["david", "zira", "mark", "kid", "deep"] {
        assert!(
            ts.iter().any(|t| t.voice == v && t.cluster.is_some()),
            "{v} clustered"
        );
    }

    // The operator: suggested, then enrolled by the user.
    let sug = voices.suggest_operator(&db).await.unwrap();
    eprintln!("operator suggestion {sug:?}");
    let david = main_cluster(&ts, "david");
    assert_eq!(sug.map(|s| s.cluster_id), Some(david));
    let me = voices
        .enrol_operator(
            &db,
            EnrolSource::Cluster(david),
            PersonTarget::New { name: "Me".into() },
            Actor::Ui,
        )
        .await
        .unwrap()
        .person_id
        .unwrap();
    let priya = voices
        .name_cluster(
            &db,
            main_cluster(&ts, "zira"),
            PersonTarget::New {
                name: "Priya".into(),
            },
            Actor::Ui,
        )
        .await
        .unwrap();
    let kid = voices
        .name_cluster(
            &db,
            main_cluster(&ts, "kid"),
            PersonTarget::New { name: "Kid".into() },
            Actor::Ui,
        )
        .await
        .unwrap()
        .person_id
        .unwrap();
    let sarah_id = priya.person_id.unwrap();
    let names: BTreeMap<i64, String> = [
        (me, "Me".to_string()),
        (sarah_id, "Priya".into()),
        (kid, "Kid".into()),
    ]
    .into_iter()
    .collect();
    let who: BTreeMap<&str, i64> = [("david", me), ("zira", sarah_id), ("kid", kid)]
        .into_iter()
        .collect();

    // Card 2 arrives: incremental, the names follow, strangers stay unknown.
    for s in &card2 {
        let (id, t) = build_clip(&cfg, &lib, &db, s, &utt).await;
        truth.insert(id, t);
        clip_names.insert(id, s.name);
    }
    let clusters_before: BTreeSet<i64> = voices
        .clusters(&db, 1)
        .await
        .unwrap()
        .iter()
        .map(|c| c.cluster_id)
        .collect();
    run_stages(&db, &lib, &cfg, &voices).await;
    let ts = tracks_with_truth(&db, &truth).await;
    print_tracks("after naming and card 2", &ts, &names, &clip_names);
    let (purity2, split2, by2) = cluster_stats(&ts);
    eprintln!(
        "clusters {}: {by2:?}\npurity {:.1}%, split {split2:?}",
        by2.len(),
        purity2 * 100.0
    );
    let (mut right, mut wrong, mut missed, mut n_named) = (0, 0, 0, 0);
    for t in ts.iter().filter(|t| t.purity >= 0.8) {
        let expect = who.get(t.voice.as_str()).copied();
        match (expect, t.person) {
            (Some(e), Some(p)) if e == p => right += 1,
            (_, Some(_)) => wrong += 1,
            (Some(_), None) => missed += 1,
            (None, None) => {}
        }
        if expect.is_some() {
            n_named += 1;
        }
    }
    eprintln!("named voices: {right}/{n_named} tracks right, {missed} missed, {wrong} wrong names");
    assert_eq!(
        wrong, 0,
        "no false names (mark and the stranger stay unknown)"
    );
    assert!(right as f64 >= 0.9 * n_named as f64, "{right}/{n_named}");
    // Named clusters kept their ids.
    for c in [david, main_cluster(&ts, "zira")] {
        assert!(clusters_before.contains(&c), "cluster {c} kept");
    }
    // Candidates explain themselves.
    let some = ts.iter().find(|t| t.voice == "mark").unwrap();
    let cands = voices.candidates(&db, some.id).await.unwrap();
    eprintln!("candidates for a mark track: {cands:?}");
    assert!(cands.iter().all(|c| !c.assigned));

    // Undo Priya: her tracks lose the name.
    voices.undo(&db, priya.audit_id, Actor::Ui).await.unwrap();
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM speaker_tracks WHERE person_id = ?1")
        .bind(sarah_id)
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(left, 0);
}

// ---------------------------------------------------------------------------------------
// The real fixture card (`DAILIES_FIXTURES`): ingest, the real audio stages and `voices`;
// prints every track, the cosines between tracks of different clips and the clusters.

async fn ingest_card(lib: &Library, db: &Db, card: &Path) -> bool {
    use dailies_core::sidecar::exiftool::ExifTool;
    let cfg = Config::default();
    let (Ok(et), Ok(fp), Ok(fm)) = (
        sidecar::locate(sidecar::Sidecar::ExifTool, &cfg),
        sidecar::locate(sidecar::Sidecar::Ffprobe, &cfg),
        sidecar::locate(sidecar::Sidecar::Ffmpeg, &cfg),
    ) else {
        return false;
    };
    let tools = dailies_ingest::Tools {
        exiftool: Arc::new(ExifTool::new(et)),
        ffprobe: fp,
        ffmpeg: Some(fm),
    };
    let (tx, _rx) = tokio::sync::broadcast::channel(4096);
    let ing = dailies_ingest::Ingestor {
        db: db.clone(),
        library: lib.clone(),
        tools,
        settings: dailies_ingest::IngestSettings {
            zone: dailies_ingest::timing::Zone::parse("America/Los_Angeles").unwrap(),
            ..Default::default()
        },
        faults: Arc::new(dailies_ingest::copy::Faults::default()),
        events: tx,
    };
    let v = dailies_ingest::VolumeInfo {
        root: card.to_owned(),
        label: Some("Pocket4P".into()),
        serial: Some("31E1D9D7".into()),
        filesystem: Some("exFAT".into()),
    };
    let s = ing
        .ingest(&v, &dailies_ingest::source::DjiPocket4Pro, &|_| {})
        .await
        .unwrap();
    assert_eq!(s.state, "done", "{s:?}");
    true
}

#[tokio::test(flavor = "multi_thread")]
async fn real_fixture_card_voices() {
    let Some(root) = std::env::var_os("DAILIES_FIXTURES") else {
        eprintln!("DAILIES_FIXTURES not set; skipping");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let Some(cfg) = ai_config(&dir.path().join("lib")) else {
        eprintln!("whisper-server / sherpa-onnx / models not found; skipping");
        return;
    };
    let lib = Library::new(dir.path().join("lib"));
    lib.create_tree().unwrap();
    let db = Db::open(&lib).await.unwrap();
    let card = PathBuf::from(root).join("pocket4p-2026-11-24");
    assert!(ingest_card(&lib, &db, &card).await);
    let voices = Voices::new(&cfg.voices);
    let tr = Arc::new(TranscribeStage::new(&cfg));
    let di = Arc::new(DiarizeStage::new(&cfg));
    let vo = Arc::new(VoicesStage::new(&cfg, voices.clone(), di.available()));
    let stages: Vec<Arc<dyn Stage>> = vec![
        Arc::new(dailies_media::AudioStage::new(&cfg)),
        tr.clone(),
        di,
        vo,
    ];
    let t = Instant::now();
    let sched = Scheduler::start(
        db.clone(),
        lib.clone(),
        Registry::new(stages).unwrap(),
        SchedulerConfig {
            poll: Duration::from_millis(100),
            ..Default::default()
        },
        dailies_jobs::power::system(),
    )
    .await
    .unwrap();
    sched.wait_idle(Duration::from_secs(1800)).await.unwrap();
    sched.shutdown().await;
    if let Some(w) = tr.whisper() {
        w.stop().await;
    }
    let voice_s: f64 = sqlx::query_scalar(
        "SELECT coalesce(sum((finished_at - started_at) / 1000.0), 0) FROM jobs WHERE kind = 'voices'",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    eprintln!(
        "real card: {:.1} s wall, voices jobs {voice_s:.2} s in total",
        t.elapsed().as_secs_f64()
    );
    let failed: i64 = sqlx::query_scalar("SELECT count(*) FROM jobs WHERE state = 'failed'")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(failed, 0);
    let rows: Vec<(
        i64,
        String,
        String,
        Option<i64>,
        Option<f64>,
        Option<f64>,
        Option<i64>,
        Option<f64>,
        Vec<u8>,
        String,
    )> = sqlx::query_as(
        "SELECT s.id, c.original_name, s.local_label, s.channel, s.speech_s, s.level_db,
                s.voice_cluster_id, s.cluster_sim, s.embedding, coalesce(a.setup, '?')
             FROM speaker_tracks s JOIN clips c ON c.id = s.clip_id
             LEFT JOIN audio_tracks a ON a.clip_id = s.clip_id
             WHERE s.embedding IS NOT NULL ORDER BY c.original_name, s.id",
    )
    .fetch_all(db.pool())
    .await
    .unwrap();
    eprintln!("\n== tracks ({})", rows.len());
    for r in &rows {
        eprintln!(
            "  {:<32} {:<10} {:<9} ch{:<4} {:>5.1}s {:>6} dB  cluster {:<4} sim {}",
            r.1,
            r.2,
            r.9,
            r.3.map(|c| c.to_string()).unwrap_or("-".into()),
            r.4.unwrap_or(0.0),
            r.5.map(|l| format!("{l:.1}")).unwrap_or("-".into()),
            r.6.map(|c| c.to_string()).unwrap_or("-".into()),
            r.7.map(|s| format!("{s:.2}")).unwrap_or("-".into()),
        );
    }
    let embs: Vec<Vec<f32>> = rows
        .iter()
        .map(|r| dailies_ai::voices::decode(&r.8))
        .collect();
    for i in 0..rows.len() {
        for j in (i + 1)..rows.len() {
            if rows[i].1 != rows[j].1 {
                eprintln!(
                    "  cos {} {} / {} {} = {:.3}",
                    &rows[i].1[13..27],
                    rows[i].2,
                    &rows[j].1[13..27],
                    rows[j].2,
                    cosine(&embs[i], &embs[j])
                );
            }
        }
    }
    let cl = voices.clusters(&db, 1).await.unwrap();
    for c in &cl {
        eprintln!(
            "  cluster {} tracks {} clips {} speech {:.1} close-mic {:.2} operator {:?}",
            c.cluster_id, c.tracks, c.clips, c.speech_s, c.close_mic_share, c.operator
        );
    }
    eprintln!(
        "operator suggestion: {:?}",
        voices.suggest_operator(&db).await.unwrap()
    );
    // Every track with an embedding long enough to start a cluster is in one; nothing is
    // named without a person.
    for r in &rows {
        if r.4.unwrap_or(0.0) >= cfg.voices.min_speech_s {
            assert!(r.6.is_some(), "{} {} unclustered", r.1, r.2);
        }
    }
    let named: i64 =
        sqlx::query_scalar("SELECT count(*) FROM speaker_tracks WHERE person_id IS NOT NULL")
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(named, 0);
    // Naming the 0016 voice links whatever is above the threshold, and undo reverts it.
    if let Some(c16) = rows
        .iter()
        .find(|r| r.1.contains("_0016_"))
        .and_then(|r| r.6)
    {
        let o = voices
            .name_cluster(
                &db,
                c16,
                PersonTarget::New {
                    name: "Mic tester".into(),
                },
                Actor::Ui,
            )
            .await
            .unwrap();
        let linked: Vec<(String, Option<f64>)> = sqlx::query_as(
            "SELECT c.original_name, s.person_conf FROM speaker_tracks s JOIN clips c ON c.id = s.clip_id
             WHERE s.person_id = ?1 ORDER BY 1",
        )
        .bind(o.person_id)
        .fetch_all(db.pool())
        .await
        .unwrap();
        eprintln!("named the 0016 cluster: {linked:?}");
        assert!(linked.iter().any(|l| l.0.contains("_0016_")));
        voices.undo(&db, o.audit_id, Actor::Ui).await.unwrap();
        let left: i64 =
            sqlx::query_scalar("SELECT count(*) FROM speaker_tracks WHERE person_id IS NOT NULL")
                .fetch_one(db.pool())
                .await
                .unwrap();
        assert_eq!(left, 0);
    }
    assert!(card.join("DCIM").is_dir(), "the card was only read");
}
