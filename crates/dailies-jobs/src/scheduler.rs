//! The scheduler: claims runnable jobs within per-class concurrency caps, runs them,
//! records outputs, retries with backoff, and holds a wake lock while busy.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dailies_core::db::now_ms;
use dailies_core::{ClipId, Db, Library};
use tokio::sync::{Notify, broadcast, watch};
use tokio::task::JoinHandle;

use crate::events::JobEvent;
use crate::power::{self, Power, WakeGuard};
use crate::queue::{self, Backoff, Claimed};
use crate::stage::{JobCtx, Registry, ResourceClass, priority};

#[derive(Debug, Clone)]
pub struct SchedulerConfig {
    pub limits: HashMap<ResourceClass, usize>,
    /// Pairs of classes that never run at the same time. Default: the VLM (`GpuHeavy`)
    /// and Whisper / the embedding server (`GpuLight`), which share the GPU (P5).
    pub exclusive: Vec<(ResourceClass, ResourceClass)>,
    pub backoff: Backoff,
    /// Upper bound on how long the loop sleeps without a kick.
    pub poll: Duration,
    pub only_on_ac_power: bool,
    /// Only start jobs after this much user inactivity.
    pub only_when_idle: Option<Duration>,
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        let limits = HashMap::from([
            (ResourceClass::Io, 2),
            (ResourceClass::Cpu, 2),
            (ResourceClass::GpuHeavy, 1),
            (ResourceClass::GpuLight, 1),
            (ResourceClass::Media, 1),
        ]);
        Self {
            limits,
            exclusive: vec![(ResourceClass::GpuHeavy, ResourceClass::GpuLight)],
            backoff: Backoff::default(),
            poll: Duration::from_secs(2),
            only_on_ac_power: false,
            only_when_idle: None,
        }
    }
}

struct Inner {
    db: Db,
    library: Library,
    registry: Registry,
    cfg: Mutex<SchedulerConfig>,
    power: Box<dyn Power>,
    events: broadcast::Sender<JobEvent>,
    paused: AtomicBool,
    notify: Notify,
    running: Mutex<HashMap<ResourceClass, usize>>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
    wake: Mutex<Option<Box<dyn WakeGuard>>>,
    stop_tx: watch::Sender<bool>,
}

/// Handle to a running scheduler. Cheap to clone.
#[derive(Clone)]
pub struct Scheduler {
    inner: Arc<Inner>,
    main: Arc<Mutex<Option<JoinHandle<()>>>>,
}

impl Scheduler {
    /// Recover interrupted jobs, reconcile every clip, and start the loop.
    pub async fn start(
        db: Db,
        library: Library,
        registry: Registry,
        cfg: SchedulerConfig,
        power: Box<dyn Power>,
    ) -> anyhow::Result<Self> {
        let recovered = queue::recover_interrupted(&db).await?;
        if recovered > 0 {
            tracing::warn!(recovered, "requeued jobs interrupted by a crash or quit");
        }
        let created = queue::reconcile_all(&db, &registry, priority::BACKFILL).await?;
        tracing::info!(
            created,
            stages = registry.stages().len(),
            "reconciled library"
        );
        let (events, _) = broadcast::channel(1024);
        let (stop_tx, stop_rx) = watch::channel(false);
        let inner = Arc::new(Inner {
            db,
            library,
            registry,
            cfg: Mutex::new(cfg),
            power,
            events,
            paused: AtomicBool::new(false),
            notify: Notify::new(),
            running: Mutex::new(HashMap::new()),
            tasks: Mutex::new(Vec::new()),
            wake: Mutex::new(None),
            stop_tx,
        });
        let main = tokio::spawn(run_loop(inner.clone(), stop_rx));
        Ok(Self {
            inner,
            main: Arc::new(Mutex::new(Some(main))),
        })
    }

    pub fn subscribe(&self) -> broadcast::Receiver<JobEvent> {
        self.inner.events.subscribe()
    }
    pub fn db(&self) -> &Db {
        &self.inner.db
    }
    pub fn registry(&self) -> &Registry {
        &self.inner.registry
    }

