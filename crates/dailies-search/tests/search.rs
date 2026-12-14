//! Search over a small synthetic library (P7-T1/T2): moments, seeks, highlights, filters,
//! moment-level person filters, the any-word fallback, CJK, and latency with a few thousand
//! transcript lines. `bench_library` (ignored) measures a real library copy.

use std::time::Instant;

use chrono::NaiveDate;
use dailies_core::{Db, Library};
use dailies_search::{Filters, SearchRequest, SearchResponse, Sort, search};

struct Fixture {
    _dir: tempfile::TempDir,
    db: Db,
}

fn today() -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 11, 24).unwrap()
}

async fn clip(
    db: &Db,
    name: &str,
    date: &str,
    start_utc: i64,
    slowmo: Option<f64>,
    profile: &str,
) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO clips (original_name, local_date, start_utc, tz_offset_min, duration_s,
                            color_profile, slowmo_factor, ingested_at)
         VALUES (?1, ?2, ?3, 480, 60, ?4, ?5, 0) RETURNING id",
    )
    .bind(name)
    .bind(date)
    .bind(start_utc)
    .bind(profile)
    .bind(slowmo)
    .fetch_one(db.pool())
    .await
    .unwrap()
}

async fn line(db: &Db, clip: i64, t0: f64, t1: f64, text: &str, speaker: Option<i64>, low: bool) {
    sqlx::query(
        "INSERT INTO transcript_lines (clip_id, t0, t1, text, speaker_track_id, low_conf, lang, pipeline_version)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'v')",
    )
    .bind(clip)
    .bind(t0)
    .bind(t1)
    .bind(text)
    .bind(speaker)
    .bind(low)
    .bind(if text.chars().any(|c| c as u32 > 0x3000) { "zh" } else { "en" })
    .execute(db.pool())
    .await
    .unwrap();
}

async fn transcribed(db: &Db, clip: i64) {
    sqlx::query(
        "INSERT INTO transcripts (clip_id, speech_s, lines, words, dropped, model, pipeline_version)
         VALUES (?1, 0, 0, 0, 0, 'm', 'v')",
    )
    .bind(clip)
    .execute(db.pool())
    .await
    .unwrap();
}

const DAY: i64 = 86_400_000;
/// 2026-11-24 00:00 UTC.
const T24: i64 = 1_795_478_400_000;

async fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::new(dir.path().join("lib"));
    lib.create_tree().unwrap();
    let db = Db::open(&lib).await.unwrap();
    // 1: today, D-Log, two lines about the microphone, a speaker.
    let c1 = clip(
        &db,
        "DJI_0017_D.MP4",
        "2026-11-24",
        T24 + 3_600_000,
        None,
        "dlog",
    )
    .await;
    transcribed(&db, c1).await;
    let priya: i64 = sqlx::query_scalar(
        "INSERT INTO people (name, created_at) VALUES ('Priya Lee', 0) RETURNING id",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    let tr: i64 = sqlx::query_scalar(
        "INSERT INTO speaker_tracks (clip_id, local_label, person_id, pipeline_version)
         VALUES (?1, 'Speaker 1', ?2, 'v') RETURNING id",
    )
    .bind(c1)
    .bind(priya)
    .fetch_one(db.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO speaker_turns (clip_id, speaker_track_id, t0, t1) VALUES (?1, ?2, 0.5, 4.5)",
    )
    .bind(c1)
    .bind(tr)
    .execute(db.pool())
    .await
    .unwrap();
    line(
        &db,
        c1,
        1.2,
        3.9,
        "Alright, we've now got potentially another microphone.",
        Some(tr),
        false,
    )
    .await;
    line(&db, c1, 4.6, 6.0, "And the other microphone.", None, false).await;
    line(
        &db,
        c1,
        20.0,
        22.0,
        "Let's talk about the move next week.",
        None,
        false,
    )
    .await;
    // 2: last Saturday, slow motion, HLG, low-confidence mention.
    let c2 = clip(
        &db,
        "DJI_0012_D.MP4",
        "2026-11-21",
        T24 - 3 * DAY,
        Some(4.0),
        "hlg",
    )
    .await;
    transcribed(&db, c2).await;
    line(
        &db,
        c2,
        8.0,
        12.0,
        "the microphone is in the car",
        None,
        true,
    )
    .await;
    // 3: last Sunday, silent.
    let c3 = clip(
        &db,
        "DJI_0018_D.MP4",
        "2026-11-22",
        T24 - 2 * DAY,
        None,
        "dlog",
    )
    .await;
    transcribed(&db, c3).await;
    // 4: October, Mandarin.
    let c4 = clip(
        &db,
        "DJI_0003_D.MP4",
        "2026-10-03",
        T24 - 52 * DAY,
        None,
        "rec709",
    )
    .await;
    transcribed(&db, c4).await;
    line(&db, c4, 2.0, 4.0, "我们明天搬家", None, false).await;
    // A caption overlapping clip 1's first line (Phase 5 data, here by hand).
    sqlx::query(
        "INSERT INTO segments (clip_id, t0, t1, kind, caption, pipeline_version)
         VALUES (?1, 0.0, 5.0, 'scene', 'A man holds a small wireless microphone to the camera', 'v')",
    )
    .bind(c1)
    .execute(db.pool())
    .await
    .unwrap();
    Fixture { _dir: dir, db }
}

