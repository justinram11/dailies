//! P10-T3: "Reprocess library with new model" is a reprocess-generation bump of a stage's
//! effective pipeline version. The reconciler queues every clip at background priority,
//! dependents follow once their input is current, the old output stays until the new
//! one is recorded, and stale queued jobs at the old version are dropped.

mod common;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use common::*;
use dailies_jobs::{JobCtx, ResourceClass, Stage, priority, queue};

const IDLE: Duration = Duration::from_secs(20);

/// A stage that writes one row per clip in `results`, replacing the old one in a single
/// transaction at the end of its run (like every real stage), and can be held open.
struct Writer {
    name: &'static str,
    deps: &'static [&'static str],
    gate: Arc<tokio::sync::Semaphore>,
    log: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Stage for Writer {
    fn name(&self) -> &'static str {
        self.name
    }
    fn version(&self) -> String {
        "m1".into()
    }
    fn deps(&self) -> &'static [&'static str] {
        self.deps
    }
    fn resource_class(&self) -> ResourceClass {
        ResourceClass::Cpu
    }
    async fn run(&self, ctx: &JobCtx) -> anyhow::Result<()> {
        let _p = self.gate.acquire().await?;
        let mut tx = ctx.db.pool().begin_with("BEGIN IMMEDIATE").await?;
        sqlx::query("DELETE FROM results WHERE clip_id = ?1 AND stage = ?2")
            .bind(ctx.clip_id)
            .bind(self.name)
            .execute(&mut *tx)
            .await?;
        sqlx::query("INSERT INTO results (clip_id, stage, version) VALUES (?1, ?2, ?3)")
            .bind(ctx.clip_id)
            .bind(self.name)
            .bind(&ctx.pipeline_version)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        self.log.lock().unwrap().push(format!(
            "{}:{}:{}",
            self.name, ctx.clip_id, ctx.pipeline_version
        ));
        Ok(())
    }
}

fn writer(
    name: &'static str,
    deps: &'static [&'static str],
    gate: &Arc<tokio::sync::Semaphore>,
    log: &Arc<Mutex<Vec<String>>>,
) -> Arc<dyn Stage> {
    Arc::new(Writer {
        name,
        deps,
        gate: gate.clone(),
        log: log.clone(),
    })
}

async fn result(db: &dailies_core::Db, clip: i64, stage: &str) -> Option<String> {
    sqlx::query_scalar("SELECT version FROM results WHERE clip_id = ?1 AND stage = ?2")
        .bind(clip)
        .bind(stage)
        .fetch_optional(db.pool())
        .await
        .unwrap()
}

#[tokio::test]
async fn generation_bump_reprocesses_at_background_priority_and_swaps_when_done() {
    let (_d, lib, db) = temp_library().await;
    sqlx::query("CREATE TABLE results (clip_id INTEGER, stage TEXT, version TEXT)")
        .execute(db.pool())
        .await
        .unwrap();
    let clips = [add_clip(&db, "a.MP4").await, add_clip(&db, "b.MP4").await];
    let gate = Arc::new(tokio::sync::Semaphore::new(1000));
    let log = Arc::new(Mutex::new(vec![]));
    let stages = vec![
        writer("proxy", &[], &gate, &log),
        writer("transcribe", &["proxy"], &gate, &log),
        writer("caption", &["transcribe"], &gate, &log),
    ];
    let sched = start(&db, &lib, stages).await;
    sched.wait_idle(IDLE).await.unwrap();
    let reg = sched.registry().clone();
    let v1 = reg.effective_version("transcribe").unwrap();
    let cap1 = reg.effective_version("caption").unwrap();
    for c in clips {
        assert_eq!(
            result(&db, c, "transcribe").await.as_deref(),
            Some(v1.as_str())
        );
    }

    // Hold every job so we can look at the state between "queued" and "done".
    let held = gate.acquire_many(1000).await.unwrap();
    reg.set_generation("transcribe", 1);
    assert_eq!(reg.generation("transcribe"), 1);
    let v2 = reg.effective_version("transcribe").unwrap();
    assert_eq!(
        v2,
        format!("{}+r1#{}", "m1", v1.rsplit('#').next().unwrap())
    );
    // The dependent's effective version changes too (it hashes its input's version);
    // the upstream stage's doesn't.
    assert_ne!(reg.effective_version("caption").unwrap(), cap1);
    assert_eq!(reg.dependents("transcribe"), ["caption"]);
    assert!(reg.effective_version("proxy").unwrap() == "m1");

    sched.reconcile_all().await.unwrap();
    let queued: Vec<(String, i64, String)> =
        sqlx::query_as("SELECT kind, priority, pipeline_version FROM jobs WHERE state IN ('queued','running') ORDER BY id")
            .fetch_all(db.pool())
            .await
            .unwrap();
    // Only transcribe now (caption waits for its new input), at background priority.
    assert_eq!(queued.len(), 2, "{queued:?}");
    for (k, p, v) in &queued {
        assert_eq!(
            (k.as_str(), *p, v.as_str()),
            ("transcribe", priority::REPROCESS, v2.as_str())
        );
    }
    // While the reprocess is pending, the old output is still there and still current in
    // stage_outputs terms for readers (search keeps working on the old transcript).
    for c in clips {
        assert_eq!(
            result(&db, c, "transcribe").await.as_deref(),
            Some(v1.as_str())
        );
    }
    drop(held);
    sched.wait_idle(IDLE).await.unwrap();
    let cap2 = reg.effective_version("caption").unwrap();
    for c in clips {
        assert_eq!(
            result(&db, c, "transcribe").await.as_deref(),
            Some(v2.as_str())
        );
        assert_eq!(
            result(&db, c, "caption").await.as_deref(),
            Some(cap2.as_str())
        );
        assert_eq!(
            result(&db, c, "proxy").await.as_deref(),
            Some("m1"),
            "upstream not redone"
        );
    }
    let progress = queue::stage_progress(&db, &reg).await.unwrap();
    let t = progress.iter().find(|p| p.stage == "transcribe").unwrap();
    assert_eq!((t.current, t.outdated, t.generation), (2, 0, 1));
    sched.shutdown().await;
}

