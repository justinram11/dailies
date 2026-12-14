//! Regression for "database is locked" (SQLITE_BUSY, code 5) during an import: stage jobs
//! wrote while ingest was writing, and a deferred transaction that read before it wrote
//! (the segment stage's `delete_segments`) failed its read→write lock upgrade at once,
//! without waiting out the busy timeout. Every write transaction is now `BEGIN IMMEDIATE`.
//!
//! An ingest of the fake card runs while several tasks hammer the library with the same
//! write shapes as the stages (segments replaced and their vectors dropped, stage outputs
//! invalidated, card times shifted); no write may fail. Without ExifTool/ffprobe the ingest
//! part is skipped and the stage writers still contend with each other.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use dailies_core::db::VecKind;
use dailies_core::sidecar::{self, Sidecar, exiftool::ExifTool};
use dailies_core::{Config, Db, Library};
use dailies_ingest::copy::Faults;
use dailies_ingest::source::DjiPocket4Pro;
use dailies_ingest::timing::Zone;
use dailies_ingest::{IngestSettings, Ingestor, Tools, VolumeInfo};
use dailies_media::scene::{Planned, delete_segments, replace_segments};

fn fake_card() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../dailies-ingest/tests/fixtures/fake-card")
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap().flatten() {
        let p = e.path();
        let dst = to.join(e.file_name());
        if p.is_dir() {
            copy_tree(&p, &dst);
        } else {
            std::fs::copy(&p, &dst).unwrap();
        }
    }
}

const WRITERS: i64 = 6;
const MIN_ROUNDS: usize = 40;

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn ingest_and_stage_writes_never_hit_busy() {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::new(dir.path().join("lib"));
    lib.create_tree().unwrap();
    let db = Db::open(&lib).await.unwrap();
    // Segment vectors exist, so dropping segments also writes the attached vectors DB.
    db.ensure_vec_table(VecKind::SegmentText, "test-model", 4)
        .await
        .unwrap();

    // One card and a clip per writer, for the stage-shaped writes.
    let card: i64 = sqlx::query_scalar(
        "INSERT INTO cards (volume_label, first_seen) VALUES ('seed', 0) RETURNING id",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    let mut clips = Vec::new();
    for i in 0..WRITERS {
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO clips (card_id, original_name, start_utc, ingested_at)
             VALUES (?1, ?2, 0, 0) RETURNING id",
        )
        .bind(card)
        .bind(format!("SEED_{i}.MP4"))
        .fetch_one(db.pool())
        .await
        .unwrap();
        clips.push(id);
    }

    let ingest_done = Arc::new(AtomicBool::new(false));
    let cfg = Config::default();
    let ingest = match (
        sidecar::locate(Sidecar::ExifTool, &cfg),
        sidecar::locate(Sidecar::Ffprobe, &cfg),
    ) {
        (Ok(et), Ok(fp)) => {
            let card_dir = dir.path().join("card");
            copy_tree(&fake_card(), &card_dir);
            let (events, _rx) = tokio::sync::broadcast::channel(4096);
            let ing = Ingestor {
                db: db.clone(),
                library: lib.clone(),
                tools: Tools {
                    exiftool: Arc::new(ExifTool::new(et)),
                    ffprobe: fp,
                    ffmpeg: sidecar::locate(Sidecar::Ffmpeg, &cfg).ok(),
                },
                settings: IngestSettings {
                    zone: Zone::parse("America/Los_Angeles").unwrap(),
                    reserve_bytes: 0,
                    ..Default::default()
                },
                faults: Arc::new(Faults::default()),
                events,
            };
            let vol = VolumeInfo {
                root: card_dir,
                label: Some("Pocket4P".into()),
                serial: Some("31E1D9D7".into()),
                filesystem: Some("exFAT".into()),
            };
            let done = ingest_done.clone();
            Some(tokio::spawn(async move {
                let r = ing.ingest(&vol, &DjiPocket4Pro, &|_| {}).await;
                done.store(true, Ordering::SeqCst);
                r.map_err(|e| e.to_string())
            }))
        }
        _ => {
            eprintln!("exiftool/ffprobe not found; stage writers only");
            ingest_done.store(true, Ordering::SeqCst);
            None
        }
    };

    let mut writers = Vec::new();
    for (w, &clip) in clips.iter().enumerate() {
        let db = db.clone();
        let done = ingest_done.clone();
        writers.push(tokio::spawn(async move {
            let planned: Vec<Planned> = (0..5)
                .map(|k| Planned {
                    f0: k * 30,
                    f1: (k + 1) * 30,
                    kind: "shot",
                    boundary: if k == 0 { "start" } else { "cut" },
                })
                .collect();
            let mut errors = Vec::new();
            let mut rounds = 0usize;
            while rounds < MIN_ROUNDS || !done.load(Ordering::SeqCst) {
                rounds += 1;
                // The segment stage: old segments and their vectors go, new ones come.
                if let Err(e) = replace_segments(&db, clip, &planned, 30.0, "test").await {
                    errors.push(format!("replace_segments: {e:#}"));
                }
                // A vector per segment, then dropped with the segments (re-segmenting).
                if let Err(e) = async {
                    let ids: Vec<i64> =
                        sqlx::query_scalar("SELECT id FROM segments WHERE clip_id = ?1")
                            .bind(clip)
                            .fetch_all(db.pool())
                            .await?;
                    let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
                    for id in ids {
                        sqlx::query(
                            "INSERT OR REPLACE INTO vec.segment_text_vec__test_model (rowid, embedding)
                             VALUES (?1, ?2)",
                        )
                        .bind(id)
                        .bind(dailies_core::db::f32_blob(&[0.1, 0.2, 0.3, 0.4]))
                        .execute(&mut *tx)
                        .await?;
                    }
                    tx.commit().await?;
                    anyhow::Ok(())
                }
                .await
                {
                    errors.push(format!("vectors: {e:#}"));
                }
                if rounds.is_multiple_of(3)
                    && let Err(e) = delete_segments(&db, clip).await
                {
                    errors.push(format!("delete_segments: {e:#}"));
                }
                if let Err(e) =
                    dailies_jobs::queue::invalidate_stages(&db, clip, &["thumbs", "segment"]).await
                {
                    errors.push(format!("invalidate_stages: {e:#}"));
                }
                // Read-then-write in one transaction (card correction).
                if w == 0
                    && let Err(e) = dailies_ingest::ingest::shift_card_times(&db, card, 1).await
                {
                    errors.push(format!("shift_card_times: {e:#}"));
                }
                tokio::task::yield_now().await;
            }
            (rounds, errors)
        }));
    }

    let mut all = Vec::new();
    let mut total = 0;
    for w in writers {
        let (rounds, errors) = w.await.unwrap();
        total += rounds;
        all.extend(errors);
    }
    if let Some(h) = ingest {
        match h.await.unwrap() {
            Ok(s) => eprintln!("ingest alongside {total} stage rounds: {s:?}"),
            Err(e) => all.push(format!("ingest: {e}")),
        }
        let clips: i64 =
            sqlx::query_scalar("SELECT count(*) FROM clips WHERE original_name NOT LIKE 'SEED_%'")
                .fetch_one(db.pool())
                .await
                .unwrap();
        assert!(clips > 0, "the ingest catalogued nothing");
    }
    assert!(
        all.is_empty(),
        "{} writes failed, e.g. {:?}",
        all.len(),
        &all[..all.len().min(5)]
    );
}
