//! P10-T6 optional card cleanup, on a **temp folder pretending to be a card** (a copy of
//! the checked-in fake card), never a real removable drive. The card is cleared only when
//! every file on it is catalogued, verified locally (fresh xxh3) and verified in the
//! backup (fresh re-check); it deletes exactly the catalogued card files and nothing else.

mod common;

use std::path::{Path, PathBuf};

use common::Site;
use common::fake::FakeRemote;
use dailies_backup::card_cleanup::{self, CleanupFaults};
use dailies_backup::upload::{self, Ctx};

struct Card {
    dir: tempfile::TempDir,
    site: Site,
    remote: FakeRemote,
    card: PathBuf,
    card_id: i64,
}

impl Card {
    async fn new() -> Option<Card> {
        let tools = common::tools()?;
        let dir = tempfile::tempdir().unwrap();
        let card = dir.path().join("FAKECARD");
        common::copy_tree(&common::fake_card(), &card);
        let site = Site::new(&dir.path().join("site")).await;
        site.ingest(&card, &tools).await;
        let remote = FakeRemote::new(&dir.path().join("remote"));
        let card_id: i64 = sqlx::query_scalar("SELECT id FROM cards LIMIT 1")
            .fetch_one(site.db.pool())
            .await
            .unwrap();
        Some(Card {
            dir,
            site,
            remote,
            card,
            card_id,
        })
    }
    fn ctx(&self) -> Ctx<'_> {
        Ctx {
            db: &self.site.db,
            library: &self.site.library,
            remote: &self.remote,
            events: None,
        }
    }
    async fn upload(&self) {
        let r = upload::run_cycle(&self.ctx(), &common::fast_opts())
            .await
            .unwrap();
        assert!(r.aborted.is_none(), "{r:?}");
    }
}

fn files(root: &Path) -> Vec<String> {
    let mut v = Vec::new();
    let mut stack = vec![root.to_owned()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else {
                v.push(
                    p.strip_prefix(root)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/"),
                );
            }
        }
    }
    v.sort();
    v
}

#[tokio::test]
async fn clears_only_when_everything_is_verified_and_only_catalogued_files() {
    let Some(c) = Card::new().await else {
        eprintln!("exiftool/ffprobe not found; skipping");
        return;
    };
    let before = files(&c.card);
    let lib_before = files(c.site.library.root());

    // Not backed up yet: blocked, nothing deleted.
    let p = card_cleanup::plan(&c.ctx(), c.card_id, &c.card)
        .await
        .unwrap();
    assert!(!p.ok());
    assert!(
        p.blockers
            .iter()
            .any(|b| b.contains("not verified in the backup")),
        "{p:#?}"
    );
    assert!(
        card_cleanup::clear(&c.ctx(), c.card_id, &c.card, None)
            .await
            .is_err()
    );
    assert_eq!(files(&c.card), before);

    c.upload().await;
    let p = card_cleanup::plan(&c.ctx(), c.card_id, &c.card)
        .await
        .unwrap();
    assert!(p.ok(), "{:#?}", p.blockers);
    assert_eq!(p.label.as_deref(), Some("Pocket4P"));
    let catalogued: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM clip_files WHERE card_id = ?1 AND role IN ('original','lrf','aac','thm','scr','other')",
    )
    .bind(c.card_id)
    .fetch_one(c.site.db.pool())
    .await
    .unwrap();
    assert_eq!(p.files.len() as i64, catalogued);
    assert!(p.clips >= 5);
    assert!(p.left_alone > 0, "system folders and the camera index stay");

    let r = card_cleanup::clear(&c.ctx(), c.card_id, &c.card, None)
        .await
        .unwrap();
    assert_eq!(r.deleted, p.files.len());
    assert!(r.skipped.is_empty(), "{:?}", r.skipped);
    let after = files(&c.card);
    for f in &p.files {
        assert!(!after.contains(&f.card_path), "{} still there", f.card_path);
    }
    // Everything the importer ignores is still there; nothing else went.
    let gone: Vec<&String> = before.iter().filter(|f| !after.contains(f)).collect();
    assert_eq!(gone.len(), p.files.len());
    for keep in [
        ".Trashes/501/DJI_20261124154044_0001_D.MP4",
        "MISC/IDX/0001.idx",
    ] {
        assert!(
            after.iter().any(|f| f == keep),
            "{keep} must stay: {after:?}"
        );
    }
    // The library is untouched.
    assert_eq!(files(c.site.library.root()), lib_before);
    // A second plan finds nothing to clear.
    let p = card_cleanup::plan(&c.ctx(), c.card_id, &c.card)
        .await
        .unwrap();
    assert!(!p.ok());
    drop(c.dir);
}

