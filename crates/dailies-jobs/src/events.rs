//! Job status events, forwarded to the UI as Tauri events (P1-T5).

use serde::Serialize;

use crate::stage::JobCtx;

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct JobEvent {
    pub job_id: i64,
    pub clip_id: i64,
    pub kind: String,
    /// `queued`, `running`, `done`, `failed`, or `progress`.
    pub state: String,
    pub attempt: i64,
    pub progress: Option<f64>,
    pub error: Option<String>,
}

impl JobEvent {
    pub(crate) fn progress(ctx: &JobCtx, fraction: f64) -> Self {
        Self {
            job_id: ctx.job_id,
            clip_id: ctx.clip_id,
            kind: ctx.kind.clone(),
            state: "progress".into(),
            attempt: ctx.attempt,
            progress: Some(fraction),
            error: None,
        }
    }
}