async fn q(f: &Fixture, query: &str) -> SearchResponse {
    let mut r = SearchRequest::new(query);
    r.today = Some(today());
    search(&f.db, &r).await.unwrap()
}

fn names(r: &SearchResponse) -> Vec<String> {
    r.moments
        .iter()
        .map(|m| m.clip.original_name.clone())
        .collect()
}

#[tokio::test]
async fn words_find_moments_with_seek_and_highlight() {
    let f = fixture().await;
    let r = q(&f, "microphone").await;
    assert_eq!(r.mode, "text");
    // Clip 1's two lines are 0.7 s apart → one moment, merged with the caption over it;
    // the low-confidence slow-mo line ranks after it.
    assert_eq!(names(&r), ["DJI_0017_D.MP4", "DJI_0012_D.MP4"]);
    let m = &r.moments[0];
    assert_eq!((m.t0, m.t1), (0.0, 6.0));
    assert_eq!(m.sources, ["caption", "transcript"]);
    assert_eq!(m.signals, ["said", "caption"]);
    // The moment spans the scene, but plays from the spoken line (1.2 s − 0.25 s lead).
    assert_eq!(m.seek, 0.95);
    assert_eq!(m.timecode, "00:00:01.200");
    let hits = |p: &[dailies_search::SnippetPart]| -> Vec<String> {
        p.iter().filter(|p| p.hit).map(|p| p.text.clone()).collect()
    };
    assert_eq!(hits(&m.snippet), ["microphone", "microphone"]);
    assert_eq!(hits(&m.caption), ["microphone"]);
    assert_eq!(m.matches.len(), 2);
    assert_eq!(m.speakers, ["Priya Lee"]);
    assert_eq!(m.people, ["Priya Lee"]);
    let low = &r.moments[1];
    assert!(low.low_conf);
    assert_eq!(low.timecode, "00:00:08.000");
    assert_eq!(low.seek, 7.75);
    // Slow motion ×4: 8 s of video is 2 s of real time after the clip start.
    assert_eq!(low.at_utc, Some(T24 - 3 * DAY + 2000));
}

#[tokio::test]
async fn questions_phrases_and_fallback() {
    let f = fixture().await;
    let r = q(&f, "when did we talk about the move?").await;
    assert_eq!(names(&r), ["DJI_0017_D.MP4"]);
    assert_eq!(r.moments[0].t0, 20.0);
    assert!(!r.moments[0].partial);
    // No line has both words: the any-word fallback finds each, marked partial.
    let r = q(&f, "microphone car").await;
    assert_eq!(names(&r)[0], "DJI_0012_D.MP4");
    assert!(!r.moments[0].partial);
    assert!(r.moments[1..].iter().all(|m| m.partial));
    let r = q(&f, "\"other microphone\"").await;
    assert_eq!(r.moments.len(), 1);
    assert_eq!(r.moments[0].t0, 4.6);
    let r = q(&f, "microphone -car").await;
    assert_eq!(names(&r), ["DJI_0017_D.MP4"]);
    let r = q(&f, "micro*").await;
    assert_eq!(r.moments.len(), 2);
}

