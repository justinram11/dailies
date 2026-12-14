//! P11-T6: phone videos as a second source profile, on synthetic phone-like files (there is
//! no phone footage in the fixtures): an iPhone-style MOV (Apple QuickTime keys, GPS,
//! local creation date, portrait rotation) and a Pixel-style MP4 (Android keys, `©xyz`
//! GPS), written with ffmpeg + ExifTool into a temp folder. Checks the clip rows, the GPS
//! in the raw dump, the dedupe of a re-muxed copy (different bytes, same recording), the
//! cheap skip on a second look, and that photos / Live Photo motion are not imported.

use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use dailies_core::sidecar::{self, Sidecar, exiftool::ExifTool};
use dailies_core::{Config, Db, Library};
use dailies_ingest::copy::Faults;
use dailies_ingest::phone::PhoneVideos;
use dailies_ingest::timing::Zone;
use dailies_ingest::{IngestSettings, Ingestor, Tools, VolumeInfo};
use serde_json::Value;
use sqlx::Row;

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

/// Write the two synthetic phone videos (+ a photo and a Live Photo pair) into `dir`.
pub fn make_phone_folder(ffmpeg: &Path, exiftool: &Path, dir: &Path) {
    std::fs::create_dir_all(dir.join("2026/11")).unwrap();
    std::fs::create_dir_all(dir.join("Camera")).unwrap();
    let mov = dir.join("2026/11/IMG_0042.MOV");
    run(Command::new(ffmpeg)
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
            "-b:a",
            "64k",
            "-metadata",
            "creation_time=2026-11-21T18:15:30Z",
        ])
        .arg(&mov));
    run(Command::new(exiftool)
        .args([
            "-q",
            "-overwrite_original",
            "-Keys:Make=Apple",
            "-Keys:Model=iPhone 15 Pro",
            "-Keys:Software=18.1",
            "-Keys:CreationDate=2026:11:21 10:15:30-08:00",
            "-Keys:GPSCoordinates#=37.7749 -122.4194 12.5",
            "-Rotation=90",
        ])
        .arg(&mov));
    let mp4 = dir.join("Camera/PXL_20261122_090005123.mp4");
    run(Command::new(ffmpeg)
        .args([
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=320x180:r=30:d=3",
            "-f",
            "lavfi",
            "-i",
            "sine=f=500:d=3:sample_rate=48000",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-b:a",
            "64k",
            "-metadata",
            "creation_time=2026-11-22T09:00:05Z",
        ])
        .arg(&mp4));
    run(Command::new(exiftool)
        .args([
            "-q",
            "-overwrite_original",
            "-Keys:AndroidMake=Google",
            "-Keys:AndroidModel=Pixel 9",
            "-Keys:AndroidVersion=15",
            "-UserData:GPSCoordinates=48.8584 2.2945",
        ])
        .arg(&mp4));
    // A photo and a Live Photo (HEIC + short MOV with the same name): not imported.
    std::fs::write(dir.join("2026/11/IMG_0050.HEIC"), b"heic").unwrap();
    std::fs::copy(&mov, dir.join("2026/11/IMG_0050.MOV")).unwrap();
    for p in [
        mov,
        mp4,
        dir.join("2026/11/IMG_0050.HEIC"),
        dir.join("2026/11/IMG_0050.MOV"),
    ] {
        age(&p);
    }
}

struct Env {
    _dir: tempfile::TempDir,
    root: std::path::PathBuf,
    db: Db,
    ing: Ingestor,
    ffmpeg: std::path::PathBuf,
    exiftool: std::path::PathBuf,
}

async fn env() -> Option<Env> {
    let cfg = Config::default();
    let (Ok(et), Ok(fp), Ok(fm)) = (
        sidecar::locate(Sidecar::ExifTool, &cfg),
        sidecar::locate(Sidecar::Ffprobe, &cfg),
        sidecar::locate(Sidecar::Ffmpeg, &cfg),
    ) else {
        eprintln!("exiftool/ffprobe/ffmpeg not found; skipping");
        return None;
    };
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::new(dir.path().join("lib"));
    lib.create_tree().unwrap();
    let db = Db::open(&lib).await.unwrap();
    let (tx, _) = tokio::sync::broadcast::channel(1024);
    let ing = Ingestor {
        db: db.clone(),
        library: lib,
        tools: Tools {
            exiftool: Arc::new(ExifTool::new(et.clone())),
            ffprobe: fp,
            ffmpeg: Some(fm.clone()),
        },
        settings: IngestSettings {
            zone: Zone::parse("America/Los_Angeles").unwrap(),
            ..Default::default()
        },
        faults: Arc::new(Faults::default()),
        events: tx,
    };
    Some(Env {
        root: dir.path().join("Phone"),
        _dir: dir,
        db,
        ing,
        ffmpeg: fm,
        exiftool: et,
    })
}

fn vol(root: &Path) -> VolumeInfo {
    VolumeInfo {
        root: root.to_owned(),
        label: Some("Phone".into()),
        serial: None,
        filesystem: None,
    }
}

