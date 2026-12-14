//! P10-T4 DB performance: the hot queries on a synthetic library and their query plans.
//!
//! Default run: one year of footage at one hour a day shrunk to 30 days (fast), checking
//! that the hot lookups use an index (`EXPLAIN QUERY PLAN`). With `DAILIES_PERF=1` the
//! library is a full year (365 h of footage: ~22k clips, ~110k files, ~300k jobs and stage
//! outputs, ~260k transcript lines) and every query is timed (`-- --nocapture` prints a
//! Markdown table; numbers recorded in docs/findings/performance.md). Run with
//! `--release` for representative timings.

use std::time::Instant;

use dailies_core::{Db, Library};
use dailies_jobs::{Registry, Stage};

const STAGES: &[&str] = &[
    "telemetry",
    "proxy",
    "thumbs",
    "audio",
    "transcribe",
    "diarize",
    "voices",
    "faces",
    "people",
    "segment",
    "keyframes",
    "caption",
    "embed",
    "day",
];

/// Fill a library with `days` days of `clips_per_day` one-minute clips, each with its card
/// files, proxy and audio, every stage output and done job, transcript lines and scenes.
async fn synth(db: &Db, days: i64, clips_per_day: i64) {
    let n = days * clips_per_day;
    let p = db.pool();
    let q = |sql: String| async move {
        sqlx::query(&sql).execute(p).await.unwrap();
    };
    q(
        "INSERT INTO cards (volume_label, serial, first_seen) VALUES ('Pocket4P', 'ABCD1234', 0)"
            .into(),
    )
    .await;
    q(format!(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {n})
         INSERT INTO clips (id, card_id, original_name, start_utc, tz_offset_min, local_date, duration_s,
                            fps, width, height, color_profile, ingested_at)
         SELECT i, 1, printf('DJI_%08d_D.MP4', i),
                1735689600000 + ((i - 1) / {clips_per_day}) * 86400000 + ((i - 1) % {clips_per_day}) * 70000,
                -480, date(1735689600 + ((i - 1) / {clips_per_day}) * 86400, 'unixepoch'), 60.0,
                25.0, 3840, 2160, CASE i % 3 WHEN 0 THEN 'dlog' WHEN 1 THEN 'dlog2' ELSE 'rec709' END, 0
         FROM n"
    ))
    .await;
    for (role, ext) in [
        ("original", "MP4"),
        ("lrf", "LRF"),
        ("thm", "THM"),
        ("proxy", "proxy.mp4"),
        ("audio", "flac"),
    ] {
        q(format!(
            "INSERT INTO clip_files (clip_id, card_id, role, name, source_path, path, size, mtime, xxh3, md5, local_state)
             SELECT id, 1, '{role}', original_name, 'DCIM/DJI_001/' || original_name,
                    'originals/2025/' || local_date || '/' || id || '.{ext}', 100000000 + id, 0,
                    printf('%032x', id), printf('%032x', id), 'present' FROM clips"
        ))
        .await;
    }
    q("INSERT INTO backups (file_id, remote, remote_path, remote_md5, remote_size, verified_at, checked_at)
       SELECT id, 'gd:Dailies', path, md5, size, 1, 1 FROM clip_files
       WHERE role IN ('original','lrf','thm') AND id % 10 != 0"
        .into())
    .await;
    for s in STAGES {
        q(format!(
            "INSERT INTO stage_outputs (clip_id, stage, pipeline_version, produced_at)
             SELECT id, '{s}', '{s}-v1', 0 FROM clips"
        ))
        .await;
        q(format!(
            "INSERT INTO jobs (clip_id, kind, state, priority, pipeline_version, created_at, finished_at)
             SELECT id, '{s}', 'done', 100, '{s}-v1', 0, 0 FROM clips"
        ))
        .await;
    }
    // A reprocess in flight: 500 queued caption jobs at a new version.
    q(
        "INSERT INTO jobs (clip_id, kind, state, priority, pipeline_version, created_at)
       SELECT id, 'caption', 'queued', 10, 'caption-v1+r1', 0 FROM clips WHERE id <= 500"
            .into(),
    )
    .await;
    q(
        "INSERT INTO thumbs (clip_id, tile_w, tile_h, cols, count, poster_index, fps, frames_json, look, pipeline_version)
       SELECT id, 320, 180, 10, 60, 18, 25.0, '[]', 'standard', 't1' FROM clips"
            .into(),
    )
    .await;
    q("INSERT INTO proxies (clip_id, codec, width, height, fps, frames, duration_s, has_audio, tonemapped, encoder, pipeline_version)
       SELECT id, 'hevc', 1920, 1080, 25.0, 1500, 60.0, 1, 0, 'hevc_amf', 'p1' FROM clips"
        .into())
    .await;
    // ~12 transcript lines per clip (a talkative day), 3 scenes per clip.
    q("WITH RECURSIVE k(j) AS (SELECT 0 UNION ALL SELECT j + 1 FROM k WHERE j < 11)
       INSERT INTO transcript_lines (clip_id, t0, t1, text, pipeline_version)
       SELECT c.id, k.j * 5.0, k.j * 5.0 + 4.0, 'we walked down to the harbour and the kids ran ahead ' || c.id, 't1'
       FROM clips c, k"
        .into())
    .await;
    q(
        "WITH RECURSIVE k(j) AS (SELECT 0 UNION ALL SELECT j + 1 FROM k WHERE j < 2)
       INSERT INTO segments (clip_id, idx, t0, t1, f0, f1, kind, caption, pipeline_version)
       SELECT c.id, k.j, k.j * 20.0, k.j * 20.0 + 20.0, k.j * 500, k.j * 500 + 500, 'scene',
              'a child running along a harbour wall at sunset', 's1'
       FROM clips c, k"
            .into(),
    )
    .await;
    q("ANALYZE".into()).await;
}

