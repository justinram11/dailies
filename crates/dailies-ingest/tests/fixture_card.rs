//! The Phase 2 exit check on the real card copy (`DAILIES_FIXTURES`, 2.2 GB, read-only):
//! ingest it into a temp library, run the `telemetry` stage, and check every clip.
//! Skips cleanly when `DAILIES_FIXTURES` is unset. Prints a per-clip table (`--nocapture`).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use dailies_core::sidecar::{self, Sidecar, exiftool::ExifTool};
use dailies_core::{Config, Db, Library};
use dailies_ingest::copy::Faults;
use dailies_ingest::source::{DjiPocket4Pro, SourceProfile};
use dailies_ingest::telemetry::TelemetryStage;
use dailies_ingest::timing::Zone;
use dailies_ingest::{IngestSettings, Ingestor, Tools, VolumeInfo};
use dailies_jobs::{Registry, Scheduler, SchedulerConfig};
use tokio::sync::broadcast;

#[derive(sqlx::FromRow, Debug)]
struct Row {
    original_name: String,
    color_profile: String,
    color_profile_source: String,
    time_source: String,
    time_flag: Option<String>,
    local_date: String,
    fps: f64,
    capture_fps: Option<f64>,
    slowmo_factor: Option<f64>,
    width: i64,
    height: i64,
    iso: Option<i64>,
    shutter: Option<String>,
    wb: Option<i64>,
    audio_setup: String,
    files: i64,
    samples: i64,
}

