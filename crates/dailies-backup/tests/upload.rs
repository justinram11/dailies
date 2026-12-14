//! P9-T2 upload worker + the backup safety rules, against a local rclone remote. These tests
//! try to get a file marked backed up without a verified remote MD5, and must fail to.
//! Need rclone, ExifTool and ffprobe (skip cleanly without them).

mod common;

use std::sync::atomic::Ordering;

use common::*;
use dailies_backup::rclone::RcError;
use dailies_backup::upload::{self, BackupEvent};
use dailies_backup::{Remote, RemoteEntry, verify};
use serde_json::json;

macro_rules! need_tools {
    () => {
        match (rclone_exe(), tools()) {
            (Some(_), Some(t)) => t,
            _ => {
                eprintln!("rclone/exiftool/ffprobe not found; skipping");
                return;
            }
        }
    };
}

async fn ingested(dir: &std::path::Path, tools: &dailies_ingest::Tools) -> Site {
    let site = Site::new(&dir.join("src")).await;
    let card = dir.join("card");
    copy_tree(&fake_card(), &card);
    site.ingest(&card, tools).await;
    site
}

#[tokio::test(flavor = "multi_thread")]
async fn every_card_file_is_uploaded_and_verified_on_its_own() {
    let tools = need_tools!();
    let dir = tempfile::tempdir().unwrap();
    let site = ingested(dir.path(), &tools).await;
    let (_rc, remote, store) = folder_remote(&site.config_dir, dir.path(), "dailies-test").await;
    let card_files = site.scalar(CARD_FILES_SQL).await;
    let loose = site
        .scalar("SELECT count(*) FROM clip_files WHERE clip_id IS NULL")
        .await;
    assert!(
        loose >= 2,
        "fake card has loose files (orphan LRF, JPGs, ...)"
    );

    let (tx, mut rx) = tokio::sync::broadcast::channel(4096);
    let mut c = ctx(&site, &remote);
    c.events = Some(&tx);
    let rep = upload::run_cycle(&c, &fast_opts()).await.unwrap();
    assert_eq!(rep.failed, 0, "{rep:?}");
    assert_eq!(rep.uploaded as i64, card_files);
    assert_eq!(verified_count(&site.db, remote.id()).await, card_files);
    let audit = rep.audit.expect("audit ran");
    assert_eq!(audit.ok as i64, card_files);
    assert!(audit.cleared.is_empty());

    // Remote layout mirrors clip_files.path, bytes and mtime included.
    let rows: Vec<(String, i64, Option<i64>, String)> =
        sqlx::query_as("SELECT path, size, mtime, md5 FROM clip_files WHERE role IN ('original','lrf','aac','thm','scr','other')")
            .fetch_all(site.db.pool())
            .await
            .unwrap();
    for (path, size, mtime, md5) in &rows {
        let p = store.join(path);
        let m = std::fs::metadata(&p).unwrap_or_else(|_| panic!("{path} not in remote"));
        assert_eq!(m.len() as i64, *size, "{path}");
        assert_eq!(&dailies_backup::md5_file(&p).unwrap(), md5, "{path}");
        let rt = m
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        assert!(
            (rt - mtime.unwrap()).abs() <= 1000,
            "{path}: mtime {rt} vs {mtime:?}"
        );
    }
    // Every clip counts as backed up; per file, sidecars included.
    let clips: Vec<i64> = sqlx::query_scalar("SELECT id FROM clips")
        .fetch_all(site.db.pool())
        .await
        .unwrap();
    for id in clips {
        assert!(
            verify::clip_is_backed_up(&site.db, id, remote.id())
                .await
                .unwrap()
        );
    }
    let counts = verify::counts(&site.db, remote.id()).await.unwrap();
    assert_eq!(counts.files_pending, 0);
    assert_eq!(counts.clips_total, counts.clips_backed_up);

    let mut verified_events = 0;
    while let Ok(ev) = rx.try_recv() {
        if matches!(ev, BackupEvent::FileVerified { .. }) {
            verified_events += 1;
        }
    }
    assert_eq!(verified_events, card_files);

    // Nothing left to do.
    let rep = upload::run_cycle(&c, &fast_opts()).await.unwrap();
    assert_eq!((rep.uploaded, rep.adopted, rep.failed), (0, 0, 0));
}

