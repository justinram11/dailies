//! Phase 5 end to end: `segment`, `keyframes`, `caption`, `embed` and `day` through the
//! real scheduler.
//!
//! - `fake_card_vision`: the synthetic card with a **fake** OpenAI-compatible server for
//!   the VLM and the text embedder (`dailies_ai::fake`), and the real SigLIP model when
//!   it is installed. Checks scenes, keyframe files (and their re-render after a purge),
//!   structured captions with a retry after broken JSON, FTS on captions, vectors, events
//!   split by time and caption similarity, the day summary and highlights, incremental
//!   rebuilds, and the vector check after a lost vectors file.
//! - `real_fixture_card_vision` (`DAILIES_FIXTURES` **and** `DAILIES_VLM_TEST=1`): the real
//!   card with the real models (the 20 GB VLM, Whisper, SigLIP, Qwen3-Embedding), printing
//!   segments, keyframes, caption/embedding/summary timings and every caption
//!   (`--nocapture`). `DAILIES_CAPTIONS_OUT=<file>` writes the captions as Markdown;
//!   `DAILIES_VISION_COMPARE=1` also times one-request-per-keyframe captions;
//!   `DAILIES_KEEP_VISION_LIB=<dir>` keeps a copy of the library for the search eval (P7).
//!
//! Needs ffmpeg/ffprobe/ExifTool; skips without them.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use dailies_ai::{CaptionStage, DayStage, EmbedModels, EmbedStage, SharedLlm};
use dailies_core::sidecar::{self, Sidecar, exiftool::ExifTool};
use dailies_core::{Config, Db, Library};
use dailies_ingest::copy::Faults;
use dailies_ingest::source::DjiPocket4Pro;
use dailies_ingest::timing::Zone;
use dailies_ingest::{IngestSettings, Ingestor, Tools, VolumeInfo};
use dailies_jobs::{Registry, Scheduler, SchedulerConfig, Stage};
use dailies_media::{KeyframesStage, ProxyStage, SegmentStage, keyframes};

fn fake_card() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../dailies-ingest/tests/fixtures/fake-card")
}

fn real_models() -> Option<PathBuf> {
    let d = directories::UserDirs::new()?
        .home_dir()
        .join("DailiesLibrary/models");
    d.is_dir().then_some(d)
}

async fn ingest(lib: &Library, db: &Db, card: &Path) -> bool {
    let cfg = Config::default();
    let (Ok(et), Ok(fp), Ok(fm)) = (
        sidecar::locate(Sidecar::ExifTool, &cfg),
        sidecar::locate(Sidecar::Ffprobe, &cfg),
        sidecar::locate(Sidecar::Ffmpeg, &cfg),
    ) else {
        return false;
    };
    let tools = Tools {
        exiftool: Arc::new(ExifTool::new(et)),
        ffprobe: fp,
        ffmpeg: Some(fm),
    };
    let (tx, _rx) = tokio::sync::broadcast::channel(4096);
    let ing = Ingestor {
        db: db.clone(),
        library: lib.clone(),
        tools,
        settings: IngestSettings {
            zone: Zone::parse("America/Los_Angeles").unwrap(),
            ..Default::default()
        },
        faults: Arc::new(Faults::default()),
        events: tx,
    };
    let v = VolumeInfo {
        root: card.to_owned(),
        label: Some("Pocket4P".into()),
        serial: Some("31E1D9D7".into()),
        filesystem: Some("exFAT".into()),
    };
    let s = ing.ingest(&v, &DjiPocket4Pro, &|_| {}).await.unwrap();
    assert_eq!(s.state, "done", "{s:?}");
    true
}

struct Pipeline {
    stages: Vec<Arc<dyn Stage>>,
    llm: Arc<SharedLlm>,
    embed: Arc<EmbedModels>,
    transcribe: Option<Arc<dailies_ai::TranscribeStage>>,
}