#[tokio::test]
async fn filters_narrow_and_filter_only_lists_clips() {
    let f = fixture().await;
    let r = q(&f, "microphone last weekend").await;
    assert_eq!(names(&r), ["DJI_0012_D.MP4"]);
    assert_eq!(r.query.chips[0].label, "Nov 21–22, 2026");
    let r = q(&f, "microphone hlg").await;
    assert_eq!(names(&r), ["DJI_0012_D.MP4"]);
    let r = q(&f, "slow-mo").await;
    assert_eq!(r.mode, "filters");
    assert_eq!(names(&r), ["DJI_0012_D.MP4"]);
    assert_eq!((r.moments[0].t0, r.moments[0].t1), (0.0, 60.0));
    assert_eq!(r.moments[0].snippet[0].text, "the microphone is in the car");
    let r = q(&f, "no speech").await;
    assert_eq!(names(&r), ["DJI_0018_D.MP4"]);
    let r = q(&f, "has:speech").await;
    assert_eq!(
        names(&r),
        ["DJI_0017_D.MP4", "DJI_0012_D.MP4", "DJI_0003_D.MP4"],
        "newest first"
    );
    let r = q(&f, "in october").await;
    assert_eq!(names(&r), ["DJI_0003_D.MP4"]);
    let r = q(&f, "file:0018").await;
    assert_eq!(names(&r), ["DJI_0018_D.MP4"]);
    let r = q(&f, "").await;
    assert_eq!(r.mode, "empty");
    assert!(r.moments.is_empty());
}

#[tokio::test]
async fn person_filter_works_at_moment_level() {
    let f = fixture().await;
    // Priya speaks 0.5–4.5 s in clip 1: the first line overlaps, the 20 s line doesn't.
    let r = q(&f, "what did Priya say").await;
    assert_eq!(r.mode, "filters");
    assert_eq!(r.moments.len(), 1);
    assert_eq!((r.moments[0].t0, r.moments[0].t1), (0.5, 4.5));
    let r = q(&f, "move with:priya").await;
    assert!(r.moments.is_empty());
    let r = q(&f, "microphone @Priya").await;
    assert_eq!(names(&r), ["DJI_0017_D.MP4"]);
    let r = q(&f, "microphone with:nobody").await;
    assert_eq!(r.query.notes.len(), 1);
    assert_eq!(r.moments.len(), 2, "unknown names don't filter");
}

#[tokio::test]
async fn cjk_sorting_paging_and_explicit_filters() {
    let f = fixture().await;
    let r = q(&f, "搬家").await;
    assert_eq!(names(&r), ["DJI_0003_D.MP4"]);
    assert!(
        r.moments[0]
            .snippet
            .iter()
            .any(|p| p.hit && p.text == "搬家")
    );
    let mut req = SearchRequest::new("microphone");
    req.today = Some(today());
    req.sort = Sort::Oldest;
    let r = search(&f.db, &req).await.unwrap();
    assert_eq!(names(&r), ["DJI_0012_D.MP4", "DJI_0017_D.MP4"]);
    req.sort = Sort::Relevance;
    req.limit = Some(1);
    req.offset = Some(1);
    let r = search(&f.db, &req).await.unwrap();
    assert_eq!((r.total, r.offset, names(&r).len()), (2, 1, 1));
    // MCP-style structured filters on top of the text.
    req.limit = None;
    req.offset = None;
    req.filters = Some(Filters {
        slowmo: Some(false),
        ..Default::default()
    });
    let r = search(&f.db, &req).await.unwrap();
    assert_eq!(names(&r), ["DJI_0017_D.MP4"]);
}

// ---------- latency ----------

const WORDS: &[&str] = &[
    "beach", "dinner", "camera", "move", "boxes", "kitchen", "tomorrow", "grandma", "birthday",
    "cake", "train", "station", "rain", "umbrella", "school", "homework", "football", "garden",
    "dog", "walk", "coffee", "market", "flight", "airport", "hotel", "swimming", "pool", "snow",
    "mountain", "hiking", "lost", "map", "picnic", "sandwich", "music", "guitar", "laughing",
    "really", "think", "going", "okay", "yeah", "look", "there", "right", "good", "nice",
];

