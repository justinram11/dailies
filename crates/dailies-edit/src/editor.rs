//! The editing service: exports, quick renders and the Resolve hand-off, each recorded as
//! an `edit_outputs` row (running → done / failed) so the app and agents can follow them.
//!
//! Every output that reads originals first brings evicted ones back from the backup
//! through [`Rehydrate`] (P9-T5's `BackupHandle::rehydrate` in the service), so files
//! referenced by an FCPXML / OTIO / EDL exist when the NLE opens it. AI stages never do
//! this (D17); a draft render from proxies doesn't need it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use dailies_core::db::now_ms;
use dailies_core::{Config, Db, Library};
use serde::Serialize;
use serde_json::{Value, json};
use sqlx::Row;

use crate::rate::Rate;
use crate::timeline::{self, ClipRange, Timeline, TimelineOptions};

/// What a render or export is made of: a sequence, or loose clip ranges (P12-T3).
#[derive(Debug, Clone, PartialEq)]
pub enum TimelineSource {
    Sequence(i64),
    Ranges {
        title: String,
        ranges: Vec<ClipRange>,
    },
}

impl TimelineSource {
    pub fn sequence_id(&self) -> Option<i64> {
        match self {
            Self::Sequence(id) => Some(*id),
            Self::Ranges { .. } => None,
        }
    }
}

/// What a rehydrate did (the service maps `BackupHandle::rehydrate`'s report onto this).
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct RehydrateSummary {
    pub clips: Vec<i64>,
    pub files: usize,
    pub bytes: u64,
    pub failures: Vec<String>,
}

/// Brings evicted originals back from the backup (P9-T5).
#[async_trait]
pub trait Rehydrate: Send + Sync {
    async fn rehydrate(&self, clips: &[i64]) -> anyhow::Result<RehydrateSummary>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Format {
    Fcpxml,
    Otio,
    Edl,
}

impl Format {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "fcpxml" | "fcp" | "fcpx" | "xml" => Some(Self::Fcpxml),
            "otio" | "opentimelineio" => Some(Self::Otio),
            "edl" | "cmx" | "cmx3600" => Some(Self::Edl),
            _ => None,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fcpxml => "fcpxml",
            Self::Otio => "otio",
            Self::Edl => "edl",
        }
    }
    pub fn ext(self) -> &'static str {
        match self {
            Self::Fcpxml => "fcpxml",
            Self::Otio => "otio",
            Self::Edl => "edl",
        }
    }
}

/// One `edit_outputs` row.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Output {
    pub output_id: i64,
    pub sequence_id: Option<i64>,
    pub kind: String,
    pub state: String,
    pub path: Option<String>,
    pub progress: Option<f64>,
    pub detail: Value,
    pub error: Option<String>,
    pub started_at: i64,
    pub finished_at: Option<i64>,
}

#[derive(Clone)]
pub struct Editor {
    pub db: Db,
    pub library: Library,
    pub config_dir: PathBuf,
    pub rehydrate: Option<Arc<dyn Rehydrate>>,
}

/// A file name from a title: letters, digits, spaces and `-_.()`, at most 80 characters.
pub fn safe_stem(title: &str) -> String {
    let s: String = title
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || " -_.()".contains(c) {
                c
            } else {
                '_'
            }
        })
        .take(80)
        .collect();
    let s = s.trim().trim_matches('.').to_owned();
    if s.is_empty() { "sequence".into() } else { s }
}

/// `dir/stem.ext`, or `dir/stem (2).ext`… if taken. Never overwrites.
pub fn unique_path(dir: &Path, stem: &str, ext: &str) -> PathBuf {
    let first = dir.join(format!("{stem}.{ext}"));
    if !first.exists() {
        return first;
    }
    (2..10_000)
        .map(|n| dir.join(format!("{stem} ({n}).{ext}")))
        .find(|p| !p.exists())
        .unwrap_or(first)
}

impl Editor {
    pub fn new(db: Db, library: Library, config_dir: PathBuf) -> Self {
        Self {
            db,
            library,
            config_dir,
            rehydrate: None,
        }
    }

    pub fn with_rehydrate(mut self, r: Arc<dyn Rehydrate>) -> Self {
        self.rehydrate = Some(r);
        self
    }