    /// Stop starting new jobs (running ones finish).
    pub fn pause(&self) {
        self.inner.paused.store(true, Ordering::SeqCst);
    }
    pub fn resume(&self) {
        self.inner.paused.store(false, Ordering::SeqCst);
        self.kick();
    }
    pub fn is_paused(&self) -> bool {
        self.inner.paused.load(Ordering::SeqCst)
    }
    pub fn set_power_options(&self, only_on_ac_power: bool, only_when_idle: Option<Duration>) {
        let mut c = self.inner.cfg.lock().unwrap();
        c.only_on_ac_power = only_on_ac_power;
        c.only_when_idle = only_when_idle;
        drop(c);
        self.kick();
    }
    /// Wake the loop now (e.g. after inserting a clip).
    pub fn kick(&self) {
        self.inner.notify.notify_one();
    }

    /// Derive jobs for a clip (call after ingest) and wake the loop.
    pub async fn reconcile_clip(&self, clip: ClipId, base_priority: i64) -> anyhow::Result<u64> {
        let n = queue::reconcile_clip(&self.inner.db, &self.inner.registry, clip, base_priority)
            .await?;
        self.kick();
        Ok(n)
    }

    pub async fn reconcile_all(&self) -> anyhow::Result<u64> {
        let n =
            queue::reconcile_all(&self.inner.db, &self.inner.registry, priority::BACKFILL).await?;
        self.kick();
        Ok(n)
    }

    pub fn running_jobs(&self) -> usize {
        self.inner.running.lock().unwrap().values().sum()
    }

    pub fn holds_wake_lock(&self) -> bool {
        self.inner.wake.lock().unwrap().is_some()
    }

    /// Stop the loop and abort running jobs. Aborted jobs stay `running` in the DB and are
    /// requeued on the next start, exactly like a crash.
    pub async fn shutdown(&self) {
        let _ = self.inner.stop_tx.send(true);
        self.inner.notify.notify_one();
        let main = self.main.lock().unwrap().take();
        if let Some(m) = main {
            let _ = m.await;
        }
        let tasks: Vec<_> = std::mem::take(&mut *self.inner.tasks.lock().unwrap());
        for t in &tasks {
            t.abort();
        }
        for t in tasks {
            let _ = t.await;
        }
        self.inner.wake.lock().unwrap().take();
    }