struct Fake(&'static str, &'static [&'static str]);

#[async_trait::async_trait]
impl Stage for Fake {
    fn name(&self) -> &'static str {
        self.0
    }
    fn version(&self) -> String {
        format!("{}-v1", self.0)
    }
    fn deps(&self) -> &'static [&'static str] {
        self.1
    }
    fn resource_class(&self) -> dailies_jobs::ResourceClass {
        dailies_jobs::ResourceClass::Cpu
    }
    async fn run(&self, _: &dailies_jobs::JobCtx) -> anyhow::Result<()> {
        Ok(())
    }
}

fn registry() -> Registry {
    // Flat (no deps): every stage's effective version is exactly "<stage>-v1", which is
    // what the synthetic outputs carry.
    Registry::new(
        STAGES
            .iter()
            .map(|s| std::sync::Arc::new(Fake(s, &[])) as std::sync::Arc<dyn Stage>)
            .collect(),
    )
    .unwrap()
}

async fn plan(db: &Db, sql: &str) -> String {
    let rows: Vec<(i64, i64, i64, String)> = sqlx::query_as(&format!("EXPLAIN QUERY PLAN {sql}"))
        .fetch_all(db.pool())
        .await
        .unwrap();
    rows.into_iter()
        .map(|r| r.3)
        .collect::<Vec<_>>()
        .join(" | ")
}

