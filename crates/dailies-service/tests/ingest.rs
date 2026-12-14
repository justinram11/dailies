//! P2-T1 + P2-T6 in the service: a card appearing in a watched folder (the stand-in for
//! plugging in the camera) fires `Requested` within 5 s, is imported, its clips get jobs
//! from the reconciler, and `Finished` / `Ready` follow with their notification texts.
//! Also `POST /ingest` (what `dailiesd ingest <path>` uses).

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use dailies_core::Config;
use dailies_core::sidecar::{self, Sidecar};
use dailies_service::{IngestEvent, Service, ServiceOptions, notification_text};

fn tools_present() -> bool {
    let c = Config::default();
    sidecar::locate(Sidecar::ExifTool, &c).is_ok() && sidecar::locate(Sidecar::Ffprobe, &c).is_ok()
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

fn options(dir: &Path, watch: &Path) -> ServiceOptions {
    let cfg_dir = dir.join("cfg");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    let toml = format!(
        "library_root = {:?}\ntimezone = \"America/Los_Angeles\"\n[ingest]\nauto_detect = false\npoll_secs = 1\nwatch_folders = [{:?}]\n",
        dir.join("lib").to_str().unwrap(),
        watch.to_str().unwrap()
    );
    std::fs::write(cfg_dir.join("config.toml"), toml).unwrap();
    let mut o = ServiceOptions::new(cfg_dir);
    o.http_port = Some(0);
    o
}

#[tokio::test]
async fn card_in_watched_folder_is_detected_imported_and_processed() {
    if !tools_present() {
        eprintln!("exiftool/ffprobe not found; skipping");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let slots = dir.path().join("slots");
    std::fs::create_dir_all(&slots).unwrap();
    // A non-camera "drive" is there from the start and must be ignored.
    std::fs::create_dir_all(slots.join("USBSTICK/Documents")).unwrap();
    let svc = Service::start(options(dir.path(), &slots)).await.unwrap();
    let mut rx = svc.subscribe_ingest();

    // "Plug in" the camera: the card appears as a new volume.
    let card_tmp = dir.path().join("staging");
    copy_tree(&fake_card(), &card_tmp);
    let t0 = Instant::now();
    std::fs::rename(&card_tmp, slots.join("Pocket4P")).unwrap();

    let mut requested_after = None;
    let mut finished = None;
    let mut ready = None;
    let deadline = Instant::now() + Duration::from_secs(60);
    while ready.is_none() && Instant::now() < deadline {
        let ev = match tokio::time::timeout(Duration::from_secs(5), rx.recv()).await {
            Ok(Ok(ev)) => ev,
            Ok(Err(_)) => continue,
            Err(_) => continue,
        };
        match &ev {
            IngestEvent::Requested { root, .. } => {
                assert!(root.ends_with("Pocket4P"), "only the camera volume: {root}");
                requested_after.get_or_insert(t0.elapsed());
            }
            IngestEvent::Finished { summary, .. } => finished = Some(summary.clone()),
            IngestEvent::Ready { .. } => ready = Some(ev.clone()),
            IngestEvent::Failed { error, .. } => panic!("ingest failed: {error}"),
            _ => {}
        }
    }
    let requested_after = requested_after.expect("IngestRequested fired");
    assert!(
        requested_after < Duration::from_secs(5),
        "detected in {requested_after:?}"
    );
    let s = finished.expect("finished");
    assert_eq!(s.clips_new, 5);
    let (_, body) = notification_text(&IngestEvent::Finished {
        ingest_id: s.ingest_id,
        summary: s.clone(),
    })
    .unwrap();
    assert!(body.starts_with("Imported 5 clips ("), "{body}");
    assert!(body.ends_with("from Pocket 4 Pro: processing…"), "{body}");

    // The reconciler created and ran a telemetry job for every new clip.
    let done: i64 =
        sqlx::query_scalar("SELECT count(*) FROM jobs WHERE kind = 'telemetry' AND state = 'done'")
            .fetch_one(svc.db().pool())
            .await
            .unwrap();
    assert_eq!(done, 5);
    let (_, body) = notification_text(&ready.expect("ready")).unwrap();
    assert_eq!(body, "Ready: Tuesday 24 Nov, 5 clips");

    // The card is "re-inserted": nothing new, and it doesn't notify.
    std::fs::rename(slots.join("Pocket4P"), dir.path().join("out")).unwrap();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    std::fs::rename(dir.path().join("out"), slots.join("Pocket4P")).unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut again = None;
    while again.is_none() && Instant::now() < deadline {
        if let Ok(Ok(IngestEvent::Finished { summary, .. })) =
            tokio::time::timeout(Duration::from_secs(5), rx.recv()).await
        {
            again = Some(summary);
        }
    }
    let again = again.expect("second ingest");
    assert_eq!(again.clips_new, 0);
    assert_eq!(again.files_copied, 0);
    assert!(
        notification_text(&IngestEvent::Finished {
            ingest_id: 0,
            summary: again
        })
        .is_none()
    );
    svc.shutdown().await;
}

#[tokio::test]
async fn post_ingest_imports_a_folder() {
    if !tools_present() {
        eprintln!("exiftool/ffprobe not found; skipping");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let card = dir.path().join("card");
    copy_tree(&fake_card(), &card);
    let svc = Service::start(options(dir.path(), &dir.path().join("none")))
        .await
        .unwrap();
    let c = reqwest::Client::new();
    let r = c
        .post(format!("{}/ingest", svc.base_url()))
        .bearer_auth(svc.api_token())
        .json(&serde_json::json!({ "path": card }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let s: serde_json::Value = r.json().await.unwrap();
    assert_eq!(s["clipsNew"], 5, "{s}");
    let clips: serde_json::Value = c
        .get(format!("{}/clips", svc.base_url()))
        .bearer_auth(svc.api_token())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(clips.as_array().unwrap().len(), 5);
    // Not media / not a folder.
    let empty = dir.path().join("empty");
    std::fs::create_dir_all(&empty).unwrap();
    let r = c
        .post(format!("{}/ingest", svc.base_url()))
        .bearer_auth(svc.api_token())
        .json(&serde_json::json!({ "path": empty }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    // Unauthenticated: refused.
    let r = c
        .post(format!("{}/ingest", svc.base_url()))
        .json(&serde_json::json!({ "path": card }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    svc.shutdown().await;
}
