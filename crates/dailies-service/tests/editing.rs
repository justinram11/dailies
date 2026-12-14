//! Phase 11 in the service:
//!
//! - `phone_watch_folder`: the opt-in phone folder watcher (P11-T6) imports synthetic
//!   phone videos (ffmpeg + ExifTool-written Apple/Android metadata) as they settle, runs
//!   the same pipeline on them (proxy, thumbnails, audio), and doesn't import a re-muxed
//!   copy of a recording it already has.
//! - `export_rehydrates_evicted_originals`: a sequence whose originals were evicted to a
//!   folder backup is exported; the export brings them back first (P9-T5
//!   `BackupHandle::rehydrate`), byte for byte, and references them.
//! - `real_fixture_editing_signals` (`DAILIES_FIXTURES`): the real card with the real
//!   models (VLM off, like CI): editing signals for every clip, near duplicates, laughter /
//!   applause, cut suggestions and a draft render; prints the numbers in
//!   docs/findings/editing-signals.md.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use dailies_core::Config;
use dailies_core::audit::Actor;
use dailies_core::sequences::{self, NewItem};
use dailies_core::sidecar::{self, Sidecar};
use dailies_service::{Service, ServiceOptions};

fn have(s: &[Sidecar]) -> bool {
    let c = Config::default();
    s.iter().all(|s| sidecar::locate(*s, &c).is_ok())
}

fn locate(s: Sidecar) -> PathBuf {
    sidecar::locate(s, &Config::default()).unwrap()
}

