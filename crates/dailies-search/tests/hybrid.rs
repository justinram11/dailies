//! Hybrid search (P7-T2, M4) with a fake query embedder: vector lists fused with the
//! keyword lists, match signals and caption snippets, similarity floors, filters pushed
//! into the vector scan, exclusions, the embedding budget (`warming`), the rewriter hook,
//! and latency with thousands of segments, chunks, vectors and lines.
//!
//! The fake embedder is a bag of words hashed into a few dimensions, so documents and
//! queries that share words are close, the way a real text model puts "children on a
//! bench" near "kids on a bench" (the real models are measured by the eval,
//! `crates/dailies-service/tests/search_eval.rs`).

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::NaiveDate;
use dailies_core::db::{VecKind, f32_blob};
use dailies_core::{Db, Library};
use dailies_search::{
    Engine, ParsedQuery, QueryEmbedder, QueryRewriter, Rewrite, SearchRequest, SearchResponse,
    VecTables, VectorSettings,
};

const DIM: usize = 256;

/// Synonyms map to the same dimension (what a real model learns).
fn canon(w: &str) -> &str {
    match w {
        "kids" | "kid" | "children" | "child" => "child",
        "car" | "suv" => "car",
        "seat" | "bench" => "bench",
        other => other,
    }
}

fn bag(text: &str) -> Vec<f32> {
    let mut v = vec![0f32; DIM];
    for w in text
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.len() > 2)
    {
        let w = canon(w);
        let h = w.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
            (h ^ b as u64).wrapping_mul(0x100_0000_01b3)
        });
        v[(h % DIM as u64) as usize] += 1.0;
    }
    let n = v.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-6);
    v.iter().map(|x| x / n).collect()
}

struct FakeEmbedder {
    delay: Duration,
    calls: AtomicUsize,
}

#[async_trait]
impl QueryEmbedder for FakeEmbedder {
    fn tables(&self) -> VecTables {
        VecTables {
            caption: Some("segment_text_vec__fake".into()),
            chunk: Some("transcript_chunk_vec__fake".into()),
            image: Some("segment_image_vec__fake".into()),
        }
    }
    async fn text(&self, q: &str) -> anyhow::Result<Vec<f32>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(self.delay).await;
        Ok(bag(q))
    }
    async fn image(&self, q: &str) -> anyhow::Result<Vec<f32>> {
        tokio::time::sleep(self.delay).await;
        Ok(bag(q))
    }
}

fn engine(delay_ms: u64) -> Engine {
    let s = VectorSettings {
        // Bag-of-words cosines: one shared word of three is ~0.3.
        min_caption: 0.3,
        min_chunk: 0.3,
        min_image: 0.3,
        caption_window: 1.0,
        chunk_window: 1.0,
        image_window: 1.0,
        ..Default::default()
    };
    Engine::hybrid(
        Arc::new(FakeEmbedder {
            delay: Duration::from_millis(delay_ms),
            calls: AtomicUsize::new(0),
        }),
        s,
    )
}

struct Fixture {
    _dir: tempfile::TempDir,
    db: Db,
}

async fn clip(db: &Db, name: &str, date: &str, start: i64, profile: &str) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO clips (original_name, local_date, start_utc, tz_offset_min, duration_s,
                            color_profile, ingested_at)
         VALUES (?1, ?2, ?3, 480, 60, ?4, 0) RETURNING id",
    )
    .bind(name)
    .bind(date)
    .bind(start)
    .bind(profile)
    .fetch_one(db.pool())
    .await
    .unwrap()
}

/// A scene with a caption, its caption vector and an image vector (here the same bag).
async fn scene(db: &Db, clip: i64, t0: f64, t1: f64, caption: &str) -> i64 {
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO segments (clip_id, t0, t1, kind, caption, pipeline_version)
         VALUES (?1, ?2, ?3, 'scene', ?4, 'v') RETURNING id",
    )
    .bind(clip)
    .bind(t0)
    .bind(t1)
    .bind(caption)
    .fetch_one(db.pool())
    .await
    .unwrap();
    for (kind, t) in [
        (VecKind::SegmentText, "segment_text_vec__fake"),
        (VecKind::SegmentImage, "segment_image_vec__fake"),
    ] {
        db.ensure_vec_table(kind, "fake", DIM).await.unwrap();
        sqlx::query(&format!(
            "INSERT INTO vec.{t} (rowid, embedding) VALUES (?1, ?2)"
        ))
        .bind(id)
        .bind(f32_blob(&bag(caption)))
        .execute(db.pool())
        .await
        .unwrap();
    }
    id
}

