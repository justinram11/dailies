//! The P7 retrieval eval and latency run with the **real** query models (opt-in):
//!
//! ```text
//! DAILIES_SEARCH_EVAL_LIBRARY=<library made by the real fixture-card run>
//!   cargo test -p dailies-service --release --test search_eval -- --nocapture
//! ```
//!
//! The library is the one `real_fixture_card_vision` keeps with `DAILIES_KEEP_VISION_LIB`
//! (captions and vectors of the fixture card). Its two DB files are copied to a temp
//! library first (never written). Models come from `DAILIES_MODELS_DIR` or
//! `~/DailiesLibrary/models` (read only). Prints the eval (keyword-only vs hybrid on
//! `crates/dailies-search/eval/example.toml`, or `DAILIES_SEARCH_EVAL_QUERIES`), then
//! latency with `DAILIES_SEARCH_BENCH_CLIPS` × 8 synthetic scenes added (default 400 →
//! 3 200 scenes, 9 600 vectors, 6 400 lines), **including embedding every query** with
//! both models.

use std::path::PathBuf;
use std::time::Instant;

use dailies_core::{Config, Db, Library};
use dailies_service::search::{Engine, SearchRequest, bench, eval};

#[tokio::test(flavor = "multi_thread")]
async fn real_models_eval_and_latency() {
    let Ok(src) = std::env::var("DAILIES_SEARCH_EVAL_LIBRARY") else {
        eprintln!("DAILIES_SEARCH_EVAL_LIBRARY not set; skipping");
        return;
    };
    let models = std::env::var_os("DAILIES_MODELS_DIR")
        .map(PathBuf::from)
        .or_else(|| {
            directories::UserDirs::new().map(|u| u.home_dir().join("DailiesLibrary/models"))
        })
        .filter(|d| d.is_dir());
    let Some(models) = models else {
        eprintln!("no models folder; skipping");
        return;
    };
    let src = Library::new(&src);
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::new(dir.path().join("lib"));
    lib.create_tree().unwrap();
    for f in ["library.sqlite", "vectors.sqlite"] {
        std::fs::copy(src.root().join(f), lib.root().join(f)).unwrap();
    }
    let db = Db::open(&lib).await.unwrap();
    let mut cfg = Config {
        library_root: lib.root().to_owned(),
        ..Default::default()
    };
    cfg.models.dir = Some(models);
    let (engine, embed) = dailies_service::hybrid::offline_engine(&cfg, lib.logs_dir());
    assert!(engine.has_vectors(), "query models not found");

    // Cold start: the first query goes ahead without the models, which keep loading.
    let t = Instant::now();
    let r = engine
        .search(&db, &SearchRequest::new("kids on a bench"))
        .await
        .unwrap();
    eprintln!(
        "cold query: {:.0} ms, warming {:?}",
        t.elapsed().as_secs_f64() * 1000.0,
        r.warming
    );
    for _ in 0..40 {
        let r = engine
            .search(&db, &SearchRequest::new("kids on a bench"))
            .await
            .unwrap();
        if r.warming.is_empty() && r.vectors.len() == 2 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }

    let file = std::env::var_os("DAILIES_SEARCH_EVAL_QUERIES")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../dailies-search/eval/example.toml")
        });
    let set = eval::load(&file).unwrap();
    let keyword = eval::run(&Engine::keyword(), &db, &set, 5, true)
        .await
        .unwrap();
    let hybrid = eval::run(&engine, &db, &set, 5, false).await.unwrap();
    let hybrid_success = hybrid.success_at_k;
    eprintln!("\n{}", eval::render(&[keyword, hybrid]));

    // Latency over a few thousand synthetic scenes, chunks, vectors and lines.
    let clips: usize = std::env::var("DAILIES_SEARCH_BENCH_CLIPS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(400);
    bench::add_synthetic(
        &db,
        clips,
        8,
        &embed.image_model_id().unwrap(),
        &embed.text_model_id().unwrap(),
    )
    .await
    .unwrap();
    let (mut total, mut text, mut image, mut retrieve) = (vec![], vec![], vec![], vec![]);
    for round in 0..6 {
        for q in bench::LATENCY_QUERIES {
            let mut req = SearchRequest::new(*q);
            // Different text per round, so nothing is answered from a warm cache line.
            if round > 0 {
                req.query = format!(
                    "{q} {}",
                    ["", "please", "again", "now", "today", "here"][round]
                );
            }
            let t = Instant::now();
            let r = engine.search(&db, &req).await.unwrap();
            let ms = t.elapsed().as_secs_f64() * 1000.0;
            if round == 0 {
                continue;
            }
            total.push(ms);
            text.extend(r.timings.embed_text_ms);
            image.extend(r.timings.embed_image_ms);
            retrieve.push(r.timings.retrieve_ms);
        }
    }
    for v in [&mut total, &mut text, &mut image, &mut retrieve] {
        v.sort_by(f64::total_cmp);
    }
    let q = eval::quantile;
    eprintln!(
        "latency, {} clips × 8 scenes added ({} vectors), {} queries:\n  total     p50 {:.1} ms, p95 {:.1} ms, max {:.1} ms\n  embed text (Qwen3)   p50 {:.1} ms, p95 {:.1} ms\n  embed image (SigLIP) p50 {:.1} ms, p95 {:.1} ms\n  retrieval + fusion   p50 {:.1} ms, p95 {:.1} ms",
        clips,
        clips * 8 * 3,
        total.len(),
        q(&total, 0.5),
        q(&total, 0.95),
        q(&total, 1.0),
        q(&text, 0.5),
        q(&text, 0.95),
        q(&image, 0.5),
        q(&image, 0.95),
        q(&retrieve, 0.5),
        q(&retrieve, 0.95),
    );
    embed.stop().await;
    assert!(hybrid_success >= 0.8, "success@5 {hybrid_success}");
    if !cfg!(debug_assertions) {
        assert!(q(&total, 0.95) < 300.0, "p95 {:.1} ms", q(&total, 0.95));
    }
}

