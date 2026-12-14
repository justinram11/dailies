//! P2-T2 acceptance on the synthetic fake card (`tests/fixtures/fake-card`, built by
//! `scripts/make-fake-card.sh`): cheap skip, dedup, interruption, not
//! enough space, corrupted copy caught and retried, and the card never being touched.
//! Needs ExifTool and ffprobe (found like any sidecar); skips cleanly without them.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use dailies_core::sidecar::{self, Sidecar, exiftool::ExifTool};
use dailies_core::{Config, Db, Library};
use dailies_ingest::copy::{Faults, xxh3_file};
use dailies_ingest::ingest::{self, IngestError};
use dailies_ingest::source::DjiPocket4Pro;
use dailies_ingest::timing::Zone;
use dailies_ingest::{IngestEvent, IngestSettings, Ingestor, Tools, VolumeInfo};
use sqlx::Row;
use tokio::sync::broadcast;

fn fake_card() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-card")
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

/// `(relative path → (size, mtime, xxh3))` of every file under `root`.
fn snapshot(root: &Path) -> BTreeMap<String, (u64, std::time::SystemTime, String)> {
    let mut out = BTreeMap::new();
    fn walk(
        root: &Path,
        dir: &Path,
        out: &mut BTreeMap<String, (u64, std::time::SystemTime, String)>,
    ) {
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(root, &p, out);
            } else {
                let m = std::fs::metadata(&p).unwrap();
                let rel = p.strip_prefix(root).unwrap().to_string_lossy().into_owned();
                out.insert(
                    rel,
                    (m.len(), m.modified().unwrap(), xxh3_file(&p).unwrap().0),
                );
            }
        }
    }
    walk(root, root, &mut out);
    out
}

struct Env {
    _dir: tempfile::TempDir,
    card: PathBuf,
    lib: Library,
    db: Db,
    ing: Ingestor,
    rx: broadcast::Receiver<IngestEvent>,
}

/// The import zone is pinned (not `auto`) so local days never depend on the machine zone.
async fn env() -> Option<Env> {
    env_in("America/Los_Angeles").await
}

async fn env_in(zone: &str) -> Option<Env> {
    let cfg = Config::default();
    let (Ok(et), Ok(fp)) = (
        sidecar::locate(Sidecar::ExifTool, &cfg),
        sidecar::locate(Sidecar::Ffprobe, &cfg),
    ) else {
        eprintln!("exiftool/ffprobe not found; skipping");
        return None;
    };
    let ffmpeg = sidecar::locate(Sidecar::Ffmpeg, &cfg).ok();
    let dir = tempfile::tempdir().unwrap();
    let card = dir.path().join("card");
    copy_tree(&fake_card(), &card);
    let lib = Library::new(dir.path().join("lib"));
    lib.create_tree().unwrap();
    let db = Db::open(&lib).await.unwrap();
    let (tx, rx) = broadcast::channel(4096);
    let ing = Ingestor {
        db: db.clone(),
        library: lib.clone(),
        tools: Tools {
            exiftool: Arc::new(ExifTool::new(et)),
            ffprobe: fp,
            ffmpeg,
        },
        settings: IngestSettings {
            zone: Zone::parse(zone).unwrap(),
            ..Default::default()
        },
        faults: Arc::new(Faults::default()),
        events: tx,
    };
    Some(Env {
        _dir: dir,
        card,
        lib,
        db,
        ing,
        rx,
    })
}

impl Env {
    fn volume(&self) -> VolumeInfo {
        VolumeInfo {
            root: self.card.clone(),
            label: Some("Pocket4P".into()),
            serial: Some("31E1D9D7".into()),
            filesystem: Some("exFAT".into()),
        }
    }
    async fn run(&self) -> Result<ingest::IngestSummary, IngestError> {
        self.ing
            .ingest(&self.volume(), &DjiPocket4Pro, &|_| {})
            .await
    }
    async fn count(&self, sql: &str) -> i64 {
        sqlx::query_scalar(sql)
            .fetch_one(self.db.pool())
            .await
            .unwrap()
    }
    /// Every catalogued file exists and still hashes to its recorded xxh3.
    async fn verify_catalogue(&self) {
        let rows = sqlx::query("SELECT path, xxh3, size, md5 FROM clip_files")
            .fetch_all(self.db.pool())
            .await
            .unwrap();
        for r in rows {
            let path: String = r.get("path");
            let abs = self.lib.join_relative(&path).unwrap();
            let (x, size) = xxh3_file(&abs).unwrap();
            assert_eq!(Some(x), r.get::<Option<String>, _>("xxh3"), "{path}");
            assert_eq!(size as i64, r.get::<i64, _>("size"), "{path}");
            assert_eq!(r.get::<Option<String>, _>("md5").map(|m| m.len()), Some(32));
        }
    }
    fn no_part_files(&self) {
        fn walk(d: &Path) {
            for e in std::fs::read_dir(d).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(&p);
                } else {
                    assert!(!p.to_string_lossy().ends_with(".part"), "leftover {p:?}");
                }
            }
        }
        walk(self.lib.root());
    }
}