async fn spoken(db: &Db, clip: i64, t0: f64, t1: f64, text: &str) {
    sqlx::query(
        "INSERT INTO transcript_lines (clip_id, t0, t1, text, lang, pipeline_version)
         VALUES (?1, ?2, ?3, ?4, 'en', 'v')",
    )
    .bind(clip)
    .bind(t0)
    .bind(t1)
    .bind(text)
    .execute(db.pool())
    .await
    .unwrap();
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO transcript_chunks (clip_id, t0, t1, text, pipeline_version)
         VALUES (?1, ?2, ?3, ?4, 'v') RETURNING id",
    )
    .bind(clip)
    .bind(t0)
    .bind(t1)
    .bind(format!("Speaker 1: {text}"))
    .fetch_one(db.pool())
    .await
    .unwrap();
    db.ensure_vec_table(VecKind::TranscriptChunk, "fake", DIM)
        .await
        .unwrap();
    sqlx::query("INSERT INTO vec.transcript_chunk_vec__fake (rowid, embedding) VALUES (?1, ?2)")
        .bind(id)
        .bind(f32_blob(&bag(text)))
        .execute(db.pool())
        .await
        .unwrap();
}

const T24: i64 = 1_795_478_400_000;
const DAY: i64 = 86_400_000;

async fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::new(dir.path().join("lib"));
    lib.create_tree().unwrap();
    let db = Db::open(&lib).await.unwrap();
    let a = clip(&db, "DJI_0003_D.MP4", "2026-11-24", T24, "dlog").await;
    scene(
        &db,
        a,
        0.0,
        19.6,
        "Two young children sit on a wooden bench next to a pink scooter.",
    )
    .await;
    let b = clip(&db, "DJI_0004_D.MP4", "2026-11-24", T24 + 60_000, "dlog2").await;
    scene(
        &db,
        b,
        0.0,
        13.8,
        "A white SUV car drives away down a street lined with a parked scooter.",
    )
    .await;
    let c = clip(&db, "DJI_0016_D.MP4", "2026-11-20", T24 - 4 * DAY, "rec709").await;
    scene(
        &db,
        c,
        0.0,
        9.0,
        "A cluttered desk with a blue audio mixer and a computer monitor.",
    )
    .await;
    spoken(&db, c, 0.8, 6.4, "This is a test using the mic mini").await;
    let d = clip(
        &db,
        "DJI_0017_D.MP4",
        "2026-11-20",
        T24 - 4 * DAY + 60_000,
        "rec709",
    )
    .await;
    scene(
        &db,
        d,
        0.0,
        13.2,
        "A room corner with a black tripod and a pink tissue box.",
    )
    .await;
    spoken(&db, d, 8.9, 10.5, "And the other microphone.").await;
    Fixture { _dir: dir, db }
}

fn today() -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 11, 25).unwrap()
}

async fn run(e: &Engine, f: &Fixture, query: &str) -> SearchResponse {
    let mut r = SearchRequest::new(query);
    r.today = Some(today());
    e.search(&f.db, &r).await.unwrap()
}

fn names(r: &SearchResponse) -> Vec<&str> {
    r.moments
        .iter()
        .map(|m| m.clip.original_name.as_str())
        .collect()
}

#[tokio::test]
async fn vectors_find_what_keywords_miss_and_say_why() {
    let f = fixture().await;
    let e = engine(0);
    // "kids" is in no caption: keyword search finds nothing, the vectors find the bench.
    let mut req = SearchRequest::new("kids on a bench");
    req.keyword_only = true;
    assert_eq!(e.search(&f.db, &req).await.unwrap().total, 0);
    let r = run(&e, &f, "kids on a bench").await;
    assert_eq!(r.vectors, ["text", "image"]);
    assert!(r.warming.is_empty());
    assert_eq!(names(&r)[0], "DJI_0003_D.MP4");
    let m = &r.moments[0];
    assert_eq!(m.signals, ["seen"]);
    assert!(m.sources.contains(&"image_vec".to_owned()));
    assert!(m.sources.contains(&"caption_vec".to_owned()));
    assert!(m.caption[0].text.contains("wooden bench"));
    assert!(m.snippet.is_empty());
    assert!(m.matches.iter().all(|x| x.rank == 1 && x.score > 0.3));
    assert!(r.timings.embed_text_ms.is_some() && r.timings.embed_image_ms.is_some());

    // Words that are said and seen: the keyword and vector lists agree on 0017, which
    // seeks to the spoken line, and the chunk's context snippet gives way to the line.
    let r = run(&e, &f, "the other microphone").await;
    assert_eq!(names(&r)[0], "DJI_0017_D.MP4");
    let m = &r.moments[0];
    assert_eq!(m.signals[0], "said");
    assert_eq!(m.seek, 8.9 - 0.25);
    assert!(m.snippet.iter().any(|p| p.hit && p.text == "microphone"));
    assert!(!m.snippet.iter().any(|p| p.text.starts_with("Speaker 1:")));

    // Nothing like it in the library: the similarity floor keeps vectors out.
    let r = run(&e, &f, "volcano eruption").await;
    assert_eq!(r.total, 0, "{:?}", names(&r));
}

