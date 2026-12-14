//! P1-T4 acceptance: retry, dependency ordering, reconcile-after-new-stage, resource caps,
//! pause/resume, wake lock. Crash recovery is in `crash.rs`.

mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::*;
use dailies_jobs::power::{Power, WakeGuard};
use dailies_jobs::{Registry, ResourceClass, Scheduler, Stage, priority, queue};

const IDLE: Duration = Duration::from_secs(20);

#[tokio::test]
async fn retries_with_backoff_then_succeeds() {
    let (_d, lib, db) = temp_library().await;
    let clip = add_clip(&db, "a.MP4").await;
    let log = Arc::new(Mutex::new(vec![]));
    let mut s = TestStage::new("flaky", &log);
    s.fail_first = 2;
    let sched = start(&db, &lib, vec![Arc::new(s)]).await;
    let mut ev = sched.subscribe();
    sched.wait_idle(IDLE).await.unwrap();

    let (state, attempts, err): (String, i64, Option<String>) =
        sqlx::query_as("SELECT state, attempts, last_error FROM jobs WHERE clip_id = ?1")
            .bind(clip)
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!((state.as_str(), attempts), ("done", 3));
    assert!(err.is_none());
    assert_eq!(*log.lock().unwrap(), [format!("flaky:{clip}")]);

    let mut states = vec![];
    while let Ok(e) = ev.try_recv() {
        states.push(e.state);
    }
    assert!(
        states.iter().filter(|s| *s == "queued").count() >= 1,
        "{states:?}"
    );
    assert!(states.contains(&"done".to_string()));
    sched.shutdown().await;
}

#[tokio::test]
async fn gives_up_after_attempt_cap() {
    let (_d, lib, db) = temp_library().await;
    add_clip(&db, "a.MP4").await;
    let log = Arc::new(Mutex::new(vec![]));
    let mut s = TestStage::new("broken", &log);
    s.fail_first = usize::MAX;
    s.max_attempts = 3;
    let sched = start(&db, &lib, vec![Arc::new(s)]).await;
    sched.wait_idle(IDLE).await.unwrap();
    let (state, attempts, err): (String, i64, Option<String>) =
        sqlx::query_as("SELECT state, attempts, last_error FROM jobs")
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!((state.as_str(), attempts), ("failed", 3));
    assert!(err.unwrap().contains("simulated failure 3"));

    // A failed job is not re-derived at the same version, but can be retried by hand.
    assert_eq!(sched.reconcile_all().await.unwrap(), 0);
    let id: i64 = sqlx::query_scalar("SELECT id FROM jobs")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert!(queue::retry_failed(&db, id).await.unwrap());
    sched.shutdown().await;
}

#[tokio::test]
async fn dependencies_run_in_order() {
    let (_d, lib, db) = temp_library().await;
    let c1 = add_clip(&db, "a.MP4").await;
    let c2 = add_clip(&db, "b.MP4").await;
    let log = Arc::new(Mutex::new(vec![]));
    let proxy = TestStage::new("proxy", &log);
    let mut scenes = TestStage::new("scene_split", &log);
    scenes.deps = &["proxy"];
    let mut caption = TestStage::new("caption", &log);
    caption.deps = &["proxy", "scene_split"];
    caption.class = ResourceClass::GpuHeavy;
    // Register out of order on purpose.
    let stages: Vec<Arc<dyn Stage>> = vec![Arc::new(caption), Arc::new(scenes), Arc::new(proxy)];

    // Before anything runs, only the root stage has jobs.
    let reg = Registry::new(stages.clone()).unwrap();
    queue::reconcile_all(&db, &reg, priority::INGEST)
        .await
        .unwrap();
    let kinds: Vec<String> = sqlx::query_scalar("SELECT DISTINCT kind FROM jobs")
        .fetch_all(db.pool())
        .await
        .unwrap();
    assert_eq!(kinds, ["proxy"]);

    let sched = start(&db, &lib, stages).await;
    sched.wait_idle(IDLE).await.unwrap();
    let log = log.lock().unwrap().clone();
    for c in [c1, c2] {
        let pos = |k: &str| log.iter().position(|e| *e == format!("{k}:{c}")).unwrap();
        assert!(pos("proxy") < pos("scene_split"), "{log:?}");
        assert!(pos("scene_split") < pos("caption"), "{log:?}");
    }
    assert_eq!(log.len(), 6);
    sched.shutdown().await;
}