/// The query rewrite against the real Qwen3.6-35B-A3B (opt-in, ~20 GB, loads in ~30 s):
/// `DAILIES_VLM_TEST=1 cargo test -p dailies-service --release --test search_eval real_llm -- --nocapture`.
/// Loads the model first (as a caption job would), then times rewrites while it is idle,
/// and checks that a stopped model is never started by a search.
#[tokio::test(flavor = "multi_thread")]
async fn real_llm_rewrite() {
    if std::env::var("DAILIES_VLM_TEST").as_deref() != Ok("1") {
        eprintln!("DAILIES_VLM_TEST=1 not set; skipping");
        return;
    }
    let Some(models) = directories::UserDirs::new()
        .map(|u| u.home_dir().join("DailiesLibrary/models"))
        .filter(|d| d.is_dir())
    else {
        eprintln!("no models folder; skipping");
        return;
    };
    use dailies_search::{ParseContext, QueryRewriter, parse};
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = Config::default();
    cfg.models.dir = Some(models);
    let llm = dailies_ai::SharedLlm::new(&cfg, dir.path().to_owned());
    if let Some(m) = llm.unavailable() {
        eprintln!("VLM unavailable ({m}); skipping");
        return;
    }
    let rw = dailies_service::hybrid::LlmRewriter::new(llm.clone());
    let ctx = ParseContext::default();
    // Not loaded: no rewrite, nothing started.
    let t = Instant::now();
    assert!(
        rw.rewrite(&parse("kids waiting by the road", &ctx))
            .await
            .is_none()
    );
    assert!(t.elapsed().as_millis() < 50);
    assert!(llm.started().is_none());
    // Load it the way a caption job does, then rewrite while idle.
    let client = llm.get().await.unwrap();
    let t = Instant::now();
    client
        .chat(
            None,
            &[dailies_ai::llm::Part::Text("Hi".into())],
            None,
            1,
            0.0,
        )
        .await
        .unwrap();
    eprintln!("VLM loaded in {:.1} s", t.elapsed().as_secs_f64());
    let mut ok = 0;
    let queries = [
        "that time we got lost hiking",
        "the kids waiting outside by the scooter",
        "when someone was testing the microphones",
        "the messy room with all the boxes",
        "a white car driving off",
    ];
    for q in queries {
        let t = Instant::now();
        let r = rw.rewrite(&parse(q, &ctx)).await;
        let ms = t.elapsed().as_secs_f64() * 1000.0;
        eprintln!("{q:?} → {r:?} ({ms:.0} ms)");
        if r.is_some() && ms < 1500.0 {
            ok += 1;
        }
    }
    llm.stop().await;
    assert!(ok >= 3, "only {ok} rewrites within the budget");
}