async fn time<F, Fut, T>(runs: usize, mut f: F) -> f64
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = T>,
{
    let _ = f().await; // warm the page cache
    let mut v = Vec::with_capacity(runs);
    for _ in 0..runs {
        let t = Instant::now();
        let _ = f().await;
        v.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

#[tokio::test(flavor = "multi_thread")]
async fn hot_queries_use_indexes_and_scale() {
    let full = std::env::var_os("DAILIES_PERF").is_some();
    let (days, per_day) = if full { (365, 60) } else { (30, 60) };
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::new(dir.path().join("lib"));
    lib.create_tree().unwrap();
    let db = Db::open(&lib).await.unwrap();
    let t0 = Instant::now();
    synth(&db, days, per_day).await;
    let clips = days * per_day;
    eprintln!(
        "synthetic library: {clips} clips ({days} days × {per_day} one-minute clips) in {:.1} s",
        t0.elapsed().as_secs_f64()
    );

    // Lookups that must use an index (they run per clip, per job, per request).
    let must_index: &[(&str, &str)] = &[
        (
            "reconcile: outputs of one clip",
            "SELECT stage, pipeline_version FROM stage_outputs WHERE clip_id = 4242",
        ),
        (
            "scheduler: claim the next job",
            "SELECT id FROM jobs WHERE state = 'queued' AND not_before <= 0 AND kind IN ('caption','embed') ORDER BY priority DESC, id LIMIT 1",
        ),
        (
            "reprocess: pending jobs of one stage",
            "SELECT count(*) FROM jobs WHERE kind = 'caption' AND state IN ('queued', 'running')",
        ),
        (
            "stage list: clips with a stage done",
            "SELECT clip_id FROM stage_outputs WHERE stage = 'transcribe'",
        ),
        (
            "day view: clips of one day",
            "SELECT id FROM clips WHERE local_date = '2025-01-15'",
        ),
        (
            "clip detail: transcript",
            "SELECT * FROM transcript_lines WHERE clip_id = 4242 ORDER BY t0",
        ),
        (
            "card cleanup: files of one card",
            "SELECT id FROM clip_files WHERE card_id = 1 AND role = 'original'",
        ),
        (
            "storage: a clip's files",
            "SELECT id FROM clip_files WHERE clip_id = 4242 AND role IN ('original','lrf','aac')",
        ),
    ];
    let mut bad = Vec::new();
    for (name, sql) in must_index {
        let p = plan(&db, sql).await;
        eprintln!("{name}: {p}");
        let scans_table = p.split(" | ").any(|step| {
            step.starts_with("SCAN ") && !step.contains("USING") && !step.contains("CONSTANT")
        });
        if scans_table {
            bad.push(format!("{name}: {p}"));
        }
    }
    let reg = registry();
    let runs = if full { 5 } else { 3 };
    let remote = "gd:Dailies";
    let rows: Vec<(&str, f64)> = vec![
        (
            "library grid (all clips, decorated)",
            time(runs, || dailies_service::views::library(&db, remote)).await,
        ),
        (
            "day view (one day)",
            time(runs, || {
                dailies_service::views::day(&db, remote, "2025-01-15")
            })
            .await,
        ),
        (
            "clip detail",
            time(runs, || {
                dailies_service::views::clip_detail(&db, remote, 4242.min(clips))
            })
            .await,
        ),
        (
            "backup counts (status)",
            time(runs, || dailies_backup::verify::counts(&db, remote)).await,
        ),
        (
            "backup pending files",
            time(runs, || dailies_backup::upload::pending_files(&db, remote)).await,
        ),
        (
            "reconcile one clip",
            time(runs, || {
                dailies_jobs::queue::reconcile_clip(&db, &reg, 4242.min(clips), 50)
            })
            .await,
        ),
        (
            "claim next job (none runnable)",
            time(runs, || {
                dailies_jobs::queue::claim_next(&db, &["telemetry"])
            })
            .await,
        ),
        (
            "job counts (status bar)",
            time(runs, || dailies_jobs::queue::counts(&db)).await,
        ),
        (
            "stage progress (Settings → Processing)",
            time(runs, || dailies_jobs::queue::stage_progress(&db, &reg)).await,
        ),
    ];
    eprintln!("\n| query ({clips} clips) | median ms |\n|---|---|");
    for (n, ms) in &rows {
        eprintln!("| {n} | {ms:.1} |");
    }
    assert!(
        bad.is_empty(),
        "full table scans on hot lookups:\n{}",
        bad.join("\n")
    );
    // Budgets for a year of footage (release build); loose in debug and small runs.
    if full && !cfg!(debug_assertions) {
        for (n, ms) in &rows {
            let budget = if n.starts_with("library grid") {
                1500.0
            } else {
                300.0
            };
            assert!(*ms < budget, "{n}: {ms:.1} ms over {budget} ms");
        }
    }
}