    pub fn config(&self) -> Config {
        Config::load_or_init(&self.config_dir).unwrap_or_default()
    }

    /// The output folder: `dir` if given (absolute), else the configured default.
    pub fn out_dir(&self, dir: Option<&Path>) -> anyhow::Result<PathBuf> {
        let d = match dir {
            Some(d) => {
                anyhow::ensure!(
                    d.is_absolute(),
                    "out_dir must be an absolute folder path, got {}",
                    d.display()
                );
                d.to_owned()
            }
            // `[edit] export_dir`, else this library's `exports/` (the library the editor
            // runs on, not whatever the config's default would be).
            None => self
                .config()
                .edit
                .export_dir
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| self.library.root().join("exports")),
        };
        std::fs::create_dir_all(&d)
            .map_err(|e| anyhow::anyhow!("can't create {}: {e}", d.display()))?;
        Ok(d)
    }

    /// LUT file per log profile (`dlog`, `dlog2`) for the configured look (`off` →
    /// standard: an editor always wants the transform named): `(profile, absolute path)`.
    pub fn luts(&self) -> BTreeMap<String, PathBuf> {
        let cfg = self.config();
        ["dlog", "dlog2"]
            .into_iter()
            .filter_map(|p| {
                dailies_media::keyframes::ai_lut(&self.library, &cfg.looks, p, false)
                    .map(|l| (p.to_owned(), l.path))
            })
            .collect()
    }

    /// LUT file per log profile for an explicit look (`standard` / `vivid`); `None` = the
    /// configured look ([`Editor::luts`]); `off` = none.
    pub fn luts_for_look(&self, look: Option<&str>) -> BTreeMap<String, PathBuf> {
        let Some(look) = look else {
            return self.luts();
        };
        if look == "off" {
            return BTreeMap::new();
        }
        let cfg = self.config();
        let files = dailies_media::lut::scan(&self.library.luts_dir());
        ["dlog", "dlog2"]
            .into_iter()
            .filter_map(|p| {
                dailies_media::lut::resolve(&files, &cfg.looks, p, look)
                    .map(|l| (p.to_owned(), l.path.clone()))
            })
            .collect()
    }

    fn lut_names(&self) -> BTreeMap<String, String> {
        self.luts()
            .into_iter()
            .map(|(p, f)| {
                (
                    p,
                    f.file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                )
            })
            .collect()
    }

    pub async fn timeline(
        &self,
        sequence: i64,
        opts: &TimelineOptions,
    ) -> anyhow::Result<Timeline> {
        timeline::load(&self.db, &self.library, sequence, opts).await
    }

    pub async fn timeline_of(
        &self,
        src: &TimelineSource,
        opts: &TimelineOptions,
    ) -> anyhow::Result<Timeline> {
        match src {
            TimelineSource::Sequence(id) => self.timeline(*id, opts).await,
            TimelineSource::Ranges { title, ranges } => {
                timeline::load_ranges(&self.db, &self.library, title, ranges, opts).await
            }
        }
    }

    /// Bring every evicted original of the timeline back; returns what was done and the
    /// reloaded timeline. Fails when something is still not local.
    pub async fn ensure_originals(
        &self,
        sequence: i64,
        opts: &TimelineOptions,
    ) -> anyhow::Result<(Timeline, RehydrateSummary)> {
        self.ensure_originals_of(&TimelineSource::Sequence(sequence), opts)
            .await
    }

    /// [`Editor::ensure_originals`] for any [`TimelineSource`].
    pub async fn ensure_originals_of(
        &self,
        src: &TimelineSource,
        opts: &TimelineOptions,
    ) -> anyhow::Result<(Timeline, RehydrateSummary)> {
        let t = self.timeline_of(src, opts).await?;
        let evicted = t.evicted_clips();
        if evicted.is_empty() {
            return Ok((t, RehydrateSummary::default()));
        }
        let Some(r) = &self.rehydrate else {
            anyhow::bail!(
                "the originals of clip(s) {evicted:?} are only in the backup and no backup is connected to download them"
            );
        };
        let summary = r.rehydrate(&evicted).await?;
        let t = self.timeline_of(src, opts).await?;
        let still = t.evicted_clips();
        anyhow::ensure!(
            still.is_empty(),
            "could not bring back the originals of clip(s) {still:?}: {}",
            summary.failures.join("; ")
        );
        Ok((t, summary))
    }

    // ---- edit_outputs bookkeeping ----

    pub async fn begin(
        &self,
        sequence: Option<i64>,
        kind: &str,
        detail: &Value,
    ) -> anyhow::Result<i64> {
        Ok(sqlx::query_scalar(
            "INSERT INTO edit_outputs (sequence_id, kind, state, progress, detail_json, started_at)
             VALUES (?1, ?2, 'running', 0, ?3, ?4) RETURNING id",
        )
        .bind(sequence)
        .bind(kind)
        .bind(detail.to_string())
        .bind(now_ms())
        .fetch_one(self.db.pool())
        .await?)
    }

    pub async fn progress(&self, id: i64, p: f64) {
        let _ = sqlx::query(
            "UPDATE edit_outputs SET progress = ?1 WHERE id = ?2 AND state = 'running'",
        )
        .bind(p.clamp(0.0, 1.0))
        .bind(id)
        .execute(self.db.pool())
        .await;
    }

    /// Record the result; a result's detail is merged over what [`Editor::begin`] stored.
    pub async fn finish(&self, id: i64, r: &anyhow::Result<(PathBuf, Value)>) {
        let q = match r {
            Ok((path, detail)) => sqlx::query(
                "UPDATE edit_outputs SET state = 'done', progress = 1, path = ?1,
                    detail_json = json_patch(coalesce(detail_json, '{}'), ?2),
                    finished_at = ?3 WHERE id = ?4",
            )
            .bind(path.to_string_lossy().into_owned())
            .bind(detail.to_string()),
            Err(e) => sqlx::query(
                "UPDATE edit_outputs SET state = 'failed', error = ?1,
                    detail_json = coalesce(?2, detail_json), finished_at = ?3 WHERE id = ?4",
            )
            .bind(format!("{e:#}"))
            .bind(None::<String>),
        };
        if let Err(e) = q.bind(now_ms()).bind(id).execute(self.db.pool()).await {
            tracing::warn!(error = %e, "edit output not recorded");
        }
    }

    pub async fn output(&self, id: i64) -> anyhow::Result<Option<Output>> {
        Ok(self
            .outputs_where("id = ?1", id, 1)
            .await?
            .into_iter()
            .next())
    }

    /// Outputs of a sequence (or all with `None`), newest first.
    pub async fn outputs(&self, sequence: Option<i64>, limit: i64) -> anyhow::Result<Vec<Output>> {
        match sequence {
            Some(s) => self.outputs_where("sequence_id = ?1", s, limit).await,
            None => self.outputs_where("?1 IS NOT NULL", 0, limit).await,
        }
    }

    async fn outputs_where(&self, cond: &str, arg: i64, limit: i64) -> anyhow::Result<Vec<Output>> {
        let rows = sqlx::query(&format!(
            "SELECT * FROM edit_outputs WHERE {cond} ORDER BY id DESC LIMIT ?2"
        ))
        .bind(arg)
        .bind(limit)
        .fetch_all(self.db.pool())
        .await?;
        Ok(rows
            .iter()
            .map(|r| Output {
                output_id: r.get("id"),
                sequence_id: r.get("sequence_id"),
                kind: r.get("kind"),
                state: r.get("state"),
                path: r.get("path"),
                progress: r.get("progress"),
                detail: r
                    .get::<Option<String>, _>("detail_json")
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or(Value::Null),
                error: r.get("error"),
                started_at: r.get("started_at"),
                finished_at: r.get("finished_at"),
            })
            .collect())
    }

    /// Wait up to `wait` for an output to leave `running`; returns its row either way.
    pub async fn wait(&self, id: i64, wait: Duration) -> anyhow::Result<Output> {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let o = self
                .output(id)
                .await?
                .ok_or_else(|| anyhow::anyhow!("no output {id}"))?;
            if o.state != "running" || tokio::time::Instant::now() >= deadline {
                return Ok(o);
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    }

    /// Outputs left `running` by a previous run (the app quit mid-render) are failed.
    pub async fn recover(&self) -> anyhow::Result<u64> {
        Ok(sqlx::query(
            "UPDATE edit_outputs SET state = 'failed', error = 'interrupted (the app stopped)', finished_at = ?1
             WHERE state = 'running'",
        )
        .bind(now_ms())
        .execute(self.db.pool())
        .await?
        .rows_affected())
    }

    // ---- interchange export (P11-T2) ----

    /// Export a sequence now (in the caller's task). See [`Editor::start_export`] for the
    /// background version.
    pub async fn export(&self, req: &ExportRequest) -> anyhow::Result<Output> {
        let id = self.begin_export(req).await?;
        let r = self.run_export(id, req).await;
        self.finish(id, &r).await;
        self.output(id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("output {id} vanished"))
    }

    /// Start an export in the background; returns its output id at once.
    pub async fn start_export(&self, req: ExportRequest) -> anyhow::Result<i64> {
        let id = self.begin_export(&req).await?;
        let me = self.clone();
        tokio::spawn(async move {
            let r = me.run_export(id, &req).await;
            me.finish(id, &r).await;
        });
        Ok(id)
    }

    async fn begin_export(&self, req: &ExportRequest) -> anyhow::Result<i64> {
        dailies_core::sequences::sequence(&self.db, req.sequence_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("no sequence {}", req.sequence_id))?;
        self.begin(
            Some(req.sequence_id),
            req.format.as_str(),
            &json!({"format": req.format.as_str()}),
        )
        .await
    }

    async fn run_export(&self, id: i64, req: &ExportRequest) -> anyhow::Result<(PathBuf, Value)> {
        let dir = self.out_dir(req.out_dir.as_deref())?;
        let (t, rehydrated) = self.ensure_originals(req.sequence_id, &req.options).await?;
        self.progress(id, 0.8).await;
        let names = self.lut_names();
        let text = match req.format {
            Format::Fcpxml => crate::fcpxml::write(&t, &names),
            Format::Otio => crate::otio::write(&t, &names),
            Format::Edl => crate::edl::write(&t, &names),
        };
        let path = unique_path(&dir, &safe_stem(&t.title), req.format.ext());
        let tmp = path.with_extension(format!("{}.part", req.format.ext()));
        std::fs::write(&tmp, text.as_bytes())?;
        std::fs::rename(&tmp, &path)?;
        Ok((path, summary_detail(&t, req.format.as_str(), &rehydrated)))
    }
}

