//! P9-T4 storage manager and P9-T5 rehydrate, against a pure-Rust fake remote and a fake
//! disk (no rclone, no network, no real Drive). The library is synthetic: clips with an
//! original, an LRF and an AAC written into a temp library, uploaded through the real
//! upload worker, so every backup row comes from `verify::record_if_verified`.
//!
//! The invariant tests try to get a local file deleted when its remote copy is missing,
//! trashed, different, or a sidecar is unverified, and must fail to.

mod common;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use common::Site;
use common::fake::{FakeDisk, FakeRemote};
use dailies_backup::storage::{self, ClipOutcome, EvictFaults, Policy, Required, RequiredOutputs};
use dailies_backup::upload::{self, Ctx};
use dailies_backup::{Remote, verify};
use dailies_core::config::EvictionConfig;
use dailies_core::db::now_ms;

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
    /// (file id, role, library-relative path)
    files: Vec<(i64, String, String)>,
    bytes: u64,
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

    /// A clip recorded `day` days into Nov 2026 at `hour`, with original + LRF + AAC (and a
    /// proxy and kept-audio file, which are never evicted), a current `telemetry` output.
    async fn clip(&self, name: &str, day: u32, hour: u32, size: usize) -> Clip {
        let date = format!("2026-11-{day:02}");
        let start = chrono::NaiveDate::from_ymd_opt(2026, 11, day)
            .unwrap()
            .and_hms_opt(hour, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp_millis();
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO clips (original_name, start_utc, local_date, ingested_at)
             VALUES (?1, ?2, ?3, ?4) RETURNING id",
        )
        .bind(format!("{name}.MP4"))
        .bind(start)
        .bind(&date)
        .bind(now_ms())
        .fetch_one(self.site.db.pool())
        .await
        .unwrap();
        let mut files = Vec::new();
        let mut bytes = 0;
        for (role, ext, len) in [
            ("original", "MP4", size),
            ("lrf", "LRF", size / 4),
            ("aac", "AAC", size / 8),
        ] {
            let rel = format!("originals/2026/{date}/{name}.{ext}");
            let fid = self
                .file(Some(id), role, &rel, len, (id as u8) ^ len as u8)
                .await;
            files.push((fid, role.to_owned(), rel));
            bytes += len as u64;
        }
        self.file(Some(id), "proxy", &format!("proxies/{id}.mp4"), 1000, 7)
            .await;
        self.file(Some(id), "audio", &format!("audio/{id}.flac"), 500, 9)
            .await;
        sqlx::query(
            "INSERT INTO stage_outputs (clip_id, stage, pipeline_version, produced_at)
             VALUES (?1, 'telemetry', 't1', 0)",
        )
        .bind(id)
        .execute(self.site.db.pool())
        .await
        .unwrap();
        Clip { id, files, bytes }
    }

    async fn file(&self, clip: Option<i64>, role: &str, rel: &str, len: usize, seed: u8) -> i64 {
        let p = self.site.library.join_relative(rel).unwrap();
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        let bytes: Vec<u8> = (0..len)
            .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
            .collect();
        std::fs::write(&p, &bytes).unwrap();
        let md5 = dailies_backup::md5_bytes(&bytes);
        let (xxh3, _) = dailies_ingest::copy::xxh3_file(&p).unwrap();
        let mtime = std::fs::metadata(&p)
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        sqlx::query_scalar(
            "INSERT INTO clip_files (clip_id, role, name, path, size, mtime, xxh3, md5, local_state, ingested_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'present', ?9) RETURNING id",
        )
        .bind(clip)
        .bind(role)
        .bind(rel.rsplit('/').next().unwrap())
        .bind(rel)
        .bind(len as i64)
        .bind(mtime)
        .bind(xxh3)
        .bind(md5)
        .bind(now_ms())
        .fetch_one(self.site.db.pool())
        .await
        .unwrap()
    }

    async fn upload(&self) {
        let rep = upload::run_cycle(&self.ctx(), &common::fast_opts())
            .await
            .unwrap();
        assert_eq!(rep.failed, 0, "{rep:?}");
        // Count only the storage manager's remote calls from here on.
        self.remote.stats.store(0, Ordering::SeqCst);
    }

    async fn state(&self, file_id: i64) -> String {
        sqlx::query_scalar("SELECT local_state FROM clip_files WHERE id = ?1")
            .bind(file_id)
            .fetch_one(self.site.db.pool())
            .await
            .unwrap()
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.site.library.join_relative(rel).unwrap()
    }

    /// Every file of the clip is on disk and `present`.
    async fn assert_intact(&self, c: &Clip) {
        for (fid, _, rel) in &c.files {
            assert!(self.path(rel).is_file(), "{rel} deleted");
            assert_eq!(self.state(*fid).await, "present", "{rel}");
        }
    }

    async fn assert_evicted(&self, c: &Clip) {
        for (fid, _, rel) in &c.files {
            assert!(!self.path(rel).exists(), "{rel} still on disk");
            assert_eq!(self.state(*fid).await, "evicted", "{rel}");
        }
        // Proxies and kept audio always stay (D17).
        assert!(self.path(&format!("proxies/{}.mp4", c.id)).is_file());
        assert!(self.path(&format!("audio/{}.flac", c.id)).is_file());
    }

    async fn verified(&self, file_id: i64) -> bool {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM backups WHERE file_id = ?1 AND verified_at IS NOT NULL",
        )
        .bind(file_id)
        .fetch_one(self.site.db.pool())
        .await
        .unwrap()
            == 1
    }

    async fn pending(&self) -> Vec<String> {
        upload::pending_files(&self.site.db, self.remote.id())
            .await
            .unwrap()
            .into_iter()
            .map(|f| f.path)
            .collect()
    }

    async fn exec(&self, sql: &str) {
        sqlx::query(sql).execute(self.site.db.pool()).await.unwrap();
    }
}

