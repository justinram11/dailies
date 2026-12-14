//! Phase 6 end to end on real models.
//!
//! - `real_fixture_card_faces` (`DAILIES_FIXTURES`): the real card through `proxy`,
//!   `faces` and `people` (plus `audio`/`transcribe`/`diarize`/`voices` when Whisper and
//!   sherpa-onnx are installed), printing every face track, the clusters, the smallest
//!   faces, timings, then the labelled test set (`eval/people-example.toml`) before and
//!   after naming each person once. `DAILIES_KEEP_FACES_LIB=<dir>` keeps a copy of the
//!   processed library (for `dailiesd people-eval` and the UI).
//! - `synthetic_faces` (`DAILIES_FIXTURES`): synthetic clips made from face crops of the
//!   card's own footage (no outside face data): a person walking across the frame (one
//!   track), the same face as a photo on a "TV" (a screen suspect), a still poster
//!   (static), sunglasses, two people at once, a talking face with a voice track (lip
//!   evidence), and the camera operator talking while someone else is filmed (no link).
//!
//! Needs ffmpeg/ffprobe/ExifTool, the InsightFace models and onnxruntime; skips without.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use dailies_ai::faces::{self, FaceModels, Faces, PeopleStage};
use dailies_core::sidecar::{self, Sidecar, exiftool::ExifTool};
use dailies_core::{Config, Db, Library};
use dailies_ingest::copy::Faults;
use dailies_ingest::source::DjiPocket4Pro;
use dailies_ingest::timing::Zone;
use dailies_ingest::{IngestSettings, Ingestor, Tools, VolumeInfo};
use dailies_jobs::{Registry, Scheduler, SchedulerConfig, Stage};
use dailies_media::ProxyStage;

fn real_models() -> Option<PathBuf> {
    let d = directories::UserDirs::new()?
        .home_dir()
        .join("DailiesLibrary/models");
    d.is_dir().then_some(d)
}

fn labels_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("eval/people-example.toml")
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

fn copy_luts(lib: &Library) {
    let real = dailies_core::config::default_library_root().join("luts");
    for e in std::fs::read_dir(&real).into_iter().flatten().flatten() {
        let _ = std::fs::copy(e.path(), lib.luts_dir().join(e.file_name()));
    }
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap().flatten() {
        let p = e.path();
        let name = e.file_name();
        if name == "originals" || name == ".lock" || name == "tmp" {
            continue;
        }
        if p.is_dir() {
            copy_dir(&p, &to.join(&name));
        } else {
            std::fs::copy(&p, to.join(&name)).unwrap();
        }
    }
}

struct Setup {
    cfg: Config,
    models: Arc<FaceModels>,
    voices: dailies_ai::SharedVoices,
    faces: dailies_ai::SharedFaces,
}

fn setup(lib: &Library) -> Option<Setup> {
    let mut cfg = Config {
        library_root: lib.root().to_owned(),
        ..Default::default()
    };
    cfg.models.dir = Some(real_models()?);
    let models = FaceModels::new(&cfg);
    if !models.available() {
        return None;
    }
    let voices = dailies_ai::Voices::new(&cfg.voices);
    let faces = Faces::new(&cfg.faces);
    Some(Setup {
        cfg,
        models,
        voices,
        faces,
    })
}

async fn run_stages(db: &Db, lib: &Library, stages: Vec<Arc<dyn Stage>>) {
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
    sched.wait_idle(Duration::from_secs(3600)).await.unwrap();
    sched.shutdown().await;
    let failed: Vec<(i64, String, Option<String>)> =
        sqlx::query_as("SELECT clip_id, kind, last_error FROM jobs WHERE state = 'failed'")
            .fetch_all(db.pool())
            .await
            .unwrap();
    assert!(failed.is_empty(), "stage jobs failed: {failed:?}");
}

type TrackOut = (
    String,
    i64,
    f64,
    f64,
    i64,
    i64,
    f64,
    f64,
    i64,
    Option<String>,
    Option<i64>,
    Option<String>,
);

