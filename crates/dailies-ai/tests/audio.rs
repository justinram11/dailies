//! Phase 4 end to end: the `audio`, `transcribe` and `diarize` stages through the real
//! scheduler.
//!
//! - `fake_card_audio`: the synthetic card (tones, a slow-motion clip with its AAC) → kept
//!   FLACs, setups, the slow-mo time scale, and no transcript for tones.
//! - `synthetic_conversation_*`: two Windows TTS voices (scripts/make-tts-conversation.ps1)
//!   mixed onto one mic, onto two mics with bleed, and slowed down 4×; checks the words,
//!   FTS, word timing, two speakers, each line once on two mics, and video-time mapping.
//! - `real_fixture_card_audio` (`DAILIES_FIXTURES`): the real card, printing a per-clip
//!   table (`--nocapture`) and checking the golden mic setups 0014/0016/0017/0018.
//!
//! Needs ffmpeg/ffprobe/ExifTool, the whisper-server sidecar, the sherpa-onnx library and
//! the models in `~/DailiesLibrary/models` (read only); each test skips when they're absent.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use dailies_ai::{DiarizeStage, TranscribeStage};
use dailies_core::sidecar::{self, Sidecar, exiftool::ExifTool};
use dailies_core::{Config, Db, Library};
use dailies_ingest::copy::Faults;
use dailies_ingest::source::DjiPocket4Pro;
use dailies_ingest::timing::Zone;
use dailies_ingest::{IngestSettings, Ingestor, Tools, VolumeInfo};
use dailies_jobs::{JobCtx, Registry, ResourceClass, Scheduler, SchedulerConfig, Stage};
use dailies_media::AudioStage;
use sqlx::Row;

fn fixtures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

/// The real models folder (read only), if the P4 models are there.
fn models_dir() -> Option<PathBuf> {
    let d = directories::UserDirs::new()?
        .home_dir()
        .join("DailiesLibrary/models");
    let a = dailies_core::config::AudioConfig::default();
    [
        &a.whisper_model,
        &a.vad_model,
        &a.segmentation_model,
        &a.embedding_model,
    ]
    .iter()
    .all(|m| d.join(m).is_file())
    .then_some(d)
}

/// A config for a temp library that reads the real models; `None` (skip) if the AI
/// runtimes are missing.
fn ai_config(root: &Path) -> Option<Config> {
    let mut cfg = Config {
        library_root: root.to_owned(),
        ..Default::default()
    };
    cfg.models.dir = Some(models_dir()?);
    sidecar::locate(Sidecar::WhisperServer, &cfg).ok()?;
    sidecar::locate_sherpa_onnx(&cfg).ok()?;
    sidecar::locate(Sidecar::Ffmpeg, &cfg).ok()?;
    Some(cfg)
}

fn media_tools(cfg: &Config) -> dailies_media::ffmpeg::Tools {
    dailies_media::ffmpeg::Tools::locate(cfg).unwrap()
}

/// Stands in for the `audio` stage when the test plants the kept audio itself.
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

/// Run `audio` (real or planted), `transcribe`, `diarize` until idle; stop Whisper.
async fn run_stages(db: &Db, lib: &Library, cfg: &Config, real_audio: bool) {
    let tr = Arc::new(TranscribeStage::new(cfg));
    let audio: Arc<dyn Stage> = if real_audio {
        Arc::new(AudioStage::new(cfg))
    } else {
        Arc::new(PlantedAudio)
    };
    let stages: Vec<Arc<dyn Stage>> = vec![audio, tr.clone(), Arc::new(DiarizeStage::new(cfg))];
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

async fn open(dir: &Path) -> (Library, Db) {
    let lib = Library::new(dir.join("lib"));
    lib.create_tree().unwrap();
    let db = Db::open(&lib).await.unwrap();
    (lib, db)
}

/// Decode a FLAC fixture to mono f32.
async fn read_flac(cfg: &Config, p: &Path) -> Vec<f32> {
    dailies_media::audio::decode_all(&media_tools(cfg), p, 1)
        .await
        .unwrap()
}

/// Write interleaved f32 as the kept FLAC of a new clip, as the audio stage would.
async fn plant_clip(
    cfg: &Config,
    lib: &Library,
    db: &Db,
    name: &str,
    pcm: &[f32],
    channels: u32,
    setup: &str,
    time_scale: f64,
) -> i64 {
    let secs = pcm.len() as f64 / channels as f64 / 16_000.0;
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO clips (original_name, duration_s, ingested_at) VALUES (?1, ?2, 0) RETURNING id",
    )
    .bind(name)
    .bind(secs * time_scale)
    .fetch_one(db.pool())
    .await
    .unwrap();
    let raw = lib.tmp_dir().join(format!("{id}.f32"));
    let bytes: Vec<u8> = pcm.iter().flat_map(|x| x.to_le_bytes()).collect();
    std::fs::write(&raw, bytes).unwrap();
    let st = std::process::Command::new(&media_tools(cfg).ffmpeg)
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
         VALUES (?1, 'mp4', ?2, ?3, ?4, 16000, ?5, ?6, 'planted')",
    )
    .bind(id)
    .bind(setup)
    .bind(channels as i64)
    .bind(if channels == 2 { "both" } else { "mix" })
    .bind(secs)
    .bind(time_scale)
    .execute(db.pool())
    .await
    .unwrap();
    id
}