#[tokio::test]
async fn ingests_fake_card_end_to_end_then_cheap_skips() {
    let Some(mut e) = env().await else { return };
    let before = snapshot(&e.card);
    let s = e.run().await.unwrap();
    assert_eq!(s.state, "done");
    assert_eq!(s.clips_new, 5, "{s:?}");
    assert_eq!(s.files_unclassified, 3);
    // 5 originals + LRF/THM/SCR + AAC + 3 loose files.
    assert_eq!(s.files_copied, 12, "{s:?}");
    assert_eq!(s.files_dup, 0);
    assert_eq!(s.days, vec!["2026-11-24".to_owned()]);
    assert_eq!(snapshot(&e.card), before, "the card is never modified");
    e.verify_catalogue().await;
    e.no_part_files();
    assert_eq!(
        e.count("SELECT count(*) FROM clip_files WHERE clip_id IS NULL")
            .await,
        3
    );

    #[derive(sqlx::FromRow, Debug)]
    struct C {
        original_name: String,
        color_profile: String,
        color_profile_source: String,
        color_profile_raw: Option<String>,
        time_source: String,
        time_flag: Option<String>,
        local_date: String,
        start_utc: i64,
        slowmo_factor: Option<f64>,
        capture_fps: Option<f64>,
        width: Option<i64>,
        serial: Option<String>,
    }
    let clips: Vec<C> = sqlx::query_as("SELECT * FROM clips ORDER BY start_utc")
        .fetch_all(e.db.pool())
        .await
        .unwrap();
    let by = |n: &str| clips.iter().find(|c| c.original_name.contains(n)).unwrap();
    let c2 = by("_0002_");
    assert_eq!(
        (c2.color_profile.as_str(), c2.color_profile_source.as_str()),
        ("dlog", "metadata")
    );
    assert_eq!(c2.time_source, "synced");
    assert_eq!(c2.start_utc, 1_795_564_351_000, "2026-11-24T23:52:31Z");
    assert_eq!(c2.serial.as_deref(), Some("FAKE0001"));
    assert_eq!(c2.width, Some(64));
    let c3 = by("_0003_");
    assert_eq!(c3.color_profile, "hlg");
    assert_eq!(c3.time_source, "unsynced_assumed");
    assert_eq!(c3.time_flag.as_deref(), Some("check"));
    assert_eq!(
        c3.start_utc, 1_795_564_800_000,
        "16:00 PST = 2026-11-25T00:00Z"
    );
    assert_eq!(c3.local_date, "2026-11-24");
    let c12 = by("_0012_");
    assert_eq!(c12.slowmo_factor, Some(4.0), "4 s of video over 1 s of AAC");
    assert!((c12.capture_fps.unwrap() - 119.88).abs() < 0.01);
    let c4 = by("_0004_");
    assert_eq!(c4.color_profile_source, "heuristic", "no tag: unconfirmed");
    let c5 = by("_0005_");
    assert_eq!(c5.color_profile, "unknown");
    assert_eq!(
        c5.color_profile_raw.as_deref(),
        Some("D-Log3"),
        "unknown tag kept raw"
    );
    assert!(s.warnings.iter().any(|w| w.contains("D-Log3")));
    // Originals keep their names in the day folder; the AAC sits next to its clip.
    for f in [
        "originals/2026/2026-11-24/DJI_20261125075231_0002_D.MP4",
        "originals/2026/2026-11-24/DJI_20261125075231_0002_D.THM",
        "originals/2026/2026-11-24/DJI_20261125083101_0012_D.AAC",
    ] {
        assert!(e.lib.root().join(f).is_file(), "{f}");
    }
    // File times preserved.
    let src = std::fs::metadata(e.card.join("DCIM/DJI_001/DJI_20261125075231_0002_D.MP4"))
        .unwrap()
        .modified()
        .unwrap();
    let dst = std::fs::metadata(
        e.lib
            .root()
            .join("originals/2026/2026-11-24/DJI_20261125075231_0002_D.MP4"),
    )
    .unwrap()
    .modified()
    .unwrap();
    assert_eq!(src, dst);
    let mixed: i64 = e.count("SELECT mixed_sync FROM cards").await;
    assert_eq!(mixed, 1, "the card mixes synced and unsynced clips");

    // Events: started, progress, finished.
    // Progress carries the phase (the window's import indicator shows "verifying") and
    // the clip count, which reaches the total once every recording is copied and verified.
    let mut kinds = Vec::new();
    let mut phases = std::collections::BTreeSet::new();
    let mut last_clips = None;
    while let Ok(ev) = e.rx.try_recv() {
        kinds.push(match ev {
            IngestEvent::Started { .. } => "started",
            IngestEvent::Progress {
                phase,
                clips_done,
                clips_total,
                ..
            } => {
                phases.insert(phase);
                last_clips = Some((clips_done, clips_total));
                "progress"
            }
            IngestEvent::Finished { .. } => "finished",
            _ => "other",
        });
    }
    assert_eq!(kinds.first(), Some(&"started"));
    assert_eq!(kinds.last(), Some(&"finished"));
    assert!(kinds.contains(&"progress"));
    assert!(
        phases.contains("copying") && phases.contains("verifying"),
        "{phases:?}"
    );
    assert_eq!(last_clips, Some((5, 5)));

    // Re-insert: nothing new, and no card file is even read (reads would now fail).
    e.ing
        .faults
        .fail_source_after_bytes
        .store(1, Ordering::SeqCst);
    let t = std::time::Instant::now();
    let s2 = e.run().await.unwrap();
    assert_eq!(s2.clips_new, 0);
    assert_eq!(s2.files_copied, 0);
    assert_eq!(s2.files_skipped, 12);
    assert_eq!(s2.clips_existing, 5);
    assert!(t.elapsed().as_secs() < 5, "cheap skip is fast");
    assert_eq!(e.count("SELECT count(*) FROM clips").await, 5);
    assert_eq!(e.count("SELECT count(*) FROM cards").await, 1, "same card");
}

