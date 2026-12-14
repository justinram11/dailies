//! P10-T5: library integrity check (hash audit, missing files, orphans, PRAGMA checks) and
//! the diagnostics bundle (secrets redacted; no media, face crops, transcripts, captions
//! or names), on the fake card ingested into a temp library.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use dailies_core::Config;
use dailies_core::sidecar::{self, Sidecar};
use dailies_service::diagnostics::{self, BundleInputs};
use dailies_service::integrity::{self, IntegrityOptions};
use dailies_service::{IngestEvent, Service, ServiceOptions};

fn tools_present() -> bool {
    let c = Config::default();
    [Sidecar::ExifTool, Sidecar::Ffprobe, Sidecar::Ffmpeg]
        .iter()
        .all(|s| sidecar::locate(*s, &c).is_ok())
}

fn fake_card() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../dailies-ingest/tests/fixtures/fake-card")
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

const CLIENT_ID: &str = "987654321-abcsecretproject.apps.googleusercontent.com";
const CLIENT_SECRET: &str = "GOCSPX-SuperSecretClientValue";
const ACCESS: &str = "ya29.SecretAccessTokenValue";
const REFRESH: &str = "1//SecretRefreshTokenValue";
const TRANSCRIPT: &str = "purple elephant whispered line";
const CAPTION: &str = "zebra standing on a red kayak";
const PERSON: &str = "Aunt Petunia Testname";

async fn library(dir: &Path) -> (Service, PathBuf) {
    let cfg_dir = dir.join("cfg");
    std::fs::create_dir_all(cfg_dir.join("rclone")).unwrap();
    std::fs::write(
        cfg_dir.join("config.toml"),
        format!(
            "library_root = {:?}\ntimezone = \"America/Los_Angeles\"\n[ingest]\nauto_detect = false\n[backup]\nclient_id = \"{CLIENT_ID}\"\n",
            dir.join("lib").to_str().unwrap()
        ),
    )
    .unwrap();
    std::fs::write(
        cfg_dir.join("rclone/rclone.conf"),
        format!(
            "[dailies-gdrive]\ntype = drive\nclient_id = {CLIENT_ID}\nclient_secret = {CLIENT_SECRET}\nscope = drive.file\ntoken = {{\"access_token\":\"{ACCESS}\",\"token_type\":\"Bearer\",\"refresh_token\":\"{REFRESH}\",\"expiry\":\"2026-11-25T10:00:00Z\"}}\n"
        ),
    )
    .unwrap();
    let card = dir.join("Pocket4P");
    copy_tree(&fake_card(), &card);
    let mut o = ServiceOptions::new(&cfg_dir);
    o.http_port = Some(0);
    let svc = Service::start(o).await.unwrap();
    let mut rx = svc.subscribe_ingest();
    svc.ingest().request(&card, false).unwrap();
    loop {
        match tokio::time::timeout(Duration::from_secs(120), rx.recv()).await {
            Ok(Ok(IngestEvent::Ready { .. })) => break,
            Ok(Ok(IngestEvent::Failed { error, .. })) => panic!("{error}"),
            Ok(_) => {}
            Err(_) => panic!("no Ready"),
        }
    }
    svc.scheduler()
        .wait_idle(Duration::from_secs(300))
        .await
        .unwrap();
    (svc, cfg_dir)
}

