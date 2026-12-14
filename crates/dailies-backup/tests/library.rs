//! P9-T3 full library backup against a local rclone remote: snapshot under concurrent
//! writes, manifest validation, additive proxies (an emptied local folder leaves the remote
//! untouched), config without secrets, clip sidecars, retention and the explicit prune.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use common::*;
use dailies_backup::library::{self, LibraryBackupOptions, SnapshotKind, VectorPolicy};
use dailies_backup::{manifest, upload};

#[tokio::test(flavor = "multi_thread")]
async fn snapshot_while_writers_run_has_no_lock_contention() {
    let dir = tempfile::tempdir().unwrap();
    let site = Site::new(dir.path()).await;
    let stop = Arc::new(AtomicBool::new(false));
    let written = Arc::new(AtomicU64::new(0));
    let errors = Arc::new(AtomicU64::new(0));
    let writers: Vec<_> = (0..3)
        .map(|_| {
            let (db, stop, written, errors) = (site.db.clone(), stop.clone(), written.clone(), errors.clone());
            tokio::spawn(async move {
                while !stop.load(Ordering::SeqCst) {
                    let blob = vec![7u8; 4096];
                    let r = sqlx::query("INSERT INTO audit_log (at, actor, action, after_json) VALUES (?1, 'system', 'load', json_object('b', hex(?2)))")
                        .bind(dailies_core::db::now_ms())
                        .bind(blob)
                        .execute(db.pool())
                        .await;
                    match r {
                        Ok(_) => written.fetch_add(1, Ordering::SeqCst),
                        Err(_) => errors.fetch_add(1, Ordering::SeqCst),
                    };
                }
            })
        })
        .collect();
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let mut snaps = Vec::new();
    for _ in 0..5 {
        let before = written.load(Ordering::SeqCst);
        let t = std::time::Instant::now();
        snaps.push(
            library::snapshot_db(&site.db, &site.library, SnapshotKind::Library)
                .await
                .unwrap(),
        );
        let during = written.load(Ordering::SeqCst) - before;
        eprintln!("snapshot in {:?}, {during} writes meanwhile", t.elapsed());
    }
    let v = library::snapshot_db(&site.db, &site.library, SnapshotKind::Vectors)
        .await
        .unwrap();
    stop.store(true, Ordering::SeqCst);
    for w in writers {
        w.await.unwrap();
    }
    assert_eq!(
        errors.load(Ordering::SeqCst),
        0,
        "a writer failed during snapshots"
    );
    assert!(written.load(Ordering::SeqCst) > 50);
    // Each snapshot is a complete, consistent database.
    for (i, s) in snaps.iter().chain([&v]).enumerate() {
        // A fresh name per snapshot: on Windows a just-closed SQLite file can stay
        // locked briefly (pool shutdown, antivirus scan), so it isn't reused or deleted
        // here; the tempdir cleans up.
        let raw = dir.path().join(format!("check-{i}.sqlite"));
        library::decompress(s, &raw).unwrap();
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&raw))
            .await
            .unwrap();
        let ok: String = sqlx::query_scalar("PRAGMA integrity_check")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(ok, "ok");
        if s != &v {
            let n: i64 = sqlx::query_scalar("SELECT count(*) FROM audit_log")
                .fetch_one(&pool)
                .await
                .unwrap();
            assert!(n > 0);
        }
        pool.close().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn library_backup_uploads_everything_and_the_manifest_validates() {
    let (Some(_), Some(tools)) = (rclone_exe(), tools()) else {
        eprintln!("rclone/exiftool/ffprobe not found; skipping");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let site = Site::new(&dir.path().join("src")).await;
    let card = dir.path().join("card");
    copy_tree(&fake_card(), &card);
    site.ingest(&card, &tools).await;
    let (_rc, remote, store) = folder_remote(&site.config_dir, dir.path(), "dailies-test").await;
    // A LUT, a proxy and kept audio to back up.
    std::fs::write(
        site.library.luts_dir().join("DLog2_to_Rec709.cube"),
        "LUT_3D_SIZE 2\n0 0 0\n",
    )
    .unwrap();
    let clip: i64 = site.scalar("SELECT min(id) FROM clips").await;
    std::fs::write(site.library.proxy_path(clip), b"proxy bytes").unwrap();
    std::fs::write(site.library.audio_path(clip), b"flac bytes").unwrap();

    let c = ctx(&site, &remote);
    upload::run_cycle(&c, &fast_opts()).await.unwrap();
    let opts = LibraryBackupOptions::new(&site.config_dir);
    let rep = library::run_library_backup(&c, &opts).await.unwrap();
    assert!(rep.snapshot.path.starts_with("library/db/library-"));
    assert!(
        rep.vector_snapshot.is_some(),
        "first run also snapshots vectors"
    );
    // The upload cycle already wrote each fully backed-up clip's sidecar.
    assert_eq!(
        (rep.sidecars_uploaded + rep.sidecars_unchanged) as i64,
        site.scalar("SELECT count(*) FROM clips").await
    );
    assert!(store.join(&rep.snapshot.path).is_file());

    // The manifest validates against the uploaded files and records the client.
    let m = manifest::fetch(&remote, &site.library.tmp_dir())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(m, rep.manifest);
    assert_eq!(m.remote.r#type, "alias");
    assert_eq!(
        m.schema_version,
        library::schema_version(&site.db).await.unwrap()
    );
    assert!(m.schema_version >= 3);
    assert_eq!(m.snapshots.len(), 2);
    assert!(
        m.config_files
            .iter()
            .any(|f| f.path == "library/config/config.toml")
    );
    assert!(
        m.config_files
            .iter()
            .any(|f| f.path == "library/config/luts/DLog2_to_Rec709.cube")
    );
    let v = manifest::validate(&m, &remote).await.unwrap();
    assert!(v.ok(), "{:?}", v.problems);
    assert_eq!(m.library.files, m.library.files_verified);

    // rclone remote definition is there, without token or secret.
    let def = std::fs::read_to_string(store.join("library/config/rclone-remote.conf")).unwrap();
    assert!(def.contains("type = alias"), "{def}");
    assert!(!def.contains("token = {"));

    // A sidecar per clip, next to its original, with the files' hashes.
    let orig: String =
        sqlx::query_scalar("SELECT path FROM clip_files WHERE role = 'original' AND clip_id = ?1")
            .bind(clip)
            .fetch_one(site.db.pool())
            .await
            .unwrap();
    let side: serde_json::Value =
        serde_json::from_slice(&std::fs::read(store.join(format!("{orig}.json"))).unwrap())
            .unwrap();
    assert_eq!(side["dailiesSidecar"], 1);
    assert!(
        side["files"]
            .as_array()
            .unwrap()
            .iter()
            .all(|f| f["md5"].as_str().unwrap().len() == 32)
    );
    assert_eq!(side["card"]["serial"], "31E1D9D7");

    // Proxies and audio are copied; emptying the local folder leaves the remote alone.
    let rproxy = store.join(format!("library/proxies/{clip}.mp4"));
    assert!(rproxy.is_file());
    assert!(store.join(format!("library/audio/{clip}.flac")).is_file());
    for d in ["proxies", "audio"] {
        for e in std::fs::read_dir(site.library.root().join(d))
            .unwrap()
            .flatten()
        {
            std::fs::remove_file(e.path()).unwrap();
        }
    }
    let rep2 = library::run_library_backup(&c, &opts).await.unwrap();
    assert!(
        rproxy.is_file(),
        "remote proxy survived an emptied local proxies/"
    );
    assert!(store.join(format!("library/audio/{clip}.flac")).is_file());
    assert_eq!(
        rep2.sidecars_uploaded, 0,
        "unchanged sidecars aren't re-uploaded"
    );
    assert!(rep2.vector_snapshot.is_none(), "vectors only weekly");
    assert_eq!(rep2.config_uploaded, 0);
    let m2 = manifest::fetch(&remote, &site.library.tmp_dir())
        .await
        .unwrap()
        .unwrap();
    // Retention keeps the newest snapshot per day: today's earlier one is replaced.
    assert_eq!(m2.snapshots.len(), 2, "{:?}", m2.snapshots);
    assert_eq!(rep2.pruned, vec![rep.snapshot.path.clone()]);
    assert_eq!(m2.snapshots[0].path, rep2.snapshot.path);
    assert!(manifest::validate(&m2, &remote).await.unwrap().ok());

    // Explicit prune: only proxies of clips the library no longer has, capped.
    std::fs::write(store.join("library/proxies/99999.mp4"), b"stale").unwrap();
    let plan = library::plan_proxy_prune(&site.db, &remote).await.unwrap();
    assert_eq!(plan, vec!["library/proxies/99999.mp4".to_string()]);
    assert!(
        library::prune_proxies(&remote, &plan, 0).await.is_err(),
        "cap"
    );
    assert_eq!(library::prune_proxies(&remote, &plan, 10).await.unwrap(), 1);
    assert!(!store.join("library/proxies/99999.mp4").exists());
    assert!(rproxy.is_file());

    // A corrupted snapshot in the remote fails validation.
    let snap = store.join(&m2.snapshots[0].path);
    let mut b = std::fs::read(&snap).unwrap();
    b[10] ^= 1;
    std::fs::write(&snap, b).unwrap();
    let v = manifest::validate(&m2, &remote).await.unwrap();
    assert_eq!(v.problems.len(), 1, "{:?}", v.problems);
}

#[tokio::test(flavor = "multi_thread")]
async fn retention_deletes_only_old_snapshots() {
    let Some(_) = rclone_exe() else { return };
    let dir = tempfile::tempdir().unwrap();
    let site = Site::new(&dir.path().join("src")).await;
    let (_rc, remote, store) = folder_remote(&site.config_dir, dir.path(), "dailies-test").await;
    // 30 old daily snapshots already in the remote, plus a file that isn't a snapshot.
    let db_dir = store.join("library/db");
    std::fs::create_dir_all(&db_dir).unwrap();
    for d in 1..=30 {
        std::fs::write(
            db_dir.join(format!("library-202610{d:02}T030000000Z.sqlite.zst")),
            b"old",
        )
        .unwrap();
    }
    std::fs::write(db_dir.join("README.txt"), b"keep me").unwrap();
    let mut opts = LibraryBackupOptions::new(&site.config_dir);
    opts.vectors = VectorPolicy::Skip;
    let rep = library::run_library_backup(&ctx(&site, &remote), &opts)
        .await
        .unwrap();
    let left: Vec<String> = std::fs::read_dir(&db_dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(db_dir.join("README.txt").exists());
    let snaps = left.iter().filter(|n| n.starts_with("library-")).count();
    // Newest (today) + 13 more days, and weekly ones further back.
    assert!((14..=22).contains(&snaps), "{snaps}: {left:?}");
    assert_eq!(rep.pruned.len() + snaps, 31);
    assert!(
        rep.pruned
            .iter()
            .all(|p| p.starts_with("library/db/library-"))
    );
}