#[derive(Debug, serde::Deserialize)]
struct ScriptLine {
    speaker: String,
    t0: f64,
    t1: f64,
    text: String,
}

fn script() -> Vec<ScriptLine> {
    let s = std::fs::read_to_string(fixtures().join("tts-script.json")).unwrap();
    serde_json::from_str(s.trim_start_matches('\u{feff}')).unwrap()
}

#[derive(Debug)]
struct LineOut {
    t0: f64,
    t1: f64,
    text: String,
    speaker: Option<String>,
    channel: Option<i64>,
}

async fn lines(db: &Db, clip: i64) -> Vec<LineOut> {
    sqlx::query(
        "SELECT l.t0, l.t1, l.text, s.local_label, l.channel FROM transcript_lines l
         LEFT JOIN speaker_tracks s ON s.id = l.speaker_track_id WHERE l.clip_id = ?1 ORDER BY l.t0",
    )
    .bind(clip)
    .fetch_all(db.pool())
    .await
    .unwrap()
    .iter()
    .map(|r| LineOut {
        t0: r.get(0),
        t1: r.get(1),
        text: r.get(2),
        speaker: r.get(3),
        channel: r.get(4),
    })
    .collect()
}

fn norm(t: &str) -> String {
    t.to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric() || c.is_whitespace())
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Word error rate of `hyp` against `reference` (word-level Levenshtein).
fn wer(reference: &str, hyp: &str) -> f64 {
    let r: Vec<String> = norm(reference).split(' ').map(String::from).collect();
    let h: Vec<String> = norm(hyp).split(' ').map(String::from).collect();
    let mut d: Vec<Vec<usize>> = vec![vec![0; h.len() + 1]; r.len() + 1];
    for (i, row) in d.iter_mut().enumerate() {
        row[0] = i;
    }
    for (j, v) in d[0].iter_mut().enumerate() {
        *v = j;
    }
    for i in 1..=r.len() {
        for j in 1..=h.len() {
            let c = if r[i - 1] == h[j - 1] { 0 } else { 1 };
            d[i][j] = (d[i - 1][j] + 1)
                .min(d[i][j - 1] + 1)
                .min(d[i - 1][j - 1] + c);
        }
    }
    d[r.len()][h.len()] as f64 / r.len().max(1) as f64
}

/// Speaker accuracy over the script: for each script line, the track that most of the
/// transcript words inside it carry, mapped to the script speaker by majority. Returns
/// (fraction of script lines whose words carry their speaker's track, word-time-weighted
/// "DER-like" error over the script's speech).
async fn speaker_accuracy(db: &Db, clip: i64, sc: &[ScriptLine], scale: f64) -> (f64, f64) {
    let words: Vec<(f64, f64, Option<i64>)> = sqlx::query_as(
        "SELECT t0, t1, speaker_track_id FROM transcript_words WHERE clip_id = ?1 ORDER BY t0",
    )
    .bind(clip)
    .fetch_all(db.pool())
    .await
    .unwrap();
    // Majority track per script speaker.
    let mut votes: std::collections::HashMap<(String, Option<i64>), f64> = Default::default();
    for (t0, t1, tr) in &words {
        let mid = (t0 + t1) / 2.0 / scale;
        if let Some(l) = sc.iter().find(|l| mid >= l.t0 - 0.3 && mid <= l.t1 + 0.3) {
            *votes.entry((l.speaker.clone(), *tr)).or_default() += t1 - t0;
        }
    }
    let best = |who: &str| {
        votes
            .iter()
            .filter(|((s, _), _)| s == who)
            .max_by(|a, b| a.1.total_cmp(b.1))
            .and_then(|((_, t), _)| *t)
    };
    let (ta, tb) = (best("A"), best("B"));
    let (mut ok_lines, mut err, mut total) = (0, 0.0, 0.0);
    for l in sc {
        let want = if l.speaker == "A" { ta } else { tb };
        let mut right = 0.0;
        let mut all = 0.0;
        for (t0, t1, tr) in &words {
            let mid = (t0 + t1) / 2.0 / scale;
            if mid >= l.t0 - 0.3 && mid <= l.t1 + 0.3 {
                all += t1 - t0;
                if *tr == want && want.is_some() {
                    right += t1 - t0;
                }
            }
        }
        if all > 0.0 && right / all >= 0.8 {
            ok_lines += 1;
        }
        err += all - right;
        total += all;
    }
    assert_ne!(ta, tb, "both script speakers map to the same track");
    (ok_lines as f64 / sc.len() as f64, err / total.max(1e-9))
}