/// The vision stages (plus proxy, and audio/transcribe/diarize when `with_audio`).
fn pipeline(cfg: &Config, lib: &Library, with_audio: bool) -> Pipeline {
    let llm = SharedLlm::new(cfg, lib.logs_dir());
    let embed = EmbedModels::new(cfg, lib.logs_dir());
    let mut stages: Vec<Arc<dyn Stage>> = vec![
        Arc::new(ProxyStage::new(cfg)),
        Arc::new(SegmentStage::new(cfg)),
        Arc::new(KeyframesStage::new(cfg)),
    ];
    let mut transcribe = None;
    if with_audio {
        let tr = Arc::new(dailies_ai::TranscribeStage::new(cfg));
        stages.push(Arc::new(dailies_media::AudioStage::new(cfg)));
        stages.push(tr.clone());
        stages.push(Arc::new(dailies_ai::DiarizeStage::new(cfg)));
        transcribe = Some(tr);
    }
    let with_tr = transcribe
        .as_ref()
        .is_some_and(|t| t.unavailable().is_none());
    stages.push(Arc::new(CaptionStage::new(cfg, llm.clone(), with_tr)));
    stages.push(Arc::new(EmbedStage::new(cfg, embed.clone(), true, with_tr)));
    stages.push(Arc::new(DayStage::new(
        cfg,
        llm.clone(),
        embed.clone(),
        true,
    )));
    Pipeline {
        stages,
        llm,
        embed,
        transcribe,
    }
}

async fn run(db: &Db, lib: &Library, p: &Pipeline) {
    let sched = Scheduler::start(
        db.clone(),
        lib.clone(),
        Registry::new(p.stages.clone()).unwrap(),
        SchedulerConfig {
            poll: Duration::from_millis(100),
            ..Default::default()
        },
        dailies_jobs::power::system(),
    )
    .await
    .unwrap();
    sched.wait_idle(Duration::from_secs(3600)).await.unwrap();
    sched.shutdown().await;
    let failed: Vec<(i64, String, Option<String>)> =
        sqlx::query_as("SELECT clip_id, kind, last_error FROM jobs WHERE state = 'failed'")
            .fetch_all(db.pool())
            .await
            .unwrap();
    assert!(failed.is_empty(), "stage jobs failed: {failed:?}");
}