#[tokio::test(flavor = "multi_thread")]
async fn ingest_real_fixture_card() {
    let Some(root) = std::env::var_os("DAILIES_FIXTURES") else {
        eprintln!("DAILIES_FIXTURES not set; skipping");
        return;
    };
    let card = PathBuf::from(root).join("pocket4p-2026-11-24");
    let cfg = Config::default();
    let (Ok(et), Ok(fp)) = (
        sidecar::locate(Sidecar::ExifTool, &cfg),
        sidecar::locate(Sidecar::Ffprobe, &cfg),
    ) else {
        eprintln!("exiftool/ffprobe not found; skipping");
        return;
    };
    assert!(DjiPocket4Pro.detect(&card));

    let dir = tempfile::tempdir().unwrap();
    let lib = Library::new(dir.path().join("lib"));
    lib.create_tree().unwrap();
    let db = Db::open(&lib).await.unwrap();
    let (tx, _rx) = broadcast::channel(4096);
    let ing = Ingestor {
        db: db.clone(),
        library: lib.clone(),
        tools: Tools {
            exiftool: Arc::new(ExifTool::new(et)),
            ffprobe: fp,
            ffmpeg: sidecar::locate(Sidecar::Ffmpeg, &cfg).ok(),
        },
        settings: IngestSettings {
            zone: Zone::parse("America/Los_Angeles").unwrap(),
            ..Default::default()
        },
        faults: Arc::new(Faults::default()),
        events: tx,
    };
    let vol = VolumeInfo {
        root: card.clone(),
        label: Some("Pocket4P".into()),
        serial: Some("31E1D9D7".into()),
        filesystem: Some("exFAT".into()),
    };
    let t0 = Instant::now();
    let s = ing.ingest(&vol, &DjiPocket4Pro, &|_| {}).await.unwrap();
    let first_secs = t0.elapsed().as_secs_f64();
    eprintln!("first ingest: {s:#?}");
    assert_eq!(s.state, "done");
    assert_eq!(s.clips_new, 17, "0002–0018 (0001's MP4 is not on the card)");
    assert_eq!(s.files_unclassified, 1, "the orphan 0001 LRF");
    assert_eq!(s.files_dup, 0);
    // 17 MP4 + 14 LRF + 3 AAC + 17×(THM+SCR) + orphan LRF.
    assert_eq!(s.files_copied, 17 + 14 + 3 + 34 + 1);
    assert!(s.warnings.is_empty(), "{:?}", s.warnings);

    // Telemetry stage through the real reconciler/scheduler.
    let reg = Registry::new(vec![Arc::new(TelemetryStage)]).unwrap();
    let sched = Scheduler::start(
        db.clone(),
        lib.clone(),
        reg,
        SchedulerConfig::default(),
        dailies_jobs::power::system(),
    )
    .await
    .unwrap();
    sched.wait_idle(Duration::from_secs(600)).await.unwrap();
    sched.shutdown().await;

    let rows: Vec<Row> = sqlx::query_as(
        "SELECT c.original_name, c.color_profile, c.color_profile_source, c.time_source,
                c.time_flag, c.local_date, c.fps, c.capture_fps, c.slowmo_factor, c.width,
                c.height, c.iso, c.shutter, c.wb, c.audio_setup,
                (SELECT count(*) FROM clip_files f WHERE f.clip_id = c.id) AS files,
                (SELECT count(*) FROM telemetry t WHERE t.clip_id = c.id) AS samples
         FROM clips c ORDER BY c.start_utc",
    )
    .fetch_all(db.pool())
    .await
    .unwrap();
    eprintln!(
        "{:<31} {:<7} {:<9} {:<17} {:>7} {:>8} {:>5} {:>9} {:>4} {:>7} {:>5} {:>5} {:>4}",
        "clip",
        "profile",
        "source",
        "time",
        "fps",
        "capture",
        "slow",
        "size",
        "iso",
        "shutter",
        "wb",
        "files",
        "tel"
    );
    for r in &rows {
        eprintln!(
            "{:<31} {:<7} {:<9} {:<17} {:>7.3} {:>8.3} {:>5} {:>9} {:>4} {:>7} {:>5} {:>5} {:>4}",
            r.original_name,
            r.color_profile,
            r.color_profile_source,
            format!(
                "{}{}",
                r.time_source,
                r.time_flag
                    .as_deref()
                    .map(|f| format!("/{f}"))
                    .unwrap_or_default()
            ),
            r.fps,
            r.capture_fps.unwrap_or(0.0),
            r.slowmo_factor.unwrap_or(0.0),
            format!("{}x{}", r.width, r.height),
            r.iso.unwrap_or(0),
            r.shutter.as_deref().unwrap_or(""),
            r.wb.unwrap_or(0),
            r.files,
            r.samples
        );
    }
    assert_eq!(rows.len(), 17);
    for r in &rows {
        let n = &r.original_name;
        assert_eq!(r.color_profile_source, "metadata", "{n}");
        assert_eq!(r.time_source, "synced", "{n}");
        assert_eq!(r.local_date, "2026-11-24", "{n}");
        assert!(r.samples > 0, "{n} telemetry");
        assert_eq!(r.audio_setup, "unknown", "{n}: decided by P4-T1");
        assert!(
            r.iso.is_some() && r.shutter.is_some() && r.wb.is_some(),
            "{n}"
        );
        let expect_profile = match &n[19..23] {
            "0002" | "0003" | "0007" => "dlog",
            "0004" | "0005" | "0006" | "0010" => "dlog2",
            "0008" => "hlg",
            _ => "rec709",
        };
        assert_eq!(r.color_profile, expect_profile, "{n}");
        match &n[19..23] {
            "0011" | "0013" => {
                assert_eq!(r.slowmo_factor, Some(8.0), "{n}");
                assert!((r.capture_fps.unwrap() - 239.76).abs() < 0.01, "{n}");
                assert_eq!(r.files, 4, "{n}: MP4 + AAC + THM + SCR");
            }
            "0012" => {
                assert_eq!(r.slowmo_factor, Some(4.0), "{n}");
                assert!((r.capture_fps.unwrap() - 119.88).abs() < 0.01, "{n}");
                assert_eq!(r.files, 4, "{n}");
            }
            _ => {
                assert_eq!(r.slowmo_factor, Some(1.0), "{n}");
                assert_eq!(r.files, 4, "{n}: MP4 + LRF + THM + SCR");
            }
        }
    }
    // Telemetry is downsampled: ~2 per second, never per frame.
    let (samples, secs): (i64, f64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM telemetry), (SELECT sum(duration_s) FROM clips)",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert!(
        (samples as f64) < secs * 2.2 + 20.0,
        "{samples} samples for {secs} s"
    );

    // Re-insert: nothing re-read, done in seconds.
    let t1 = Instant::now();
    let s2 = ing.ingest(&vol, &DjiPocket4Pro, &|_| {}).await.unwrap();
    let again = t1.elapsed().as_secs_f64();
    eprintln!("first ingest {first_secs:.1} s, re-insert {again:.2} s");
    assert_eq!(s2.clips_new, 0);
    assert_eq!(s2.files_copied, 0);
    assert!(again < 5.0);
}
