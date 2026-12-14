//! P1-T3 acceptance: migrations apply from empty and are idempotent; a clip, its files,
//! a segment and a vector round-trip; FTS5 tables are populated by triggers.

use dailies_core::db::{Db, VecKind, f32_blob, now_ms};
use dailies_core::layout::Library;
use sqlx::Row;

async fn open_temp() -> (tempfile::TempDir, Library, Db) {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::new(dir.path().join("lib"));
    lib.create_tree().unwrap();
    let db = Db::open(&lib).await.unwrap();
    (dir, lib, db)
}

#[tokio::test]
async fn migrations_apply_and_are_idempotent() {
    let (_dir, lib, db) = open_temp().await;
    let mode: String = sqlx::query_scalar("PRAGMA journal_mode")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(mode.to_lowercase(), "wal");
    let fk: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(fk, 1);
    db.close().await;

    // Re-open: the migrator must see everything applied and change nothing.
    let db = Db::open(&lib).await.unwrap();
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(n as usize, dailies_core::db::MIGRATOR.iter().count());

    for t in [
        "cards",
        "clips",
        "clip_files",
        "backups",
        "clip_raw_metadata",
        "telemetry",
        "takes",
        "segments",
        "transcript_words",
        "transcript_lines",
        "speaker_tracks",
        "face_tracks",
        "face_detections",
        "people",
        "person_face_refs",
        "person_voice_refs",
        "voice_clusters",
        "voice_candidates",
        "voice_state",
        "events",
        "days",
        "tags",
        "clip_tags",
        "collections",
        "collection_items",
        "saved_searches",
        "audit_log",
        "jobs",
        "stage_outputs",
        "transcript_fts",
        "segment_fts",
        "people_fts",
    ] {
        let c: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM sqlite_master WHERE name = ?1 AND type IN ('table')",
        )
        .bind(t)
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(c, 1, "missing table {t}");
    }
    for col in [
        "rating",
        "pinned",
        "time_source",
        "slowmo_factor",
        "capture_fps",
        "audio_setup",
    ] {
        let c: i64 =
            sqlx::query_scalar("SELECT count(*) FROM pragma_table_info('clips') WHERE name = ?1")
                .bind(col)
                .fetch_one(db.pool())
                .await
                .unwrap();
        assert_eq!(c, 1, "clips.{col} missing");
    }
    assert!(
        lib.vectors_path().exists(),
        "vectors.sqlite is created and attached"
    );
}