fn run(cmd: &mut Command) {
    let o = cmd.output().unwrap();
    assert!(
        o.status.success(),
        "{cmd:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
}

fn age(p: &Path) {
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    std::fs::File::options()
        .write(true)
        .open(p)
        .unwrap()
        .set_modified(old)
        .unwrap();
}

fn start_opts(cfg: &Path) -> ServiceOptions {
    let mut o = ServiceOptions::new(cfg);
    o.http_port = Some(0);
    o
}

async fn n(svc: &Service, sql: &str) -> i64 {
    sqlx::query_scalar(sql)
        .fetch_one(svc.db().pool())
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn phone_watch_folder() {
    if !have(&[Sidecar::ExifTool, Sidecar::Ffprobe, Sidecar::Ffmpeg]) {
        eprintln!("exiftool/ffprobe/ffmpeg not found; skipping");
        return;
    }
    let (ff, et) = (locate(Sidecar::Ffmpeg), locate(Sidecar::ExifTool));
    let dir = tempfile::tempdir().unwrap();
    let phone = dir.path().join("Phone sync");
    std::fs::create_dir_all(&phone).unwrap();
    let cfg = dir.path().join("cfg");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::write(
        cfg.join("config.toml"),
        format!(
            "library_root = {:?}\ntimezone = \"America/Los_Angeles\"\n[ingest]\nauto_detect = false\n[phone]\nenabled = true\nwatch_folders = [{:?}]\npoll_secs = 1\n",
            dir.path().join("lib").to_str().unwrap(),
            phone.to_str().unwrap()
        ),
    )
    .unwrap();
    let svc = Service::start(start_opts(&cfg)).await.unwrap();
    // An iPhone video lands in the folder; a second one is still being written (fresh).
    let mov = phone.join("IMG_0042.MOV");
    run(Command::new(&ff)
        .args([
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=320x180:r=30:d=2",
            "-f",
            "lavfi",
            "-i",
            "sine=f=300:d=2:sample_rate=48000",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-metadata",
            "creation_time=2026-11-21T18:15:30Z",
        ])
        .arg(&mov));
    run(Command::new(&et)
        .args([
            "-q",
            "-overwrite_original",
            "-Keys:Make=Apple",
            "-Keys:Model=iPhone 15 Pro",
            "-Keys:CreationDate=2026:11:21 10:15:30-08:00",
            "-Keys:GPSCoordinates#=37.7749 -122.4194 12.5",
        ])
        .arg(&mov));
    age(&mov);
    let fresh = phone.join("PXL_20261122_090005123.mp4");
    run(Command::new(&ff)
        .args([
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=320x180:r=30:d=1",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-metadata",
            "creation_time=2026-11-22T09:00:05Z",
        ])
        .arg(&fresh));
    let deadline = Instant::now() + Duration::from_secs(60);
    while n(&svc, "SELECT count(*) FROM clips").await < 1 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert_eq!(
        n(
            &svc,
            "SELECT count(*) FROM clips WHERE source_profile = 'phone'"
        )
        .await,
        1
    );
    // The fresh file was left alone; once it settles, the next look imports it.
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(
        n(&svc, "SELECT count(*) FROM clips").await,
        1,
        "a file still being written is not imported"
    );
    age(&fresh);
    let deadline = Instant::now() + Duration::from_secs(60);
    while n(&svc, "SELECT count(*) FROM clips").await < 2 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert_eq!(n(&svc, "SELECT count(*) FROM clips").await, 2);
    // Same pipeline downstream: proxies, thumbnails and kept audio.
    svc.scheduler()
        .wait_idle(Duration::from_secs(600))
        .await
        .unwrap();
    assert_eq!(n(&svc, "SELECT count(*) FROM proxies").await, 2);
    assert_eq!(n(&svc, "SELECT count(*) FROM thumbs").await, 2);
    assert_eq!(
        n(&svc, "SELECT count(*) FROM audio_tracks WHERE channels > 0").await,
        1,
        "the iPhone clip has sound, the Pixel one doesn't"
    );
    assert_eq!(
        n(&svc, "SELECT count(*) FROM clip_raw_metadata WHERE json_extract(json, '$.phone.gps.lat') = 37.7749").await,
        1
    );
    // A re-muxed copy of the iPhone video (another export of the same recording).
    let twin = phone.join("export").join("IMG_0042 (1).MOV");
    std::fs::create_dir_all(twin.parent().unwrap()).unwrap();
    run(Command::new(&ff)
        .args(["-v", "error", "-y", "-i"])
        .arg(&mov)
        .args(["-map", "0", "-c", "copy", "-movflags", "+faststart"])
        .arg(&twin));
    run(Command::new(&et)
        .args(["-q", "-overwrite_original", "-tagsFromFile"])
        .arg(&mov)
        .args(["-Keys:All", "-QuickTime:CreateDate"])
        .arg(&twin));
    age(&twin);
    let ingests = n(&svc, "SELECT count(*) FROM ingests").await;
    let deadline = Instant::now() + Duration::from_secs(30);
    while n(&svc, "SELECT count(*) FROM ingests").await == ingests && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let deadline = Instant::now() + Duration::from_secs(30);
    while n(
        &svc,
        "SELECT count(*) FROM ingests WHERE state IS NULL OR finished_at IS NULL",
    )
    .await
        > 0
        && Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert_eq!(
        n(&svc, "SELECT count(*) FROM clips").await,
        2,
        "the twin is not imported"
    );
    // ...and it isn't looked at again on every poll.
    let after = n(&svc, "SELECT count(*) FROM ingests").await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(n(&svc, "SELECT count(*) FROM ingests").await, after);
    svc.shutdown().await;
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
async fn export_rehydrates_evicted_originals() {
    if !have(&[
        Sidecar::ExifTool,
        Sidecar::Ffprobe,
        Sidecar::Ffmpeg,
        Sidecar::Rclone,
    ]) {
        eprintln!("exiftool/ffprobe/ffmpeg/rclone not found; skipping");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("cfg");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::write(
        cfg.join("config.toml"),
        format!(
            "library_root = {:?}\ntimezone = \"America/Los_Angeles\"\n[ingest]\nauto_detect = false\n",
            dir.path().join("lib").to_str().unwrap()
        ),
    )
    .unwrap();
    let svc = Service::start(start_opts(&cfg)).await.unwrap();
    svc.backup()
        .connect_folder(&dir.path().join("store"))
        .await
        .unwrap();
    let card = dir.path().join("card");
    copy_tree(
        &PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../dailies-ingest/tests/fixtures/fake-card"),
        &card,
    );
    svc.ingest().ingest_path(&card, false).await.unwrap();
    svc.scheduler()
        .wait_idle(Duration::from_secs(600))
        .await
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(120);
    while svc.backup().status().await.unwrap().counts.files_pending > 0 && Instant::now() < deadline
    {
        svc.backup().run_once(false).await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    // Evict everything (threshold above the real free space, eviction confirmed).
    let b = svc.backup();
    b.set_eviction_threshold(0.0, u64::MAX / 4).await.unwrap();
    b.set_eviction(true, true).await.unwrap();
    b.storage_tick().await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while n(
        &svc,
        "SELECT count(*) FROM clip_files WHERE role = 'original' AND local_state = 'evicted'",
    )
    .await
        < 5
        && Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    b.set_eviction(false, false).await.unwrap();
    let evicted: Vec<(i64, String, String)> = sqlx::query_as(
        "SELECT c.id, f.path, f.xxh3 FROM clips c JOIN clip_files f ON f.clip_id = c.id AND f.role = 'original'
         WHERE f.local_state = 'evicted' ORDER BY c.id LIMIT 2",
    )
    .fetch_all(svc.db().pool())
    .await
    .unwrap();
    assert_eq!(evicted.len(), 2, "two evicted clips to export");
    for (_, p, _) in &evicted {
        assert!(!svc.library().join_relative(p).unwrap().exists());
    }
    // A sequence of evicted clips protects them from eviction from now on (D64 + P11).
    let (seq, _) = sequences::create_sequence(svc.db(), "From the backup", None, Actor::Ui)
        .await
        .unwrap();
    sequences::add_items(
        svc.db(),
        seq,
        &evicted
            .iter()
            .map(|(c, _, _)| NewItem {
                clip_id: *c,
                ..Default::default()
            })
            .collect::<Vec<_>>(),
        None,
        Actor::Ui,
    )
    .await
    .unwrap();
    let mut req = dailies_edit::ExportRequest::new(seq, dailies_edit::Format::Otio);
    req.out_dir = Some(dir.path().join("out"));
    let o = svc.editor().export(&req).await.unwrap();
    assert_eq!(o.state, "done", "{o:?}");
    let mut got: Vec<i64> = serde_json::from_value(o.detail["rehydrated_clips"].clone()).unwrap();
    got.sort();
    assert_eq!(got, evicted.iter().map(|e| e.0).collect::<Vec<_>>());
    let text = std::fs::read_to_string(o.path.unwrap()).unwrap();
    for (_, p, x) in &evicted {
        let abs = svc.library().join_relative(p).unwrap();
        assert!(abs.is_file(), "{p} is back");
        assert_eq!(
            &dailies_ingest::copy::xxh3_file(&abs).unwrap().0,
            x,
            "byte for byte"
        );
        assert!(text.contains(abs.file_name().unwrap().to_str().unwrap()));
    }
    assert_eq!(
        n(&svc, &format!("SELECT count(*) FROM clip_files WHERE clip_id IN ({}, {}) AND role = 'original' AND local_state = 'present'", evicted[0].0, evicted[1].0)).await,
        2
    );
    // Clips in a sequence are not evicted again.
    let plan = b
        .storage_plan(&Config::load_or_init(&cfg).unwrap(), true)
        .await
        .unwrap();
    assert!(
        plan.next
            .iter()
            .all(|c| !evicted.iter().any(|e| e.0 == c.clip_id)),
        "{plan:?}"
    );
    svc.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn real_fixture_editing_signals() {
    let Some(fx) = std::env::var_os("DAILIES_FIXTURES") else {
        eprintln!("DAILIES_FIXTURES not set; skipping");
        return;
    };
    if !have(&[Sidecar::ExifTool, Sidecar::Ffprobe, Sidecar::Ffmpeg]) {
        eprintln!("exiftool/ffprobe/ffmpeg not found; skipping");
        return;
    }
    let card = PathBuf::from(fx).join("pocket4p-2026-11-24");
    let home = directories::UserDirs::new().unwrap().home_dir().to_owned();
    // Read-only use of the installed models and LUTs (like the other real-card tests).
    let models = home.join("DailiesLibrary").join("models");
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("cfg");
    std::fs::create_dir_all(&cfg).unwrap();
    let lib = dir.path().join("lib");
    let toml = format!(
        "library_root = {:?}\ntimezone = \"America/Los_Angeles\"\n[ingest]\nauto_detect = false\n[models]\ndir = {:?}\n[vision]\nvlm_model = \"none/not-installed.gguf\"\n",
        lib.to_str().unwrap(),
        models.to_str().unwrap()
    );
    std::fs::write(cfg.join("config.toml"), toml).unwrap();
    std::fs::create_dir_all(lib.join("luts")).unwrap();
    if let Ok(rd) = std::fs::read_dir(home.join("DailiesLibrary").join("luts")) {
        for e in rd.flatten().filter(|e| e.path().is_file()) {
            std::fs::copy(e.path(), lib.join("luts").join(e.file_name())).unwrap();
        }
    }
    let svc = Service::start(start_opts(&cfg)).await.unwrap();
    let t0 = Instant::now();
    let s = svc.ingest().ingest_path(&card, false).await.unwrap();
    svc.scheduler()
        .wait_idle(Duration::from_secs(3600))
        .await
        .unwrap();
    eprintln!(
        "real card: {} clips ready in {:?}",
        s.clips_new,
        t0.elapsed()
    );
    let cfgv = svc.config().clone();
    let clips: Vec<(i64, String, Option<f64>, String)> = sqlx::query_as(
        "SELECT id, original_name, duration_s, color_profile FROM clips ORDER BY original_name",
    )
    .fetch_all(svc.db().pool())
    .await
    .unwrap();
    eprintln!(
        "| clip | profile | s | quality mean | flagged seconds | gimbal max °/s | words | pauses ≥0.3 s | laughter | applause | took |"
    );
    let mut total = Duration::ZERO;
    for (id, name, dur, profile) in &clips {
        let t = Instant::now();
        let q = dailies_edit::signals::quality(svc.db(), svc.library(), &cfgv, *id)
            .await
            .unwrap();
        let ev = dailies_edit::signals::sound_events(svc.db(), svc.library(), &cfgv, *id)
            .await
            .unwrap();
        let took = t.elapsed();
        total += took;
        let ws = dailies_edit::signals::words(svc.db(), *id).await.unwrap();
        let mean = q.windows.iter().map(|w| w.score).sum::<f32>() / q.windows.len().max(1) as f32;
        let mut flags: std::collections::BTreeMap<String, usize> = Default::default();
        for w in &q.windows {
            for f in &w.flags {
                *flags.entry(f.clone()).or_default() += 1;
            }
        }
        let gmax = q
            .windows
            .iter()
            .filter_map(|w| w.gimbal_dps)
            .fold(0f32, f32::max);
        let short = name.trim_start_matches("DJI_").trim_end_matches("_D.MP4");
        eprintln!(
            "| {short} | {profile} | {:.1} | {mean:.2} | {flags:?} | {gmax:.0} | {} | {} | {} | {} | {:.1} s |",
            dur.unwrap_or(0.0),
            ws.len(),
            dailies_edit::signals::gaps(&ws, dur.unwrap_or(0.0), 0.3).len(),
            ev.iter()
                .filter(|e| e.kind == "laughter")
                .map(|e| format!("{:.1}-{:.1}", e.t0, e.t1))
                .collect::<Vec<_>>()
                .join(" "),
            ev.iter()
                .filter(|e| e.kind == "applause")
                .map(|e| format!("{:.1}-{:.1}", e.t0, e.t1))
                .collect::<Vec<_>>()
                .join(" "),
            took.as_secs_f64()
        );
        // Every clip with a proxy gets a quality judgement for every second.
        assert!(!q.windows.is_empty());
        // Second call is cached.
        let t = Instant::now();
        dailies_edit::signals::quality(svc.db(), svc.library(), &cfgv, *id)
            .await
            .unwrap();
        let cached = t.elapsed();
        if cached > Duration::from_millis(500) {
            let row: Option<(String, String)> = sqlx::query_as(
                "SELECT version, substr(json, 1, 400) FROM edit_signals WHERE clip_id = ?1 AND kind = 'quality'",
            )
            .bind(id)
            .fetch_optional(svc.db().pool())
            .await
            .unwrap();
            let quats: Vec<(f64, Option<String>)> =
                sqlx::query_as("SELECT t, gimbal_quat FROM telemetry WHERE clip_id = ?1 LIMIT 3")
                    .bind(id)
                    .fetch_all(svc.db().pool())
                    .await
                    .unwrap();
            panic!(
                "not cached ({cached:?}): {row:?}; telemetry {quats:?}; first window {:?}",
                q.windows.first()
            );
        }
    }
    eprintln!("signals for {} clips: {:?}", clips.len(), total);
    let ids: Vec<i64> = clips.iter().map(|c| c.0).collect();
    let vectors = n(
        &svc,
        "SELECT count(*) FROM vec.vec_tables WHERE kind = 'segment_image'",
    )
    .await;
    for thr in [0.80f32, 0.85, 0.90, 0.95] {
        let g = dailies_edit::signals::duplicate_groups(svc.db(), &ids, thr)
            .await
            .unwrap();
        let names: Vec<Vec<String>> = g
            .iter()
            .map(|g| {
                g.iter()
                    .map(|(c, s)| {
                        let n = &clips.iter().find(|x| x.0 == *c).unwrap().1;
                        format!(
                            "{}({s:.3})",
                            n.trim_start_matches("DJI_2026112")
                                .trim_end_matches("_D.MP4")
                        )
                    })
                    .collect()
            })
            .collect();
        eprintln!("near-duplicate groups at {thr}: {names:?}");
    }
    if vectors == 0 {
        eprintln!("no SigLIP vectors (model not installed): near duplicates not measured");
    }
    // Cut suggestions on the speech clip (0017 says "microphone").
    let c17 = clips.iter().find(|c| c.1.contains("_0017_")).unwrap();
    let ws = dailies_edit::signals::words(svc.db(), c17.0).await.unwrap();
    if !ws.is_empty() {
        let q = dailies_edit::signals::quality(svc.db(), svc.library(), &cfgv, c17.0)
            .await
            .unwrap();
        let mid = ws[ws.len() / 2].clone();
        let s = dailies_edit::signals::suggest(
            Some(&q),
            &ws,
            c17.2.unwrap_or(0.0),
            (mid.t0 + mid.t1) / 2.0,
            c17.2.unwrap_or(0.0),
            Some(4.0),
        );
        eprintln!(
            "0017 cut from mid-word {:.2} ({}): {s:?}",
            (mid.t0 + mid.t1) / 2.0,
            mid.word
        );
        assert!(dailies_edit::signals::inside_word(&ws, s.t0, 0.0).is_none());
        assert!(dailies_edit::signals::inside_word(&ws, s.t1, 0.0).is_none());
    }
    // A draft render of three clips from the proxies.
    let (seq, _) = sequences::create_sequence(svc.db(), "Real draft", None, Actor::Ui)
        .await
        .unwrap();
    let pick: Vec<i64> = clips
        .iter()
        .filter(|c| c.1.contains("_0002_") || c.1.contains("_0011_") || c.1.contains("_0017_"))
        .map(|c| c.0)
        .collect();
    sequences::add_items(
        svc.db(),
        seq,
        &pick
            .iter()
            .map(|c| NewItem {
                clip_id: *c,
                t0: Some(0.0),
                t1: Some(3.0),
                note: None,
            })
            .collect::<Vec<_>>(),
        None,
        Actor::Ui,
    )
    .await
    .unwrap();
    let mut req = dailies_edit::RenderRequest::new(seq);
    req.source = dailies_edit::Source::Draft;
    req.captions = true;
    req.crossfade_s = 0.5;
    req.out_dir = Some(dir.path().join("out"));
    let t = Instant::now();
    let o = svc.editor().render(&req).await.unwrap();
    eprintln!("draft render in {:?}: {}", t.elapsed(), o.detail);
    assert_eq!(o.state, "done", "{o:?}");
    svc.shutdown().await;
}
