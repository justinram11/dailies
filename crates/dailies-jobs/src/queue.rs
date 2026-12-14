//! The SQLite-backed queue: reconcile (derive jobs), claim, complete, fail, recover.

use dailies_core::db::now_ms;
use dailies_core::{ClipId, Db};
use serde::Serialize;
use sqlx::Row;

use crate::stage::{Registry, priority};

/// Reconcile one clip: for every stage, if there is no output at the current effective
/// pipeline version and every dependency's output is current, make sure a job row exists.
/// Returns the number of new jobs.
pub async fn reconcile_clip(
    db: &Db,
    reg: &Registry,
    clip: ClipId,
    base_priority: i64,
) -> anyhow::Result<u64> {
    let outputs: Vec<(String, String)> =
        sqlx::query_as("SELECT stage, pipeline_version FROM stage_outputs WHERE clip_id = ?1")
            .bind(clip)
            .fetch_all(db.pool())
            .await?;
    let output_version = |stage: &str| {
        outputs
            .iter()
            .find(|(s, _)| s == stage)
            .map(|(_, v)| v.as_str())
    };
    let Some(source): Option<String> =
        // Deleted clips (Recently deleted, or footage deleted) get no work (D78).
        sqlx::query_scalar("SELECT source_profile FROM clips WHERE id = ?1 AND deleted_at IS NULL")
            .bind(clip)
            .fetch_optional(db.pool())
            .await?
    else {
        return Ok(0);
    };
    let versions = reg.effective_versions();
    let mut created = 0;
    for stage in reg.stages() {
        if !stage.applies_to(&source) {
            continue;
        }
        let current = versions[stage.name()].as_str();
        let have = output_version(stage.name());
        if have == Some(current) {
            continue;
        }
        let deps_ready = stage
            .deps()
            .iter()
            .all(|d| output_version(d) == versions.get(d).map(String::as_str));
        if !deps_ready {
            continue; // enqueued once the dependency finishes
        }
        let prio = if have.is_some() {
            priority::REPROCESS
        } else {
            base_priority
        };
        let r = sqlx::query(
            "INSERT OR IGNORE INTO jobs (clip_id, kind, pipeline_version, priority, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )
        .bind(clip)
        .bind(stage.name())
        .bind(current)
        .bind(prio)
        .bind(now_ms())
        .execute(db.pool())
        .await?;
        created += r.rows_affected();
    }
    Ok(created)
}

/// Reconcile every clip (startup, new stage shipped, model upgrade, restore).
pub async fn reconcile_all(db: &Db, reg: &Registry, base_priority: i64) -> anyhow::Result<u64> {
    let ids: Vec<i64> =
        sqlx::query_scalar("SELECT id FROM clips WHERE deleted_at IS NULL ORDER BY id")
            .fetch_all(db.pool())
            .await?;
    let mut n = 0;
    for id in ids {
        n += reconcile_clip(db, reg, id, base_priority).await?;
    }
    Ok(n)
}

/// Drop queued or failed jobs whose pipeline version is no longer the stage's effective
/// version (after a reprocess generation bump, P10-T3): they would only redo work that
/// is about to be redone at the new version. Running jobs finish. Returns rows removed.
pub async fn drop_stale_jobs(db: &Db, reg: &Registry) -> anyhow::Result<u64> {
    let mut n = 0;
    for (stage, version) in reg.effective_versions() {
        n += sqlx::query(
            "DELETE FROM jobs WHERE kind = ?1 AND pipeline_version != ?2
                AND state IN ('queued', 'failed')",
        )
        .bind(stage)
        .bind(&version)
        .execute(db.pool())
        .await?
        .rows_affected();
    }
    Ok(n)
}

/// Per stage: clips with an output at the current version, at another version, and
/// reprocess jobs waiting or running (for the Settings → Processing table, P10-T3).
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct StageProgress {
    pub stage: String,
    pub version: String,
    pub generation: u32,
    pub current: i64,
    pub outdated: i64,
    pub queued: i64,
    pub running: i64,
    pub failed: i64,
}

pub async fn stage_progress(db: &Db, reg: &Registry) -> anyhow::Result<Vec<StageProgress>> {
    let versions = reg.effective_versions();
    let outs: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT stage, pipeline_version, count(*) FROM stage_outputs GROUP BY stage, pipeline_version",
    )
    .fetch_all(db.pool())
    .await?;
    let jobs: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT kind, state, count(*) FROM jobs WHERE state IN ('queued', 'running', 'failed')
         GROUP BY kind, state",
    )
    .fetch_all(db.pool())
    .await?;
    let mut v = Vec::new();
    for s in reg.stages() {
        let name = s.name();
        let ver = versions[name].clone();
        let mut p = StageProgress {
            stage: name.to_owned(),
            generation: reg.generation(name),
            version: ver.clone(),
            ..Default::default()
        };
        for (st, pv, n) in &outs {
            if st == name {
                if *pv == ver {
                    p.current += n;
                } else {
                    p.outdated += n;
                }
            }
        }
        for (k, state, n) in &jobs {
            if k == name {
                match state.as_str() {
                    "queued" => p.queued += n,
                    "running" => p.running += n,
                    _ => p.failed += n,
                }
            }
        }
        v.push(p);
    }
    Ok(v)
}