#[tokio::test]
async fn reconcile_after_new_stage_and_version_bump() {
    let (_d, lib, db) = temp_library().await;
    let clip = add_clip(&db, "a.MP4").await;
    let log = Arc::new(Mutex::new(vec![]));

    let sched = start(&db, &lib, vec![Arc::new(TestStage::new("proxy", &log))]).await;
    sched.wait_idle(IDLE).await.unwrap();
    sched.shutdown().await;
    assert_eq!(log.lock().unwrap().len(), 1);

    // A later build ships a new stage: only it runs.
    let mut thumbs = TestStage::new("thumbs", &log);
    thumbs.deps = &["proxy"];
    let sched = start(
        &db,
        &lib,
        vec![Arc::new(TestStage::new("proxy", &log)), Arc::new(thumbs)],
    )
    .await;
    sched.wait_idle(IDLE).await.unwrap();
    sched.shutdown().await;
    assert_eq!(
        *log.lock().unwrap(),
        [format!("proxy:{clip}"), format!("thumbs:{clip}")]
    );

    // A model upgrade bumps proxy's version: proxy reprocesses (at reprocess priority) and
    // the change cascades to thumbs through its effective version.
    log.lock().unwrap().clear();
    let mut proxy2 = TestStage::new("proxy", &log);
    proxy2.version = "v2".into();
    let mut thumbs = TestStage::new("thumbs", &log);
    thumbs.deps = &["proxy"];
    let sched = start(&db, &lib, vec![Arc::new(proxy2), Arc::new(thumbs)]).await;
    sched.wait_idle(IDLE).await.unwrap();
    sched.shutdown().await;
    assert_eq!(
        *log.lock().unwrap(),
        [format!("proxy:{clip}"), format!("thumbs:{clip}")]
    );
    let prio: i64 = sqlx::query_scalar(
        "SELECT priority FROM jobs WHERE kind = 'proxy' AND pipeline_version = 'v2'",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(prio, priority::REPROCESS);
    let outputs: i64 = sqlx::query_scalar("SELECT count(*) FROM stage_outputs")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(outputs, 2);
}

#[tokio::test]
async fn resource_class_caps_concurrency() {
    let (_d, lib, db) = temp_library().await;
    for i in 0..4 {
        add_clip(&db, &format!("{i}.MP4")).await;
    }
    let log = Arc::new(Mutex::new(vec![]));
    let mut vlm = TestStage::new("caption", &log);
    vlm.class = ResourceClass::GpuHeavy;
    vlm.work = Duration::from_millis(40);
    let vlm_max = vlm.max_concurrent.clone();
    let mut io = TestStage::new("copy", &log);
    io.class = ResourceClass::Io;
    io.work = Duration::from_millis(40);
    let io_max = io.max_concurrent.clone();
    let sched = start(&db, &lib, vec![Arc::new(vlm), Arc::new(io)]).await;
    sched.wait_idle(IDLE).await.unwrap();
    assert_eq!(
        vlm_max.load(Ordering::SeqCst),
        1,
        "gpu_heavy is capped at 1"
    );
    assert_eq!(io_max.load(Ordering::SeqCst), 2, "io runs 2 at a time");
    sched.shutdown().await;
}

/// P5: the VLM (gpu_heavy) and Whisper (gpu_light) never run at the same time, and both
/// make progress (the group runs its best job by priority, then age).
#[tokio::test]
async fn vlm_and_whisper_never_overlap() {
    let (_d, lib, db) = temp_library().await;
    for i in 0..4 {
        add_clip(&db, &format!("{i}.MP4")).await;
    }
    let log = Arc::new(Mutex::new(vec![]));
    let shared = Arc::new(AtomicUsize::new(0));
    let shared_max = Arc::new(AtomicUsize::new(0));
    let mut vlm = TestStage::new("caption", &log);
    vlm.class = ResourceClass::GpuHeavy;
    vlm.work = Duration::from_millis(30);
    vlm.concurrent = shared.clone();
    vlm.max_concurrent = shared_max.clone();
    let mut stt = TestStage::new("transcribe", &log);
    stt.class = ResourceClass::GpuLight;
    stt.work = Duration::from_millis(30);
    stt.concurrent = shared.clone();
    stt.max_concurrent = shared_max.clone();
    let sched = start(&db, &lib, vec![Arc::new(stt), Arc::new(vlm)]).await;
    sched.wait_idle(IDLE).await.unwrap();
    assert_eq!(
        shared_max.load(Ordering::SeqCst),
        1,
        "gpu_heavy and gpu_light overlapped"
    );
    let ran = log.lock().unwrap().clone();
    assert_eq!(ran.len(), 8, "{ran:?}");
    sched.shutdown().await;
}

#[tokio::test]
async fn priorities_order_the_queue() {
    let (_d, lib, db) = temp_library().await;
    let old = add_clip(&db, "old.MP4").await;
    let log = Arc::new(Mutex::new(vec![]));
    let reg = Registry::new(vec![
        Arc::new(TestStage::new("proxy", &log)) as Arc<dyn Stage>
    ])
    .unwrap();
    queue::reconcile_clip(&db, &reg, old, priority::BACKFILL)
        .await
        .unwrap();
    let new = add_clip(&db, "new.MP4").await;
    queue::reconcile_clip(&db, &reg, new, priority::INGEST)
        .await
        .unwrap();
    let first = queue::claim_next(&db, &["proxy"]).await.unwrap().unwrap();
    assert_eq!(first.clip_id, new, "new ingest beats backfill");
    let _ = lib;
}

#[tokio::test]
async fn pause_and_resume() {
    let (_d, lib, db) = temp_library().await;
    let log = Arc::new(Mutex::new(vec![]));
    let sched = start(&db, &lib, vec![Arc::new(TestStage::new("proxy", &log))]).await;
    sched.pause();
    let clip = add_clip(&db, "a.MP4").await;
    sched.reconcile_clip(clip, priority::INGEST).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(log.lock().unwrap().is_empty(), "paused: nothing starts");
    sched.resume();
    sched.wait_idle(IDLE).await.unwrap();
    assert_eq!(log.lock().unwrap().len(), 1);
    sched.shutdown().await;
}

struct CountingPower(Arc<AtomicUsize>);
struct CountingGuard(Arc<AtomicUsize>);
impl WakeGuard for CountingGuard {}
impl Drop for CountingGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}
impl Power for CountingPower {
    fn on_ac_power(&self) -> Option<bool> {
        Some(true)
    }
    fn idle_for(&self) -> Option<Duration> {
        None
    }
    fn wake_lock(&self) -> Box<dyn WakeGuard> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Box::new(CountingGuard(self.0.clone()))
    }
}