    /// Test helper: wait until nothing is running and nothing is runnable within `within`.
    pub async fn wait_idle(&self, timeout: Duration) -> anyhow::Result<()> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let c = queue::counts(&self.inner.db).await?;
            if c.running == 0 && c.queued == 0 && self.running_jobs() == 0 {
                return Ok(());
            }
            anyhow::ensure!(
                tokio::time::Instant::now() < deadline,
                "queue not idle: {c:?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

async fn run_loop(inner: Arc<Inner>, mut stop: watch::Receiver<bool>) {
    loop {
        if *stop.borrow() {
            break;
        }
        let cfg = inner.cfg.lock().unwrap().clone();
        let gate = !inner.paused.load(Ordering::SeqCst)
            && power::gate_open(
                inner.power.as_ref(),
                cfg.only_on_ac_power,
                cfg.only_when_idle,
            );
        if gate {
            for class in ResourceClass::ALL {
                let limit = cfg.limits.get(&class).copied().unwrap_or(1);
                // Classes that may not run alongside this one (the VLM and Whisper share
                // the GPU): while one of them is busy this class waits; when all are free,
                // the best job of the whole group runs (priority, then age), so neither
                // starves the other.
                let partners: Vec<ResourceClass> = cfg
                    .exclusive
                    .iter()
                    .filter_map(|&(a, b)| {
                        if a == class {
                            Some(b)
                        } else if b == class {
                            Some(a)
                        } else {
                            None
                        }
                    })
                    .collect();
                let mut kinds = inner.registry.kinds_for(class);
                for p in &partners {
                    kinds.extend(inner.registry.kinds_for(*p));
                }
                loop {
                    let (busy, partner_busy) = {
                        let running = inner.running.lock().unwrap();
                        let n = |c: &ResourceClass| running.get(c).copied().unwrap_or(0);
                        (n(&class), partners.iter().map(n).sum::<usize>())
                    };
                    if busy >= limit || partner_busy > 0 {
                        break;
                    }
                    match queue::claim_next(&inner.db, &kinds).await {
                        Ok(Some(job)) => {
                            let class = inner
                                .registry
                                .get(&job.kind)
                                .map(|s| s.resource_class())
                                .unwrap_or(class);
                            *inner.running.lock().unwrap().entry(class).or_default() += 1;
                            let h = tokio::spawn(run_job(inner.clone(), job, class, cfg.backoff));
                            let mut tasks = inner.tasks.lock().unwrap();
                            tasks.retain(|t| !t.is_finished());
                            tasks.push(h);
                        }
                        Ok(None) => break,
                        Err(e) => {
                            tracing::error!(error = %e, "claiming a job failed");
                            break;
                        }
                    }
                }
            }
        }
        update_wake_lock(&inner, gate).await;

        // Sleep until kicked, stopped, the next backoff expires, or the poll interval.
        let mut wait = cfg.poll;
        if let Ok(Some(nb)) = queue::next_wakeup_ms(&inner.db).await {
            let ms = (nb - now_ms()).max(5) as u64;
            wait = wait.min(Duration::from_millis(ms));
        }
        tokio::select! {
            _ = inner.notify.notified() => {}
            _ = tokio::time::sleep(wait) => {}
            _ = stop.changed() => {}
        }
    }
}

/// Hold the wake lock while anything runs or is runnable (and the gate is open); release it
/// when the queue drains. With "AC only" on and the machine on battery the gate is closed,
/// so no lock is held.
async fn update_wake_lock(inner: &Inner, gate: bool) {
    let running: usize = inner.running.lock().unwrap().values().sum();
    let pending = gate
        && sqlx::query_scalar::<_, i64>("SELECT count(*) FROM jobs WHERE state = 'queued'")
            .fetch_one(inner.db.pool())
            .await
            .map(|n| n > 0)
            .unwrap_or(false);
    let want = running > 0 || pending;
    let mut wake = inner.wake.lock().unwrap();
    match (want, wake.is_some()) {
        (true, false) => {
            tracing::debug!("acquiring wake lock");
            *wake = Some(inner.power.wake_lock());
        }
        (false, true) => {
            tracing::debug!("queue drained, releasing wake lock");
            *wake = None;
        }
        _ => {}
    }
}

fn event(job: &Claimed, state: &str, error: Option<String>) -> JobEvent {
    JobEvent {
        job_id: job.id,
        clip_id: job.clip_id,
        kind: job.kind.clone(),
        state: state.into(),
        attempt: job.attempt,
        progress: None,
        error,
    }
}

async fn run_job(inner: Arc<Inner>, job: Claimed, class: ResourceClass, backoff: Backoff) {
    let _ = inner.events.send(event(&job, "running", None));
    let (result, max_attempts): (Result<(), String>, i64) =
        match inner.registry.get(&job.kind).cloned() {
            None => (Err(format!("no stage {:?} in this build", job.kind)), 1),
            Some(stage) => {
                let ctx = JobCtx {
                    job_id: job.id,
                    clip_id: job.clip_id,
                    kind: job.kind.clone(),
                    attempt: job.attempt,
                    pipeline_version: job.pipeline_version.clone(),
                    db: inner.db.clone(),
                    library: inner.library.clone(),
                    events: inner.events.clone(),
                };
                let max = stage.max_attempts();
                // Own task, so a panic becomes a job failure, not a dead scheduler.
                let r = match tokio::spawn(async move { stage.run(&ctx).await }).await {
                    Ok(Ok(())) => Ok(()),
                    Ok(Err(e)) => Err(format!("{e:#}")),
                    Err(join) => Err(format!("stage panicked: {join}")),
                };
                (r, max)
            }
        };
    match result {
        Ok(()) => match queue::complete(&inner.db, &job).await {
            Ok(()) => {
                tracing::info!(job = job.id, kind = %job.kind, clip = job.clip_id, "job done");
                let _ = inner.events.send(event(&job, "done", None));
                // Dependents of this stage may be runnable now.
                let prio = job.priority.max(priority::BACKFILL);
                if let Err(e) =
                    queue::reconcile_clip(&inner.db, &inner.registry, job.clip_id, prio).await
                {
                    tracing::error!(error = %e, "reconcile after job failed");
                }
            }
            Err(e) => tracing::error!(error = %e, job = job.id, "recording job output failed"),
        },
        Err(msg) => match queue::fail(&inner.db, &job, &msg, max_attempts, backoff).await {
            Ok(dead) => {
                tracing::warn!(job = job.id, kind = %job.kind, attempt = job.attempt, dead, error = %msg, "job failed");
                let state = if dead { "failed" } else { "queued" };
                let _ = inner.events.send(event(&job, state, Some(msg)));
            }
            Err(e) => tracing::error!(error = %e, job = job.id, "recording job failure failed"),
        },
    }
    if let Some(n) = inner.running.lock().unwrap().get_mut(&class) {
        *n = n.saturating_sub(1);
    }
    inner.notify.notify_one();
}
