//! P9 in the service: an ingest kicks an upload cycle at once, and once the clips are
//! processed (`Ready`) the library backup runs, without anyone asking.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use dailies_core::Config;
use dailies_core::sidecar::{self, Sidecar};
use dailies_service::{BackupEvent, Service, ServiceOptions};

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
async fn ingest_is_backed_up_automatically() {
    let c = Config::default();
    if [Sidecar::ExifTool, Sidecar::Ffprobe, Sidecar::Rclone]
        .iter()
        .any(|s| sidecar::locate(*s, &c).is_err())
    {
        eprintln!("exiftool/ffprobe/rclone not found; skipping");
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
    let mut o = ServiceOptions::new(&cfg_dir);
    o.http_port = Some(0);
    let svc = Service::start(o).await.unwrap();
    let st = svc.backup().status().await.unwrap();
    assert!(!st.configured);
    // Connect a folder backup while running (the Settings flow).
    let store = dir.path().join("store");
    svc.backup().connect_folder(&store).await.unwrap();
    let mut rx = svc.subscribe_backup();

    let card = dir.path().join("card");
    copy_tree(
        &PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../dailies-ingest/tests/fixtures/fake-card"),
        &card,
    );
    let s = svc.ingest().ingest_path(&card, false).await.unwrap();
    assert_eq!(s.clips_new, 5);

    let deadline = Instant::now() + Duration::from_secs(120);
    // (Connecting already ran one library backup of the empty library; wait for the one
    // after the files are verified.)
    let mut verified = 0;
    let mut library_done = false;
    while !library_done && Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_secs(5), rx.recv()).await {
            Ok(Ok(BackupEvent::FileVerified { .. })) => verified += 1,
            Ok(Ok(BackupEvent::LibraryBackedUp { .. })) if verified == 12 => library_done = true,
            _ => {}
        }
    }
    assert_eq!(verified, 12, "every card file uploaded after the ingest");
    assert!(
        library_done,
        "library backup ran after the clips were processed"
    );
    let st = svc.backup().status().await.unwrap();
    assert!(st.configured);
    assert_eq!(st.remote_type, "alias");
    assert_eq!(st.counts.files_pending, 0, "{st:?}");
    assert_eq!(st.counts.clips_backed_up, 5);
    assert!(st.alerts.is_empty());
    assert!(store.join("Dailies/library/manifest.json").is_file());

    // P9-T4/T6 through the service, with a threshold above the real free space (= low
    // disk). Eviction is off by default: the check deletes nothing and warns.
    let b = svc.backup();
    let plan = st.storage.clone().expect("storage plan in the status");
    assert!(!plan.enabled, "eviction is off by default (D22)");
    b.set_eviction_threshold(0.0, u64::MAX / 4).await.unwrap();
    let tick = b.storage_tick().await.unwrap();
    assert!(tick.plan.below_threshold && tick.pass.is_none(), "{tick:?}");
    let originals = |state: &'static str| {
        let db = svc.db().clone();
        async move {
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM clip_files WHERE role = 'original' AND local_state = ?1",
            )
            .bind(state)
            .fetch_one(db.pool())
            .await
            .unwrap()
        }
    };
    assert_eq!(
        originals("present").await,
        5,
        "nothing deleted with eviction off"
    );
    let st = b.status().await.unwrap();
    assert!(
        st.alerts.iter().any(|a| a.kind == "low_disk"),
        "{:?}",
        st.alerts
    );
    // Turning it on first only previews.
    let preview = b.set_eviction(true, false).await.unwrap();
    assert!(!preview.applied && !preview.enabled);
    assert!(!Config::load_or_init(&cfg_dir).unwrap().eviction.enabled);
    let expected: Vec<i64> = preview.plan.would_evict.iter().map(|c| c.clip_id).collect();
    assert_eq!(originals("present").await, 5);
    // Confirmed: the next check evicts exactly what the preview showed (every clip whose
    // stages that read the original have run; all of them when ffmpeg is installed).
    b.set_eviction(true, true).await.unwrap();
    // (Confirming kicks a cycle, whose storage check runs the pass; run one here too: the
    // two are serialised, so whichever comes second finds nothing left to do.)
    b.storage_tick().await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while originals("evicted").await < expected.len() as i64 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let mut evicted: Vec<i64> = sqlx::query_scalar(
        "SELECT clip_id FROM clip_files WHERE role = 'original' AND local_state = 'evicted'",
    )
    .fetch_all(svc.db().pool())
    .await
    .unwrap();
    evicted.sort();
    let mut want = expected.clone();
    want.sort();
    assert_eq!(evicted, want, "exactly what the preview showed");
    if sidecar::locate(Sidecar::Ffmpeg, &c).is_ok() {
        assert_eq!(expected.len(), 5, "every processed clip was evictable");
    }
    // Off again: immediate; evicted clips stay evicted until downloaded.
    let off = b.set_eviction(false, false).await.unwrap();
    assert!(off.applied && !off.enabled);
    assert!(b.storage_tick().await.unwrap().pass.is_none());
    if let Some(&first) = expected.first() {
        let r = b.rehydrate(&[first]).await.unwrap();
        assert!(r.failures.is_empty() && r.clips == vec![first], "{r:?}");
        assert_eq!(originals("evicted").await, expected.len() as i64 - 1);
        assert_eq!(b.set_keep_local(&[first], true).await.unwrap(), 1);
    }
    svc.shutdown().await;
}