/// What every output reports about the timeline it wrote.
pub fn summary_detail(t: &Timeline, kind: &str, rehydrated: &RehydrateSummary) -> Value {
    json!({
        "format": kind,
        "title": t.title,
        "items": t.items.len(),
        "clips": t.clips.len(),
        "duration_s": (t.duration_s() * 1000.0).round() / 1000.0,
        "fps": t.rate.label(),
        "drop_frame": t.drop,
        "start_timecode": t.tc_format().format(t.start_frame),
        "rehydrated_clips": rehydrated.clips,
        "rehydrated_bytes": rehydrated.bytes,
        "media": t.clips.iter().map(|c| json!({
            "clip_id": c.clip_id,
            "path": c.path,
            "fps": c.rate.label(),
            "timecode": c.timecode,
            "drop_frame": c.tc_drop,
            "color_profile": c.profile,
        })).collect::<Vec<_>>(),
    })
}

#[derive(Debug, Clone)]
pub struct ExportRequest {
    pub sequence_id: i64,
    pub format: Format,
    /// Absolute folder; `None` = the configured export folder.
    pub out_dir: Option<PathBuf>,
    pub options: TimelineOptions,
}

impl ExportRequest {
    pub fn new(sequence_id: i64, format: Format) -> Self {
        Self {
            sequence_id,
            format,
            out_dir: None,
            options: TimelineOptions::with_markers(),
        }
    }
}

/// Parse an `fps` argument (`23.976`, `29.97`, `24000/1001`, `25`).
pub fn parse_rate_arg(s: &str) -> Option<Rate> {
    Rate::parse(s)
        .filter(|_| s.contains('/'))
        .or_else(|| s.trim().parse::<f64>().ok().and_then(Rate::from_f64))
}