#[tokio::test(flavor = "multi_thread")]
async fn real_fixture_card_faces() {
    let Some(root) = std::env::var_os("DAILIES_FIXTURES") else {
        eprintln!("DAILIES_FIXTURES not set; skipping");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::new(dir.path().join("lib"));
    lib.create_tree().unwrap();
    copy_luts(&lib);
    let Some(s) = setup(&lib) else {
        eprintln!("face models / onnxruntime not found; skipping");
        return;
    };
    let db = Db::open(&lib).await.unwrap();
    let card = PathBuf::from(root).join("pocket4p-2026-11-24");
    assert!(ingest(&lib, &db, &card).await);
    let cfg = &s.cfg;
    let tr = Arc::new(dailies_ai::TranscribeStage::new(cfg));
    let di = Arc::new(dailies_ai::DiarizeStage::new(cfg));
    let with_voices = tr.unavailable().is_none() && di.available();
    let mut stages: Vec<Arc<dyn Stage>> = vec![Arc::new(ProxyStage::new(cfg))];
    if with_voices {
        stages.push(Arc::new(dailies_media::AudioStage::new(cfg)));
        stages.push(tr.clone());
        stages.push(di.clone());
        stages.push(Arc::new(dailies_ai::VoicesStage::new(
            cfg,
            s.voices.clone(),
            true,
        )));
    }
    // First everything faces need, then the face stages alone, so their wall time is
    // what an hour of footage costs (the scheduler runs CPU jobs side by side).
    let wall = Instant::now();
    run_stages(&db, &lib, stages.clone()).await;
    if let Some(w) = tr.whisper() {
        w.stop().await;
    }
    eprintln!(
        "proxies + audio: {:.1} s (voices: {with_voices})",
        wall.elapsed().as_secs_f64()
    );
    stages.push(Arc::new(faces::FacesStage::new(cfg, s.models.clone())));
    stages.push(Arc::new(PeopleStage::new(
        cfg,
        s.faces.clone(),
        true,
        with_voices,
    )));
    let wall = Instant::now();
    run_stages(&db, &lib, stages).await;
    let faces_wall = wall.elapsed().as_secs_f64();
    let per_stage: Vec<(String, i64, f64)> = sqlx::query_as(
        "SELECT kind, count(*), sum(finished_at - started_at) / 1000.0 FROM jobs
         WHERE state = 'done' GROUP BY kind ORDER BY kind",
    )
    .fetch_all(db.pool())
    .await
    .unwrap();
    let footage: f64 = sqlx::query_scalar("SELECT sum(duration_s) FROM clips")
        .fetch_one(db.pool())
        .await
        .unwrap();
    for (k, n, t) in &per_stage {
        eprintln!(
            "  {k:<10} {n:>3} jobs {t:>7.1} s  ({:.1} min per hour of footage, summed job time)",
            t / footage * 60.0
        );
    }
    eprintln!(
        "faces + people wall time: {faces_wall:.1} s for {footage:.1} s of footage = {:.1} min per hour",
        faces_wall / footage * 60.0
    );
    let tracks: Vec<TrackOut> = sqlx::query_as(
        "SELECT c.original_name, f.id, f.t0, f.t1, f.detections, f.embedded, f.max_w, f.quality,
            f.small, f.suspect, f.cluster_id, f.best_thumb
         FROM face_tracks f JOIN clips c ON c.id = f.clip_id ORDER BY c.original_name, f.t0",
    )
    .fetch_all(db.pool())
    .await
    .unwrap();
    eprintln!(
        "{} face tracks over {footage:.1} s of footage:",
        tracks.len()
    );
    for t in &tracks {
        eprintln!(
            "  {} #{:<4} {:>6.2}-{:<6.2} dets {:>3} emb {:>3} w {:>6.1} q {:.2} {}{} cluster {:?}",
            &t.0[19..23],
            t.1,
            t.2,
            t.3,
            t.4,
            t.5,
            t.6,
            t.7,
            if t.8 == 1 { "small " } else { "" },
            t.9.as_deref().map(|s| format!("{s} ")).unwrap_or_default(),
            t.10
        );
    }
    let smallest: Option<f64> =
        sqlx::query_scalar("SELECT min(max_w) FROM face_tracks WHERE small = 0")
            .fetch_one(db.pool())
            .await
            .unwrap();
    let smallest_det: Option<f64> =
        sqlx::query_scalar("SELECT min(json_extract(bbox, '$[2]')) FROM face_detections")
            .fetch_one(db.pool())
            .await
            .unwrap();
    eprintln!(
        "smallest embedded track (widest detection) {smallest:?} px; smallest detection {smallest_det:?} px"
    );
    let clusters = s.faces.clusters(&db, 1, true).await.unwrap();
    eprintln!("{} face clusters:", clusters.len());
    for c in &clusters {
        let clips: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT substr(c.original_name, 20, 4) FROM face_tracks f JOIN clips c ON c.id = f.clip_id
             WHERE f.cluster_id = ?1 ORDER BY 1",
        )
        .bind(c.cluster_id)
        .fetch_all(db.pool())
        .await
        .unwrap();
        eprintln!(
            "  cluster {} tracks {} clips {:?} seen {:.1} s",
            c.cluster_id, c.tracks, clips, c.seen_s
        );
    }
    let thumbs: i64 =
        sqlx::query_scalar("SELECT count(*) FROM face_tracks WHERE best_thumb IS NOT NULL")
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert!(thumbs > 0 || tracks.is_empty());
    assert!(!tracks.is_empty(), "the card has faces");

    if let Ok(keep) = std::env::var("DAILIES_KEEP_FACES_LIB") {
        db.close().await;
        copy_dir(lib.root(), Path::new(&keep));
        eprintln!("library kept at {keep}");
        return;
    }
    // The labelled set: before and after naming each person once.
    if labels_path().is_file() {
        let labels = faces::eval::load(&labels_path()).unwrap();
        let people = faces::People::new(s.faces.clone(), s.voices.clone());
        let before = faces::eval::evaluate(&db, &labels).await.unwrap();
        assert_eq!(before.false_names_on_strangers, 0);
        let named = faces::eval::name_once(&db, &people, &labels).await.unwrap();
        let mut after = faces::eval::evaluate(&db, &labels).await.unwrap();
        after.named = named;
        eprintln!("\n{}", faces::eval::markdown(&after));
        assert_eq!(
            after.false_names_on_strangers, 0,
            "no false names on strangers"
        );
        assert_eq!(after.operator_misattributed, 0);
    }
}