/// Crash recovery: one process owns the queue, so anything still `running` at startup was
/// interrupted. Put it back in the queue (its attempt stays counted).
pub async fn recover_interrupted(db: &Db) -> anyhow::Result<u64> {
    let r = sqlx::query(
        "UPDATE jobs SET state = 'queued', started_at = NULL, progress = NULL,
                last_error = coalesce(last_error, 'interrupted')
         WHERE state = 'running'",
    )
    .execute(db.pool())
    .await?;
    Ok(r.rows_affected())
}

#[derive(Debug, Clone)]
pub struct Claimed {
    pub id: i64,
    pub clip_id: i64,
    pub kind: String,
    pub attempt: i64,
    pub pipeline_version: String,
    pub priority: i64,
}

/// Claim the best runnable job whose kind is in `kinds`.
pub async fn claim_next(db: &Db, kinds: &[&str]) -> anyhow::Result<Option<Claimed>> {
    if kinds.is_empty() {
        return Ok(None);
    }
    let placeholders = (0..kinds.len())
        .map(|i| format!("?{}", i + 2))
        .collect::<Vec<_>>()
        .join(",");
    let sql = format!(
        "UPDATE jobs SET state = 'running', attempts = attempts + 1, started_at = ?1, progress = 0
         WHERE id = (SELECT id FROM jobs
                     WHERE state = 'queued' AND not_before <= ?1 AND kind IN ({placeholders})
                     ORDER BY priority DESC, id LIMIT 1)
         RETURNING id, clip_id, kind, attempts, pipeline_version, priority"
    );
    let mut q = sqlx::query(&sql).bind(now_ms());
    for k in kinds {
        q = q.bind(*k);
    }
    let row = q.fetch_optional(db.pool()).await?;
    Ok(row.map(|r| Claimed {
        id: r.get("id"),
        clip_id: r.get("clip_id"),
        kind: r.get("kind"),
        attempt: r.get("attempts"),
        pipeline_version: r.get("pipeline_version"),
        priority: r.get("priority"),
    }))
}