/// Start time of the transcript word matching each script line's first word.
async fn first_word_offsets(db: &Db, clip: i64, sc: &[ScriptLine], scale: f64) -> Vec<f64> {
    let words: Vec<(f64, String)> =
        sqlx::query_as("SELECT t0, word FROM transcript_words WHERE clip_id = ?1 ORDER BY t0")
            .bind(clip)
            .fetch_all(db.pool())
            .await
            .unwrap();
    sc.iter()
        .filter_map(|l| {
            let first = norm(l.text.split_whitespace().next()?);
            words
                .iter()
                .filter(|(_, w)| norm(w) == first)
                .map(|(t, _)| t / scale - l.t0)
                .min_by(|a, b| a.abs().total_cmp(&b.abs()))
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn synthetic_conversation() {
    let dir = tempfile::tempdir().unwrap();
    let Some(cfg) = ai_config(&dir.path().join("lib")) else {
        eprintln!("whisper-server / sherpa-onnx / models not found; skipping");
        return;
    };
    let (lib, db) = open(dir.path()).await;
    let a = read_flac(&cfg, &fixtures().join("tts-a.flac")).await;
    let b = read_flac(&cfg, &fixtures().join("tts-b.flac")).await;
    let n = a.len().min(b.len());
    let sc = script();

    // One mic: both voices mixed.
    let mono: Vec<f32> = (0..n).map(|i| 0.7 * (a[i] + b[i])).collect();
    let mono_id = plant_clip(&cfg, &lib, &db, "mono.MP4", &mono, 1, "builtin", 1.0).await;
    // Two mics: each voice on its own channel, the other one bleeding in at −26 dB, 4 ms late.
    let d = 64;
    let at = |v: &[f32], i: usize| if i >= d { v[i - d] } else { 0.0 };
    let mut stereo = Vec::with_capacity(2 * n);
    for i in 0..n {
        stereo.push(0.8 * a[i] + 0.04 * at(&b, i));
        stereo.push(0.8 * b[i] + 0.04 * at(&a, i));
    }
    let two_id = plant_clip(&cfg, &lib, &db, "two.MP4", &stereo, 2, "two_mics", 1.0).await;
    // Slow motion 4×: the audio is real time, the video four times longer.
    let slow_id = plant_clip(&cfg, &lib, &db, "slow.MP4", &mono, 1, "builtin", 4.0).await;
    // Near-silence (room tone) must produce no transcript.
    let quiet: Vec<f32> = (0..10 * 16_000)
        .map(|i| 0.0005 * (((i as u32).wrapping_mul(2654435761) >> 16) as f32 / 65536.0 - 0.5))
        .collect();
    let quiet_id = plant_clip(&cfg, &lib, &db, "quiet.MP4", &quiet, 1, "builtin", 1.0).await;

    let t = Instant::now();
    run_stages(&db, &lib, &cfg, false).await;
    eprintln!(
        "stages: {:.1} s for {:.1} s of audio ×3 + 10 s silence",
        t.elapsed().as_secs_f64(),
        n as f64 / 16_000.0
    );

    let reference: String = sc
        .iter()
        .map(|l| l.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    for (name, id, scale) in [
        ("mono", mono_id, 1.0),
        ("two_mics", two_id, 1.0),
        ("slow4x", slow_id, 4.0),
    ] {
        let ls = lines(&db, id).await;
        let hyp: String = ls
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        let w = wer(&reference, &hyp);
        let (ok, der) = speaker_accuracy(&db, id, &sc, scale).await;
        let offs = first_word_offsets(&db, id, &sc, scale).await;
        let tracks: Vec<(String, Option<i64>, f64)> = sqlx::query_as(
            "SELECT local_label, channel, speech_s FROM speaker_tracks WHERE clip_id = ?1 ORDER BY id",
        )
        .bind(id)
        .fetch_all(db.pool())
        .await
        .unwrap();
        eprintln!(
            "\n== {name}: WER {:.1}%, speaker lines ok {:.0}%, word-time speaker error {:.1}%",
            w * 100.0,
            ok * 100.0,
            der * 100.0
        );
        eprintln!("   tracks {tracks:?}");
        eprintln!("   first-word offsets vs script (s, audio time): {offs:.2?}");
        for l in &ls {
            eprintln!(
                "   {:7.2}-{:7.2} [{}] ch{:?} {}",
                l.t0,
                l.t1,
                l.speaker.as_deref().unwrap_or("-"),
                l.channel,
                l.text
            );
        }
        assert!(w < 0.15, "{name}: WER {w}");
        assert_eq!(tracks.len(), 2, "{name}: two speakers");
        assert!(ok >= 0.8, "{name}: speaker labels per line {ok}");
        assert!(
            offs.len() >= 4 && offs.iter().all(|o| o.abs() < 0.6),
            "{name}: word times {offs:?}"
        );
        // Each scripted line appears once (two mics: no bleed duplicates).
        for key in ["cooler", "sandwiches tonight", "wake the kids"] {
            let n = ls.iter().filter(|l| norm(&l.text).contains(key)).count();
            assert_eq!(n, 1, "{name}: {key:?} transcribed {n} times");
        }
        if name == "two_mics" {
            let chans: Vec<Option<i64>> = tracks.iter().map(|t| t.1).collect();
            assert!(
                chans.contains(&Some(0)) && chans.contains(&Some(1)),
                "{chans:?}"
            );
        }
    }
    // Slow motion: the same words at 4× the times.
    let (m, s) = (lines(&db, mono_id).await, lines(&db, slow_id).await);
    let ratio = s[0].t0 / m[0].t0;
    assert!(
        (ratio - 4.0).abs() < 0.3,
        "slow-mo times ×4: {} vs {}",
        s[0].t0,
        m[0].t0
    );
    // Silence: transcribed (a transcripts row), nothing said, no speakers.
    let (nl, speech): (i64, f64) =
        sqlx::query_as("SELECT lines, speech_s FROM transcripts WHERE clip_id = ?1")
            .bind(quiet_id)
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(nl, 0, "silence transcribed as text (speech {speech} s)");
    // FTS finds spoken words, with the clip and time.
    let hits: Vec<(i64, f64)> = sqlx::query_as(
        "SELECT l.clip_id, l.t0 FROM transcript_fts f JOIN transcript_lines l ON l.id = f.rowid
         WHERE transcript_fts MATCH 'sandwiches' ORDER BY l.clip_id, l.t0",
    )
    .fetch_all(db.pool())
    .await
    .unwrap();
    let clips: std::collections::BTreeSet<i64> = hits.iter().map(|h| h.0).collect();
    assert_eq!(
        clips,
        [mono_id, two_id, slow_id].into_iter().collect(),
        "{hits:?}"
    );
}

async fn ingest(lib: &Library, db: &Db, card: &Path) -> bool {
    let cfg = Config::default();
    let (Ok(et), Ok(fp), Ok(fm)) = (
        sidecar::locate(Sidecar::ExifTool, &cfg),
        sidecar::locate(Sidecar::Ffprobe, &cfg),
        sidecar::locate(Sidecar::Ffmpeg, &cfg),
    ) else {
        return false;
    };
    let tools = Tools {
        exiftool: Arc::new(ExifTool::new(et)),
        ffprobe: fp,
        ffmpeg: Some(fm),
    };
    let (tx, _rx) = tokio::sync::broadcast::channel(4096);
    let ing = Ingestor {
        db: db.clone(),
        library: lib.clone(),
        tools,
        settings: IngestSettings {
            zone: Zone::parse("America/Los_Angeles").unwrap(),
            ..Default::default()
        },
        faults: Arc::new(Faults::default()),
        events: tx,
    };
    let v = VolumeInfo {
        root: card.to_owned(),
        label: Some("Pocket4P".into()),
        serial: Some("31E1D9D7".into()),
        filesystem: Some("exFAT".into()),
    };
    let s = ing.ingest(&v, &DjiPocket4Pro, &|_| {}).await.unwrap();
    assert_eq!(s.state, "done", "{s:?}");
    true
}

#[derive(Debug, sqlx::FromRow)]
struct ClipAudio {
    original_name: String,
    setup: Option<String>,
    source: Option<String>,
    time_scale: Option<f64>,
    duration_s: Option<f64>,
    metrics_json: Option<String>,
    audio_file: Option<String>,
    lines: Option<i64>,
    speech_s: Option<f64>,
    dropped: Option<i64>,
    transcribe_s: Option<f64>,
    speakers: i64,
}

async fn clip_audio(db: &Db) -> Vec<ClipAudio> {
    sqlx::query_as(
        "SELECT c.original_name, a.setup, a.source, a.time_scale, a.duration_s, a.metrics_json,
            (SELECT path FROM clip_files f WHERE f.clip_id = c.id AND f.role = 'audio') AS audio_file,
            t.lines, t.speech_s, t.dropped, t.transcribe_s,
            (SELECT count(*) FROM speaker_tracks s WHERE s.clip_id = c.id) AS speakers
         FROM clips c LEFT JOIN audio_tracks a ON a.clip_id = c.id LEFT JOIN transcripts t ON t.clip_id = c.id
         ORDER BY c.original_name",
    )
    .fetch_all(db.pool())
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn fake_card_audio() {
    let dir = tempfile::tempdir().unwrap();
    let Some(cfg) = ai_config(&dir.path().join("lib")) else {
        eprintln!("whisper-server / sherpa-onnx / models not found; skipping");
        return;
    };
    let (lib, db) = open(dir.path()).await;
    let card = dir.path().join("card");
    copy_tree(
        &PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../dailies-ingest/tests/fixtures/fake-card"),
        &card,
    );
    if !ingest(&lib, &db, &card).await {
        eprintln!("exiftool/ffprobe not found; skipping");
        return;
    }
    run_stages(&db, &lib, &cfg, true).await;
    let rows = clip_audio(&db).await;
    for r in &rows {
        eprintln!("{r:?}");
        // Tones duplicated on both channels (the fake card is made with -ac 2 from mono).
        assert_eq!(r.setup.as_deref(), Some("one_mic"), "{r:?}");
        let f = r.audio_file.as_ref().expect("kept audio catalogued");
        assert!(lib.join_relative(f).unwrap().is_file());
        assert_eq!(r.lines, Some(0), "a tone is not speech: {r:?}");
        assert_eq!(r.speakers, 0);
    }
    let slow = rows
        .iter()
        .find(|r| r.original_name.contains("_0012_"))
        .unwrap();
    assert_eq!(slow.source.as_deref(), Some("aac"));
    assert_eq!(slow.time_scale, Some(4.0));
    assert!(
        (slow.duration_s.unwrap() - 1.0).abs() < 0.1,
        "real-time AAC length"
    );
    // Kept audio is 16 kHz mono FLAC.
    let p = lib
        .join_relative(rows[0].audio_file.as_ref().unwrap())
        .unwrap();
    let info = dailies_media::audio::probe_audio(&media_tools(&cfg), &p)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(info.channels, 1);
}

async fn clip_lines(db: &Db, n: &str) -> Vec<LineOut> {
    let id: i64 = sqlx::query_scalar("SELECT id FROM clips WHERE original_name LIKE ?1")
        .bind(format!("%{n}%"))
        .fetch_one(db.pool())
        .await
        .unwrap();
    lines(db, id).await
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap().flatten() {
        let p = e.path();
        let dst = to.join(e.file_name());
        if p.is_dir() {
            copy_tree(&p, &dst);
        } else {
            std::fs::copy(&p, &dst).unwrap();
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn real_fixture_card_audio() {
    let Some(root) = std::env::var_os("DAILIES_FIXTURES") else {
        eprintln!("DAILIES_FIXTURES not set; skipping");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let Some(cfg) = ai_config(&dir.path().join("lib")) else {
        eprintln!("whisper-server / sherpa-onnx / models not found; skipping");
        return;
    };
    let (lib, db) = open(dir.path()).await;
    let card = PathBuf::from(root).join("pocket4p-2026-11-24");
    let t = Instant::now();
    assert!(ingest(&lib, &db, &card).await);
    eprintln!("ingest {:.1} s", t.elapsed().as_secs_f64());
    let t = Instant::now();
    run_stages(&db, &lib, &cfg, true).await;
    let wall = t.elapsed().as_secs_f64();
    let rows = clip_audio(&db).await;
    let stage_s: Vec<(String, f64)> = sqlx::query_as(
        "SELECT kind, sum((finished_at - started_at) / 1000.0) FROM jobs GROUP BY kind ORDER BY kind",
    )
    .fetch_all(db.pool())
    .await
    .unwrap();
    eprintln!("\n=== real card, audio stages: {wall:.1} s wall; per stage (s): {stage_s:?}");
    let mut total_audio = 0.0;
    let mut total_tr = 0.0;
    for r in &rows {
        let m: serde_json::Value = r
            .metrics_json
            .as_deref()
            .map(|s| serde_json::from_str(s).unwrap())
            .unwrap_or_default();
        let id: i64 = sqlx::query_scalar("SELECT id FROM clips WHERE original_name = ?1")
            .bind(&r.original_name)
            .fetch_one(db.pool())
            .await
            .unwrap();
        let ls = lines(&db, id).await;
        total_audio += r.duration_s.unwrap_or(0.0);
        total_tr += r.transcribe_s.unwrap_or(0.0);
        eprintln!(
            "{:<32} {:<9} {:<4} x{:<3} {:>5.1}s lvl {:>6.1} corr {:>5.2} L-R p5/p95 {:>6.1}/{:>5.1}  speech {:>4.1}s lines {} dropped {} speakers {} stt {:.2}s",
            r.original_name,
            r.setup.as_deref().unwrap_or("?"),
            r.source.as_deref().unwrap_or("?"),
            r.time_scale.unwrap_or(1.0),
            r.duration_s.unwrap_or(0.0),
            m["levelDb"].as_f64().unwrap_or(0.0),
            m["corr"].as_f64().unwrap_or(0.0),
            m["lrP5"].as_f64().unwrap_or(0.0),
            m["lrP95"].as_f64().unwrap_or(0.0),
            r.speech_s.unwrap_or(0.0),
            r.lines.unwrap_or(0),
            r.dropped.unwrap_or(0),
            r.speakers,
            r.transcribe_s.unwrap_or(0.0)
        );
        for l in &ls {
            eprintln!(
                "      {:6.2}-{:6.2} [{}] ch{:?} {}",
                l.t0,
                l.t1,
                l.speaker.as_deref().unwrap_or("-"),
                l.channel,
                l.text
            );
        }
    }
    eprintln!(
        "transcription: {total_tr:.1} s for {total_audio:.1} s of audio, RTF {:.3} (incl. the server start)",
        total_tr / total_audio.max(1.0)
    );
    let setup = |n: &str| {
        rows.iter()
            .find(|r| r.original_name.contains(n))
            .and_then(|r| r.setup.clone())
            .unwrap()
    };
    // Golden mic setups (docs/findings/footage.md).
    assert_eq!(setup("_0014_"), "builtin");
    assert_eq!(setup("_0016_"), "one_mic");
    assert_eq!(setup("_0017_"), "two_mics");
    assert_eq!(setup("_0018_"), "builtin");
    let get = |n: &str| rows.iter().find(|r| r.original_name.contains(n)).unwrap();
    assert_eq!(
        get("_0018_").lines,
        Some(0),
        "near-silent 0018 has no transcript"
    );
    for n in ["_0011_", "_0012_", "_0013_"] {
        assert_eq!(get(n).source.as_deref(), Some("aac"), "{n} slow motion");
        assert!(get(n).time_scale.unwrap() >= 4.0);
    }
    let l16 = clip_lines(&db, "_0016_").await;
    assert!(
        l16.iter().any(|l| norm(&l.text).contains("test")),
        "{l16:?}"
    );
    let l17 = clip_lines(&db, "_0017_").await;
    let all17 = l17
        .iter()
        .map(|l| norm(&l.text))
        .collect::<Vec<_>>()
        .join(" ");
    assert!(all17.contains("microphone"), "{l17:?}");
    // Each spoken phrase once (bleed suppressed).
    assert!(all17.matches("now got").count() <= 1, "{l17:?}");
    // The card was only read.
    assert!(card.join("DCIM").is_dir());
}