#[tokio::test]
async fn blocked_by_a_trashed_backup_copy_a_changed_local_copy_or_a_new_clip() {
    let Some(c) = Card::new().await else {
        return;
    };
    c.upload().await;
    let before = files(&c.card);
    let (orig_id, orig): (i64, String) = sqlx::query_as(
        "SELECT id, path FROM clip_files WHERE role = 'original' ORDER BY id LIMIT 1",
    )
    .fetch_one(c.site.db.pool())
    .await
    .unwrap();

    // Trashed in the backup: blocked, and the row is cleared so it re-uploads.
    c.remote.trash(&orig);
    let p = card_cleanup::plan(&c.ctx(), c.card_id, &c.card)
        .await
        .unwrap();
    assert!(!p.ok());
    assert!(
        p.blockers
            .iter()
            .any(|b| b.contains("not verified in the backup")),
        "{p:#?}"
    );
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM backups WHERE file_id = ?1")
        .bind(orig_id)
        .fetch_one(c.site.db.pool())
        .await
        .unwrap();
    assert_eq!(rows, 0);
    c.upload().await;
    assert!(
        card_cleanup::plan(&c.ctx(), c.card_id, &c.card)
            .await
            .unwrap()
            .ok()
    );

    // The library copy changed (same size): blocked.
    let lp = c.site.library.join_relative(&orig).unwrap();
    let good = std::fs::read(&lp).unwrap();
    let mut bad = good.clone();
    bad[10] ^= 1;
    std::fs::write(&lp, &bad).unwrap();
    let p = card_cleanup::plan(&c.ctx(), c.card_id, &c.card)
        .await
        .unwrap();
    assert!(
        p.blockers
            .iter()
            .any(|b| b.contains("differs from the card")),
        "{p:#?}"
    );
    std::fs::write(&lp, &good).unwrap();

    // A clip shot after the import: blocked.
    let src = c.card.join("DCIM/DJI_001/DJI_20261124160000_0003_D.MP4");
    let newer = c.card.join("DCIM/DJI_001/DJI_20261126120000_0099_D.MP4");
    std::fs::copy(&src, &newer).unwrap();
    let p = card_cleanup::plan(&c.ctx(), c.card_id, &c.card)
        .await
        .unwrap();
    assert!(
        p.blockers.iter().any(|b| b.contains("not imported yet")),
        "{p:#?}"
    );
    assert!(
        card_cleanup::clear(&c.ctx(), c.card_id, &c.card, None)
            .await
            .is_err()
    );
    std::fs::remove_file(&newer).unwrap();
    assert_eq!(files(&c.card), before, "nothing was deleted");

    // The library folder itself is never treated as a card.
    let lib = c.site.library.root().to_owned();
    let p = card_cleanup::plan(&c.ctx(), c.card_id, &lib).await.unwrap();
    assert!(p.blockers.iter().any(|b| b.contains("library")), "{p:#?}");
    let parent = lib.parent().unwrap().to_owned();
    let p = card_cleanup::plan(&c.ctx(), c.card_id, &parent)
        .await
        .unwrap();
    assert!(!p.ok());

    // A file that changes between the check and the delete is skipped, not deleted.
    let victim = c.card.join("DCIM/DJI_001/DJI_20261124160000_0003_D.MP4");
    let v2 = victim.clone();
    let faults = CleanupFaults {
        before_delete: Some(Box::new(move || {
            std::fs::OpenOptions::new()
                .append(true)
                .open(&v2)
                .and_then(|mut f| std::io::Write::write_all(&mut f, b"x"))
                .unwrap();
        })),
    };
    let r = card_cleanup::clear(&c.ctx(), c.card_id, &c.card, Some(&faults))
        .await
        .unwrap();
    assert_eq!(r.skipped.len(), 1, "{r:?}");
    assert!(victim.exists());
}