#[tokio::test]
async fn clip_files_segment_vector_roundtrip() {
    let (_dir, _lib, db) = open_temp().await;
    let p = db.pool();

    let clip_id: i64 = sqlx::query_scalar(
        "INSERT INTO clips (original_name, color_profile, audio_setup, ingested_at, slowmo_factor, capture_fps)
         VALUES ('DJI_20261124154044_0001_D.MP4', 'dlog', 'builtin', ?1, 4.0, 119.88) RETURNING id",
    )
    .bind(now_ms())
    .fetch_one(p)
    .await
    .unwrap();

    for (role, path) in [
        (
            "original",
            "originals/2026/2026-11-24/DJI_20261124154044_0001_D.MP4",
        ),
        (
            "lrf",
            "originals/2026/2026-11-24/DJI_20261124154044_0001_D.LRF",
        ),
    ] {
        sqlx::query("INSERT INTO clip_files (clip_id, role, path, size, xxh3) VALUES (?1, ?2, ?3, 123, 'abc')")
            .bind(clip_id)
            .bind(role)
            .bind(path)
            .execute(p)
            .await
            .unwrap();
    }
    let roles: Vec<String> =
        sqlx::query_scalar("SELECT role FROM clip_files WHERE clip_id = ?1 ORDER BY role")
            .bind(clip_id)
            .fetch_all(p)
            .await
            .unwrap();
    assert_eq!(roles, ["lrf", "original"]);

    // CHECK constraints guard the enums.
    let bad = sqlx::query(
        "INSERT INTO clips (original_name, color_profile, ingested_at) VALUES ('x', 'dlogm', 0)",
    )
    .execute(p)
    .await;
    assert!(bad.is_err());

    let seg_id: i64 = sqlx::query_scalar(
        "INSERT INTO segments (clip_id, t0, t1, kind, caption, pipeline_version)
         VALUES (?1, 0.0, 4.5, 'scene', 'Two kids building a sandcastle on the beach', 'vlm:qwen3.6-35b-a3b:p1')
         RETURNING id",
    )
    .bind(clip_id)
    .fetch_one(p)
    .await
    .unwrap();

    // FTS5 via trigger.
    let hit: i64 =
        sqlx::query_scalar("SELECT rowid FROM segment_fts WHERE segment_fts MATCH 'sandcastle'")
            .fetch_one(p)
            .await
            .unwrap();
    assert_eq!(hit, seg_id);
    sqlx::query("INSERT INTO transcript_lines (clip_id, t0, t1, text, pipeline_version) VALUES (?1, 1, 2, 'when are we moving house', 'stt:whisper')")
        .bind(clip_id)
        .execute(p)
        .await
        .unwrap();
    let n: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM transcript_fts WHERE transcript_fts MATCH 'moving'",
    )
    .fetch_one(p)
    .await
    .unwrap();
    assert_eq!(n, 1);
    sqlx::query("INSERT INTO people (name, created_at) VALUES ('Priya', 0)")
        .execute(p)
        .await
        .unwrap();
    let n: i64 =
        sqlx::query_scalar("SELECT count(*) FROM people_fts WHERE people_fts MATCH 'priya'")
            .fetch_one(p)
            .await
            .unwrap();
    assert_eq!(n, 1);

    // Vector in the attached vectors DB.
    let table = db
        .ensure_vec_table(VecKind::SegmentText, "test-embed-4d", 4)
        .await
        .unwrap();
    assert_eq!(
        db.ensure_vec_table(VecKind::SegmentText, "test-embed-4d", 4)
            .await
            .unwrap(),
        table
    );
    assert!(
        db.ensure_vec_table(VecKind::SegmentText, "test-embed-4d", 8)
            .await
            .is_err()
    );
    sqlx::query(&format!(
        "INSERT INTO vec.{table} (rowid, embedding) VALUES (?1, ?2)"
    ))
    .bind(seg_id)
    .bind(f32_blob(&[1.0, 0.0, 0.0, 0.0]))
    .execute(p)
    .await
    .unwrap();
    sqlx::query(&format!(
        "INSERT INTO vec.{table} (rowid, embedding) VALUES (?1, ?2)"
    ))
    .bind(seg_id + 1000)
    .bind(f32_blob(&[0.0, 1.0, 0.0, 0.0]))
    .execute(p)
    .await
    .unwrap();
    let row = sqlx::query(&format!(
        "SELECT v.rowid AS id, v.distance AS d, s.caption AS caption
         FROM vec.{table} v JOIN segments s ON s.id = v.rowid
         WHERE v.embedding MATCH ?1 AND k = 1"
    ))
    .bind(f32_blob(&[0.9, 0.1, 0.0, 0.0]))
    .fetch_one(p)
    .await
    .unwrap();
    assert_eq!(row.get::<i64, _>("id"), seg_id);
    assert!(row.get::<f64, _>("d") < 0.05);
    assert!(row.get::<String, _>("caption").contains("sandcastle"));
    // A KNN restricted to pre-filtered rows (P7 pushes date filters in this way): the
    // nearest row overall is excluded, so the other one comes back.
    let ids: Vec<i64> = sqlx::query_scalar(&format!(
        "SELECT rowid FROM vec.{table}
         WHERE embedding MATCH ?1 AND k = 1 AND rowid IN (SELECT ?2)"
    ))
    .bind(f32_blob(&[0.9, 0.1, 0.0, 0.0]))
    .bind(seg_id + 1000)
    .fetch_all(p)
    .await
    .unwrap();
    assert_eq!(ids, vec![seg_id + 1000]);

    let version: String = sqlx::query_scalar("SELECT vec_version()")
        .fetch_one(p)
        .await
        .unwrap();
    assert!(version.starts_with('v'));
}

/// Every write transaction is `BEGIN IMMEDIATE`: a deferred one that reads before it writes
/// fails its lock upgrade with SQLITE_BUSY at once (no busy-timeout wait) whenever another
/// connection is writing, e.g. a stage job during an import. Guards against `pool().begin()`
/// creeping back in anywhere in the workspace (`pool().begin()` with `.await`).
#[test]
fn no_deferred_transactions_in_workspace() {
    fn walk(dir: &std::path::Path, out: &mut Vec<String>) {
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let p = e.path();
            let name = e.file_name();
            if p.is_dir() {
                if name != "target" && name != "node_modules" {
                    walk(&p, out);
                }
            } else if p.extension().is_some_and(|x| x == "rs") {
                let text = std::fs::read_to_string(&p).unwrap();
                for (i, line) in text.lines().enumerate() {
                    if line.contains(concat!(".begin", "().await"))
                        || line.contains(concat!("\"BEGIN ", "DEFERRED"))
                    {
                        out.push(format!("{}:{}", p.display(), i + 1));
                    }
                }
            }
        }
    }
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut hits = Vec::new();
    walk(&root, &mut hits);
    let tauri = root.join("../app/src-tauri/src");
    if tauri.is_dir() {
        walk(&tauri, &mut hits);
    }
    assert!(
        hits.is_empty(),
        "use begin_with(\"BEGIN IMMEDIATE\") for write transactions: {hits:?}"
    );
}