async fn scalar(db: &Db, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(db.pool()).await.unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn fake_card_vision() {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::new(dir.path().join("lib"));
    lib.create_tree().unwrap();
    let db = Db::open(&lib).await.unwrap();
    if !ingest(&lib, &db, &fake_card()).await {
        eprintln!("ffmpeg/ffprobe/exiftool not found; skipping");
        return;
    }
    let fake = dailies_ai::fake::start().await;
    fake.counters.broken_left.store(1, Ordering::SeqCst);
    let mut cfg = Config {
        library_root: lib.root().to_owned(),
        ..Default::default()
    };
    cfg.models.llm_base_url = Some(fake.url.clone());
    cfg.vision.embed_base_url = Some(fake.url.clone());
    // The real SigLIP model, if installed (read only); otherwise image vectors are off.
    if let Some(m) = real_models() {
        cfg.vision.image_model = m.join("siglip2-base-patch16-224");
    }
    let p = pipeline(&cfg, &lib, false);
    let has_image = p.embed.has_image();
    let t = Instant::now();
    run(&db, &lib, &p).await;
    eprintln!(
        "pipeline {:.1}s (image vectors: {has_image})",
        t.elapsed().as_secs_f64()
    );

    let clips = scalar(&db, "SELECT count(*) FROM clips").await;
    let segs = scalar(&db, "SELECT count(*) FROM segments").await;
    assert!(segs >= clips, "every clip has a scene ({segs} for {clips})");
    assert_eq!(
        scalar(
            &db,
            "SELECT count(*) FROM clips WHERE id NOT IN (SELECT clip_id FROM segments)"
        )
        .await,
        0
    );
    // Keyframes on disk, LUT'd JPEGs under frames/<clip>/.
    let kfs: Vec<(i64, String)> =
        sqlx::query_as("SELECT clip_id, keyframes_json FROM segments ORDER BY id")
            .fetch_all(db.pool())
            .await
            .unwrap();
    let mut n_kf = 0;
    for (_, j) in &kfs {
        let k: Vec<keyframes::Keyframe> = serde_json::from_str(j).unwrap();
        assert!(!k.is_empty());
        for f in k {
            assert!(lib.join_relative(&f.path).unwrap().is_file(), "{}", f.path);
            n_kf += 1;
        }
    }
    // Captions: structured, versioned, one broken answer retried.
    assert_eq!(
        scalar(
            &db,
            "SELECT count(*) FROM segments WHERE caption IS NULL OR caption_version IS NULL"
        )
        .await,
        0
    );
    assert_eq!(fake.counters.broken_sent.load(Ordering::SeqCst), 1);
    assert_eq!(
        fake.counters.images.load(Ordering::SeqCst),
        n_kf + 1,
        "every keyframe was sent once (the broken answer's request twice)"
    );
    let cj: String = sqlx::query_scalar("SELECT caption_json FROM segments LIMIT 1")
        .fetch_one(db.pool())
        .await
        .unwrap();
    let c: dailies_ai::caption::Caption = serde_json::from_str(&cj).unwrap();
    assert_eq!(c.people_descriptions, vec!["person in a red coat"]);
    // Captions are searchable.
    let hits = scalar(
        &db,
        "SELECT count(*) FROM segment_fts WHERE segment_fts MATCH 'train'",
    )
    .await;
    let caps: Vec<(String, String)> = sqlx::query_as("SELECT caption, coalesce((SELECT local_date || ' ' || start_utc FROM clips c WHERE c.id = s.clip_id), '') FROM segments s")
        .fetch_all(db.pool())
        .await
        .unwrap();
    assert!(hits >= 1, "caption FTS: {caps:?}");
    // Vectors: one text vector per scene; image vectors when SigLIP is installed.
    let tables: Vec<(String, i64)> =
        sqlx::query_as("SELECT name, dim FROM vec.vec_tables ORDER BY name")
            .fetch_all(db.pool())
            .await
            .unwrap();
    eprintln!("vector tables: {tables:?}");
    let text_t = "segment_text_vec__qwen3_embedding_0_6b_q8_0";
    assert!(tables.iter().any(|(n, d)| n == text_t && *d == 64));
    assert_eq!(
        scalar(&db, &format!("SELECT count(*) FROM vec.{text_t}")).await,
        segs
    );
    if has_image {
        let img_t = "segment_image_vec__siglip2_base_patch16_224";
        assert!(tables.iter().any(|(n, d)| n == img_t && *d == 768));
        assert_eq!(
            scalar(&db, &format!("SELECT count(*) FROM vec.{img_t}")).await,
            segs
        );
    }

    // Events: in the display zone (Los Angeles) the card is one day, 2026-11-24, with clips
    // at 15:52, 16:00, 16:31, 17:00 and 17:01. The fake captions change theme by hour, so
    // the 29 min gap before 17:00 splits (soft gap, unlike captions); the 31 min gap before
    // 16:31 does not (same "museum" theme as 16:00).
    let ev: Vec<(i64, Option<String>, Option<String>, i64)> = sqlx::query_as(
        "SELECT e.id, e.title, e.summary, count(ec.clip_id) FROM events e
         JOIN event_clips ec ON ec.event_id = e.id WHERE e.local_date = '2026-11-24'
         GROUP BY e.id ORDER BY e.t_start_utc",
    )
    .fetch_all(db.pool())
    .await
    .unwrap();
    eprintln!("events: {ev:?}");
    assert_eq!(ev.iter().map(|e| e.3).collect::<Vec<_>>(), vec![3, 2]);
    assert!(ev.iter().all(|e| {
        e.1.as_deref()
            .is_some_and(|t| t.starts_with("Morning at the"))
    }));
    let day: (Option<String>, String, String) = sqlx::query_as(
        "SELECT summary, highlight_clip_ids, highlights_json FROM days WHERE date = '2026-11-24'",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert!(
        day.0
            .as_deref()
            .is_some_and(|s| s.starts_with("A day with")),
        "{day:?}"
    );
    let hl: Vec<dailies_ai::days::Highlight> = serde_json::from_str(&day.2).unwrap();
    assert_eq!(
        hl.len(),
        5,
        "the first scene of each clip is notable: {hl:?}"
    );
    assert_eq!(
        scalar(&db, "SELECT count(*) FROM days").await,
        1,
        "the card is one local day"
    );
    // Every clip is in exactly one event.
    assert_eq!(
        scalar(&db, "SELECT count(DISTINCT clip_id) FROM event_clips").await,
        clips
    );
    assert_eq!(scalar(&db, "SELECT count(*) FROM event_clips").await, clips);

    // Incremental: rebuilding an unchanged day calls the model for nothing; changing one
    // clip's caption re-names its event only (plus the day summary).
    let llm = p.llm.get().await.unwrap();
    let ver = "test";
    let s = dailies_ai::days::build_day(&llm, &cfg, &db, Some(&p.embed), "2026-11-24", ver)
        .await
        .unwrap();
    assert_eq!(
        (s.events, s.llm_calls),
        (2, 3),
        "new version → everything is new"
    );
    let s = dailies_ai::days::build_day(&llm, &cfg, &db, Some(&p.embed), "2026-11-24", ver)
        .await
        .unwrap();
    assert_eq!((s.events_reused, s.llm_calls), (2, 0), "{s:?}");
    let ids_before: Vec<i64> =
        sqlx::query_scalar("SELECT id FROM events WHERE local_date = '2026-11-24' ORDER BY id")
            .fetch_all(db.pool())
            .await
            .unwrap();
    sqlx::query(
        "UPDATE segments SET caption = 'train train train, now with a dog' WHERE clip_id =
            (SELECT id FROM clips WHERE original_name = 'DJI_20261125090100_0005_D.MP4')",
    )
    .execute(db.pool())
    .await
    .unwrap();
    let s = dailies_ai::days::build_day(&llm, &cfg, &db, Some(&p.embed), "2026-11-24", ver)
        .await
        .unwrap();
    assert_eq!((s.events_reused, s.llm_calls), (1, 2), "{s:?}");
    let ids_after: Vec<i64> =
        sqlx::query_scalar("SELECT id FROM events WHERE local_date = '2026-11-24' ORDER BY id")
            .fetch_all(db.pool())
            .await
            .unwrap();
    assert_eq!(
        ids_after[..1],
        ids_before[..1],
        "unchanged events keep their ids"
    );

    // Purged keyframes are re-rendered from the stored frame indices.
    let clip0 = kfs[0].0;
    let before: Vec<(String, u64)> = std::fs::read_dir(lib.frames_dir(clip0))
        .unwrap()
        .flatten()
        .map(|e| {
            (
                e.file_name().to_string_lossy().into_owned(),
                e.metadata().unwrap().len(),
            )
        })
        .collect();
    std::fs::remove_dir_all(lib.frames_dir(clip0)).unwrap();
    let n = keyframes::ensure_files(&cfg, &db, &lib, clip0)
        .await
        .unwrap();
    assert_eq!(n, before.len());
    let mut after: Vec<(String, u64)> = std::fs::read_dir(lib.frames_dir(clip0))
        .unwrap()
        .flatten()
        .map(|e| {
            (
                e.file_name().to_string_lossy().into_owned(),
                e.metadata().unwrap().len(),
            )
        })
        .collect();
    after.sort();
    let mut before = before;
    before.sort();
    assert_eq!(after, before, "same frames, same JPEG bytes");

    // A lost vector (an older vectors snapshot after a restore) re-queues that clip's
    // embeddings; an orphan vector is dropped.
    let some_seg: i64 = scalar(&db, "SELECT max(id) FROM segments").await;
    sqlx::query(&format!("DELETE FROM vec.{text_t} WHERE rowid = ?1"))
        .bind(some_seg)
        .execute(db.pool())
        .await
        .unwrap();
    sqlx::query(&format!(
        "INSERT INTO vec.{text_t} (rowid, embedding) VALUES (999999, ?1)"
    ))
    .bind(dailies_core::db::f32_blob(&[0.125f32; 64]))
    .execute(db.pool())
    .await
    .unwrap();
    let stale = dailies_ai::embed::reconcile_vectors(&db, &p.embed)
        .await
        .unwrap();
    assert_eq!(stale.len(), 1, "{stale:?}");
    assert_eq!(
        scalar(
            &db,
            &format!("SELECT count(*) FROM vec.{text_t} WHERE rowid = 999999")
        )
        .await,
        0
    );
    run(&db, &lib, &p).await;
    assert_eq!(
        scalar(&db, &format!("SELECT count(*) FROM vec.{text_t}")).await,
        segs
    );

    // Query embedding paths (P7) answer with the table dimensions.
    assert_eq!(
        p.embed
            .text_query("a dog on the beach")
            .await
            .unwrap()
            .len(),
        64
    );
    if has_image {
        let q = p.embed.image_query("a dog on the beach").await.unwrap();
        assert_eq!(q.len(), 768);
    }
    p.llm.stop().await;
    p.embed.stop().await;
}

// ---- the real card with the real models ----

#[derive(Debug, sqlx::FromRow)]
struct SceneOut {
    original_name: String,
    idx: i64,
    t0: f64,
    t1: f64,
    kind: String,
    boundary: Option<String>,
    keyframes_json: Option<String>,
    caption_json: Option<String>,
}

#[tokio::test(flavor = "multi_thread")]
async fn real_fixture_card_vision() {
    let (Some(root), Ok("1")) = (
        std::env::var_os("DAILIES_FIXTURES"),
        std::env::var("DAILIES_VLM_TEST").as_deref(),
    ) else {
        eprintln!("DAILIES_FIXTURES and DAILIES_VLM_TEST=1 not both set; skipping");
        return;
    };
    let Some(models) = real_models() else {
        eprintln!("no ~/DailiesLibrary/models; skipping");
        return;
    };
    let card = PathBuf::from(root).join("pocket4p-2026-11-24");
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::new(dir.path().join("lib"));
    lib.create_tree().unwrap();
    // The user's DJI LUTs (read only), so log keyframes get the real LUT.
    let real_luts = dailies_core::config::default_library_root().join("luts");
    for e in std::fs::read_dir(&real_luts)
        .into_iter()
        .flatten()
        .flatten()
    {
        std::fs::copy(e.path(), lib.luts_dir().join(e.file_name())).unwrap();
    }
    let db = Db::open(&lib).await.unwrap();
    let mut cfg = Config {
        library_root: lib.root().to_owned(),
        ..Default::default()
    };
    cfg.models.dir = Some(models);
    if let Some(m) = SharedLlm::new(&cfg, lib.logs_dir()).unavailable() {
        eprintln!("VLM unavailable ({m}); skipping");
        return;
    }
    let wall = Instant::now();
    assert!(ingest(&lib, &db, &card).await);
    let p = pipeline(&cfg, &lib, true);
    assert!(
        p.embed.has_image() && p.embed.has_text(),
        "embedding models"
    );
    run(&db, &lib, &p).await;
    let wall_s = wall.elapsed().as_secs_f64();
    if let Some(t) = &p.transcribe
        && let Some(w) = t.whisper()
    {
        w.stop().await;
    }

    // Per-stage job time.
    let per_stage: Vec<(String, i64, f64)> = sqlx::query_as(
        "SELECT kind, count(*), sum(finished_at - started_at) / 1000.0 FROM jobs
         WHERE state = 'done' GROUP BY kind ORDER BY kind",
    )
    .fetch_all(db.pool())
    .await
    .unwrap();
    let footage: f64 = sqlx::query_scalar("SELECT sum(duration_s) FROM clips")
        .fetch_one(db.pool())
        .await
        .unwrap();
    let scenes: Vec<SceneOut> = sqlx::query_as(
        "SELECT c.original_name, s.idx, s.t0, s.t1, s.kind, s.boundary, s.keyframes_json, s.caption_json
         FROM segments s JOIN clips c ON c.id = s.clip_id ORDER BY c.original_name, s.idx",
    )
    .fetch_all(db.pool())
    .await
    .unwrap();
    let n_kf: usize = scenes
        .iter()
        .map(|s| {
            serde_json::from_str::<Vec<keyframes::Keyframe>>(
                s.keyframes_json.as_deref().unwrap_or("[]"),
            )
            .unwrap()
            .len()
        })
        .sum();
    let clips = scalar(&db, "SELECT count(*) FROM clips").await;
    eprintln!(
        "\n== real card: {clips} clips, {footage:.1} s of footage, {} scenes, {n_kf} keyframes",
        scenes.len()
    );
    eprintln!("stage | jobs | seconds");
    for (k, n, s) in &per_stage {
        eprintln!("{k} | {n} | {s:.1}");
    }
    let cap_s = per_stage
        .iter()
        .find(|r| r.0 == "caption")
        .map(|r| r.2)
        .unwrap_or(0.0);
    eprintln!(
        "caption: {:.2} s per scene, {:.2} s per keyframe; wall {wall_s:.1} s for the card → {:.1} min per hour of footage",
        cap_s / scenes.len().max(1) as f64,
        cap_s / n_kf.max(1) as f64,
        wall_s / footage * 60.0
    );
    let mut md = String::from(
        "| Clip | Scene | Time | Kind | Caption | Tags | Notable |\n|---|---|---|---|---|---|---|\n",
    );
    for s in &scenes {
        let c: Option<dailies_ai::caption::Caption> = s
            .caption_json
            .as_deref()
            .and_then(|j| serde_json::from_str(j).ok());
        let short = &s.original_name[s.original_name.len() - 11..s.original_name.len() - 4];
        eprintln!(
            "{short} #{} {:.1}-{:.1} {} {} | {}",
            s.idx,
            s.t0,
            s.t1,
            s.kind,
            s.boundary.as_deref().unwrap_or(""),
            c.as_ref().map(|c| c.caption.as_str()).unwrap_or("-")
        );
        if let Some(c) = c {
            md.push_str(&format!(
                "| {short} | {} | {:.1}–{:.1} s | {} | {} | {} | {} |\n",
                s.idx + 1,
                s.t0,
                s.t1,
                s.kind,
                c.caption.replace('|', "/"),
                c.tags.join(", "),
                if c.notable { "yes" } else { "" }
            ));
        }
    }
    let events: Vec<(String, Option<String>, Option<String>, i64)> = sqlx::query_as(
        "SELECT e.local_date, e.title, e.summary, (SELECT count(*) FROM event_clips ec WHERE ec.event_id = e.id)
         FROM events e ORDER BY e.t_start_utc",
    )
    .fetch_all(db.pool())
    .await
    .unwrap();
    let days: Vec<(String, Option<String>, Option<String>)> =
        sqlx::query_as("SELECT date, summary, highlight_clip_ids FROM days ORDER BY date")
            .fetch_all(db.pool())
            .await
            .unwrap();
    md.push_str("\n### Events\n\n");
    for e in &events {
        eprintln!("event {} ({} clips): {:?} — {:?}", e.0, e.3, e.1, e.2);
        md.push_str(&format!(
            "- **{}** ({}, {} clips): {}\n",
            e.1.as_deref().unwrap_or("-"),
            e.0,
            e.3,
            e.2.as_deref().unwrap_or("")
        ));
    }
    md.push_str("\n### Days\n\n");
    for d in &days {
        eprintln!("day {}: {:?} highlights {:?}", d.0, d.1, d.2);
        md.push_str(&format!(
            "- **{}**: {}\n",
            d.0,
            d.1.as_deref().unwrap_or("")
        ));
    }
    assert!(scenes.iter().all(|s| s.caption_json.is_some()));
    assert!(!events.is_empty() && !days.is_empty());
    // Captions should be specific, not "a person is outside".
    let vague = scenes
        .iter()
        .filter(|s| s.caption_json.as_deref().is_some_and(|j| j.len() < 120))
        .count();
    assert!(vague * 4 < scenes.len(), "{vague} very short answers");

    // Text-to-image sanity (P5-T4 "done when" uses a beach/dog query; the card has
    // neither, so ask for what it has): top 5 by SigLIP and by caption text.
    for q in [
        "children on a bench",
        "a man looking at the camera",
        "computer monitor and audio mixer",
        "a dog on the beach",
    ] {
        let qi = p.embed.image_query(q).await.unwrap();
        let qt = p.embed.text_query(q).await.unwrap();
        for (table, v) in [
            ("segment_image_vec__siglip2_base_patch16_224", &qi),
            ("segment_text_vec__qwen3_embedding_0_6b_q8_0", &qt),
        ] {
            let top: Vec<(String, f64, f64)> = sqlx::query_as(&format!(
                "SELECT c.original_name, s.t0, v.distance FROM vec.{table} v
                 JOIN segments s ON s.id = v.rowid JOIN clips c ON c.id = s.clip_id
                 WHERE v.embedding MATCH ?1 AND k = 5 ORDER BY v.distance"
            ))
            .bind(dailies_core::db::f32_blob(v))
            .fetch_all(db.pool())
            .await
            .unwrap();
            eprintln!(
                "{q:?} [{}]: {}",
                &table[..13],
                top.iter()
                    .map(|(n, t, d)| format!(
                        "{}@{t:.0}({:.3})",
                        &n[n.len() - 11..n.len() - 4],
                        1.0 - d
                    ))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
    }

    if std::env::var("DAILIES_VISION_COMPARE").as_deref() == Ok("1") {
        // One request per keyframe instead of one per scene, same keyframes.
        let llm = p.llm.get().await.unwrap();
        let mut c2 = cfg.clone();
        c2.vision.caption_mode = "keyframe".into();
        let ids: Vec<i64> = sqlx::query_scalar("SELECT id FROM clips ORDER BY id")
            .fetch_all(db.pool())
            .await
            .unwrap();
        let t = Instant::now();
        let mut st = dailies_ai::caption::CaptionStats::default();
        for id in ids {
            let s = dailies_ai::caption::caption_clip(&llm, &c2, &db, &lib, id, "compare")
                .await
                .unwrap();
            st.requests += s.requests;
            st.images += s.images;
            st.llm_seconds += s.llm_seconds;
        }
        eprintln!(
            "per-keyframe mode: {} requests, {} images, {:.1} s ({:.2} s/keyframe, {:.2} s per scene) wall {:.1} s",
            st.requests,
            st.images,
            st.llm_seconds,
            st.llm_seconds / st.images.max(1) as f64,
            st.llm_seconds / scenes.len().max(1) as f64,
            t.elapsed().as_secs_f64()
        );
    }
    if let Ok(out) = std::env::var("DAILIES_CAPTIONS_OUT") {
        std::fs::write(&out, md).unwrap();
        eprintln!("captions written to {out}");
    }
    p.llm.stop().await;
    p.embed.stop().await;
    if let Ok(keep) = std::env::var("DAILIES_KEEP_VISION_LIB") {
        // A copy of the derived library (DB, vectors, frames, proxies; no originals or
        // audio) for the search eval (P7, `dailiesd search-eval`). Never the real library.
        let dst = PathBuf::from(keep);
        assert!(!dst.starts_with(dailies_core::config::default_library_root()));
        db.close().await;
        copy_tree_except(lib.root(), &dst, &["originals", "audio", "tmp"]);
        eprintln!("kept a copy at {}", dst.display());
    }
}

fn copy_tree_except(from: &Path, to: &Path, skip: &[&str]) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap().flatten() {
        let p = e.path();
        if skip.iter().any(|s| e.file_name() == *s) {
            continue;
        }
        let dst = to.join(e.file_name());
        if p.is_dir() {
            copy_tree_except(&p, &dst, &[]);
        } else {
            std::fs::copy(&p, &dst).unwrap();
        }
    }
}
