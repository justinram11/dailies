//! The `telemetry` stage (P2-T7): decode a clip's `djmd` track, keep ~2 samples per second
//! in `telemetry`, and write the clip-level ISO / shutter / WB (medians) into `clips`.
//! Per-frame data is never stored (an hour is ~86,000 samples).

use async_trait::async_trait;
use dailies_jobs::{JobCtx, ResourceClass, Stage};

use crate::djmd::{self, DjmdSample};

/// Seconds between kept samples.
pub const TELEMETRY_STEP_S: f64 = 0.5;

pub struct TelemetryStage;

fn median(mut v: Vec<f64>) -> Option<f64> {
    if v.is_empty() {
        return None;
    }
    v.sort_by(f64::total_cmp);
    Some(v[v.len() / 2])
}

#[async_trait]
impl Stage for TelemetryStage {
    fn name(&self) -> &'static str {
        "telemetry"
    }
    fn version(&self) -> String {
        "djmd-pocket4-v1".into()
    }
    fn resource_class(&self) -> ResourceClass {
        ResourceClass::Cpu
    }
    fn applies_to(&self, source_profile: &str) -> bool {
        source_profile == crate::source::DJI_POCKET4P
    }
    async fn run(&self, ctx: &JobCtx) -> anyhow::Result<()> {
        let row: Option<(String, String)> = sqlx::query_as(
            "SELECT path, local_state FROM clip_files WHERE clip_id = ?1 AND role = 'original' LIMIT 1",
        )
        .bind(ctx.clip_id)
        .fetch_optional(ctx.db.pool())
        .await?;
        let Some((rel, state)) = row else {
            anyhow::bail!("clip {} has no original file", ctx.clip_id);
        };
        // The track lives only in the original. An evicted original is decoded after
        // rehydration (P9); until then there is simply no telemetry.
        anyhow::ensure!(state == "present", "original is evicted");
        let path = ctx.library.join_relative(&rel)?;
        let samples: Vec<DjmdSample> =
            tokio::task::spawn_blocking(move || djmd::decode_downsampled(&path, TELEMETRY_STEP_S))
                .await??;
        ctx.progress(0.8).await;
        let iso = median(samples.iter().filter_map(|s| s.iso).collect());
        let exposure = median(samples.iter().filter_map(|s| s.exposure_s).collect());
        let wb = median(
            samples
                .iter()
                .filter_map(|s| s.wb_kelvin.map(|k| k as f64))
                .collect(),
        );
        let mut tx = ctx.db.pool().begin_with("BEGIN IMMEDIATE").await?;
        sqlx::query("DELETE FROM telemetry WHERE clip_id = ?1")
            .bind(ctx.clip_id)
            .execute(&mut *tx)
            .await?;
        for s in &samples {
            sqlx::query(
                "INSERT OR REPLACE INTO telemetry (clip_id, t, iso, shutter, wb, gimbal_quat)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )
            .bind(ctx.clip_id)
            .bind((s.t * 1000.0).round() / 1000.0)
            .bind(s.iso.map(|i| i.round() as i64))
            .bind(s.exposure_s.map(djmd::shutter_display))
            .bind(s.wb_kelvin.map(|k| k as i64))
            .bind(s.gimbal_quat.map(|q| serde_json::json!(q).to_string()))
            .execute(&mut *tx)
            .await?;
        }
        if !samples.is_empty() {
            sqlx::query(
                "UPDATE clips SET iso = coalesce(?1, iso), shutter = coalesce(?2, shutter),
                    wb = coalesce(wb, ?3) WHERE id = ?4",
            )
            .bind(iso.map(|i| i.round() as i64))
            .bind(exposure.map(djmd::shutter_display))
            .bind(wb.map(|k| k.round() as i64))
            .bind(ctx.clip_id)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        tracing::debug!(
            clip = ctx.clip_id,
            samples = samples.len(),
            "telemetry stored"
        );
        Ok(())
    }
}