#[tokio::test]
async fn integrity_check_and_diagnostics_bundle() {
    if !tools_present() {
        eprintln!("exiftool/ffprobe/ffmpeg not found; skipping");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (svc, cfg_dir) = library(dir.path()).await;
    let lib = svc.library().clone();
    let db = svc.db().clone();

    // ---- integrity: a healthy library ----
    let quick = integrity::check(&db, &lib, IntegrityOptions { full: false }, &|_, _, _| {})
        .await
        .unwrap();
    assert!(quick.ok, "{quick:#?}");
    assert_eq!(quick.db_check, ["ok"]);
    assert_eq!(quick.bytes_hashed, 0);
    let full = integrity::check(&db, &lib, IntegrityOptions { full: true }, &|_, _, _| {})
        .await
        .unwrap();
    assert!(full.ok, "{full:#?}");
    assert!(full.bytes_hashed > 0);
    assert!(full.orphans.is_empty(), "{:?}", full.orphans);

    // Damage: a flipped byte (same size), a deleted LRF, a missing proxy, orphans.
    let (orig,): (String,) =
        sqlx::query_as("SELECT path FROM clip_files WHERE role = 'original' ORDER BY id LIMIT 1")
            .fetch_one(db.pool())
            .await
            .unwrap();
    let p = lib.join_relative(&orig).unwrap();
    let mut bytes = std::fs::read(&p).unwrap();
    let mid = bytes.len() / 2;
    bytes[mid] ^= 0xff;
    std::fs::write(&p, &bytes).unwrap();
    let (lrf,): (String,) =
        sqlx::query_as("SELECT path FROM clip_files WHERE role = 'lrf' ORDER BY id LIMIT 1")
            .fetch_one(db.pool())
            .await
            .unwrap();
    std::fs::remove_file(lib.join_relative(&lrf).unwrap()).unwrap();
    let (proxy,): (String,) =
        sqlx::query_as("SELECT path FROM clip_files WHERE role = 'proxy' ORDER BY id LIMIT 1")
            .fetch_one(db.pool())
            .await
            .unwrap();
    std::fs::remove_file(lib.join_relative(&proxy).unwrap()).unwrap();
    let stray = lib.root().join("originals/2026/2026-11-24/STRAY.MP4");
    std::fs::write(&stray, b"not catalogued").unwrap();
    std::fs::write(lib.root().join("proxies/99999.mp4"), b"x").unwrap();
    std::fs::create_dir_all(lib.root().join("frames/99999")).unwrap();
    std::fs::write(lib.root().join("frames/99999/face.jpg"), b"crop").unwrap();

    let quick = integrity::check(&db, &lib, IntegrityOptions { full: false }, &|_, _, _| {})
        .await
        .unwrap();
    assert!(!quick.ok);
    let probs: Vec<(&str, &str)> = quick
        .card_file_issues
        .iter()
        .map(|i| (i.path.as_str(), i.problem.as_str()))
        .collect();
    assert_eq!(
        probs,
        [(lrf.as_str(), "not on disk")],
        "a flipped byte needs the full check"
    );
    assert_eq!(quick.derived_missing.len(), 1);
    assert_eq!(quick.derived_missing[0].path, proxy);
    for o in [
        "originals/2026/2026-11-24/STRAY.MP4",
        "proxies/99999.mp4",
        "frames/99999/",
    ] {
        assert!(
            quick.orphans.iter().any(|x| x == o),
            "{o} in {:?}",
            quick.orphans
        );
    }
    let full = integrity::check(&db, &lib, IntegrityOptions { full: true }, &|_, _, _| {})
        .await
        .unwrap();
    assert!(
        full.card_file_issues
            .iter()
            .any(|i| i.path == orig && i.problem.contains("xxh3")),
        "{:#?}",
        full.card_file_issues
    );
    // Report only: nothing was deleted or "fixed".
    assert!(stray.exists() && lib.root().join("frames/99999/face.jpg").exists());
    assert!(integrity::last_report(&lib).is_some());

    // ---- diagnostics bundle ----
    let clip: i64 = sqlx::query_scalar("SELECT id FROM clips ORDER BY id LIMIT 1")
        .fetch_one(db.pool())
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO transcript_lines (clip_id, t0, t1, text, pipeline_version) VALUES (?1, 0, 1, ?2, 't')",
    )
    .bind(clip)
    .bind(TRANSCRIPT)
    .execute(db.pool())
    .await
    .unwrap();
    sqlx::query("UPDATE segments SET caption = ?1 WHERE clip_id = ?2")
        .bind(CAPTION)
        .bind(clip)
        .execute(db.pool())
        .await
        .unwrap();
    sqlx::query("INSERT INTO people (name, created_at) VALUES (?1, 0)")
        .bind(PERSON)
        .execute(db.pool())
        .await
        .unwrap();
    let api_token = svc.api_token().to_owned();
    let media_token = svc.media_token().to_owned();
    std::fs::write(
        lib.logs_dir().join("dailies.test-extra.log"),
        format!(
            "GET /media/proxies/1.mp4?token={media_token}&v=2 200\nAuthorization: Bearer {api_token}\nclient_secret={CLIENT_SECRET}\nordinary line\n"
        ),
    )
    .unwrap();
    std::fs::write(
        lib.logs_dir().join("whisper-server.log"),
        format!("loading model\nrequest with key {api_token}\n"),
    )
    .unwrap();

    let out = dir.path().join("out");
    let rep = diagnostics::export(
        &BundleInputs {
            config_dir: &cfg_dir,
            library: &lib,
            db: &db,
            app_version: "0.1.0-test",
            extra: serde_json::json!({"sidecars": {"ffmpeg": "9.0.2"}}),
        },
        &out,
    )
    .await
    .unwrap();
    assert!(rep.path.starts_with(&out) && rep.bytes > 0);
    let mut zip = zip::ZipArchive::new(std::fs::File::open(&rep.path).unwrap()).unwrap();
    let mut all = String::new();
    let mut names = Vec::new();
    for i in 0..zip.len() {
        let mut f = zip.by_index(i).unwrap();
        names.push(f.name().to_owned());
        let mut s = String::new();
        f.read_to_string(&mut s).unwrap();
        all.push_str(&format!("\n=== {}\n{s}", f.name()));
    }
    for want in [
        "config/config.toml",
        "config/rclone.conf",
        "versions.json",
        "db-stats.json",
        "integrity-last.json",
        "logs/dailies.test-extra.log",
        "logs/whisper-server.log",
        "README.txt",
    ] {
        assert!(
            names.iter().any(|n| n == want),
            "{want} missing from {names:?}"
        );
    }
    for n in &names {
        assert!(
            !(n.starts_with("frames")
                || n.starts_with("proxies")
                || n.starts_with("originals")
                || n.starts_with("audio")
                || n.starts_with("thumbs")
                || n.ends_with(".sqlite")
                || n.ends_with(".mp4")
                || n.ends_with(".jpg")
                || n.ends_with(".webp")),
            "media in the bundle: {n}"
        );
    }
    for secret in [
        CLIENT_ID,
        CLIENT_SECRET,
        ACCESS,
        REFRESH,
        &api_token,
        &media_token,
        TRANSCRIPT,
        CAPTION,
        PERSON,
    ] {
        assert!(
            !all.contains(secret),
            "{secret} leaked into the bundle:\n{all}"
        );
    }
    assert!(all.contains("ordinary line"), "logs are there");
    assert!(all.contains("(redacted)"));
    assert!(
        all.contains("\"ffmpeg\": \"9.0.2\""),
        "extra versions merged"
    );
    assert!(all.contains("transcript_lines"), "row counts only");
    svc.shutdown().await;
}