#[tokio::test]
async fn wake_lock_held_while_busy_and_released_when_drained() {
    let (_d, lib, db) = temp_library().await;
    let log = Arc::new(Mutex::new(vec![]));
    let mut slow = TestStage::new("proxy", &log);
    slow.work = Duration::from_millis(400);
    let held = Arc::new(AtomicUsize::new(0));
    let sched = Scheduler::start(
        db.clone(),
        lib.clone(),
        Registry::new(vec![Arc::new(slow) as Arc<dyn Stage>]).unwrap(),
        fast_config(),
        Box::new(CountingPower(held.clone())),
    )
    .await
    .unwrap();
    let clip = add_clip(&db, "a.MP4").await;
    sched.reconcile_clip(clip, priority::INGEST).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        held.load(Ordering::SeqCst),
        1,
        "lock held while the job runs"
    );
    sched.wait_idle(IDLE).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(held.load(Ordering::SeqCst), 0, "lock released once drained");
    assert!(!sched.holds_wake_lock());
    sched.shutdown().await;
}

#[test]
fn registry_rejects_bad_graphs() {
    let log = Arc::new(Mutex::new(vec![]));
    let mut a = TestStage::new("a", &log);
    a.deps = &["missing"];
    assert!(Registry::new(vec![Arc::new(a) as Arc<dyn Stage>]).is_err());
    let mut a = TestStage::new("a", &log);
    a.deps = &["b"];
    let mut b = TestStage::new("b", &log);
    b.deps = &["a"];
    assert!(Registry::new(vec![Arc::new(a) as Arc<dyn Stage>, Arc::new(b)]).is_err());
    let r = Registry::new(vec![
        Arc::new(TestStage::new("a", &log)) as Arc<dyn Stage>,
        Arc::new(TestStage::new("a", &log)),
    ]);
    assert!(r.is_err());
}