#[tokio::test(flavor = "multi_thread")]
async fn corrupted_or_deleted_remote_file_is_detected_and_reuploaded() {
    let tools = need_tools!();
    let dir = tempfile::tempdir().unwrap();
    let site = ingested(dir.path(), &tools).await;
    let (_rc, remote, store) = folder_remote(&site.config_dir, dir.path(), "dailies-test").await;
    let c = ctx(&site, &remote);
    upload::run_cycle(&c, &fast_opts()).await.unwrap();
    let total = verified_count(&site.db, remote.id()).await;

    let victim: String = sqlx::query_scalar(
        "SELECT path FROM clip_files WHERE role = 'original' ORDER BY id LIMIT 1",
    )
    .fetch_one(site.db.pool())
    .await
    .unwrap();
    let gone: String =
        sqlx::query_scalar("SELECT path FROM clip_files WHERE role = 'lrf' ORDER BY id LIMIT 1")
            .fetch_one(site.db.pool())
            .await
            .unwrap();
    // Flip one byte in the middle of the remote copy (same size), delete another.
    let p = store.join(&victim);
    let mut bytes = std::fs::read(&p).unwrap();
    let mid = bytes.len() / 2;
    bytes[mid] ^= 0xff;
    std::fs::write(&p, &bytes).unwrap();
    std::fs::remove_file(store.join(&gone)).unwrap();

    let audit = upload::audit(&c).await.unwrap();
    assert_eq!(audit.cleared.len(), 2, "{audit:?}");
    assert!(audit.cleared.contains(&victim) && audit.cleared.contains(&gone));
    assert!(audit.cleared_not_local.is_empty());
    assert_eq!(verified_count(&site.db, remote.id()).await, total - 2);

    let rep = upload::run_cycle(&c, &fast_opts()).await.unwrap();
    assert_eq!(rep.uploaded, 2, "{rep:?}");
    assert_eq!(verified_count(&site.db, remote.id()).await, total);
    let local = site.library.join_relative(&victim).unwrap();
    assert_eq!(
        dailies_backup::md5_file(&p).unwrap(),
        dailies_backup::md5_file(&local).unwrap(),
        "remote repaired"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_marked_backed_up_without_a_matching_remote_md5() {
    let tools = need_tools!();
    let dir = tempfile::tempdir().unwrap();
    let site = ingested(dir.path(), &tools).await;
    let (_rc, real, _store) = folder_remote(&site.config_dir, dir.path(), "dailies-test").await;
    let remote = Faulty::new(real);
    let c = ctx(&site, &remote);
    let card_files = site.scalar(CARD_FILES_SQL).await;

    // 1. Upload claims success but never happened.
    remote.upload_noop.store(true, Ordering::SeqCst);
    let rep = upload::run_cycle(&c, &fast_opts()).await.unwrap();
    assert_eq!(rep.uploaded, 0);
    assert_eq!(rep.failed as i64, card_files);
    assert_eq!(verified_count(&site.db, remote.id()).await, 0);
    let errors: Vec<String> = sqlx::query_scalar("SELECT last_error FROM backup_attempts")
        .fetch_all(site.db.pool())
        .await
        .unwrap();
    assert!(
        errors.iter().all(|e| e.contains("doesn't list")),
        "{errors:?}"
    );
    remote.upload_noop.store(false, Ordering::SeqCst);

    // 2. The remote reports no MD5 at all.
    *remote.md5_override.lock().unwrap() = Some(None);
    let rep = upload::run_cycle(&c, &fast_opts()).await.unwrap();
    assert_eq!(rep.uploaded + rep.adopted, 0);
    assert_eq!(verified_count(&site.db, remote.id()).await, 0);

    // 3. The remote reports a different MD5.
    *remote.md5_override.lock().unwrap() = Some(Some("0123456789abcdef0123456789abcdef".into()));
    upload::run_cycle(&c, &fast_opts()).await.unwrap();
    assert_eq!(verified_count(&site.db, remote.id()).await, 0);

    // 4. Right MD5, wrong size.
    *remote.md5_override.lock().unwrap() = None;
    remote.size_lie.store(true, Ordering::SeqCst);
    upload::run_cycle(&c, &fast_opts()).await.unwrap();
    assert_eq!(verified_count(&site.db, remote.id()).await, 0);

    // 5. Honest remote: everything verifies (adopted: the bytes were uploaded in 2-4).
    remote.size_lie.store(false, Ordering::SeqCst);
    let rep = upload::run_cycle(&c, &fast_opts()).await.unwrap();
    assert_eq!((rep.uploaded + rep.adopted) as i64, card_files, "{rep:?}");
    assert_eq!(verified_count(&site.db, remote.id()).await, card_files);
    assert_eq!(site.scalar("SELECT count(*) FROM backup_attempts").await, 0);

    // 6. An audit that sees a lying remote clears everything again.
    *remote.md5_override.lock().unwrap() = Some(Some("0123456789abcdef0123456789abcdef".into()));
    let a = upload::audit(&c).await.unwrap();
    assert_eq!(a.cleared.len() as i64, card_files);
    assert_eq!(verified_count(&site.db, remote.id()).await, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_database_refuses_unverified_backup_rows() {
    let tools = need_tools!();
    let dir = tempfile::tempdir().unwrap();
    let site = ingested(dir.path(), &tools).await;
    let (id, path, md5, size): (i64, String, String, i64) = sqlx::query_as(
        "SELECT id, path, md5, size FROM clip_files WHERE role = 'original' ORDER BY id LIMIT 1",
    )
    .fetch_one(site.db.pool())
    .await
    .unwrap();
    let ins = |md5: Option<&str>, size: Option<i64>, p: &str| {
        let q = sqlx::query(
            "INSERT INTO backups (file_id, remote, remote_path, remote_md5, remote_size, verified_at)
             VALUES (?1, 'x:Dailies', ?2, ?3, ?4, 1)",
        )
        .bind(id)
        .bind(p.to_owned())
        .bind(md5.map(str::to_owned))
        .bind(size);
        q.execute(site.db.pool())
    };
    assert!(ins(None, Some(size), &path).await.is_err(), "no md5");
    assert!(
        ins(Some("0123456789abcdef0123456789abcdef"), Some(size), &path)
            .await
            .is_err()
    );
    assert!(ins(Some(&md5), None, &path).await.is_err(), "no size");
    assert!(ins(Some(&md5), Some(size + 1), &path).await.is_err());
    assert!(
        ins(Some(&md5), Some(size), "originals/elsewhere.MP4")
            .await
            .is_err()
    );
    // An unverified row (upload attempt bookkeeping) is fine...
    sqlx::query("INSERT INTO backups (file_id, remote, remote_path) VALUES (?1, 'x:Dailies', ?2)")
        .bind(id)
        .bind(&path)
        .execute(site.db.pool())
        .await
        .unwrap();
    // ...but it can't be flipped to verified with a wrong hash.
    assert!(
        sqlx::query("UPDATE backups SET verified_at = 1, remote_md5 = 'deadbeef', remote_size = ?2 WHERE file_id = ?1")
            .bind(id)
            .bind(size)
            .execute(site.db.pool())
            .await
            .is_err()
    );
    // A matching one is accepted; then changing the remote MD5 under it is refused.
    sqlx::query(
        "UPDATE backups SET verified_at = 1, remote_md5 = ?2, remote_size = ?3 WHERE file_id = ?1",
    )
    .bind(id)
    .bind(&md5)
    .bind(size)
    .execute(site.db.pool())
    .await
    .unwrap();
    assert!(
        sqlx::query(
            "UPDATE backups SET remote_md5 = '0123456789abcdef0123456789abcdef' WHERE file_id = ?1"
        )
        .bind(id)
        .execute(site.db.pool())
        .await
        .is_err()
    );
    // A file whose catalogue MD5 changes loses its backup rows.
    sqlx::query("UPDATE clip_files SET md5 = '0123456789abcdef0123456789abcdef' WHERE id = ?1")
        .bind(id)
        .execute(site.db.pool())
        .await
        .unwrap();
    assert_eq!(site.scalar("SELECT count(*) FROM backups").await, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_clip_is_backed_up_only_when_every_file_is() {
    let tools = need_tools!();
    let dir = tempfile::tempdir().unwrap();
    let site = ingested(dir.path(), &tools).await;
    let (_rc, real, store) = folder_remote(&site.config_dir, dir.path(), "dailies-test").await;
    let c = ctx(&site, &real);
    upload::run_cycle(&c, &fast_opts()).await.unwrap();
    // The slow-motion clip has an AAC sidecar: lose just that one in the remote.
    let (clip, aac): (i64, String) = sqlx::query_as(
        "SELECT clip_id, path FROM clip_files WHERE role = 'aac' AND clip_id IS NOT NULL LIMIT 1",
    )
    .fetch_one(site.db.pool())
    .await
    .unwrap();
    assert!(
        verify::clip_is_backed_up(&site.db, clip, real.id())
            .await
            .unwrap()
    );
    std::fs::remove_file(store.join(&aac)).unwrap();
    upload::audit(&c).await.unwrap();
    assert!(
        !verify::clip_is_backed_up(&site.db, clip, real.id())
            .await
            .unwrap()
    );
    let c2 = verify::counts(&site.db, real.id()).await.unwrap();
    assert_eq!(c2.files_pending, 1);
    assert_eq!(c2.clips_total - c2.clips_backed_up, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn network_drops_and_restarts_lose_nothing() {
    let tools = need_tools!();
    let dir = tempfile::tempdir().unwrap();
    let site = ingested(dir.path(), &tools).await;
    let (rc, real, _store) = folder_remote(&site.config_dir, dir.path(), "dailies-test").await;
    let card_files = site.scalar(CARD_FILES_SQL).await;
    let remote = Faulty::new(real);
    let c = ctx(&site, &remote);

    // Network drops: three uploads in a row fail, the cycle gives up and raises an alert.
    remote.fail_uploads.store(3, Ordering::SeqCst);
    let rep = upload::run_cycle(&c, &fast_opts()).await.unwrap();
    assert!(rep.aborted.is_some(), "{rep:?}");
    assert_eq!(rep.uploaded, 0);
    let alerts = dailies_backup::state::alerts(&site.db).await.unwrap();
    assert!(
        alerts.iter().any(|a| a.kind == "remote_unreachable"),
        "{alerts:?}"
    );
    assert_eq!(verified_count(&site.db, remote.id()).await, 0);

    // The rclone daemon dies (crash, sleep, killed): the next call restarts it.
    rc.kill_daemon().await;
    // A fresh worker (= app restart) picks up exactly where things stood.
    let rep = upload::run_cycle(&c, &fast_opts()).await.unwrap();
    assert_eq!(rep.failed, 0, "{rep:?}");
    assert_eq!(verified_count(&site.db, remote.id()).await, card_files);
    assert!(
        dailies_backup::state::alerts(&site.db)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn killing_rclone_mid_upload_never_marks_the_file() {
    let Some(_) = rclone_exe() else {
        eprintln!("rclone not found; skipping");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let site = Site::new(&dir.path().join("src")).await;
    // One big loose file, uploaded slowly (bwlimit), so the kill lands mid-transfer.
    let rel = "originals/2026/2026-11-24/BIG.MP4";
    let p = site.library.join_relative(rel).unwrap();
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    let data: Vec<u8> = (0..12_000_000u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(&p, &data).unwrap();
    let md5 = dailies_backup::md5_bytes(&data);
    sqlx::query(
        "INSERT INTO clip_files (role, path, size, md5, xxh3) VALUES ('other', ?1, ?2, ?3, 'x')",
    )
    .bind(rel)
    .bind(data.len() as i64)
    .bind(&md5)
    .execute(site.db.pool())
    .await
    .unwrap();
    let exe = rclone_exe().unwrap();
    let b = dailies_backup::setup::connect_folder(
        &site.config_dir,
        exe.clone(),
        "dailies-test",
        &dir.path().join("store"),
    )
    .await
    .unwrap();
    let rc = std::sync::Arc::new(dailies_backup::setup::rclone_for(
        &site.config_dir,
        exe,
        "2M",
    ));
    let remote = dailies_backup::RcloneRemote::new(rc.clone(), b.rclone_remote);
    let c = ctx(&site, &remote);
    let killer = {
        let rc = rc.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(2500)).await;
            rc.kill_daemon().await;
        })
    };
    let rep = upload::run_cycle(&c, &fast_opts()).await.unwrap();
    killer.await.unwrap();
    assert_eq!(rep.uploaded, 0, "{rep:?}");
    assert_eq!(verified_count(&site.db, remote.id()).await, 0);
    // Restarted daemon, next cycle: done and verified. (Remove the bwlimit to be quick.)
    rc.shutdown().await;
    let rc2 = std::sync::Arc::new(dailies_backup::setup::rclone_for(
        &site.config_dir,
        rclone_exe().unwrap(),
        "",
    ));
    let remote2 = dailies_backup::RcloneRemote::new(rc2, remote.id().to_owned());
    let c2 = ctx(&site, &remote2);
    let rep = upload::run_cycle(&c2, &fast_opts()).await.unwrap();
    assert_eq!(rep.uploaded, 1, "{rep:?}");
    assert_eq!(verified_count(&site.db, remote.id()).await, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn revoked_token_raises_a_persistent_alert_within_one_cycle() {
    let tools = need_tools!();
    let dir = tempfile::tempdir().unwrap();
    let site = ingested(dir.path(), &tools).await;
    let (_rc, real, _store) = folder_remote(&site.config_dir, dir.path(), "dailies-test").await;
    let remote = Faulty::new(real);
    let c = ctx(&site, &remote);
    remote.auth_broken.store(true, Ordering::SeqCst);
    let rep = upload::run_cycle(&c, &fast_opts()).await.unwrap();
    assert!(rep.aborted.is_some());
    assert_eq!(verified_count(&site.db, remote.id()).await, 0);
    // No per-file attempts are burnt on an auth problem.
    assert_eq!(site.scalar("SELECT count(*) FROM backup_attempts").await, 0);
    let a = dailies_backup::state::alerts(&site.db).await.unwrap();
    assert_eq!(a.len(), 1);
    assert_eq!(a[0].kind, "token_invalid");
    assert!(a[0].message.contains("reconnect"));
    // It survives a restart (it's in the DB) and clears once the token works again.
    remote.auth_broken.store(false, Ordering::SeqCst);
    upload::run_cycle(&c, &fast_opts()).await.unwrap();
    assert!(
        dailies_backup::state::alerts(&site.db)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_remote_without_md5_support_is_never_trusted() {
    // A real rclone backend without hashes (crypt over a local folder; the password is a
    // throwaway test value) instead of a mock: uploads work, verification must not.
    let tools = need_tools!();
    let Some(exe) = rclone_exe() else { return };
    let dir = tempfile::tempdir().unwrap();
    let site = ingested(dir.path(), &tools).await;
    let rc = std::sync::Arc::new(dailies_backup::setup::rclone_for(
        &site.config_dir,
        exe.clone(),
        "",
    ));
    std::fs::create_dir_all(dir.path().join("crypt-store")).unwrap();
    let store = dir
        .path()
        .join("crypt-store")
        .to_string_lossy()
        .replace('\\', "/");
    let out = std::process::Command::new(&exe)
        .args(["obscure", "dailies-test-only"])
        .output()
        .unwrap();
    let pw = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    assert!(
        rc.config_step(
            "nohash",
            "crypt",
            &[("remote", &store), ("password", &pw)],
            None
        )
        .await
        .unwrap()
        .is_none()
    );
    let remote = dailies_backup::RcloneRemote::new(rc, "nohash:Dailies");
    let c = ctx(&site, &remote);
    let rep = upload::run_cycle(&c, &fast_opts()).await.unwrap();
    assert_eq!(rep.uploaded + rep.adopted, 0, "{rep:?}");
    assert!(rep.failed > 0, "{rep:?}");
    assert_eq!(verified_count(&site.db, "nohash:Dailies").await, 0);
    let e: String = sqlx::query_scalar("SELECT last_error FROM backup_attempts LIMIT 1")
        .fetch_one(site.db.pool())
        .await
        .unwrap();
    assert!(e.contains("no MD5"), "{e}");
}

#[tokio::test(flavor = "multi_thread")]
async fn memory_remote_replacement_is_caught_by_the_audit() {
    // rclone's `memory` backend stores the MD5 computed at upload, like Drive's
    // md5Checksum, instead of hashing the bytes on every listing like a local folder.
    let tools = need_tools!();
    let dir = tempfile::tempdir().unwrap();
    let site = ingested(dir.path(), &tools).await;
    let rc = std::sync::Arc::new(dailies_backup::setup::rclone_for(
        &site.config_dir,
        rclone_exe().unwrap(),
        "",
    ));
    assert!(
        rc.config_step("memtest", "memory", &[], None)
            .await
            .unwrap()
            .is_none()
    );
    let remote = dailies_backup::RcloneRemote::new(rc.clone(), "memtest:Dailies");
    let c = ctx(&site, &remote);
    let rep = upload::run_cycle(&c, &fast_opts()).await.unwrap();
    assert_eq!(rep.failed, 0, "{rep:?}");
    let card_files = site.scalar(CARD_FILES_SQL).await;
    assert_eq!(verified_count(&site.db, remote.id()).await, card_files);
    // Someone replaces a file in the remote with other bytes (Drive: a new revision).
    let victim: String =
        sqlx::query_scalar("SELECT path FROM clip_files WHERE role = 'original' LIMIT 1")
            .fetch_one(site.db.pool())
            .await
            .unwrap();
    let other = dir.path().join("other.bin");
    std::fs::write(&other, b"not the original").unwrap();
    remote.upload(&other, &victim, &|_| {}).await.unwrap();
    let a = upload::audit(&c).await.unwrap();
    assert_eq!(a.cleared, vec![victim.clone()]);
    let rep = upload::run_cycle(&c, &fast_opts()).await.unwrap();
    assert_eq!(rep.uploaded, 1);
    let e: RemoteEntry = remote.stat(&victim).await.unwrap().unwrap();
    let want: String = sqlx::query_scalar("SELECT md5 FROM clip_files WHERE path = ?1")
        .bind(&victim)
        .fetch_one(site.db.pool())
        .await
        .unwrap();
    assert_eq!(e.md5.as_deref(), Some(want.as_str()));
}

#[tokio::test(flavor = "multi_thread")]
async fn deleting_and_syncing_calls_are_unreachable() {
    let Some(_) = rclone_exe() else { return };
    let dir = tempfile::tempdir().unwrap();
    let site = Site::new(&dir.path().join("src")).await;
    let (rc, remote, _store) = folder_remote(&site.config_dir, dir.path(), "dailies-test").await;
    for m in [
        "sync/sync",
        "sync/move",
        "operations/purge",
        "operations/delete",
        "operations/movefile",
    ] {
        let r = rc
            .call(
                m,
                json!({ "srcFs": "x", "dstFs": remote.id(), "fs": remote.id(), "remote": "" }),
            )
            .await;
        assert!(matches!(r, Err(RcError::Refused(_))), "{m}: {r:?}");
    }
    let r = rc
        .call(
            "operations/deletefile",
            json!({ "fs": remote.id(), "remote": "originals/2026/x.MP4" }),
        )
        .await;
    assert!(matches!(r, Err(RcError::Refused(_))));
    let r = remote.delete_file("originals/2026/2026-11-24/x.MP4").await;
    assert!(r.is_err());
    assert!(
        remote
            .delete_file("library/config/config.toml")
            .await
            .is_err()
    );
}
