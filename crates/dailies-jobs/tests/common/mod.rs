#![allow(dead_code)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use dailies_core::db::now_ms;
use dailies_core::{Db, Library};
use dailies_jobs::power::NoPower;
use dailies_jobs::queue::Backoff;
use dailies_jobs::{JobCtx, Registry, ResourceClass, Scheduler, SchedulerConfig, Stage};

pub async fn temp_library() -> (tempfile::TempDir, Library, Db) {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::new(dir.path().join("lib"));
    lib.create_tree().unwrap();
    let db = Db::open(&lib).await.unwrap();
    (dir, lib, db)
}

pub async fn add_clip(db: &Db, name: &str) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO clips (original_name, ingested_at) VALUES (?1, ?2) RETURNING id",
    )
    .bind(name)
    .bind(now_ms())
    .fetch_one(db.pool())
    .await
    .unwrap()
}

pub fn fast_config() -> SchedulerConfig {
    SchedulerConfig {
        backoff: Backoff {
            base_ms: 10,
            max_ms: 50,
        },
        poll: Duration::from_millis(50),
        ..Default::default()
    }
}

pub async fn start(db: &Db, lib: &Library, stages: Vec<Arc<dyn Stage>>) -> Scheduler {
    Scheduler::start(
        db.clone(),
        lib.clone(),
        Registry::new(stages).unwrap(),
        fast_config(),
        Box::new(NoPower),
    )
    .await
    .unwrap()
}

/// A configurable test stage that records what ran, in order.
pub struct TestStage {
    pub name: &'static str,
    pub version: String,
    pub deps: &'static [&'static str],
    pub class: ResourceClass,
    pub fail_first: usize,
    pub max_attempts: i64,
    pub work: Duration,
    pub log: Arc<Mutex<Vec<String>>>,
    pub calls: AtomicUsize,
    pub concurrent: Arc<AtomicUsize>,
    pub max_concurrent: Arc<AtomicUsize>,
}

impl TestStage {
    pub fn new(name: &'static str, log: &Arc<Mutex<Vec<String>>>) -> Self {
        Self {
            name,
            version: "v1".into(),
            deps: &[],
            class: ResourceClass::Cpu,
            fail_first: 0,
            max_attempts: 5,
            work: Duration::from_millis(5),
            log: log.clone(),
            calls: AtomicUsize::new(0),
            concurrent: Arc::new(AtomicUsize::new(0)),
            max_concurrent: Arc::new(AtomicUsize::new(0)),
        }
    }
}

#[async_trait]
impl Stage for TestStage {
    fn name(&self) -> &'static str {
        self.name
    }
    fn version(&self) -> String {
        self.version.clone()
    }
    fn deps(&self) -> &'static [&'static str] {
        self.deps
    }
    fn resource_class(&self) -> ResourceClass {
        self.class
    }
    fn max_attempts(&self) -> i64 {
        self.max_attempts
    }
    async fn run(&self, ctx: &JobCtx) -> anyhow::Result<()> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        let now = self.concurrent.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_concurrent.fetch_max(now, Ordering::SeqCst);
        ctx.progress(0.5).await;
        tokio::time::sleep(self.work).await;
        self.concurrent.fetch_sub(1, Ordering::SeqCst);
        if n < self.fail_first {
            anyhow::bail!("simulated failure {}", n + 1);
        }
        self.log
            .lock()
            .unwrap()
            .push(format!("{}:{}", self.name, ctx.clip_id));
        Ok(())
    }
}
