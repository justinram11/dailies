//! P10-T3 in the service: "Reprocess library with new model" on a library whose originals
//! are evicted (only in the backup). The reprocessed stages read the proxy (D17), so they
//! complete without any original on disk and nothing is downloaded from the backup;
//! stages that read the original are refused.

use std::path::{Path, PathBuf};
use std::time::Duration;

use dailies_core::Config;
use dailies_core::db::now_ms;
use dailies_core::sidecar::{self, Sidecar};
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

async fn scalar(svc: &Service, sql: &str) -> i64 {
    sqlx::query_scalar(sql)
        .fetch_one(svc.db().pool())
        .await
        .unwrap()
}

#[tokio::test]
async fn reprocess_runs_on_evicted_clips_without_downloads() {
    if !tools_present() {
        eprintln!("exiftool/ffprobe/ffmpeg not found; skipping");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let cfg_dir = dir.path().join("cfg");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::write(
        cfg_dir.join("config.toml"),
        format!(
            "library_root = {:?}\ntimezone = \"America/Los_Angeles\"\n[ingest]\nauto_detect = false\n",
            dir.path().join("lib").to_str().unwrap()
        ),
    )
    .unwrap();
    let card = dir.path().join("Pocket4P");
    copy_tree(&fake_card(), &card);
    let mut o = ServiceOptions::new(&cfg_dir);
    o.http_port = Some(0);
    let svc = Service::start(o).await.unwrap();
    let mut rx = svc.subscribe_ingest();
    svc.ingest().request(&card, false).unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
    loop {
        match tokio::time::timeout(Duration::from_secs(5), rx.recv()).await {
            Ok(Ok(IngestEvent::Ready { .. })) => break,
            Ok(Ok(IngestEvent::Failed { error, .. })) => panic!("{error}"),
            _ => assert!(tokio::time::Instant::now() < deadline, "no Ready"),
        }
    }
    svc.scheduler()
        .wait_idle(Duration::from_secs(300))
        .await
        .unwrap();
    let clips = scalar(&svc, "SELECT count(*) FROM clips").await;
    let segmented = scalar(
        &svc,
        "SELECT count(*) FROM stage_outputs WHERE stage = 'segment'",
    )
    .await;
    assert_eq!(segmented, clips, "every clip segmented before the test");

    // "Evict" every original: a fresh verified backup row (what verify::recheck leaves),
    // the state change through the 0010 guard, and the files gone from disk.
    let files: Vec<(i64, String, Option<String>, i64)> = sqlx::query_as(
        "SELECT id, path, md5, size FROM clip_files WHERE role IN ('original','lrf','aac')",
    )
    .fetch_all(svc.db().pool())
    .await
    .unwrap();
    assert!(!files.is_empty());
    for (id, path, md5, size) in &files {
        sqlx::query(
            "INSERT INTO backups (file_id, remote, remote_path, remote_md5, remote_size, uploaded_at, verified_at, checked_at)
             VALUES (?1, 'test:Dailies', ?2, ?3, ?4, ?5, ?5, ?5)",
        )
        .bind(id)
        .bind(path)
        .bind(md5)
        .bind(size)
        .bind(now_ms())
        .execute(svc.db().pool())
        .await
        .unwrap();
        sqlx::query("UPDATE clip_files SET local_state = 'evicted' WHERE id = ?1")
            .bind(id)
            .execute(svc.db().pool())
            .await
            .unwrap();
        std::fs::remove_file(svc.library().join_relative(path).unwrap()).unwrap();
    }
    let originals_before = count_files(&svc.library().root().join("originals"));

    // Stages that read the original are refused.
    for s in ["proxy", "telemetry", "audio"] {
        let e = dailies_service::reprocess::reprocess(&svc, s)
            .await
            .unwrap_err();
        assert!(e.to_string().contains("original"), "{e}");
    }
    assert!(
        dailies_service::reprocess::reprocess(&svc, "nope")
            .await
            .is_err()
    );

    let segments_before: Vec<(i64, String)> = sqlx::query_as(
        "SELECT clip_id, pipeline_version FROM stage_outputs WHERE stage = 'segment' ORDER BY clip_id",
    )
    .fetch_all(svc.db().pool())
    .await
    .unwrap();
    let r = dailies_service::reprocess::reprocess(&svc, "segment")
        .await
        .unwrap();
    assert_eq!(r.generation, 1);
    assert!(r.version.contains("+r1"), "{r:?}");
    assert_eq!(r.jobs_created as i64, clips, "{r:?}");
    assert!(r.dependents.contains(&"keyframes"), "{r:?}");
    let t = dailies_service::reprocess::reprocess(&svc, "thumbs")
        .await
        .unwrap();
    assert_eq!(t.jobs_created as i64, clips);
    // The generation is saved: a restart keeps the new version (no second reprocess).
    let cfg = Config::load_or_init(&cfg_dir).unwrap();
    assert_eq!(cfg.reprocess.get("segment"), Some(&1));

    svc.scheduler()
        .wait_idle(Duration::from_secs(300))
        .await
        .unwrap();
    let failed = scalar(&svc, "SELECT count(*) FROM jobs WHERE state = 'failed'").await;
    assert_eq!(failed, 0, "no reprocess job needs the original");
    let segments_after: Vec<(i64, String)> = sqlx::query_as(
        "SELECT clip_id, pipeline_version FROM stage_outputs WHERE stage = 'segment' ORDER BY clip_id",
    )
    .fetch_all(svc.db().pool())
    .await
    .unwrap();
    assert_eq!(segments_after.len(), segments_before.len());
    for ((c1, v1), (c2, v2)) in segments_before.iter().zip(&segments_after) {
        assert_eq!(c1, c2);
        assert_ne!(v1, v2);
        assert_eq!(v2, &r.version);
    }
    let kf_current = scalar(
        &svc,
        &format!(
            "SELECT count(*) FROM stage_outputs WHERE stage = 'keyframes' AND pipeline_version = '{}'",
            svc.scheduler().registry().effective_version("keyframes").unwrap()
        ),
    )
    .await;
    assert_eq!(kf_current, clips, "keyframes followed the new scenes");
    // Nothing came back from the backup: originals still evicted, none on disk, no
    // download logged.
    assert_eq!(
        scalar(&svc, "SELECT count(*) FROM clip_files WHERE role IN ('original','lrf','aac') AND local_state != 'evicted'").await,
        0
    );
    assert_eq!(
        count_files(&svc.library().root().join("originals")),
        originals_before
    );
    assert_eq!(
        scalar(
            &svc,
            "SELECT count(*) FROM storage_log WHERE action = 'rehydrate'"
        )
        .await,
        0
    );
    let stages = dailies_service::reprocess::stages(&svc).await.unwrap();
    let seg = stages
        .iter()
        .find(|s| s.progress.stage == "segment")
        .unwrap();
    assert_eq!((seg.progress.current, seg.progress.outdated), (clips, 0));
    assert!(
        !stages
            .iter()
            .find(|s| s.progress.stage == "proxy")
            .unwrap()
            .reprocessable
    );
    svc.shutdown().await;
}

fn count_files(dir: &Path) -> usize {
    let mut n = 0;
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                n += count_files(&p);
            } else {
                n += 1;
            }
        }
    }
    n
}