/// The same card under two pinned import zones (P2-T5): the day buckets, stored offsets
/// and the instant of the unsynced clip follow the configured zone, never the machine's.
#[tokio::test]
async fn import_zone_decides_days_whatever_the_machine_zone() {
    for (zone, days, off, start_0003, date_0002) in [
        (
            "America/Los_Angeles",
            &["2026-11-24"][..],
            -480,
            1_795_564_800_000, // 16:00 PST = 2026-11-25T00:00Z
            "2026-11-24",
        ),
        (
            "Asia/Taipei",
            &["2026-11-24", "2026-11-25"][..],
            480,
            1_795_507_200_000, // 16:00 CST (+8) = 2026-11-24T08:00Z
            "2026-11-25",
        ),
    ] {
        let Some(e) = env_in(zone).await else { return };
        let s = e.run().await.unwrap();
        assert_eq!(s.days, days, "{zone}");
        let rows: Vec<(String, i64, i64, String)> =
            sqlx::query_as("SELECT original_name, start_utc, tz_offset_min, local_date FROM clips")
                .fetch_all(e.db.pool())
                .await
                .unwrap();
        assert_eq!(rows.len(), 5, "{zone}");
        assert!(rows.iter().all(|r| r.2 == off), "{zone}: {rows:?}");
        let get = |n: &str| rows.iter().find(|r| r.0.contains(n)).unwrap();
        // Unsynced (filename == creation): wall clock read in the import zone.
        assert_eq!(get("_0003_").1, start_0003, "{zone}");
        assert_eq!(get("_0003_").3, "2026-11-24", "{zone}");
        // Synced: the instant is fixed (23:52:31Z); only the day bucket moves.
        assert_eq!(get("_0002_").1, 1_795_564_351_000, "{zone}");
        assert_eq!(get("_0002_").3, date_0002, "{zone}");
        // The originals folder follows the day bucket.
        for d in days {
            assert!(
                e.lib.originals_dir(d.parse().unwrap()).is_dir(),
                "{zone}: {d}"
            );
        }
    }
}