/// Add `n` synthetic transcript lines spread over `clips` new clips (deterministic).
pub async fn add_synthetic(db: &Db, clips: usize, n: usize) {
    let mut s: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut next = || {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        s
    };
    let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await.unwrap();
    let mut ids = Vec::new();
    for k in 0..clips {
        let date =
            NaiveDate::from_ymd_opt(2026, 1, 1).unwrap() + chrono::Duration::days((k % 320) as i64);
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO clips (original_name, local_date, start_utc, duration_s, color_profile, ingested_at, slowmo_factor)
             VALUES (?1, ?2, ?3, 120, ?4, 0, ?5) RETURNING id",
        )
        .bind(format!("SYN_{k:05}.MP4"))
        .bind(date.to_string())
        .bind(1_767_225_600_000i64 + k as i64 * 3_600_000)
        .bind(["dlog", "dlog2", "rec709", "hlg"][k % 4])
        .bind(if k % 17 == 0 { Some(4.0) } else { None })
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        ids.push(id);
    }
    for i in 0..n {
        let clip = ids[i % ids.len()];
        let t0 = (i / ids.len()) as f64 * 4.0;
        let len = 4 + (next() % 9) as usize;
        let text: Vec<&str> = (0..len)
            .map(|_| WORDS[(next() % WORDS.len() as u64) as usize])
            .collect();
        sqlx::query(
            "INSERT INTO transcript_lines (clip_id, t0, t1, text, low_conf, lang, pipeline_version)
             VALUES (?1, ?2, ?3, ?4, ?5, 'en', 'syn')",
        )
        .bind(clip)
        .bind(t0)
        .bind(t0 + 3.5)
        .bind(text.join(" "))
        .bind(next() % 10 == 0)
        .execute(&mut *tx)
        .await
        .unwrap();
    }
    tx.commit().await.unwrap();
}

/// The latency query set: words, phrases, questions, filters, combinations.
pub const LATENCY_QUERIES: &[&str] = &[
    "microphone",
    "beach",
    "the other microphone",
    "\"birthday cake\"",
    "when did we talk about the move",
    "grandma laughing in the kitchen",
    "hiking lost map last month",
    "slow-mo",
    "dlog last weekend",
    "has:speech in march",
    "coffee market -rain",
    "foot*",
    "that time we got lost hiking in the snow",
    "two mics",
    "airport flight hotel",
];

async fn measure(db: &Db, rounds: usize) -> (f64, f64, f64) {
    let mut times = Vec::new();
    for _ in 0..rounds {
        for qtext in LATENCY_QUERIES {
            let mut r = SearchRequest::new(*qtext);
            r.today = Some(today());
            let t = Instant::now();
            let resp = search(db, &r).await.unwrap();
            times.push(t.elapsed().as_secs_f64() * 1000.0);
            std::hint::black_box(resp);
        }
    }
    times.sort_by(f64::total_cmp);
    let p = |q: f64| times[((times.len() as f64 - 1.0) * q).round() as usize];
    (p(0.5), p(0.95), *times.last().unwrap())
}

#[tokio::test]
async fn latency_with_thousands_of_lines() {
    let f = fixture().await;
    add_synthetic(&f.db, 400, 5000).await;
    // Warm the page cache once.
    let _ = measure(&f.db, 1).await;
    let (p50, p95, max) = measure(&f.db, 5).await;
    println!(
        "search latency, 5000 synthetic lines: p50 {p50:.1} ms, p95 {p95:.1} ms, max {max:.1} ms"
    );
    // The P7 budget is 300 ms p95 *including* query embedding (M4); keyword search alone
    // has to leave most of it. Debug builds are slower than release, hence the slack.
    assert!(p95 < 150.0, "p95 {p95:.1} ms");
}