#[tokio::test]
async fn filters_are_pushed_into_the_vector_scan() {
    let f = fixture().await;
    let e = engine(0);
    let r = run(&e, &f, "scooter").await;
    assert_eq!(r.moments.len(), 2);
    // Profile and date filters apply to vector hits too.
    let r = run(&e, &f, "scooter dlog2").await;
    assert_eq!(names(&r), ["DJI_0004_D.MP4"]);
    let r = run(&e, &f, "pink nov 20").await;
    assert_eq!(names(&r), ["DJI_0017_D.MP4"]);
    // An exclusion drops vector rows that mention it.
    let r = run(&e, &f, "scooter -car").await;
    assert_eq!(names(&r), ["DJI_0003_D.MP4"]);
    // `lang:` is about speech; scenes have none.
    let r = run(&e, &f, "scooter lang:en").await;
    assert_eq!(r.total, 0);
}

#[tokio::test]
async fn slow_embedder_is_skipped_and_marked_warming() {
    let f = fixture().await;
    let e = engine(1500);
    let t = Instant::now();
    let r = run(&e, &f, "the other microphone").await;
    assert!(
        t.elapsed() < Duration::from_millis(1400),
        "{:?}",
        t.elapsed()
    );
    assert_eq!(r.warming, ["text", "image"]);
    assert!(r.vectors.is_empty());
    // Keyword lists still answer.
    assert_eq!(names(&r), ["DJI_0017_D.MP4"]);
}

struct Rewriter;

#[async_trait]
impl QueryRewriter for Rewriter {
    async fn rewrite(&self, p: &ParsedQuery) -> Option<Rewrite> {
        (p.text() == "that time the kids waited outside").then(|| Rewrite {
            text: "children waiting bench this week".into(),
            visual: Some("two children sitting on a bench".into()),
            ..Default::default()
        })
    }
}

#[tokio::test]
async fn rewrite_feeds_text_filters_and_the_visual_query() {
    let f = fixture().await;
    let e = engine(0).with_rewriter(Arc::new(Rewriter));
    let mut req = SearchRequest::new("that time the kids waited outside");
    req.today = Some(today());
    req.rewrite = true;
    let r = e.search(&f.db, &req).await.unwrap();
    assert!(r.rewritten);
    assert_eq!(
        r.rewrite.as_ref().and_then(|x| x.visual.as_deref()),
        Some("two children sitting on a bench")
    );
    // "this week" in the rewrite became a date chip.
    assert!(
        r.query.chips.iter().any(|c| c.kind == "date"),
        "{:?}",
        r.query.chips
    );
    assert_eq!(names(&r)[0], "DJI_0003_D.MP4");
}

// ---- latency ----

/// Query vectors of the real dimensions, at once (the real models are timed by the eval).
struct BenchEmbedder;

#[async_trait]
impl QueryEmbedder for BenchEmbedder {
    fn tables(&self) -> VecTables {
        VecTables {
            caption: Some("segment_text_vec__bench".into()),
            chunk: Some("transcript_chunk_vec__bench".into()),
            image: Some("segment_image_vec__bench".into()),
        }
    }
    async fn text(&self, q: &str) -> anyhow::Result<Vec<f32>> {
        Ok(spread(q, 1024))
    }
    async fn image(&self, q: &str) -> anyhow::Result<Vec<f32>> {
        Ok(spread(q, 768))
    }
}

fn spread(q: &str, dim: usize) -> Vec<f32> {
    let b = bag(q);
    let v: Vec<f32> = (0..dim).map(|i| b[i % DIM] + 0.01).collect();
    let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    v.iter().map(|x| x / n).collect()
}

#[tokio::test]
async fn hybrid_latency_with_thousands_of_segments() {
    let f = fixture().await;
    // 400 clips × 8 scenes = 3 200 scenes (two vectors each), 3 200 chunk vectors,
    // 6 400 lines.
    dailies_search::bench::add_synthetic(&f.db, 400, 8, "bench", "bench")
        .await
        .unwrap();
    let e = Engine::hybrid(Arc::new(BenchEmbedder), VectorSettings::default());
    let mut times = Vec::new();
    for round in 0..4 {
        for qtext in dailies_search::bench::LATENCY_QUERIES {
            let mut r = SearchRequest::new(*qtext);
            r.today = Some(today());
            let t = Instant::now();
            let resp = e.search(&f.db, &r).await.unwrap();
            if round > 0 {
                times.push(t.elapsed().as_secs_f64() * 1000.0);
            }
            std::hint::black_box(resp);
        }
    }
    times.sort_by(f64::total_cmp);
    let p = |q: f64| dailies_search::eval::quantile(&times, q);
    println!(
        "hybrid search, 3200 scenes + 3200 chunks (9600 vectors) + 6400 lines, excluding query embedding: p50 {:.1} ms, p95 {:.1} ms, max {:.1} ms",
        p(0.5),
        p(0.95),
        p(1.0)
    );
    // 300 ms p95 is the budget with query embedding (~20 ms per model, in parallel) in a
    // release build; debug builds are several times slower, hence the slack here.
    assert!(p(0.95) < 250.0, "p95 {:.1} ms", p(0.95));
}