#[tokio::test]
async fn renamed_copies_are_deduplicated() {
    let Some(e) = env().await else { return };
    e.run().await.unwrap();
    // The same clip under another name, imported as a plain folder.
    let other = e.card.parent().unwrap().join("renamed");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::copy(
        e.card.join("DCIM/DJI_001/DJI_20261125075231_0002_D.MP4"),
        other.join("DJI_20261125075231_0099_D.MP4"),
    )
    .unwrap();
    let s = e
        .ing
        .ingest(&VolumeInfo::folder(&other), &DjiPocket4Pro, &|_| {})
        .await
        .unwrap();
    assert_eq!(s.clips_new, 0);
    assert_eq!(s.files_dup, 1);
    assert_eq!(s.files_copied, 0);
    assert_eq!(e.count("SELECT count(*) FROM clips").await, 5);

    // "Verify card fully": every file is hashed again; all are recognised by content.
    let mut ing2 = Ingestor {
        settings: IngestSettings {
            verify_full: true,
            ..e.ing.settings.clone()
        },
        db: e.db.clone(),
        library: e.lib.clone(),
        tools: e.ing.tools.clone(),
        faults: Arc::new(Faults::default()),
        events: e.ing.events.clone(),
    };
    ing2.settings.copy_attempts = 1;
    let s = ing2
        .ingest(&e.volume(), &DjiPocket4Pro, &|_| {})
        .await
        .unwrap();
    assert_eq!(s.clips_new, 0);
    assert_eq!(s.files_copied, 0);
    assert_eq!(s.files_dup, 12, "every file recognised by content");
    assert_eq!(e.count("SELECT count(*) FROM clip_files").await, 12);
}

#[tokio::test]
async fn pulled_card_is_resumed_on_next_insert() {
    let Some(e) = env().await else { return };
    // The card "disappears" partway through.
    e.ing
        .faults
        .fail_source_after_bytes
        .store(40_000, Ordering::SeqCst);
    let r = e.run().await;
    assert!(matches!(r, Err(IngestError::SourceLost(_))), "{r:?}");
    let state: String = sqlx::query_scalar("SELECT state FROM ingests ORDER BY id DESC LIMIT 1")
        .fetch_one(e.db.pool())
        .await
        .unwrap();
    assert_eq!(state, "interrupted");
    e.no_part_files();
    let partial = e.count("SELECT count(*) FROM clips").await;
    assert!(partial < 5, "stopped early ({partial} clips)");
    e.verify_catalogue().await;

    // Plugged back in: picks up where it stopped, nothing duplicated.
    e.ing
        .faults
        .fail_source_after_bytes
        .store(0, Ordering::SeqCst);
    let s = e.run().await.unwrap();
    assert_eq!(s.state, "done");
    assert_eq!(e.count("SELECT count(*) FROM clips").await, 5);
    assert_eq!(e.count("SELECT count(*) FROM clip_files").await, 12);
    e.verify_catalogue().await;
    e.no_part_files();
}

#[tokio::test]
async fn file_on_disk_but_not_catalogued_is_adopted() {
    let Some(e) = env().await else { return };
    // A previous run died between the rename and the DB insert.
    let dest = e
        .lib
        .root()
        .join("originals/2026/2026-11-24/DJI_20261125075231_0002_D.MP4");
    std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
    std::fs::copy(
        e.card.join("DCIM/DJI_001/DJI_20261125075231_0002_D.MP4"),
        &dest,
    )
    .unwrap();
    // And a different file squats on another clip's name.
    let squat = dest.with_file_name("DJI_20261124160000_0003_D.MP4");
    std::fs::write(&squat, b"not the same bytes").unwrap();
    let s = e.run().await.unwrap();
    assert_eq!(s.files_adopted, 1);
    assert_eq!(s.clips_new, 5);
    let p: String = sqlx::query_scalar(
        "SELECT path FROM clip_files WHERE name = 'DJI_20261124160000_0003_D.MP4'",
    )
    .fetch_one(e.db.pool())
    .await
    .unwrap();
    assert_eq!(
        p,
        "originals/2026/2026-11-24/DJI_20261124160000_0003_D~2.MP4"
    );
    assert_eq!(
        std::fs::read(&squat).unwrap(),
        b"not the same bytes",
        "never overwritten"
    );
    e.verify_catalogue().await;
}

