//! D78: deleting a clip's footage from this computer (`dailies_backup::purge`), against the
//! pure-Rust fake remote (no rclone, no Drive). Synthetic clips like `storage.rs`: an
//! original, LRF and AAC in a shared day folder, plus a proxy, kept audio, a thumbnail
//! sprite and `frames/<clip>/` (keyframes and face crops), uploaded through the real
//! upload worker.
//!
//! Checked: exactly the clip's local files go (another clip in the same day folder and
//! everything remote stay), its derived rows go, the tombstone stays (card files `evicted`
//! with their verified backups, or `missing` without one), the backup is re-checked at
//! delete time, a crash at either step is recovered (put back / finished), a file that
//! can't be moved keeps everything, a running job blocks the delete, and the clip comes
//! back from the backup (rehydrate) byte for byte. The DB refuses to make a purged clip
//! live again without its original on disk.

mod common;

use std::path::PathBuf;
use std::sync::atomic::Ordering;

use common::Site;
use common::fake::{FakeDisk, FakeRemote};
use dailies_backup::Remote;
use dailies_backup::purge::{self, PurgeFaults, PurgeOutcome};
use dailies_backup::storage;
use dailies_backup::upload::{self, Ctx};
use dailies_core::audit::Actor;
use dailies_core::db::now_ms;
use dailies_core::trash;

const GB: u64 = 1_000_000_000;
const TB: u64 = 1000 * GB;

struct Lib {
    _dir: tempfile::TempDir,
    site: Site,
    remote: FakeRemote,
}

#[derive(Debug, Clone)]
struct Clip {
    id: i64,
    /// (file id, role, library-relative path) of the card files.
    files: Vec<(i64, String, String)>,
}

impl Lib {
    async fn new() -> Lib {
        let dir = tempfile::tempdir().unwrap();
        let site = Site::new(&dir.path().join("src")).await;
        let remote = FakeRemote::new(&dir.path().join("remote"));
        Lib {
            _dir: dir,
            site,
            remote,
        }
    }