/// Migration 0014 (D96): clips whose original video is full range lose their proxy and the
/// stages derived from it so they are redone; DJI-style clips (limited range, even with a
/// full-range MJPEG cover) keep everything and their proxy is recorded as `tv`. The DML
/// part of the migration is replayed on a library populated as it was before 0014.
#[tokio::test]
async fn migration_0014_redoes_full_range_proxies_only() {
    let (_dir, _lib, db) = open_temp().await;
    let p = db.pool();
    let probe = |range: &str, pix: &str| {
        serde_json::json!({"ffprobe": {"streams": [
            {"codec_type": "video", "codec_name": "h264", "pix_fmt": pix, "color_range": range,
             "disposition": {"attached_pic": 0}},
            {"codec_type": "audio"},
            {"codec_type": "video", "codec_name": "mjpeg", "pix_fmt": "yuvj420p", "color_range": "pc",
             "disposition": {"attached_pic": 1}}]}})
    };
    let mut ids = Vec::new();
    for (name, meta) in [
        ("DJI_0001.MP4", probe("tv", "yuv420p10le")),
        ("MVI_8262.MP4", probe("pc", "yuvj420p")),
        ("IMG_0001.MOV", probe("pc", "yuv420p")),
    ] {
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO clips (original_name, color_profile, ingested_at) VALUES (?1, 'rec709', 0) RETURNING id",
        )
        .bind(name)
        .fetch_one(p)
        .await
        .unwrap();
        sqlx::query("INSERT INTO clip_raw_metadata (clip_id, json) VALUES (?1, ?2)")
            .bind(id)
            .bind(meta.to_string())
            .execute(p)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO proxies (clip_id, codec, width, height, fps, has_audio, tonemapped, encoder, pipeline_version)
             VALUES (?1, 'hevc', 1920, 1080, 29.97, 1, 0, 'amf', 'v')",
        )
        .bind(id)
        .execute(p)
        .await
        .unwrap();
        for stage in [
            "proxy",
            "thumbs",
            "keyframes",
            "faces",
            "people",
            "caption",
            "transcribe",
        ] {
            sqlx::query("INSERT INTO stage_outputs (clip_id, stage, pipeline_version, produced_at) VALUES (?1, ?2, 'v', 0)")
                .bind(id)
                .bind(stage)
                .execute(p)
                .await
                .unwrap();
            sqlx::query("INSERT INTO jobs (clip_id, kind, state, created_at, pipeline_version) VALUES (?1, ?2, 'done', 0, 'v')")
                .bind(id)
                .bind(stage)
                .execute(p)
                .await
                .unwrap();
        }
        ids.push(id);
    }
    // Replay 0014 without its ALTER TABLE (the column already exists here).
    let sql = include_str!("../migrations/0014_proxy_range.sql");
    let dml: String = sql
        .lines()
        .filter(|l| !l.starts_with("ALTER TABLE"))
        .collect::<Vec<_>>()
        .join("\n");
    sqlx::raw_sql(&dml).execute(p).await.unwrap();

    let stages = |id: i64| async move {
        sqlx::query_scalar::<_, String>(
            "SELECT stage FROM stage_outputs WHERE clip_id = ?1 ORDER BY stage",
        )
        .bind(id)
        .fetch_all(p)
        .await
        .unwrap()
    };
    let range = |id: i64| async move {
        sqlx::query_scalar::<_, Option<String>>(
            "SELECT source_range FROM proxies WHERE clip_id = ?1",
        )
        .bind(id)
        .fetch_one(p)
        .await
        .unwrap()
    };
    // DJI: untouched, recorded as limited range (the full-range cover art is ignored).
    assert_eq!(stages(ids[0]).await.len(), 7);
    assert_eq!(range(ids[0]).await.as_deref(), Some("tv"));
    // Canon (yuvj) and iPhone (pc tag): only speech/caption outputs remain; proxy re-encodes.
    for &id in &ids[1..] {
        assert_eq!(stages(id).await, vec!["caption", "transcribe"]);
        assert_eq!(range(id).await, None);
        let jobs: Vec<String> =
            sqlx::query_scalar("SELECT kind FROM jobs WHERE clip_id = ?1 ORDER BY kind")
                .bind(id)
                .fetch_all(p)
                .await
                .unwrap();
        assert_eq!(jobs, vec!["caption", "transcribe"]);
    }
}