#[tokio::test]
async fn new_ingest_runs_before_reprocess_and_stale_jobs_are_dropped() {
    let (_d, lib, db) = temp_library().await;
    sqlx::query("CREATE TABLE results (clip_id INTEGER, stage TEXT, version TEXT)")
        .execute(db.pool())
        .await
        .unwrap();
    let old = add_clip(&db, "old.MP4").await;
    let gate = Arc::new(tokio::sync::Semaphore::new(1000));
    let log = Arc::new(Mutex::new(vec![]));
    let stages = vec![writer("faces", &[], &gate, &log)];
    let sched = start(&db, &lib, stages).await;
    sched.wait_idle(IDLE).await.unwrap();
    let reg = sched.registry().clone();

    let held = gate.acquire_many(1000).await.unwrap();
    // A failed job at the old version must not linger after the bump.
    let stale = add_clip(&db, "stale.MP4").await;
    sqlx::query(
        "INSERT INTO jobs (clip_id, kind, pipeline_version, priority, state, created_at)
         VALUES (?1, 'faces', 'm1', 100, 'failed', 0)",
    )
    .bind(stale)
    .execute(db.pool())
    .await
    .unwrap();
    reg.set_generations(&BTreeMap::from([("faces".to_string(), 3u32)]));
    assert_eq!(reg.effective_version("faces").unwrap(), "m1+r3");
    assert_eq!(queue::drop_stale_jobs(&db, &reg).await.unwrap(), 1);
    sched.reconcile_all().await.unwrap();
    let new = add_clip(&db, "new.MP4").await;
    sched.reconcile_clip(new, priority::INGEST).await.unwrap();
    let best: (i64, i64) = sqlx::query_as(
        "SELECT clip_id, priority FROM jobs WHERE state IN ('queued', 'running') ORDER BY priority DESC, id LIMIT 1",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(best, (new, priority::INGEST), "new footage first");
    let reproc: i64 = sqlx::query_scalar(
        "SELECT priority FROM jobs WHERE clip_id = ?1 AND state IN ('queued', 'running')",
    )
    .bind(old)
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(reproc, priority::REPROCESS);
    drop(held);
    sched.wait_idle(IDLE).await.unwrap();
    for c in [old, new, stale] {
        assert_eq!(result(&db, c, "faces").await.as_deref(), Some("m1+r3"));
    }
    // Unknown stage names in the config are ignored.
    reg.set_generations(&BTreeMap::from([("nope".to_string(), 1u32)]));
    assert_eq!(reg.effective_version("faces").unwrap(), "m1");
    sched.shutdown().await;
}