/// `DAILIES_FACES_BENCH_LIB=<kept library>`: re-detect every clip one after the other and
/// print frames, detection time and total time per clip (where the time goes).
#[tokio::test(flavor = "multi_thread")]
async fn bench_faces_sequential() {
    let Ok(root) = std::env::var("DAILIES_FACES_BENCH_LIB") else {
        return;
    };
    let lib = Library::new(PathBuf::from(root));
    let Some(s) = setup(&lib) else { return };
    let db = Db::open(&lib).await.unwrap();
    let clips: Vec<(i64, String, f64)> =
        sqlx::query_as("SELECT id, original_name, duration_s FROM clips ORDER BY id")
            .fetch_all(db.pool())
            .await
            .unwrap();
    let (mut total, mut footage) = (0.0, 0.0);
    for (id, name, dur) in clips {
        let work = lib.tmp_dir().join(format!("bench-{id}"));
        let r = faces::stage::detect_clip(&s.models, &s.cfg, &db, &lib, id, &work, "bench")
            .await
            .unwrap();
        let _ = std::fs::remove_dir_all(&work);
        total += r.seconds;
        footage += dur;
        eprintln!(
            "{name}: {dur:5.1} s, {} frames, {} dets, {} embedded, detect {:.2} s, total {:.2} s ({:.0} ms/frame)",
            r.frames,
            r.detections,
            r.embedded,
            r.detect_s,
            r.seconds,
            1000.0 * r.detect_s / r.frames.max(1) as f64
        );
    }
    eprintln!(
        "sequential: {total:.1} s for {footage:.1} s = {:.1} min per hour",
        total / footage * 60.0
    );
}