/// Record a successful run: the stage output and the job state, in one transaction.
pub async fn complete(db: &Db, job: &Claimed) -> anyhow::Result<()> {
    let now = now_ms();
    let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query(
        "INSERT INTO stage_outputs (clip_id, stage, pipeline_version, produced_at) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (clip_id, stage) DO UPDATE SET pipeline_version = excluded.pipeline_version,
                                                    produced_at = excluded.produced_at",
    )
    .bind(job.clip_id)
    .bind(&job.kind)
    .bind(&job.pipeline_version)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE jobs SET state = 'done', finished_at = ?1, progress = 1, last_error = NULL WHERE id = ?2",
    )
    .bind(now)
    .bind(job.id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Retry policy: exponential backoff from `base_ms`, capped at `max_ms`.
#[derive(Debug, Clone, Copy)]
pub struct Backoff {
    pub base_ms: i64,
    pub max_ms: i64,
}

impl Default for Backoff {
    fn default() -> Self {
        Self {
            base_ms: 5_000,
            max_ms: 30 * 60_000,
        }
    }
}

impl Backoff {
    /// Delay after the `attempt`-th failure (1-based).
    pub fn delay_ms(&self, attempt: i64) -> i64 {
        let exp = (attempt - 1).clamp(0, 30) as u32;
        self.base_ms.saturating_mul(1i64 << exp).min(self.max_ms)
    }
}

/// Record a failure: requeue with backoff, or mark `failed` once attempts are used up.
/// Returns true if the job is permanently failed.
pub async fn fail(
    db: &Db,
    job: &Claimed,
    error: &str,
    max_attempts: i64,
    backoff: Backoff,
) -> anyhow::Result<bool> {
    let now = now_ms();
    let dead = job.attempt >= max_attempts;
    if dead {
        sqlx::query(
            "UPDATE jobs SET state = 'failed', finished_at = ?1, last_error = ?2 WHERE id = ?3",
        )
        .bind(now)
        .bind(error)
        .bind(job.id)
        .execute(db.pool())
        .await?;
    } else {
        sqlx::query(
            "UPDATE jobs SET state = 'queued', not_before = ?1, last_error = ?2, started_at = NULL WHERE id = ?3",
        )
        .bind(now + backoff.delay_ms(job.attempt))
        .bind(error)
        .bind(job.id)
        .execute(db.pool())
        .await?;
    }
    Ok(dead)
}

/// Mark some stages of a clip stale (e.g. its colour profile was overridden): drop their
/// outputs and their finished job rows, so the next reconcile derives fresh jobs at the
/// same pipeline version. Running jobs are left alone and simply finish.
pub async fn invalidate_stages(db: &Db, clip: ClipId, stages: &[&str]) -> anyhow::Result<()> {
    let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
    for s in stages {
        sqlx::query("DELETE FROM stage_outputs WHERE clip_id = ?1 AND stage = ?2")
            .bind(clip)
            .bind(s)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM jobs WHERE clip_id = ?1 AND kind = ?2 AND state != 'running'")
            .bind(clip)
            .bind(s)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Put a failed job back in the queue with a fresh attempt budget (UI "retry").
pub async fn retry_failed(db: &Db, job_id: i64) -> anyhow::Result<bool> {
    let r = sqlx::query(
        "UPDATE jobs SET state = 'queued', attempts = 0, not_before = 0, finished_at = NULL
         WHERE id = ?1 AND state = 'failed'",
    )
    .bind(job_id)
    .execute(db.pool())
    .await?;
    Ok(r.rows_affected() == 1)
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct JobRow {
    pub id: i64,
    pub clip_id: i64,
    pub kind: String,
    pub state: String,
    pub priority: i64,
    pub attempts: i64,
    pub last_error: Option<String>,
    pub progress: Option<f64>,
    pub pipeline_version: String,
    pub created_at: i64,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
}

/// Most recent jobs first (for `/jobs` and the UI).
pub async fn list_jobs(db: &Db, limit: i64) -> anyhow::Result<Vec<JobRow>> {
    Ok(sqlx::query_as(
        "SELECT id, clip_id, kind, state, priority, attempts, last_error, progress, pipeline_version,
                created_at, started_at, finished_at
         FROM jobs ORDER BY id DESC LIMIT ?1",
    )
    .bind(limit)
    .fetch_all(db.pool())
    .await?)
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct QueueCounts {
    pub queued: i64,
    pub running: i64,
    pub done: i64,
    pub failed: i64,
}

pub async fn counts(db: &Db) -> anyhow::Result<QueueCounts> {
    let rows: Vec<(String, i64)> =
        sqlx::query_as("SELECT state, count(*) FROM jobs GROUP BY state")
            .fetch_all(db.pool())
            .await?;
    let mut c = QueueCounts::default();
    for (s, n) in rows {
        match s.as_str() {
            "queued" => c.queued = n,
            "running" => c.running = n,
            "done" => c.done = n,
            "failed" => c.failed = n,
            _ => {}
        }
    }
    Ok(c)
}

/// Earliest `not_before` among queued jobs, to know when to wake up.
pub async fn next_wakeup_ms(db: &Db) -> anyhow::Result<Option<i64>> {
    Ok(
        sqlx::query_scalar("SELECT min(not_before) FROM jobs WHERE state = 'queued'")
            .fetch_one(db.pool())
            .await?,
    )
}