fn policy() -> Policy {
    Policy::new(
        &EvictionConfig::default(),
        RequiredOutputs(vec![Required {
            stage: "telemetry".into(),
            version: "t1".into(),
            applies: Arc::new(|_| true),
        }]),
    )
}

fn on() -> EvictionConfig {
    EvictionConfig {
        enabled: true,
        ..Default::default()
    }
}

fn always() -> impl Fn() -> bool + Send + Sync {
    || true
}

// ---------------------------------------------------------------------------------------
// Off by default (D22)

#[tokio::test(flavor = "multi_thread")]
async fn off_by_default_low_disk_deletes_nothing_and_warns() {
    let l = Lib::new().await;
    let a = l.clip("A", 1, 10, 4000).await;
    let b = l.clip("B", 2, 10, 4000).await;
    l.upload().await;
    let cfg = EvictionConfig::default();
    assert!(!cfg.enabled, "eviction is off by default");
    // 1 TB volume, 10 GB free: far below max(15 %, 200 GB).
    let disk = FakeDisk::new(10 * GB, TB);
    let (tx, mut rx) = tokio::sync::broadcast::channel(64);
    let rep = storage::tick(
        &l.site.db,
        &l.site.library,
        Some(&l.ctx()),
        &cfg,
        &policy(),
        &disk,
        Some(&tx),
        &always(),
    )
    .await
    .unwrap();
    assert!(
        rep.pass.is_none(),
        "no eviction pass while the setting is off"
    );
    assert!(rep.plan.below_threshold);
    assert_eq!(rep.plan.threshold_bytes, 200 * GB);
    assert_eq!(rep.plan.evictable_clips, 2);
    assert_eq!(rep.plan.would_free_bytes, a.bytes + b.bytes);
    l.assert_intact(&a).await;
    l.assert_intact(&b).await;
    assert_eq!(
        l.remote.stats.load(Ordering::SeqCst),
        0,
        "not even a re-check"
    );
    let alerts = dailies_backup::state::alerts(&l.site.db).await.unwrap();
    let low = alerts
        .iter()
        .find(|a| a.kind == "low_disk")
        .expect("low_disk alert");
    assert!(low.message.contains("would free"), "{}", low.message);
    assert!(matches!(
        rx.try_recv(),
        Ok(dailies_backup::BackupEvent::Alert { .. })
    ));
    // Raised once, not on every tick.
    storage::tick(
        &l.site.db,
        &l.site.library,
        Some(&l.ctx()),
        &cfg,
        &policy(),
        &disk,
        Some(&tx),
        &always(),
    )
    .await
    .unwrap();
    assert!(rx.try_recv().is_err());
    // Space back: the alert clears.
    disk.free.store(500 * GB, Ordering::SeqCst);
    storage::tick(
        &l.site.db,
        &l.site.library,
        Some(&l.ctx()),
        &cfg,
        &policy(),
        &disk,
        None,
        &always(),
    )
    .await
    .unwrap();
    assert!(
        dailies_backup::state::alerts(&l.site.db)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn low_disk_without_a_backup_warns_too() {
    let l = Lib::new().await;
    let a = l.clip("A", 1, 10, 4000).await;
    let disk = FakeDisk::new(GB, TB);
    for cfg in [EvictionConfig::default(), on()] {
        let rep = storage::tick(
            &l.site.db,
            &l.site.library,
            None,
            &cfg,
            &policy(),
            &disk,
            None,
            &always(),
        )
        .await
        .unwrap();
        assert!(rep.pass.is_none());
    }
    l.assert_intact(&a).await;
    let alerts = dailies_backup::state::alerts(&l.site.db).await.unwrap();
    assert_eq!(alerts.len(), 1);
    assert!(alerts[0].message.contains("Low disk space"));
}

// ---------------------------------------------------------------------------------------
// On: exactly the right files

#[tokio::test(flavor = "multi_thread")]
async fn on_evicts_oldest_unprotected_backed_up_clips_only() {
    let l = Lib::new().await;
    let old = l.clip("OLD", 1, 9, 4000).await;
    let pinned = l.clip("PINNED", 1, 8, 4000).await;
    let starred = l.clip("STARRED", 1, 7, 4000).await;
    let collected = l.clip("COLLECTED", 1, 6, 4000).await;
    let busy = l.clip("BUSY", 1, 5, 4000).await;
    let stale = l.clip("STALE", 1, 4, 4000).await;
    let unverified = l.clip("SIDECAR_UNVERIFIED", 1, 3, 4000).await;
    let newer = l.clip("NEWER", 3, 9, 4000).await;
    let newest = l.clip("NEWEST", 5, 9, 4000).await;
    l.upload().await;
    l.exec(&format!(
        "UPDATE clips SET pinned = 1 WHERE id = {}",
        pinned.id
    ))
    .await;
    l.exec(&format!(
        "UPDATE clips SET rating = 2 WHERE id = {}",
        starred.id
    ))
    .await;
    l.exec("INSERT INTO collections (name, created_at) VALUES ('picks', 0)")
        .await;
    l.exec(&format!(
        "INSERT INTO collection_items (collection_id, clip_id) VALUES (1, {})",
        collected.id
    ))
    .await;
    l.exec(&format!(
        "INSERT INTO jobs (clip_id, kind, pipeline_version, created_at) VALUES ({}, 'caption', 'v', 0)",
        busy.id
    ))
    .await;
    l.exec(&format!(
        "UPDATE stage_outputs SET pipeline_version = 't0' WHERE clip_id = {}",
        stale.id
    ))
    .await;
    // The AAC sidecar's verified row is gone (e.g. the audit cleared it).
    verify::clear(&l.site.db, unverified.files[2].0, l.remote.id())
        .await
        .unwrap();

    let disk = FakeDisk::new(GB, TB);
    let p = storage::plan(
        &l.site.db,
        &l.site.library,
        Some(l.remote.id()),
        &on(),
        &policy(),
        &disk,
    )
    .await
    .unwrap();
    let order: Vec<i64> = p.next.iter().map(|c| c.clip_id).collect();
    assert_eq!(
        order,
        vec![old.id, newer.id, newest.id],
        "oldest first, protected ones out"
    );
    assert_eq!(p.blocked.pinned, 1);
    assert_eq!(p.blocked.starred, 1);
    assert_eq!(p.blocked.in_collection, 1);
    assert_eq!(p.blocked.pending_jobs, 1);
    assert_eq!(p.blocked.outputs_not_current, 1);
    assert_eq!(p.blocked.not_backed_up, 1);

    // Need: free + 2 clips' worth reaches the target → exactly OLD and NEWER.
    let target = GB + old.bytes + 1;
    let rep = storage::run_pass(&l.ctx(), &policy(), &disk, target, &always(), None)
        .await
        .unwrap();
    assert_eq!(rep.evicted, vec![old.id, newer.id], "{rep:?}");
    assert_eq!(rep.freed_bytes, old.bytes + newer.bytes);
    assert!(rep.refused.is_empty() && rep.aborted.is_none(), "{rep:?}");
    l.assert_evicted(&old).await;
    l.assert_evicted(&newer).await;
    for c in [
        &pinned,
        &starred,
        &collected,
        &busy,
        &stale,
        &unverified,
        &newest,
    ] {
        l.assert_intact(c).await;
    }
    // Each file was re-checked on the remote right before (3 files × 2 clips).
    assert_eq!(l.remote.stats.load(Ordering::SeqCst), 6);
    let log = storage::recent_log(&l.site.db, 50).await.unwrap();
    assert_eq!(log.len(), 6);
    assert!(log.iter().all(|r| r.action == "evict"));
    // Remote untouched.
    for (_, _, rel) in old.files.iter().chain(&newer.files) {
        assert!(l.remote.has(rel));
    }
    // The plan now reports them as evicted.
    let p = storage::plan(
        &l.site.db,
        &l.site.library,
        Some(l.remote.id()),
        &on(),
        &policy(),
        &disk,
    )
    .await
    .unwrap();
    assert_eq!(p.evicted_clips, 2);
    assert_eq!(p.evicted_bytes as u64, old.bytes + newer.bytes);

    // tick with the setting on evicts up to the threshold (here: everything evictable).
    let rep = storage::tick(
        &l.site.db,
        &l.site.library,
        Some(&l.ctx()),
        &on(),
        &policy(),
        &disk,
        None,
        &always(),
    )
    .await
    .unwrap();
    assert_eq!(rep.pass.unwrap().evicted, vec![newest.id]);
    l.assert_evicted(&newest).await;
    // Eviction on but not enough to free: the alert says so.
    let alerts = dailies_backup::state::alerts(&l.site.db).await.unwrap();
    assert!(
        alerts
            .iter()
            .any(|a| a.kind == "low_disk" && a.message.contains("can free only"))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn turning_eviction_off_stops_the_pass() {
    let l = Lib::new().await;
    let a = l.clip("A", 1, 9, 4000).await;
    let b = l.clip("B", 2, 9, 4000).await;
    l.upload().await;
    let calls = AtomicUsize::new(0);
    // On for the first clip, then the user turns it off.
    let keep_going = move || calls.fetch_add(1, Ordering::SeqCst) == 0;
    let rep = storage::run_pass(
        &l.ctx(),
        &policy(),
        &FakeDisk::new(GB, TB),
        200 * GB,
        &keep_going,
        None,
    )
    .await
    .unwrap();
    assert_eq!(rep.evicted, vec![a.id]);
    assert_eq!(rep.aborted.as_deref(), Some("eviction was turned off"));
    l.assert_evicted(&a).await;
    l.assert_intact(&b).await;
}

// ---------------------------------------------------------------------------------------
// Invariants: nothing is deleted unless the remote copy holds right now

async fn refused(l: &Lib, c: &Clip) -> ClipOutcome {
    let out = storage::evict_clip(&l.ctx(), &policy(), c.id, None)
        .await
        .unwrap();
    l.assert_intact(c).await;
    assert!(
        !l.site
            .library
            .root()
            .join(storage::STAGING_DIR)
            .read_dir()
            .is_ok_and(|mut d| d.next().is_some()),
        "nothing left in .evicting"
    );
    out
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_deleted_when_the_remote_file_is_missing() {
    let l = Lib::new().await;
    let c = l.clip("A", 1, 9, 4000).await;
    l.upload().await;
    let original = &c.files[0];
    l.remote.forget(&original.2);
    assert!(
        l.verified(original.0).await,
        "verified_at still says backed up"
    );
    let out = refused(&l, &c).await;
    assert!(
        matches!(out, ClipOutcome::Refused { ref requeued, .. } if requeued == &vec![original.2.clone()]),
        "{out:?}"
    );
    assert!(!l.verified(original.0).await, "row cleared");
    assert_eq!(
        l.pending().await,
        vec![original.2.clone()],
        "re-queued for upload"
    );
    // The next cycle uploads it again; then it can be evicted.
    l.upload().await;
    assert!(l.verified(original.0).await);
    assert!(matches!(
        storage::evict_clip(&l.ctx(), &policy(), c.id, None)
            .await
            .unwrap(),
        ClipOutcome::Evicted { .. }
    ));
    l.assert_evicted(&c).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_deleted_when_the_remote_file_is_trashed() {
    let l = Lib::new().await;
    let c = l.clip("A", 1, 9, 4000).await;
    l.upload().await;
    l.remote.trash(&c.files[0].2);
    let out = refused(&l, &c).await;
    assert!(matches!(out, ClipOutcome::Refused { .. }), "{out:?}");
    assert_eq!(l.pending().await, vec![c.files[0].2.clone()]);
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_deleted_when_the_remote_md5_differs() {
    let l = Lib::new().await;
    let c = l.clip("A", 1, 9, 4000).await;
    l.upload().await;
    // Same size, other bytes: only the MD5 can tell.
    l.remote.replace_same_size(&c.files[0].2);
    let out = refused(&l, &c).await;
    assert!(
        matches!(out, ClipOutcome::Refused { ref reason, .. } if reason.contains("Mismatch")),
        "{out:?}"
    );
    assert!(!l.verified(c.files[0].0).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_deleted_when_a_sidecar_fails_the_recheck_or_is_unverified() {
    let l = Lib::new().await;
    let c = l.clip("A", 1, 9, 4000).await;
    let d = l.clip("B", 2, 9, 4000).await;
    l.upload().await;
    // LRF gone from the remote: the original (fine) is not deleted either.
    l.remote.forget(&c.files[1].2);
    let out = refused(&l, &c).await;
    assert!(
        matches!(out, ClipOutcome::Refused { ref requeued, .. } if requeued == &vec![c.files[1].2.clone()]),
        "{out:?}"
    );
    assert!(
        l.verified(c.files[0].0).await,
        "the healthy original keeps its row"
    );
    // AAC never verified (no backups row at all): skipped before any remote call.
    verify::clear(&l.site.db, d.files[2].0, l.remote.id())
        .await
        .unwrap();
    l.exec(&format!(
        "INSERT INTO backup_attempts (file_id, remote, attempts, not_before, updated_at)
         VALUES ({}, 'fake:Dailies', 1, {}, 0)",
        d.files[2].0,
        now_ms() + 3_600_000
    ))
    .await;
    let before = l.remote.stats.load(Ordering::SeqCst);
    let out = refused(&l, &d).await;
    assert!(matches!(out, ClipOutcome::Skipped { .. }), "{out:?}");
    assert_eq!(l.remote.stats.load(Ordering::SeqCst), before);
}

#[tokio::test(flavor = "multi_thread")]
async fn remote_errors_abort_without_deleting_or_clearing() {
    let l = Lib::new().await;
    let c = l.clip("A", 1, 9, 4000).await;
    l.upload().await;
    for flag in [&l.remote.auth_broken, &l.remote.transient] {
        flag.store(true, Ordering::SeqCst);
        let rep = storage::run_pass(
            &l.ctx(),
            &policy(),
            &FakeDisk::new(GB, TB),
            200 * GB,
            &always(),
            None,
        )
        .await
        .unwrap();
        assert!(rep.evicted.is_empty() && rep.aborted.is_some(), "{rep:?}");
        l.assert_intact(&c).await;
        for (fid, _, _) in &c.files {
            assert!(
                l.verified(*fid).await,
                "a flaky remote proves nothing either way"
            );
        }
        flag.store(false, Ordering::SeqCst);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_db_refuses_eviction_without_a_fresh_check() {
    let l = Lib::new().await;
    let c = l.clip("A", 1, 9, 4000).await;
    l.upload().await;
    let (fid, _, _) = &c.files[0];
    // Verified at upload, but checked more than 120 s ago: refused.
    l.exec(&format!(
        "UPDATE backups SET checked_at = {} WHERE file_id = {fid}",
        now_ms() - 10 * 60_000
    ))
    .await;
    let r = sqlx::query("UPDATE clip_files SET local_state = 'evicted' WHERE id = ?1")
        .bind(fid)
        .execute(l.site.db.pool())
        .await;
    assert!(r.is_err(), "stale check must be refused");
    // No backup row at all: refused.
    let (lrf, _, _) = &c.files[1];
    verify::clear(&l.site.db, *lrf, l.remote.id())
        .await
        .unwrap();
    assert!(
        sqlx::query("UPDATE clip_files SET local_state = 'evicted' WHERE id = ?1")
            .bind(lrf)
            .execute(l.site.db.pool())
            .await
            .is_err()
    );
    // A proxy or kept audio: never.
    assert!(
        sqlx::query(
            "UPDATE clip_files SET local_state = 'evicted' WHERE role IN ('proxy', 'audio')"
        )
        .execute(l.site.db.pool())
        .await
        .is_err()
    );
    // After a fresh re-check the state may change.
    let e = l.remote.stat(&c.files[0].2).await.unwrap();
    assert!(
        verify::recheck(&l.site.db, *fid, l.remote.id(), e.as_ref())
            .await
            .unwrap()
            .is_verified()
    );
    sqlx::query("UPDATE clip_files SET local_state = 'evicted' WHERE id = ?1")
        .bind(fid)
        .execute(l.site.db.pool())
        .await
        .unwrap();
}

// ---------------------------------------------------------------------------------------
// Crashes and concurrency

#[tokio::test(flavor = "multi_thread")]
async fn crash_after_commit_or_after_staging_is_recovered_without_loss() {
    let l = Lib::new().await;
    let a = l.clip("A", 1, 9, 4000).await;
    let b = l.clip("B", 2, 9, 4000).await;
    l.upload().await;
    let hashes = |c: &Clip| {
        c.files
            .iter()
            .map(|(_, _, rel)| dailies_ingest::copy::xxh3_file(&l.path(rel)).unwrap().0)
            .collect::<Vec<_>>()
    };
    let (ha, hb) = (hashes(&a), hashes(&b));

    // Died right after the DB said evicted: files are still in place.
    let f = EvictFaults::default();
    f.crash_after_commit.store(true, Ordering::SeqCst);
    assert!(
        storage::evict_clip(&l.ctx(), &policy(), a.id, Some(&f))
            .await
            .is_err()
    );
    // Died after moving the files to .evicting/, before deleting them.
    let f = EvictFaults::default();
    f.crash_after_stage.store(true, Ordering::SeqCst);
    assert!(
        storage::evict_clip(&l.ctx(), &policy(), b.id, Some(&f))
            .await
            .is_err()
    );
    for (_, _, rel) in &b.files {
        assert!(!l.path(rel).exists());
    }
    // Next start.
    let rep = storage::recover(&l.site.db, &l.site.library).await.unwrap();
    assert_eq!(rep.restored.len(), 3, "{rep:?}");
    assert_eq!(rep.present_again.len(), 3, "{rep:?}");
    assert!(rep.left.is_empty());
    l.assert_intact(&a).await;
    l.assert_intact(&b).await;
    assert_eq!((hashes(&a), hashes(&b)), (ha, hb), "same bytes");
    // And they can be evicted properly afterwards.
    assert!(matches!(
        storage::evict_clip(&l.ctx(), &policy(), b.id, None)
            .await
            .unwrap(),
        ClipOutcome::Evicted { .. }
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_that_cant_be_moved_keeps_the_whole_clip() {
    let l = Lib::new().await;
    let a = l.clip("A", 1, 9, 4000).await;
    l.upload().await;
    let f = EvictFaults::default();
    *f.fail_move_role.lock().unwrap() = Some("aac".into());
    let out = storage::evict_clip(&l.ctx(), &policy(), a.id, Some(&f))
        .await
        .unwrap();
    assert!(matches!(out, ClipOutcome::Skipped { .. }), "{out:?}");
    l.assert_intact(&a).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn changes_during_the_check_win() {
    let l = Lib::new().await;
    let a = l.clip("A", 1, 9, 4000).await;
    let b = l.clip("B", 2, 9, 4000).await;
    let c = l.clip("C", 3, 9, 4000).await;
    l.upload().await;
    let db = l.site.db.clone();
    // While A is being re-checked a job is queued for it (e.g. a reprocess).
    let (aid, bid) = (a.id, b.id);
    l.remote.set_on_stat(Some(Box::new(move |path: String| {
        let db = db.clone();
        Box::pin(async move {
            if path.ends_with("A.MP4") {
                sqlx::query("INSERT OR IGNORE INTO jobs (clip_id, kind, pipeline_version, created_at) VALUES (?1, 'proxy', 'v9', 0)")
                    .bind(aid)
                    .execute(db.pool())
                    .await
                    .unwrap();
            }
            if path.ends_with("B.MP4") {
                // ... and B is starred meanwhile.
                sqlx::query("UPDATE clips SET rating = 5 WHERE id = ?1")
                    .bind(bid)
                    .execute(db.pool())
                    .await
                    .unwrap();
            }
        })
    })));
    let rep = storage::run_pass(
        &l.ctx(),
        &policy(),
        &FakeDisk::new(GB, TB),
        200 * GB,
        &always(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(rep.evicted, vec![c.id], "{rep:?}");
    assert_eq!(rep.skipped.len(), 2, "{rep:?}");
    l.assert_intact(&a).await;
    l.assert_intact(&b).await;
    l.assert_evicted(&c).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_ingest_is_untouched() {
    let l = Arc::new(Lib::new().await);
    let a = l.clip("A", 1, 9, 4000).await;
    let b = l.clip("B", 1, 10, 4000).await;
    l.upload().await;
    // An import writes a new clip into the same day folder while the pass runs.
    let l2 = l.clone();
    let (tx, rx) = tokio::sync::oneshot::channel::<Clip>();
    let tx = std::sync::Mutex::new(Some(tx));
    l.remote.set_on_stat(Some(Box::new(move |path: String| {
        let l2 = l2.clone();
        let tx = if path.ends_with("A.MP4") {
            tx.lock().unwrap().take()
        } else {
            None
        };
        Box::pin(async move {
            if let Some(tx) = tx {
                let n = l2.clip("NEW", 1, 11, 4000).await;
                let _ = tx.send(n);
            }
        })
    })));
    let rep = storage::run_pass(
        &l.ctx(),
        &policy(),
        &FakeDisk::new(GB, TB),
        200 * GB,
        &always(),
        None,
    )
    .await
    .unwrap();
    l.remote.set_on_stat(None);
    let new = rx.await.unwrap();
    assert_eq!(rep.evicted, vec![a.id, b.id], "{rep:?}");
    l.assert_evicted(&a).await;
    l.assert_evicted(&b).await;
    l.assert_intact(&new).await;
    assert!(
        !l.verified(new.files[0].0).await,
        "new clip not backed up yet"
    );
}

// ---------------------------------------------------------------------------------------
// P9-T5 rehydrate

#[tokio::test(flavor = "multi_thread")]
async fn rehydrate_brings_back_verified_bytes() {
    let l = Lib::new().await;
    let a = l.clip("A", 1, 9, 40_000).await;
    l.upload().await;
    let before: Vec<(String, i64)> = sqlx::query_as(
        "SELECT xxh3, mtime FROM clip_files WHERE clip_id = ?1 AND role IN ('original','lrf','aac') ORDER BY id",
    )
    .bind(a.id)
    .fetch_all(l.site.db.pool())
    .await
    .unwrap();
    assert!(matches!(
        storage::evict_clip(&l.ctx(), &policy(), a.id, None)
            .await
            .unwrap(),
        ClipOutcome::Evicted { .. }
    ));
    l.assert_evicted(&a).await;

    // A corrupted download is refused: still evicted, nothing at the destination.
    l.remote.corrupt_download.store(true, Ordering::SeqCst);
    let rep = storage::rehydrate(&l.ctx(), &[a.id], &FakeDisk::new(TB, TB), GB)
        .await
        .unwrap();
    assert_eq!(rep.failures.len(), 3, "{rep:?}");
    l.assert_evicted(&a).await;
    assert_eq!(
        std::fs::read_dir(l.site.library.tmp_dir()).unwrap().count(),
        0,
        "no .part left"
    );
    l.remote.corrupt_download.store(false, Ordering::SeqCst);
    // Not enough room: refused before downloading.
    let rep = storage::rehydrate(&l.ctx(), &[a.id], &FakeDisk::new(GB / 2, TB), GB)
        .await
        .unwrap();
    assert!(
        rep.failures.iter().all(|f| f.contains("not enough space")),
        "{rep:?}"
    );

    let (tx, mut rx) = tokio::sync::broadcast::channel(64);
    let mut ctx = l.ctx();
    ctx.events = Some(&tx);
    let rep = storage::rehydrate(&ctx, &[a.id], &FakeDisk::new(TB, TB), GB)
        .await
        .unwrap();
    assert_eq!(
        (rep.files_downloaded, rep.failures.len()),
        (3, 0),
        "{rep:?}"
    );
    assert_eq!(rep.clips, vec![a.id]);
    l.assert_intact(&a).await;
    for ((_, _, rel), (xxh3, mtime)) in a.files.iter().zip(&before) {
        let p = l.path(rel);
        assert_eq!(&dailies_ingest::copy::xxh3_file(&p).unwrap().0, xxh3);
        let mt = std::fs::metadata(&p)
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        assert!((mt - mtime).abs() <= 1000, "card mtime restored");
    }
    let mut progress = 0;
    while let Ok(ev) = rx.try_recv() {
        if matches!(ev, dailies_backup::BackupEvent::RehydrateProgress { .. }) {
            progress += 1;
        }
    }
    assert!(progress >= 3);
    // Just downloaded: not evicted again right away.
    let (cands, blocked) = storage::candidates(&l.site.db, l.remote.id(), &policy())
        .await
        .unwrap();
    assert!(cands.is_empty());
    assert_eq!(blocked.recently_downloaded, 1);
    // Already local: nothing to do.
    let rep = storage::rehydrate(&l.ctx(), &[a.id], &FakeDisk::new(TB, TB), GB)
        .await
        .unwrap();
    assert_eq!(rep.already_local, vec![a.id]);
}

#[tokio::test(flavor = "multi_thread")]
async fn rehydrate_refuses_a_remote_copy_that_is_not_intact() {
    let l = Lib::new().await;
    let a = l.clip("A", 1, 9, 4000).await;
    l.upload().await;
    storage::evict_clip(&l.ctx(), &policy(), a.id, None)
        .await
        .unwrap();
    l.remote.replace_same_size(&a.files[0].2);
    let rep = storage::rehydrate(&l.ctx(), &[a.id], &FakeDisk::new(TB, TB), GB)
        .await
        .unwrap();
    assert_eq!(rep.failures.len(), 1, "{rep:?}");
    assert!(rep.failures[0].contains("not intact"));
    assert_eq!(l.state(a.files[0].0).await, "evicted");
    assert!(!l.path(&a.files[0].2).exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn files_not_backed_up_for_48h_raise_an_alert() {
    let l = Lib::new().await;
    let a = l.clip("A", 1, 9, 4000).await;
    let disk = FakeDisk::new(TB, TB);
    let (cfg, pol) = (EvictionConfig::default(), policy());
    let check = || {
        storage::check(
            &l.site.db,
            &l.site.library,
            Some(l.remote.id()),
            &cfg,
            &pol,
            &disk,
            None,
        )
    };
    check().await.unwrap();
    assert!(
        dailies_backup::state::alerts(&l.site.db)
            .await
            .unwrap()
            .is_empty(),
        "fresh imports are fine"
    );
    l.exec(&format!(
        "UPDATE clip_files SET ingested_at = {} WHERE id = {}",
        now_ms() - 49 * 3600 * 1000,
        a.files[0].0
    ))
    .await;
    check().await.unwrap();
    let alerts = dailies_backup::state::alerts(&l.site.db).await.unwrap();
    assert_eq!(alerts.len(), 1);
    assert_eq!(alerts[0].kind, "unbacked_48h");
    l.upload().await;
    check().await.unwrap();
    assert!(
        dailies_backup::state::alerts(&l.site.db)
            .await
            .unwrap()
            .is_empty()
    );
}