    fn ctx(&self) -> Ctx<'_> {
        Ctx {
            db: &self.site.db,
            library: &self.site.library,
            remote: &self.remote,
            events: None,
        }
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.site.library.join_relative(rel).unwrap()
    }

    async fn exec(&self, sql: &str) {
        sqlx::query(sql).execute(self.site.db.pool()).await.unwrap();
    }

    async fn n(&self, sql: &str) -> i64 {
        sqlx::query_scalar(sql)
            .fetch_one(self.site.db.pool())
            .await
            .unwrap()
    }

    async fn file(&self, clip: i64, role: &str, rel: &str, len: usize, seed: u8) -> i64 {
        let p = self.path(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        let bytes: Vec<u8> = (0..len)
            .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
            .collect();
        std::fs::write(&p, &bytes).unwrap();
        let (xxh3, _) = dailies_ingest::copy::xxh3_file(&p).unwrap();
        sqlx::query_scalar(
            "INSERT INTO clip_files (clip_id, role, name, path, size, mtime, xxh3, md5, local_state, ingested_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 0, ?6, ?7, 'present', ?8) RETURNING id",
        )
        .bind(clip)
        .bind(role)
        .bind(rel.rsplit('/').next().unwrap())
        .bind(rel)
        .bind(len as i64)
        .bind(xxh3)
        .bind(dailies_backup::md5_bytes(&bytes))
        .bind(now_ms())
        .fetch_one(self.site.db.pool())
        .await
        .unwrap()
    }

    /// A clip on 2026-11-01 with card files, derived files and derived rows.
    async fn clip(&self, name: &str) -> Clip {
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO clips (original_name, start_utc, local_date, duration_s, ingested_at)
             VALUES (?1, 1000, '2026-11-01', 10.0, 0) RETURNING id",
        )
        .bind(format!("{name}.MP4"))
        .fetch_one(self.site.db.pool())
        .await
        .unwrap();
        let mut files = Vec::new();
        for (role, ext, len) in [
            ("original", "MP4", 9000),
            ("lrf", "LRF", 3000),
            ("aac", "AAC", 1000),
        ] {
            let rel = format!("originals/2026/2026-11-01/{name}.{ext}");
            let fid = self.file(id, role, &rel, len, id as u8).await;
            files.push((fid, role.to_owned(), rel));
        }
        self.file(id, "proxy", &format!("proxies/{id}.mp4"), 700, 7)
            .await;
        self.file(id, "audio", &format!("audio/{id}.flac"), 300, 9)
            .await;
        // Not catalogued: the sprite and frames/ (keyframes, face crops).
        std::fs::write(self.path(&format!("thumbs/{id}.webp")), b"sprite").unwrap();
        let faces = self.path(&format!("frames/{id}/faces"));
        std::fs::create_dir_all(&faces).unwrap();
        std::fs::write(faces.join("1.jpg"), b"face").unwrap();
        std::fs::write(self.path(&format!("frames/{id}/k0.jpg")), b"key").unwrap();
        // Derived rows of every kind the purge removes.
        let db = self.site.db.pool();
        for sql in [
            "INSERT INTO segments (clip_id, idx, t0, t1, f0, f1, kind, caption, pipeline_version) VALUES (?1, 0, 0, 5, 0, 150, 'scene', 'a giraffe', 'v')",
            "INSERT INTO transcript_lines (clip_id, t0, t1, text, low_conf, pipeline_version) VALUES (?1, 1, 2, 'hello giraffe', 0, 'v')",
            "INSERT INTO face_tracks (clip_id, t0, t1, detections, embedded, max_w, quality, small, pipeline_version) VALUES (?1, 0, 2, 3, 1, 80, 0.8, 0, 'v')",
            "INSERT INTO stage_outputs (clip_id, stage, pipeline_version, produced_at) VALUES (?1, 'proxy', 'v', 0)",
            "INSERT INTO proxies (clip_id, codec, width, height, fps, duration_s, has_audio, tonemapped, encoder, pipeline_version) VALUES (?1, 'hevc', 1920, 1080, 30, 10, 1, 0, 'x', 'v')",
        ] {
            sqlx::query(sql).bind(id).execute(db).await.unwrap();
        }
        Clip { id, files }
    }

    async fn upload(&self) {
        let rep = upload::run_cycle(&self.ctx(), &common::fast_opts())
            .await
            .unwrap();
        assert_eq!(rep.failed, 0, "{rep:?}");
    }

    async fn state(&self, file_id: i64) -> String {
        sqlx::query_scalar("SELECT local_state FROM clip_files WHERE id = ?1")
            .bind(file_id)
            .fetch_one(self.site.db.pool())
            .await
            .unwrap()
    }

    async fn deleted_state(&self, clip: i64) -> Option<String> {
        sqlx::query_scalar("SELECT deleted_state FROM clips WHERE id = ?1")
            .bind(clip)
            .fetch_one(self.site.db.pool())
            .await
            .unwrap()
    }

    /// Every local file of the clip (card + derived) on disk.
    fn local_paths(&self, c: &Clip) -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> = c.files.iter().map(|f| self.path(&f.2)).collect();
        for rel in [
            format!("proxies/{}.mp4", c.id),
            format!("audio/{}.flac", c.id),
            format!("thumbs/{}.webp", c.id),
            format!("frames/{}", c.id),
        ] {
            v.push(self.path(&rel));
        }
        v
    }

    fn assert_all_here(&self, c: &Clip) {
        for p in self.local_paths(c) {
            assert!(p.exists(), "{} gone", p.display());
        }
    }

    fn assert_all_gone(&self, c: &Clip) {
        for p in self.local_paths(c) {
            assert!(!p.exists(), "{} still here", p.display());
        }
    }

    async fn trash(&self, c: &Clip) {
        let ch = trash::soft_delete(&self.site.db, &[c.id], Actor::Ui)
            .await
            .unwrap();
        assert_eq!(ch.clip_ids, vec![c.id]);
    }

    async fn purge(&self, c: &Clip, faults: Option<&PurgeFaults>) -> anyhow::Result<PurgeOutcome> {
        purge::purge_clip(
            &self.site.db,
            &self.site.library,
            Some(self.remote.id()),
            c.id,
            faults,
        )
        .await
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn purge_removes_exactly_the_clip_and_keeps_a_tombstone() {
    let l = Lib::new().await;
    let a = l.clip("A").await;
    let b = l.clip("B").await;
    l.upload().await;
    let remote_before: Vec<bool> = a.files.iter().map(|f| l.remote.has(&f.2)).collect();
    assert!(remote_before.iter().all(|x| *x));

    l.trash(&a).await;
    let check = purge::check_backups(&l.site.db, Some(&l.remote), &[a.id, b.id])
        .await
        .unwrap();
    assert!(check.checked_remote && check.remote_error.is_none());
    assert_eq!(check.unbacked(&[a.id, b.id]), Vec::<i64>::new());
    let out = l.purge(&a, None).await.unwrap();
    let PurgeOutcome::Purged { bytes } = out else {
        panic!("{out:?}")
    };
    assert!(bytes >= 9000 + 3000 + 1000 + 700 + 300, "{bytes}");

    // Exactly A's local files are gone; B (same day folder) is untouched; nothing staged.
    l.assert_all_gone(&a);
    l.assert_all_here(&b);
    for (fid, _, _) in &b.files {
        assert_eq!(l.state(*fid).await, "present");
    }
    assert!(
        !l.site
            .library
            .root()
            .join(purge::STAGING_DIR)
            .join(a.id.to_string())
            .exists()
    );
    // The backup is untouched (safety rule 2).
    for f in &a.files {
        assert!(l.remote.has(&f.2), "{} removed from the backup", f.2);
    }
    // Tombstone: the clip row and its card files, evicted with their verified backups.
    assert_eq!(l.deleted_state(a.id).await.as_deref(), Some("purged"));
    for (fid, _, _) in &a.files {
        assert_eq!(l.state(*fid).await, "evicted");
    }
    assert_eq!(
        l.n(&format!(
            "SELECT count(*) FROM backups b JOIN clip_files f ON f.id = b.file_id
             WHERE f.clip_id = {} AND b.verified_at IS NOT NULL",
            a.id
        ))
        .await,
        3
    );
    // Derived rows gone for A, kept for B.
    for t in [
        "segments",
        "transcript_lines",
        "face_tracks",
        "stage_outputs",
        "proxies",
    ] {
        assert_eq!(
            l.n(&format!(
                "SELECT count(*) FROM {t} WHERE clip_id = {}",
                a.id
            ))
            .await,
            0,
            "{t}"
        );
        assert_eq!(
            l.n(&format!(
                "SELECT count(*) FROM {t} WHERE clip_id = {}",
                b.id
            ))
            .await,
            1,
            "{t} of B"
        );
    }
    assert_eq!(
        l.n(&format!(
            "SELECT count(*) FROM clip_files WHERE clip_id = {} AND role IN ('proxy', 'audio')",
            a.id
        ))
        .await,
        0
    );
    // FTS follows (the transcript and caption are no longer searchable).
    assert_eq!(
        l.n("SELECT count(*) FROM transcript_fts WHERE transcript_fts MATCH 'giraffe'")
            .await,
        1
    );
    // Logged per file.
    assert_eq!(
        l.n(&format!(
            "SELECT count(*) FROM storage_log WHERE action = 'delete' AND clip_id = {}",
            a.id
        ))
        .await,
        7
    );
    // A second purge does nothing.
    assert!(matches!(
        l.purge(&a, None).await.unwrap(),
        PurgeOutcome::Skipped { .. }
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_live_clip_is_never_purged_and_unbacked_files_become_missing() {
    let l = Lib::new().await;
    let a = l.clip("A").await;
    // Live: refused.
    assert!(l.purge(&a, None).await.is_err());
    l.assert_all_here(&a);
    // No backup at all: nothing is backed up; files go to `missing`.
    let check = purge::check_backups(&l.site.db, None, &[a.id])
        .await
        .unwrap();
    assert_eq!(check.unbacked(&[a.id]), vec![a.id]);
    assert!(!check.checked_remote);
    l.trash(&a).await;
    assert!(matches!(
        l.purge(&a, None).await.unwrap(),
        PurgeOutcome::Purged { .. }
    ));
    l.assert_all_gone(&a);
    for (fid, _, _) in &a.files {
        assert_eq!(l.state(*fid).await, "missing");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_backup_is_rechecked_at_delete_time() {
    let l = Lib::new().await;
    let a = l.clip("A").await;
    let b = l.clip("B").await;
    l.upload().await;
    // Both verified as far as the DB knows; A's LRF was trashed in Drive since.
    l.remote.trash(&a.files[1].2);
    let check = purge::check_backups(&l.site.db, Some(&l.remote), &[a.id, b.id])
        .await
        .unwrap();
    assert_eq!(check.unbacked(&[a.id, b.id]), vec![a.id]);
    // The failing file lost its backup row (it will be uploaded again).
    assert_eq!(
        l.n(&format!(
            "SELECT count(*) FROM backups WHERE file_id = {}",
            a.files[1].0
        ))
        .await,
        0
    );
    // Purging A anyway (the user confirmed the only copy): the trashed LRF is `missing`,
    // the others `evicted`.
    l.trash(&a).await;
    assert!(matches!(
        l.purge(&a, None).await.unwrap(),
        PurgeOutcome::Purged { .. }
    ));
    assert_eq!(l.state(a.files[0].0).await, "evicted");
    assert_eq!(l.state(a.files[1].0).await, "missing");
    assert_eq!(l.state(a.files[2].0).await, "evicted");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stale_check_is_refused_by_the_database() {
    let l = Lib::new().await;
    let a = l.clip("A").await;
    l.upload().await;
    purge::check_backups(&l.site.db, Some(&l.remote), &[a.id])
        .await
        .unwrap();
    // The check was long ago: the purge marks the files `missing`, never `evicted` on
    // the strength of an old check (the 0010 trigger would refuse that).
    l.exec("UPDATE backups SET checked_at = checked_at - 600000")
        .await;
    l.trash(&a).await;
    assert!(matches!(
        l.purge(&a, None).await.unwrap(),
        PurgeOutcome::Purged { .. }
    ));
    assert_eq!(l.state(a.files[0].0).await, "missing");
}

#[tokio::test(flavor = "multi_thread")]
async fn crash_before_commit_is_put_back_and_after_commit_is_finished() {
    let l = Lib::new().await;
    let a = l.clip("A").await;
    let b = l.clip("B").await;
    l.upload().await;
    purge::check_backups(&l.site.db, Some(&l.remote), &[a.id, b.id])
        .await
        .unwrap();
    l.trash(&a).await;
    l.trash(&b).await;
    let bytes_of = |c: &Clip| -> Vec<Vec<u8>> {
        c.files
            .iter()
            .map(|f| std::fs::read(l.path(&f.2)).unwrap())
            .collect()
    };
    let a_bytes = bytes_of(&a);

    // A: crash after the files were staged, before the commit.
    let f = PurgeFaults::default();
    f.crash_after_stage.store(true, Ordering::SeqCst);
    assert!(l.purge(&a, Some(&f)).await.is_err());
    l.assert_all_gone(&a); // in .deleting/
    // B: crash after the commit, before the staged files were deleted.
    let g = PurgeFaults::default();
    g.crash_after_commit.store(true, Ordering::SeqCst);
    assert!(l.purge(&b, Some(&g)).await.is_err());
    let staged_b = l
        .site
        .library
        .root()
        .join(purge::STAGING_DIR)
        .join(b.id.to_string());
    assert!(staged_b.is_dir());

    let rep = purge::recover(&l.site.db, &l.site.library).await.unwrap();
    assert_eq!(rep.rolled_back, vec![a.id], "{rep:?}");
    assert_eq!(rep.finished, vec![b.id], "{rep:?}");
    assert!(rep.left.is_empty(), "{rep:?}");
    // A: every file back, byte for byte, still present, still in Recently deleted.
    l.assert_all_here(&a);
    assert_eq!(bytes_of(&a), a_bytes);
    for (fid, _, _) in &a.files {
        assert_eq!(l.state(*fid).await, "present");
    }
    assert_eq!(l.deleted_state(a.id).await.as_deref(), Some("trash"));
    assert_eq!(
        l.n(&format!(
            "SELECT count(*) FROM segments WHERE clip_id = {}",
            a.id
        ))
        .await,
        1
    );
    // B: the committed delete finished.
    assert!(!staged_b.exists());
    l.assert_all_gone(&b);
    assert_eq!(l.deleted_state(b.id).await.as_deref(), Some("purged"));
    // The storage manager's own recovery leaves the tombstone alone.
    storage::recover(&l.site.db, &l.site.library).await.unwrap();
    assert_eq!(l.state(b.files[0].0).await, "evicted");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_that_cant_be_moved_keeps_everything_and_a_running_job_blocks() {
    let l = Lib::new().await;
    let a = l.clip("A").await;
    l.trash(&a).await;
    let f = PurgeFaults::default();
    *f.fail_move_suffix.lock().unwrap() = Some("A.AAC".into());
    let out = l.purge(&a, Some(&f)).await.unwrap();
    assert!(matches!(out, PurgeOutcome::Skipped { .. }), "{out:?}");
    l.assert_all_here(&a);
    assert_eq!(l.deleted_state(a.id).await.as_deref(), Some("trash"));
    assert!(
        !l.site
            .library
            .root()
            .join(purge::STAGING_DIR)
            .join(a.id.to_string())
            .exists()
    );

    l.exec(&format!(
        "INSERT INTO jobs (clip_id, kind, state, pipeline_version, priority, created_at) VALUES ({}, 'faces', 'running', 'v', 0, 0)",
        a.id
    ))
    .await;
    let out = l.purge(&a, None).await.unwrap();
    assert!(matches!(out, PurgeOutcome::Skipped { .. }), "{out:?}");
    l.assert_all_here(&a);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_purged_clip_comes_back_from_the_backup() {
    let l = Lib::new().await;
    let a = l.clip("A").await;
    l.upload().await;
    let before: Vec<Vec<u8>> = a
        .files
        .iter()
        .map(|f| std::fs::read(l.path(&f.2)).unwrap())
        .collect();
    purge::check_backups(&l.site.db, Some(&l.remote), &[a.id])
        .await
        .unwrap();
    l.trash(&a).await;
    assert!(matches!(
        l.purge(&a, None).await.unwrap(),
        PurgeOutcome::Purged { .. }
    ));
    // Not back without its original (the clips_purged_guard trigger).
    let r = sqlx::query("UPDATE clips SET deleted_state = NULL, deleted_at = NULL WHERE id = ?1")
        .bind(a.id)
        .execute(l.site.db.pool())
        .await;
    assert!(r.is_err(), "a purged clip came back without its footage");
    // Nor through the Recently deleted restore (that is for files kept here).
    let ch = trash::restore(&l.site.db, &[a.id], Actor::Ui)
        .await
        .unwrap();
    assert!(ch.clip_ids.is_empty());

    let rep = storage::rehydrate(&l.ctx(), &[a.id], &FakeDisk::new(TB, TB), GB)
        .await
        .unwrap();
    assert!(rep.failures.is_empty(), "{rep:?}");
    let after: Vec<Vec<u8>> = a
        .files
        .iter()
        .map(|f| std::fs::read(l.path(&f.2)).unwrap())
        .collect();
    assert_eq!(after, before, "byte for byte");
    sqlx::query("UPDATE clips SET deleted_state = NULL, deleted_at = NULL WHERE id = ?1")
        .bind(a.id)
        .execute(l.site.db.pool())
        .await
        .unwrap();
    assert_eq!(l.deleted_state(a.id).await, None);
}