/// Run ffmpeg (from the config) with `args` in `cwd`; panics on failure.
fn ffmpeg(cfg: &Config, cwd: &Path, args: &[&str]) {
    let exe = sidecar::locate(Sidecar::Ffmpeg, cfg).unwrap();
    let out = std::process::Command::new(exe)
        .current_dir(cwd)
        .args(["-hide_banner", "-v", "error", "-y"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "ffmpeg {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A synthetic clip whose "proxy" is `file`: rows in `clips` and `proxies`, the file in
/// `proxies/`.
async fn add_synthetic(db: &Db, lib: &Library, name: &str, file: &Path, dur: f64) -> i64 {
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO clips (original_name, start_utc, local_date, duration_s, color_profile, ingested_at)
         VALUES (?1, 1764000000000, '2026-11-24', ?2, 'rec709', 0) RETURNING id",
    )
    .bind(name)
    .bind(dur)
    .fetch_one(db.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO proxies (clip_id, codec, width, height, fps, frames, duration_s, has_audio, tonemapped, encoder, pipeline_version)
         VALUES (?1, 'h264', 1920, 1080, 30, ?2, ?3, 0, 0, 'synthetic', 'synthetic')",
    )
    .bind(id)
    .bind((dur * 30.0) as i64)
    .bind(dur)
    .execute(db.pool())
    .await
    .unwrap();
    std::fs::create_dir_all(lib.root().join("proxies")).unwrap();
    std::fs::copy(file, lib.proxy_path(id)).unwrap();
    id
}

type SynthTrack = (
    i64,
    f64,
    f64,
    i64,
    f64,
    Option<String>,
    Option<i64>,
    i64,
    Option<f64>,
);

/// Synthetic clips made from two children's faces cut from the fixture card (0003, the
/// user's own footage; nothing downloaded): a walk across the frame, a face on a "TV", a
/// still poster, and the two side by side with one of them talking (lip evidence against
/// planted speaker turns), through the real detector, tracker and embedder.
#[tokio::test(flavor = "multi_thread")]
async fn synthetic_faces() {
    let Some(root) = std::env::var_os("DAILIES_FIXTURES") else {
        eprintln!("DAILIES_FIXTURES not set; skipping");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::new(dir.path().join("lib"));
    lib.create_tree().unwrap();
    let Some(s) = setup(&lib) else {
        eprintln!("face models / onnxruntime not found; skipping");
        return;
    };
    let cfg = &s.cfg;
    if sidecar::locate(Sidecar::Ffmpeg, cfg).is_err() {
        return;
    }
    let dcim = PathBuf::from(root).join("pocket4p-2026-11-24/DCIM");
    let orig = std::fs::read_dir(&dcim)
        .unwrap()
        .flatten()
        .flat_map(|d| std::fs::read_dir(d.path()).into_iter().flatten().flatten())
        .map(|e| e.path())
        .find(|p| p.to_string_lossy().ends_with("_0003_D.MP4"))
        .expect("clip 0003 on the fixture card");
    let work = dir.path().join("synth");
    std::fs::create_dir_all(&work).unwrap();
    let lut = dailies_core::config::default_library_root()
        .join("luts/DJI OSMO Pocket 4P D-Log to Rec.709 V2.0 size33.cube");
    if !lut.is_file() {
        eprintln!("D-Log LUT not found; skipping");
        return;
    }
    std::fs::copy(&lut, work.join("lut.cube")).unwrap();
    let orig = orig.to_string_lossy().into_owned();
    // Kid A at 3.0 s and kid B at 12.3 s, 260 px squares around the face (proxy pixels).
    ffmpeg(
        cfg,
        &work,
        &[
            "-ss",
            "3.0",
            "-i",
            &orig,
            "-frames:v",
            "1",
            "-vf",
            "scale=1920:1080,lut3d=file=lut.cube,crop=260:260:695:299",
            "kid_a.png",
        ],
    );
    ffmpeg(
        cfg,
        &work,
        &[
            "-ss",
            "12.3",
            "-i",
            &orig,
            "-frames:v",
            "1",
            "-vf",
            "scale=1920:1080,lut3d=file=lut.cube,crop=260:260:990:339",
            "kid_b.png",
        ],
    );
    let bg = "color=c=0x4a5a66:s=1920x1080:r=30";
    let enc = ["-c:v", "libx264", "-crf", "20", "-pix_fmt", "yuv420p"];
    let mk = |name: &str, dur: &str, inputs: &[&str], filter: &str| {
        let mut a: Vec<&str> = vec!["-f", "lavfi", "-i", bg];
        a.extend_from_slice(inputs);
        a.extend_from_slice(&["-filter_complex", filter, "-t", dur]);
        a.extend_from_slice(&enc);
        a.push(name);
        ffmpeg(cfg, &work, &a);
    };
    // A child running across the frame (1400 px in 8 s, with some bounce).
    mk(
        "walk.mp4",
        "8",
        &["-loop", "1", "-i", "kid_a.png"],
        "[0]noise=alls=6:allf=t[b];[b][1]overlay=x='80+t*175':y='380+25*sin(t*6)':shortest=1,format=yuv420p",
    );
    // Kid B on a "TV": a dark bezel around a bright picture, the camera still.
    mk(
        "tv.mp4",
        "6",
        &["-loop", "1", "-i", "kid_b.png"],
        "[0]noise=alls=6:allf=t,drawbox=x=560:y=200:w=800:h=640:color=black:t=fill,drawbox=x=600:y=240:w=720:h=560:color=0xc8c8c8:t=fill[b];[b][1]overlay=x=830:y=390:shortest=1,format=yuv420p",
    );
    // Kid A as a poster on a wall, the camera drifting.
    mk(
        "poster.mp4",
        "6",
        &["-loop", "1", "-i", "kid_a.png"],
        "[0]noise=alls=6:allf=t[b];[b][1]overlay=x='800+30*sin(t)':y='400+10*t':shortest=1,format=yuv420p",
    );
    // Both children; kid A's mouth opens and closes while "they" talk (2–4 s, 6–8 s).
    mk(
        "talk.mp4",
        "10",
        &[
            "-loop",
            "1",
            "-i",
            "kid_a.png",
            "-loop",
            "1",
            "-i",
            "kid_b.png",
        ],
        "[1]drawbox=x=100:y=172:w=60:h=22:color=0x301818:t=fill:enable='gt(sin(19.5*t),0)*(between(t,2,4)+between(t,6,8))'[a];[0]noise=alls=6:allf=t[b];[b][a]overlay=x='300+8*sin(t*2)':y=400:shortest=1[c];[c][2]overlay=x=1250:y='420+6*sin(t*3)':shortest=1,format=yuv420p",
    );
    let db = Db::open(&lib).await.unwrap();
    let mut ids = std::collections::BTreeMap::new();
    for (name, dur) in [("walk", 8.0), ("tv", 6.0), ("poster", 6.0), ("talk", 10.0)] {
        let id = add_synthetic(
            &db,
            &lib,
            &format!("{name}.MP4"),
            &work.join(format!("{name}.mp4")),
            dur,
        )
        .await;
        let r = faces::stage::detect_clip(
            &s.models,
            cfg,
            &db,
            &lib,
            id,
            &lib.tmp_dir().join(name),
            "synthetic",
        )
        .await
        .unwrap();
        eprintln!("{name}: {r:?}");
        ids.insert(name, id);
    }
    // Planted speech in the talk clip: one voice at 2–4 s and 6–8 s.
    let talk = ids["talk"];
    let spk: i64 = sqlx::query_scalar(
        "INSERT INTO speaker_tracks (clip_id, local_label, embedding, embedding_model, speech_s, pipeline_version)
         VALUES (?1, 'Speaker 1', ?2, 'planted', 4.0, 'planted') RETURNING id",
    )
    .bind(talk)
    .bind(dailies_ai::voices::encode(&[1.0, 0.0, 0.0]))
    .fetch_one(db.pool())
    .await
    .unwrap();
    for (a, b) in [(2.0, 4.0), (6.0, 8.0)] {
        sqlx::query(
            "INSERT INTO speaker_turns (clip_id, speaker_track_id, t0, t1) VALUES (?1, ?2, ?3, ?4)",
        )
        .bind(talk)
        .bind(spk)
        .bind(a)
        .bind(b)
        .execute(db.pool())
        .await
        .unwrap();
    }
    for id in ids.values() {
        s.faces.process_clip(&db, *id).await.unwrap();
    }
    let tracks: Vec<SynthTrack> = sqlx::query_as(
        "SELECT clip_id, t0, t1, detections, max_w, suspect, cluster_id, small, motion FROM face_tracks ORDER BY clip_id, t0",
    )
    .fetch_all(db.pool())
    .await
    .unwrap();
    for t in &tracks {
        eprintln!("{t:?}");
    }
    // Landmark shape spread per track (what the static test looks at).
    let kps: Vec<(i64, String)> =
        sqlx::query_as("SELECT track_id, kps FROM face_detections ORDER BY track_id, t")
            .fetch_all(db.pool())
            .await
            .unwrap();
    let mut by: std::collections::BTreeMap<i64, Vec<[f32; 6]>> = Default::default();
    for (t, k) in kps {
        let v: Vec<[f32; 2]> = serde_json::from_str(&k).unwrap();
        let k5: [[f32; 2]; 5] = [v[0], v[1], v[2], v[3], v[4]];
        by.entry(t)
            .or_default()
            .push(faces::model::landmark_shape(&k5));
    }
    for (t, v) in &by {
        let n = v.len() as f32;
        let spread: f32 = (0..6)
            .map(|k| {
                let m = v.iter().map(|s| s[k]).sum::<f32>() / n;
                (v.iter().map(|s| (s[k] - m).powi(2)).sum::<f32>() / n).sqrt()
            })
            .sum::<f32>()
            / 6.0;
        eprintln!("track {t}: landmark spread {spread:.4}");
    }
    let of = |clip: i64| -> Vec<&SynthTrack> {
        tracks.iter().filter(|t| t.0 == clip && t.7 == 0).collect()
    };
    let walk = of(ids["walk"]);
    assert_eq!(
        walk.len(),
        1,
        "one child walking through the frame is one track: {walk:?}"
    );
    assert!(walk[0].2 - walk[0].1 >= 6.0, "{walk:?}");
    let tv = of(ids["tv"]);
    assert!(
        !tv.is_empty() && tv.iter().all(|t| t.5.as_deref() == Some("screen")),
        "a face on a TV: {tv:?}"
    );
    // A still picture moved by the camera never changes its expression: static.
    let poster = of(ids["poster"]);
    assert!(
        poster.iter().all(|t| t.5.as_deref() == Some("static")),
        "a poster: {poster:?}"
    );
    let talk_tracks = of(talk);
    assert_eq!(talk_tracks.len(), 2, "two children: {talk_tracks:?}");
    assert_ne!(
        talk_tracks[0].6, talk_tracks[1].6,
        "on screen together: two clusters"
    );
    // Kid A's track everywhere is one cluster (walk, poster, talk).
    let kid_a_cluster = walk[0].6;
    assert!(kid_a_cluster.is_some());
    assert!(
        talk_tracks.iter().any(|t| t.6 == kid_a_cluster),
        "kid A in the talk clip: {talk_tracks:?}"
    );
    let ev: Vec<(i64, String, f64)> =
        sqlx::query_as("SELECT e.face_track_id, e.kind, e.score FROM face_voice_evidence e")
            .fetch_all(db.pool())
            .await
            .unwrap();
    eprintln!("evidence: {ev:?}");
    let kid_a_talk: i64 =
        sqlx::query_scalar("SELECT id FROM face_tracks WHERE clip_id = ?1 AND cluster_id = ?2")
            .bind(talk)
            .bind(kid_a_cluster)
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert!(
        ev.iter().any(|e| e.0 == kid_a_talk && e.1 == "lips"),
        "kid A's mouth moves with the voice: {ev:?}"
    );
    // Kid B is a pasted still here: static, so it gives no evidence at all.
    assert!(
        ev.iter().all(|e| e.0 == kid_a_talk),
        "and kid B's doesn't: {ev:?}"
    );
}