#[tokio::test]
async fn phone_videos_import_with_gps_and_dedupe() {
    let Some(e) = env().await else { return };
    make_phone_folder(&e.ffmpeg, &e.exiftool, &e.root);
    // A manual import of the folder detects it as phone videos.
    let p = dailies_ingest::source::detect(&e.root, true).unwrap();
    assert_eq!(p.id(), "phone");
    assert!(dailies_ingest::source::detect(&e.root, false).is_none());

    let s = e
        .ing
        .ingest(&vol(&e.root), &PhoneVideos::default(), &|_| {})
        .await
        .unwrap();
    assert_eq!(s.state, "done");
    assert_eq!(s.clips_new, 2, "{s:?}");
    assert_eq!(s.files_unclassified, 0, "photos are not copied");
    let rows = sqlx::query(
        "SELECT c.id, c.original_name, c.source_profile, c.camera_make, c.camera_model, c.start_utc,
                c.time_source, c.local_date, c.width, c.height, c.color_profile, c.audio_setup, m.json
         FROM clips c JOIN clip_raw_metadata m ON m.clip_id = c.id ORDER BY c.start_utc",
    )
    .fetch_all(e.db.pool())
    .await
    .unwrap();
    assert_eq!(rows.len(), 2);
    let iphone = &rows[0];
    assert_eq!(iphone.get::<String, _>("original_name"), "IMG_0042.MOV");
    assert_eq!(iphone.get::<String, _>("source_profile"), "phone");
    assert_eq!(
        iphone.get::<Option<String>, _>("camera_make").as_deref(),
        Some("Apple")
    );
    assert_eq!(
        iphone.get::<Option<String>, _>("camera_model").as_deref(),
        Some("iPhone 15 Pro")
    );
    // 2026-11-21T18:15:30Z, synced; 10:15 in Los Angeles → that local date.
    assert_eq!(iphone.get::<i64, _>("start_utc"), 1_795_284_930_000);
    assert_eq!(iphone.get::<String, _>("time_source"), "synced");
    assert_eq!(iphone.get::<String, _>("local_date"), "2026-11-21");
    // Portrait: stored 320x180 with a 90° rotation → shown 180x320.
    assert_eq!(
        (
            iphone.get::<i64, _>("width"),
            iphone.get::<i64, _>("height")
        ),
        (180, 320)
    );
    assert_eq!(iphone.get::<String, _>("color_profile"), "rec709");
    let raw: Value = serde_json::from_str(&iphone.get::<String, _>("json")).unwrap();
    assert_eq!(raw["phone"]["gps"]["lat"], 37.7749);
    assert_eq!(raw["phone"]["gps"]["lon"], -122.4194);
    assert_eq!(raw["phone"]["utc_offset_min"], -480);
    let pixel = &rows[1];
    assert_eq!(
        pixel.get::<Option<String>, _>("camera_make").as_deref(),
        Some("Google")
    );
    assert_eq!(
        pixel.get::<Option<String>, _>("camera_model").as_deref(),
        Some("Pixel 9")
    );
    let raw: Value = serde_json::from_str(&pixel.get::<String, _>("json")).unwrap();
    assert_eq!(raw["phone"]["gps"]["lat"], 48.8584);
    assert_eq!(raw["phone"]["gps"]["source"], "UserData:GPSCoordinates");

    // A second look at the same folder copies nothing (cheap skip).
    let again = e
        .ing
        .ingest(&vol(&e.root), &PhoneVideos::default(), &|_| {})
        .await
        .unwrap();
    assert_eq!((again.clips_new, again.files_copied), (0, 0), "{again:?}");

    // The same recordings re-muxed by another export (new bytes, new names) are not
    // imported again; a genuinely new video is.
    let other = e.root.parent().unwrap().join("Google Photos");
    std::fs::create_dir_all(&other).unwrap();
    run(Command::new(&e.ffmpeg)
        .args(["-v", "error", "-y", "-i"])
        .arg(e.root.join("2026/11/IMG_0042.MOV"))
        .args([
            "-map",
            "0",
            "-c",
            "copy",
            "-map_metadata",
            "0",
            "-movflags",
            "+faststart+use_metadata_tags",
        ])
        .arg(other.join("IMG_0042(1).MOV")));
    run(Command::new(&e.exiftool)
        .args(["-q", "-overwrite_original", "-tagsFromFile"])
        .arg(e.root.join("2026/11/IMG_0042.MOV"))
        .args(["-Keys:All", "-QuickTime:CreateDate"])
        .arg(other.join("IMG_0042(1).MOV")));
    run(Command::new(&e.ffmpeg)
        .args([
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=320x180:r=30:d=1.5",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-metadata",
            "creation_time=2026-11-23T12:00:00Z",
        ])
        .arg(other.join("VID_20261123_120000.mp4")));
    for f in ["IMG_0042(1).MOV", "VID_20261123_120000.mp4"] {
        age(&other.join(f));
    }
    let a = std::fs::read(e.root.join("2026/11/IMG_0042.MOV")).unwrap();
    let b = std::fs::read(other.join("IMG_0042(1).MOV")).unwrap();
    assert_ne!(a, b, "the re-muxed copy has different bytes");
    let s = e
        .ing
        .ingest(&vol(&other), &PhoneVideos::default(), &|_| {})
        .await
        .unwrap();
    assert_eq!(s.clips_new, 1, "{s:?}");
    assert_eq!(s.files_dup, 1, "{s:?}");
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM clips")
        .fetch_one(e.db.pool())
        .await
        .unwrap();
    assert_eq!(n, 3);
}