#[tokio::test]
async fn not_enough_space_pauses_without_copying() {
    let Some(mut e) = env().await else { return };
    let (free, _) = dailies_ingest::copy::disk_space(e.lib.root()).unwrap();
    e.ing.settings.reserve_bytes = free; // can never fit
    let before = snapshot(&e.card);
    let s = e.run().await.unwrap();
    assert_eq!(s.state, "paused_space");
    assert_eq!(s.files_copied, 0);
    assert_eq!(e.count("SELECT count(*) FROM clips").await, 0);
    assert_eq!(snapshot(&e.card), before);
    let mut paused = None;
    while let Ok(ev) = e.rx.try_recv() {
        if let IngestEvent::PausedForSpace { message, .. } = ev {
            paused = Some(message);
        }
    }
    let msg = paused.expect("paused event");
    assert!(msg.contains("Not enough space"), "{msg}");
    // Space freed up: the next insert imports everything.
    e.ing.settings.reserve_bytes = 0;
    assert_eq!(e.run().await.unwrap().clips_new, 5);
}

#[tokio::test]
async fn corrupted_copy_is_caught_and_retried() {
    let Some(e) = env().await else { return };
    e.ing.faults.corrupt_next_writes.store(2, Ordering::SeqCst);
    let s = e.run().await.unwrap();
    assert_eq!(s.copy_retries, 2);
    assert_eq!(s.clips_new, 5);
    e.verify_catalogue().await;
    // A copy that never verifies fails the run rather than cataloguing bad bytes.
    let Some(e) = env().await else { return };
    e.ing
        .faults
        .corrupt_next_writes
        .store(1000, Ordering::SeqCst);
    assert!(e.run().await.is_err());
    assert_eq!(e.count("SELECT count(*) FROM clip_files").await, 0);
    e.no_part_files();
}

#[tokio::test]
async fn card_corrections_and_color_override() {
    let Some(e) = env().await else { return };
    let s = e.run().await.unwrap();
    let card = s.card_id;
    // Travel: the card was shot in India. Unsynced clips are reinterpreted, synced ones
    // keep their instant but move to the new display zone.
    ingest::set_card_zone(&e.db, card, Some("Asia/Kolkata"), &e.ing.settings.zone)
        .await
        .unwrap();
    let (start, off, date): (i64, i64, String) = sqlx::query_as(
        "SELECT start_utc, tz_offset_min, local_date FROM clips WHERE original_name LIKE '%_0003_%'",
    )
    .fetch_one(e.db.pool())
    .await
    .unwrap();
    assert_eq!(off, 330);
    assert_eq!(start, 1_795_516_200_000, "16:00 IST");
    assert_eq!(date, "2026-11-24");
    let (start2, date2): (i64, String) = sqlx::query_as(
        "SELECT start_utc, local_date FROM clips WHERE original_name LIKE '%_0002_%'",
    )
    .fetch_one(e.db.pool())
    .await
    .unwrap();
    assert_eq!(start2, 1_795_564_351_000);
    assert_eq!(date2, "2026-11-25", "05:22 IST on the 25th");

    // The camera clock was an hour slow: shift the card.
    let n = ingest::shift_card_times(&e.db, card, 3_600_000)
        .await
        .unwrap();
    assert_eq!(n, 5);
    let src: Vec<String> = sqlx::query_scalar("SELECT DISTINCT time_source FROM clips")
        .fetch_all(e.db.pool())
        .await
        .unwrap();
    assert_eq!(src, vec!["user".to_owned()]);

    // Colour override for a day (batch), invalidating colour-dependent outputs.
    let ids = ingest::clips_where(&e.db, Some(card), None).await.unwrap();
    sqlx::query("INSERT INTO stage_outputs (clip_id, stage, pipeline_version, produced_at) VALUES (?1, 'thumbs', 'v1', 0)")
        .bind(ids[0])
        .execute(e.db.pool())
        .await
        .unwrap();
    ingest::set_color_profile(&e.db, &ids, dailies_ingest::color::Profile::Dlog2)
        .await
        .unwrap();
    assert_eq!(
        e.count("SELECT count(*) FROM clips WHERE color_profile = 'dlog2' AND color_profile_source = 'user'").await,
        5
    );
    assert_eq!(
        e.count("SELECT count(*) FROM stage_outputs WHERE stage = 'thumbs'")
            .await,
        0
    );
}
