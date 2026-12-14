//! A demo stage for the foundation build: shows live progress and a retry in the UI.
//! It only applies to clips with `source_profile = 'demo'`, which only the dev UI creates.

use std::time::Duration;

use async_trait::async_trait;
use dailies_core::db::now_ms;
use dailies_jobs::{JobCtx, ResourceClass, Stage, priority};

pub const DEMO_SOURCE: &str = "demo";

pub struct DemoStage {
    /// Total run time of one attempt.
    pub duration: Duration,
    /// Fail the first attempt on purpose, to exercise the retry path.
    pub fail_first_attempt: bool,
}

impl Default for DemoStage {
    fn default() -> Self {
        Self {
            duration: Duration::from_secs(4),
            fail_first_attempt: true,
        }
    }
}

#[async_trait]
impl Stage for DemoStage {
    fn name(&self) -> &'static str {
        "demo"
    }
    fn version(&self) -> String {
        "demo-v1".into()
    }
    fn resource_class(&self) -> ResourceClass {
        ResourceClass::Cpu
    }
    fn applies_to(&self, source_profile: &str) -> bool {
        source_profile == DEMO_SOURCE
    }
    async fn run(&self, ctx: &JobCtx) -> anyhow::Result<()> {
        let steps = 20u32;
        for i in 1..=steps {
            tokio::time::sleep(self.duration / steps).await;
            ctx.progress(i as f64 / steps as f64).await;
            if self.fail_first_attempt && ctx.attempt == 1 && i == steps / 2 {
                anyhow::bail!("simulated failure on the first attempt (demo)");
            }
        }
        Ok(())
    }
}

/// Insert a demo clip and derive its jobs. Returns the clip id.
pub async fn add_demo_clip(scheduler: &dailies_jobs::Scheduler) -> anyhow::Result<i64> {
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO clips (original_name, source_profile, ingested_at) VALUES ('demo clip', ?1, ?2) RETURNING id",
    )
    .bind(DEMO_SOURCE)
    .bind(now_ms())
    .fetch_one(scheduler.db().pool())
    .await?;
    scheduler.reconcile_clip(id, priority::INGEST).await?;
    Ok(id)
}