/// Measure a real library: `DAILIES_SEARCH_BENCH_LIBRARY=<library root>` (its
/// `library.sqlite` is copied, never written) plus `DAILIES_SEARCH_BENCH_LINES` synthetic
/// lines (default 5000). `cargo test -p dailies-search --release --test search -- --ignored --nocapture`
#[tokio::test]
#[ignore = "needs DAILIES_SEARCH_BENCH_LIBRARY"]
async fn bench_library() {
    let Ok(root) = std::env::var("DAILIES_SEARCH_BENCH_LIBRARY") else {
        eprintln!("DAILIES_SEARCH_BENCH_LIBRARY not set");
        return;
    };
    let src = Library::new(&root);
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::new(dir.path().join("lib"));
    lib.create_tree().unwrap();
    // A consistent copy without touching the source: VACUUM INTO from a read-only handle.
    {
        use sqlx::ConnectOptions;
        let mut conn = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(src.db_path())
            .read_only(true)
            .connect()
            .await
            .unwrap();
        sqlx::query("VACUUM INTO ?1")
            .bind(lib.db_path().to_string_lossy().into_owned())
            .execute(&mut conn)
            .await
            .unwrap();
    }
    let db = Db::open(&lib).await.unwrap();
    let real: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM clips), (SELECT count(*) FROM transcript_lines)",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    for qtext in ["microphone", "the other microphone", "camera", "test mic"] {
        let mut r = SearchRequest::new(qtext);
        r.today = Some(today());
        let resp = search(&db, &r).await.unwrap();
        for m in resp.moments.iter().take(3) {
            let text: String = m.snippet.iter().map(|p| p.text.as_str()).collect();
            println!(
                "{qtext:>24} → {} {} {text}",
                m.clip.original_name, m.timecode
            );
        }
    }
    let n: usize = std::env::var("DAILIES_SEARCH_BENCH_LINES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(5000);
    add_synthetic(&db, 400, n).await;
    let _ = measure(&db, 1).await;
    let (p50, p95, max) = measure(&db, 10).await;
    println!(
        "library {root}: {} clips, {} real lines + {n} synthetic; {} queries × 10: p50 {p50:.1} ms, p95 {p95:.1} ms, max {max:.1} ms",
        real.0,
        real.1,
        LATENCY_QUERIES.len()
    );
}

#[tokio::test]
async fn odd_input_never_errors() {
    let f = fixture().await;
    for query in [
        "\"",
        "\"\"",
        "-",
        "*",
        "- * \" :",
        "text:microphone",
        "NOT AND OR",
        "micro* NOT",
        "(microphone",
        "microphone)",
        "\"unbalanced phrase",
        "with:",
        "date:",
        "date:nonsense",
        "dur:>abc",
        "-\"\"",
        "'; DROP TABLE clips; --",
        "%_\\",
        "搬家 microphone",
        "🎤 microphone",
        "a an the",
        "the last weekend",
    ] {
        let r = q(&f, query).await;
        assert!(r.total <= 10, "{query}: {}", r.total);
    }
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM clips")
        .fetch_one(f.db.pool())
        .await
        .unwrap();
    assert_eq!(n, 4);
}

#[tokio::test]
async fn people_seen_by_face_filter_moments_too() {
    // P6: someone only seen (a face track, no voice) is found by `with:` / `@` and a bare
    // name, at the time their face is on screen.
    let f = fixture().await;
    let clip: i64 =
        sqlx::query_scalar("SELECT id FROM clips WHERE original_name = 'DJI_0017_D.MP4'")
            .fetch_one(f.db.pool())
            .await
            .unwrap();
    let nora: i64 =
        sqlx::query_scalar("INSERT INTO people (name, created_at) VALUES ('Nora', 0) RETURNING id")
            .fetch_one(f.db.pool())
            .await
            .unwrap();
    sqlx::query(
        "INSERT INTO face_tracks (clip_id, t0, t1, person_id, person_source, pipeline_version)
         VALUES (?1, 19.5, 23.0, ?2, 'face', 'v')",
    )
    .bind(clip)
    .bind(nora)
    .execute(f.db.pool())
    .await
    .unwrap();
    let r = q(&f, "move with:nora").await;
    assert_eq!(names(&r), ["DJI_0017_D.MP4"], "{:?}", r.query);
    assert!(r.moments[0].t0 >= 19.5);
    let r = q(&f, "move @Nora").await;
    assert_eq!(names(&r), ["DJI_0017_D.MP4"]);
    // Her face isn't on screen during the microphone lines.
    let r = q(&f, "microphone with:Nora").await;
    assert!(r.moments.is_empty(), "{:?}", names(&r));
    let r = q(&f, "Nora").await;
    assert_eq!(r.mode, "filters");
    assert_eq!((r.moments[0].t0, r.moments[0].t1), (19.5, 23.0));
    assert!(r.moments[0].people.contains(&"Nora".to_owned()));
}
