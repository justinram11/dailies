//! P10-T6 through the service: off by default, needs a backup, and two confirmations (a
//! one-time token from the check, then the card's name typed back). The "card" is a temp
//! folder copy of the checked-in fake card, never a real drive.

use std::path::{Path, PathBuf};

use dailies_core::Config;
use dailies_core::sidecar::{self, Sidecar};
use dailies_service::{Service, ServiceOptions};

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

fn count_files(d: &Path) -> usize {
    std::fs::read_dir(d)
        .map(|rd| {
            rd.flatten()
                .map(|e| {
                    if e.path().is_dir() {
                        count_files(&e.path())
                    } else {
                        1
                    }
                })
                .sum()
        })
        .unwrap_or(0)
}

#[tokio::test(flavor = "multi_thread")]
async fn card_cleanup_is_opt_in_and_double_confirmed() {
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
    let card = dir.path().join("TESTCARD");
    copy_tree(
        &PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../dailies-ingest/tests/fixtures/fake-card"),
        &card,
    );
    let b = svc.backup();

    // Off by default.
    assert!(
        !Config::load_or_init(&cfg_dir)
            .unwrap()
            .ingest
            .offer_card_cleanup
    );
    let e = b.card_cleanup_plan(&card).await.unwrap_err();
    assert!(e.to_string().contains("off"), "{e}");
    let mut cfg = Config::load_or_init(&cfg_dir).unwrap();
    cfg.ingest.offer_card_cleanup = true;
    cfg.save(&cfg_dir).unwrap();
    // No backup: refused.
    let e = b.card_cleanup_plan(&card).await.unwrap_err();
    assert!(e.to_string().contains("backup"), "{e}");
    b.connect_folder(&dir.path().join("store")).await.unwrap();
    // Never imported: refused.
    assert!(b.card_cleanup_plan(&card).await.is_err());

    svc.ingest().ingest_path(&card, false).await.unwrap();
    let before = count_files(&card);
    // Imported but not uploaded yet: no token.
    let offer = b.card_cleanup_plan(&card).await.unwrap();
    if !offer.ok {
        assert!(offer.confirm_token.is_none());
    }
    b.run_once(false).await.unwrap();
    let offer = b.card_cleanup_plan(&card).await.unwrap();
    assert!(offer.ok, "{:#?}", offer.plan.blockers);
    assert_eq!(offer.confirm_text, "TESTCARD");
    let token = offer.confirm_token.clone().unwrap();

    // Wrong name: refused, and the token is used up.
    assert!(b.card_cleanup_clear(&token, "testcard!").await.is_err());
    let e = b.card_cleanup_clear(&token, "TESTCARD").await.unwrap_err();
    assert!(e.to_string().contains("unknown or was already used"), "{e}");
    assert_eq!(count_files(&card), before, "nothing deleted yet");

    // Turned off between the two steps: refused.
    let offer = b.card_cleanup_plan(&card).await.unwrap();
    let mut cfg = Config::load_or_init(&cfg_dir).unwrap();
    cfg.ingest.offer_card_cleanup = false;
    cfg.save(&cfg_dir).unwrap();
    assert!(
        b.card_cleanup_clear(offer.confirm_token.as_deref().unwrap(), "TESTCARD")
            .await
            .is_err()
    );
    cfg.ingest.offer_card_cleanup = true;
    cfg.save(&cfg_dir).unwrap();

    let offer = b.card_cleanup_plan(&card).await.unwrap();
    let r = b
        .card_cleanup_clear(offer.confirm_token.as_deref().unwrap(), " TESTCARD ")
        .await
        .unwrap();
    assert_eq!(r.deleted, offer.plan.files.len());
    assert_eq!(count_files(&card), before - r.deleted);
    let originals: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM clip_files WHERE role = 'original' AND local_state = 'present'",
    )
    .fetch_one(svc.db().pool())
    .await
    .unwrap();
    assert_eq!(originals, 5, "the library keeps every original");
    svc.shutdown().await;
}
