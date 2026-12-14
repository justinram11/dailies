//! P9-T7 restore round-trip: back a library up to a local rclone remote, restore it into a
//! fresh library root + config dir, and compare. Staged by milestone: at M1 it checks
//! clips, metadata, files and their hashes, originals (bytes + mtime), the DB tables in
//! `common::compare::TABLES`, a clip uploaded after the last snapshot and a file deleted
//! from the remote. M2 adds proxies and kept audio (restored byte for byte from the
//! backup; a proxy missing from it is re-encoded) and thumbnails (never uploaded,
//! regenerated from the restored proxies, D12). M3 makes the kept audio real (the `audio`
//! stage on every clip), adds the audio/transcript/speaker tables to `TABLES`, a planted
//! transcript with a speaker (the fake card has only tones) and an FTS query that must
//! answer the same after the restore; the real card adds Whisper's own transcripts.
//! Later milestones extend `TABLES` and add checks here. M7 (P9-T4/T5): one clip is evicted
//! and another pinned before the snapshot; the restore brings the evicted original back
//! (verified in the backup) and the storage log with it. `evicted_clips_survive_a_restore`
//! restores without downloading originals and downloads one clip back (P9-T5).
//!
//! The real card (`DAILIES_FIXTURES`) runs the same round trip in
//! `real_fixture_card_round_trip` and prints counts, bytes and timings (`--nocapture`).

mod common;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

use common::compare::{
    caption_hits, compare_dbs, compare_vectors, fts_hits, table_counts, vectors,
};
use common::*;
use dailies_backup::library::{self, LibraryBackupOptions};
use dailies_backup::restore::{self, RestoreError, RestoreOptions, RestoreReport};
use dailies_backup::{Remote, upload, verify};
use dailies_core::Db;
use dailies_ingest::copy::xxh3_file;

const LATE_CLIP: &str = "DCIM/DJI_002/DJI_20261125090100_0005_D.MP4";
/// The clip whose proxy is deleted from the remote before the restore.
const PROXY_LOST_CLIP: &str = "DJI_20261125090000_0004_D.MP4";
const DELETED: &str = "DJI_20261125075231_0002_D.LRF";
/// M7: the clip evicted before the snapshot, and the clip pinned ("keep original here").
const EVICTED_CLIP: &str = "DJI_20261125083101_0012_D.MP4";
const PINNED_CLIP: &str = "DJI_20261125090000_0004_D.MP4";

/// Evict `name` through the storage manager (fresh re-check against `remote`). Stage
/// requirements are tested in `storage.rs`; here every stage has run anyway.
async fn evict(site: &Site, remote: &dyn Remote, name: &str) -> i64 {
    let id: i64 = sqlx::query_scalar("SELECT id FROM clips WHERE original_name = ?1")
        .bind(name)
        .fetch_one(site.db.pool())
        .await
        .unwrap();
    let policy = dailies_backup::storage::Policy::new(
        &dailies_core::config::EvictionConfig::default(),
        Default::default(),
    );
    let out = dailies_backup::storage::evict_clip(&ctx(site, remote), &policy, id, None)
        .await
        .unwrap();
    assert!(
        matches!(out, dailies_backup::storage::ClipOutcome::Evicted { .. }),
        "{out:?}"
    );
    id
}

struct Restored {
    config_dir: PathBuf,
    db: Db,
    library: dailies_core::Library,
    report: RestoreReport,
}

async fn restore_into(
    dir: &Path,
    store_parent: &Path,
    tools: Option<dailies_ingest::Tools>,
) -> Restored {
    let (config_dir, library) = Site::bare(dir);
    let (rc, remote) = same_folder_remote(&config_dir, store_parent, "dailies-test").await;
    let report = restore::restore(
        &config_dir,
        &library,
        &remote,
        tools,
        &RestoreOptions::default(),
    )
    .await
    .unwrap();
    rc.shutdown().await;
    let db = Db::open(&library).await.unwrap();
    Restored {
        config_dir,
        db,
        library,
        report,
    }
}

/// Every card file the source has (minus `except`) is in the restored library with the
/// same bytes (xxh3) and mtime, and marked present with a verified backup.
async fn check_originals(
    src: &Site,
    dst: &Restored,
    remote_id: &str,
    except: &[String],
) -> (usize, u64) {
    let rows: Vec<(String, i64, String, Option<i64>)> = sqlx::query_as(
        "SELECT path, size, xxh3, mtime FROM clip_files WHERE role IN ('original','lrf','aac','thm','scr','other')",
    )
    .fetch_all(src.db.pool())
    .await
    .unwrap();
    let (mut n, mut bytes) = (0, 0u64);
    for (path, size, xxh3, mtime) in rows {
        let (state, verified): (String, i64) = sqlx::query_as(
            "SELECT f.local_state, (SELECT count(*) FROM backups b WHERE b.file_id = f.id AND b.remote = ?2 AND b.verified_at IS NOT NULL)
             FROM clip_files f WHERE f.path = ?1",
        )
        .bind(&path)
        .bind(remote_id)
        .fetch_one(dst.db.pool())
        .await
        .unwrap_or_else(|_| panic!("{path} not in the restored catalogue"));
        let local = dst.library.join_relative(&path).unwrap();
        if except.contains(&path) {
            assert_eq!(state, "missing", "{path}");
            assert_eq!(verified, 0, "{path}");
            assert!(!local.exists(), "{path}");
            continue;
        }
        assert_eq!(state, "present", "{path}");
        assert_eq!(verified, 1, "{path} has a verified backup row");
        let (h, len) = xxh3_file(&local).unwrap();
        assert_eq!((h.as_str(), len as i64), (xxh3.as_str(), size), "{path}");
        let mt = std::fs::metadata(&local).unwrap().modified().unwrap();
        let mt = mt
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        assert!(
            (mt - mtime.unwrap()).abs() <= 1000,
            "{path}: mtime {mt} vs {mtime:?}"
        );
        n += 1;
        bytes += size as u64;
    }
    (n, bytes)
}

/// M3: plant a transcript with a speaker for one clip (the fake card has only tones, so
/// the real stages produce empty transcripts), written the way the transcribe and diarize
/// stages write them; lines reach the FTS index through its triggers.
async fn plant_transcript(site: &Site, clip_name: &str) {
    let id: i64 = sqlx::query_scalar("SELECT id FROM clips WHERE original_name = ?1")
        .bind(clip_name)
        .fetch_one(site.db.pool())
        .await
        .unwrap();
    let emb: Vec<u8> = [0.6f32, 0.8, 0.0]
        .iter()
        .flat_map(|x| x.to_le_bytes())
        .collect();
    let track: i64 = sqlx::query_scalar(
        "INSERT INTO speaker_tracks (clip_id, local_label, embedding, conf, channel, speech_s, embedding_model, pipeline_version)
         VALUES (?1, 'Speaker 1', ?2, 0.8, NULL, 1.5, 'planted-emb', 'planted') RETURNING id",
    )
    .bind(id)
    .bind(emb)
    .fetch_one(site.db.pool())
    .await
    .unwrap();
    sqlx::query("INSERT INTO speaker_turns (clip_id, speaker_track_id, t0, t1, conf) VALUES (?1, ?2, 0.1, 1.6, 0.8)")
        .bind(id)
        .bind(track)
        .execute(site.db.pool())
        .await
        .unwrap();
    for (t0, t1, text, words) in [
        (
            0.1,
            0.8,
            "when are we moving house",
            &["when", "are", "we", "moving", "house"][..],
        ),
        (0.9, 1.6, "next spring", &["next", "spring"][..]),
    ] {
        sqlx::query(
            "INSERT INTO transcript_lines (clip_id, t0, t1, text, speaker_track_id, conf, low_conf, lang, pipeline_version)
             VALUES (?1, ?2, ?3, ?4, ?5, 0.9, 0, 'en', 'planted')",
        )
        .bind(id)
        .bind(t0)
        .bind(t1)
        .bind(text)
        .bind(track)
        .execute(site.db.pool())
        .await
        .unwrap();
        for (k, w) in words.iter().enumerate() {
            let wt = t0 + k as f64 * 0.1;
            sqlx::query(
                "INSERT INTO transcript_words (clip_id, t0, t1, word, speaker_track_id, conf, pipeline_version)
                 VALUES (?1, ?2, ?3, ?4, ?5, 0.9, 'planted')",
            )
            .bind(id)
            .bind(wt)
            .bind(wt + 0.1)
            .bind(w)
            .bind(track)
            .execute(site.db.pool())
            .await
            .unwrap();
        }
    }
    sqlx::query(
        "INSERT OR REPLACE INTO transcripts (clip_id, language, speech_s, lines, words, dropped, model, transcribe_s, pipeline_version)
         VALUES (?1, 'en', 1.5, 2, 7, 0, 'planted', 0.1, 'planted')",
    )
    .bind(id)
    .execute(site.db.pool())
    .await
    .unwrap();
}

/// M5: one voice heard in two clips (planted tracks, the fake card has only tones), clustered
/// by the `voices` service, the cluster named "Priya" (a person, voice refs, candidates and
/// an audit row). Returns who each track is.
async fn plant_voices(site: &Site, clips: &[&str]) -> Vec<(String, Option<String>)> {
    use dailies_ai::voices::{Actor, PersonTarget, Voices, encode};
    let voices = Voices::new(&Default::default());
    let mut ids = Vec::new();
    for (k, name) in clips.iter().enumerate() {
        let id: i64 = sqlx::query_scalar("SELECT id FROM clips WHERE original_name = ?1")
            .bind(name)
            .fetch_one(site.db.pool())
            .await
            .unwrap();
        let e = [0.8f32, 0.6 - 0.05 * k as f32, 0.05 * k as f32];
        let n = (e.iter().map(|x| x * x).sum::<f32>()).sqrt();
        let e: Vec<f32> = e.iter().map(|x| x / n).collect();
        let t: i64 = sqlx::query_scalar(
            "INSERT INTO speaker_tracks (clip_id, local_label, embedding, conf, speech_s, embedding_model, level_db, pipeline_version)
             VALUES (?1, 'Speaker 9', ?2, 0.8, 4.0, 'planted-emb', -20.0, 'planted') RETURNING id",
        )
        .bind(id)
        .bind(encode(&e))
        .fetch_one(site.db.pool())
        .await
        .unwrap();
        sqlx::query("INSERT INTO speaker_turns (clip_id, speaker_track_id, t0, t1, conf) VALUES (?1, ?2, 2.0, 6.0, 0.8)")
            .bind(id)
            .bind(t)
            .execute(site.db.pool())
            .await
            .unwrap();
        ids.push(id);
    }
    for id in &ids {
        voices.process_clip(&site.db, *id).await.unwrap();
    }
    let cluster: i64 = sqlx::query_scalar(
        "SELECT voice_cluster_id FROM speaker_tracks WHERE local_label = 'Speaker 9' LIMIT 1",
    )
    .fetch_one(site.db.pool())
    .await
    .unwrap();
    voices
        .name_cluster(
            &site.db,
            cluster,
            PersonTarget::New {
                name: "Priya".into(),
            },
            Actor::Ui,
        )
        .await
        .unwrap();
    let who: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT c.original_name || '/' || s.local_label, p.name FROM speaker_tracks s
         JOIN clips c ON c.id = s.clip_id LEFT JOIN people p ON p.id = s.person_id ORDER BY 1",
    )
    .fetch_all(site.db.pool())
    .await
    .unwrap();
    assert!(
        who.iter()
            .filter(|w| w.1.as_deref() == Some("Priya"))
            .count()
            == 2,
        "{who:?}"
    );
    assert!(site.scalar("SELECT count(*) FROM voice_candidates").await >= 2);
    assert!(site.scalar("SELECT count(*) FROM audit_log").await >= 1);
    who
}

/// M6 (P8-T3): tags from the app and from an agent, a rating, a collection with a whole
/// clip and a range, a saved search; returns a readable summary to compare after restore.
async fn plant_curation(site: &Site, clips: &[&str]) -> Vec<String> {
    use dailies_core::audit::Actor;
    use dailies_core::curation::{self, ItemRange};
    let mut ids = Vec::new();
    for name in clips {
        ids.push(
            sqlx::query_scalar::<_, i64>("SELECT id FROM clips WHERE original_name = ?1")
                .bind(name)
                .fetch_one(site.db.pool())
                .await
                .unwrap(),
        );
    }
    curation::tag_clips(&site.db, &ids, &["beach".into()], Actor::Ui)
        .await
        .unwrap();
    curation::tag_clips(&site.db, &ids[..1], &["Kids".into()], Actor::Mcp)
        .await
        .unwrap();
    curation::set_rating(&site.db, &ids[..1], Some(5), Actor::Mcp)
        .await
        .unwrap();
    let (cid, _) = curation::create_collection(&site.db, "Beach selects", Actor::Mcp)
        .await
        .unwrap();
    curation::add_to_collection(
        &site.db,
        cid,
        &[
            ItemRange {
                clip_id: ids[0],
                t0: Some(1.25),
                t1: Some(3.0),
            },
            ItemRange {
                clip_id: ids[1],
                t0: None,
                t1: None,
            },
        ],
        Actor::Mcp,
    )
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO saved_searches (name, query, created_at) VALUES ('Beach', 'tag:beach', 1)",
    )
    .execute(site.db.pool())
    .await
    .unwrap();
    // M8 (P11-T1): an agent's sequence: a range, a whole clip, reordered, with a note.
    use dailies_core::sequences::{self, NewItem};
    let (sid, _) = sequences::create_sequence(&site.db, "Beach recap", None, Actor::Mcp)
        .await
        .unwrap();
    let (items, _) = sequences::add_items(
        &site.db,
        sid,
        &[
            NewItem {
                clip_id: ids[0],
                t0: Some(0.25),
                t1: Some(0.75),
                note: Some("opening".into()),
            },
            NewItem {
                clip_id: ids[1],
                ..Default::default()
            },
        ],
        None,
        Actor::Mcp,
    )
    .await
    .unwrap();
    sequences::reorder(&site.db, sid, &[items[1], items[0]], Actor::Mcp)
        .await
        .unwrap();
    let c = curation_of(site).await;
    assert_eq!(c.len(), 8, "{c:?}");
    c
}

async fn curation_of(site: &Site) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT 'tag ' || c.original_name || ' ' || t.name || ' ' || ct.source FROM clip_tags ct
           JOIN clips c ON c.id = ct.clip_id JOIN tags t ON t.id = ct.tag_id
         UNION ALL SELECT 'rating ' || original_name || ' ' || rating FROM clips WHERE rating IS NOT NULL
         UNION ALL SELECT 'item ' || k.name || ' ' || i.position || ' ' || c.original_name || ' ' || coalesce(i.t0, '-')
           FROM collection_items i JOIN collections k ON k.id = i.collection_id JOIN clips c ON c.id = i.clip_id
         UNION ALL SELECT 'seq ' || q.title || ' ' || i.position || ' ' || c.original_name || ' ' || i.t0 || '-' || i.t1 || ' ' || coalesce(i.note, '')
           FROM sequence_items i JOIN sequences q ON q.id = i.sequence_id JOIN clips c ON c.id = i.clip_id
         ORDER BY 1",
    )
    .fetch_all(site.db.pool())
    .await
    .unwrap()
}

/// P6: two faces in each of those clips: "Nora" (her lips move while Priya's planted voice
/// speaks, 2–6 s: lip evidence) and a stranger; clustered by the `Faces` service, Nora's
/// group named once, and the stranger's face said not to be Priya's voice (a rejected
/// link question). Returns who each face is.
async fn plant_faces(site: &Site, clips: &[&str]) -> Vec<(String, Option<String>)> {
    use dailies_ai::faces::{Faces, People};
    use dailies_ai::voices::{Actor, PersonTarget, Voices, encode};
    let faces = Faces::new(&Default::default());
    let people = People::new(faces.clone(), Voices::new(&Default::default()));
    let unit = |axis: usize, k: usize| {
        let mut v = vec![0.0f32; 8];
        v[axis] = 1.0;
        v[(axis + 1 + k) % 8] = 0.3;
        let n = (v.iter().map(|x| x * x).sum::<f32>()).sqrt();
        v.into_iter().map(|x| x / n).collect::<Vec<f32>>()
    };
    let mut ids = Vec::new();
    for (k, name) in clips.iter().enumerate() {
        let id: i64 = sqlx::query_scalar("SELECT id FROM clips WHERE original_name = ?1")
            .bind(name)
            .fetch_one(site.db.pool())
            .await
            .unwrap();
        for (axis, t0, t1, talks) in [(0usize, 0.0, 9.0, true), (5, 0.5, 3.0, false)] {
            let f: i64 = sqlx::query_scalar(
                "INSERT INTO face_tracks (clip_id, t0, t1, detections, embedded, max_w, quality, best_t, best_frame,
                    best_bbox, embedding_mean, embedding_model, motion, pipeline_version)
                 VALUES (?1, ?2, ?3, 4, 4, ?4, 0.7, ?2, 3, '[40,30,60,70]', ?5, 'planted-face', 9.0, 'planted') RETURNING id",
            )
            .bind(id)
            .bind(t0)
            .bind(t1)
            .bind(100.0 + axis as f64)
            .bind(encode(&unit(axis, k)))
            .fetch_one(site.db.pool())
            .await
            .unwrap();
            let mut t = t0 + 0.25;
            let mut n = 0;
            while t < t1 {
                let m = if talks && (2.0..6.0).contains(&t) {
                    9.0 + (n % 3) as f64
                } else {
                    1.0 + (n % 2) as f64 * 0.5
                };
                sqlx::query(
                    "INSERT INTO face_detections (track_id, t, frame, bbox, score, quality, mouth)
                     VALUES (?1, ?2, ?3, '[40,30,60,70]', 0.8, 0.7, ?4)",
                )
                .bind(f)
                .bind(t)
                .bind((t * 30.0) as i64)
                .bind(m)
                .execute(site.db.pool())
                .await
                .unwrap();
                t += 0.5;
                n += 1;
            }
        }
        ids.push(id);
    }
    for id in &ids {
        faces.process_clip(&site.db, *id).await.unwrap();
    }
    assert!(
        site.scalar("SELECT count(*) FROM face_voice_evidence WHERE kind IN ('lips', 'mic')")
            .await
            >= 2,
        "Nora's lips move with Priya's voice"
    );
    let mia_cluster: i64 =
        sqlx::query_scalar("SELECT cluster_id FROM face_tracks WHERE max_w = 100.0 LIMIT 1")
            .fetch_one(site.db.pool())
            .await
            .unwrap();
    people
        .name_face_cluster(
            &site.db,
            mia_cluster,
            PersonTarget::New {
                name: "Nora".into(),
            },
            Actor::Ui,
        )
        .await
        .unwrap();
    let stranger_cluster: i64 =
        sqlx::query_scalar("SELECT cluster_id FROM face_tracks WHERE max_w = 105.0 LIMIT 1")
            .fetch_one(site.db.pool())
            .await
            .unwrap();
    let sarah_voice: i64 = sqlx::query_scalar(
        "SELECT voice_cluster_id FROM speaker_tracks WHERE local_label = 'Speaker 9' LIMIT 1",
    )
    .fetch_one(site.db.pool())
    .await
    .unwrap();
    people
        .reject_link(&site.db, stranger_cluster, sarah_voice, Actor::Ui)
        .await
        .unwrap();
    let who: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT c.original_name || '@' || f.t0, p.name FROM face_tracks f
         JOIN clips c ON c.id = f.clip_id LEFT JOIN people p ON p.id = f.person_id ORDER BY 1",
    )
    .fetch_all(site.db.pool())
    .await
    .unwrap();
    assert_eq!(
        who.iter()
            .filter(|w| w.1.as_deref() == Some("Nora"))
            .count(),
        clips.len()
    );
    assert!(
        who.iter().filter(|w| w.1.is_none()).count() == clips.len(),
        "the stranger stays unknown"
    );
    who
}

/// Derived files (proxies, audio) of the source that the restored library got back from the
/// backup, byte for byte, marked present. Returns how many were checked.
async fn check_derived_restored(src: &Site, dst: &Restored, except: &[String]) -> usize {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT path, xxh3 FROM clip_files WHERE role IN ('proxy', 'audio') ORDER BY path",
    )
    .fetch_all(src.db.pool())
    .await
    .unwrap();
    let mut n = 0;
    for (path, xxh3) in rows {
        if except.contains(&path) {
            continue;
        }
        let state: String =
            sqlx::query_scalar("SELECT local_state FROM clip_files WHERE path = ?1")
                .bind(&path)
                .fetch_one(dst.db.pool())
                .await
                .unwrap_or_else(|_| panic!("{path} not in the restored catalogue"));
        assert_eq!(state, "present", "{path}");
        let (h, _) = xxh3_file(&dst.library.join_relative(&path).unwrap()).unwrap();
        assert_eq!(h, xxh3, "{path} restored byte for byte");
        n += 1;
    }
    n
}

/// Thumbnails after restore: none on disk and no `thumbs` outputs (D12: not uploaded,
/// regenerated); after the stages run, one sprite per clip again.
async fn thumbs_on_disk(site: &Site) -> (usize, i64) {
    let ids: Vec<i64> = sqlx::query_scalar("SELECT id FROM clips")
        .fetch_all(site.db.pool())
        .await
        .unwrap();
    let files = ids
        .iter()
        .filter(|id| site.library.thumb_path(**id).is_file())
        .count();
    let outputs = site
        .scalar("SELECT count(*) FROM stage_outputs WHERE stage = 'thumbs'")
        .await;
    (files, outputs)
}

#[tokio::test(flavor = "multi_thread")]
async fn fake_card_round_trip() {
    let (Some(_), Some(tools)) = (rclone_exe(), tools()) else {
        eprintln!("rclone/exiftool/ffprobe not found; skipping");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    // Source library: the card minus one clip, backed up with a DB snapshot.
    let src = Site::new(&dir.path().join("src")).await;
    std::fs::write(
        src.library.luts_dir().join("DLog2_to_Rec709.cube"),
        "LUT_3D_SIZE 2\n",
    )
    .unwrap();
    let card = dir.path().join("card");
    copy_tree(&fake_card(), &card);
    let late = card.join(LATE_CLIP);
    let held = dir.path().join("held.MP4");
    std::fs::rename(&late, &held).unwrap();
    src.ingest(&card, &tools).await;
    src.run_stages().await;
    let clips_at_snapshot = src.scalar("SELECT count(*) FROM clips").await;
    assert_eq!(
        src.scalar("SELECT count(*) FROM proxies").await,
        clips_at_snapshot,
        "M2: every clip has a proxy before the backup"
    );
    assert_eq!(
        src.scalar("SELECT count(*) FROM audio_tracks").await,
        clips_at_snapshot,
        "M3: every clip has its kept-audio facts before the backup"
    );
    let audio_rel: String = sqlx::query_scalar(
        "SELECT f.path FROM clip_files f JOIN clips c ON c.id = f.clip_id
         WHERE c.original_name = 'DJI_20261125075231_0002_D.MP4' AND f.role = 'audio'",
    )
    .fetch_one(src.db.pool())
    .await
    .unwrap();
    // M4: scenes with captions, an event, a day summary and vectors before the backup.
    assert!(
        src.scalar("SELECT count(*) FROM segments WHERE caption_json IS NOT NULL")
            .await
            >= clips_at_snapshot,
        "every clip has captioned scenes"
    );
    assert!(src.scalar("SELECT count(*) FROM events").await >= 1);
    assert!(
        src.scalar("SELECT count(*) FROM days WHERE summary IS NOT NULL")
            .await
            >= 1
    );
    assert!(
        vectors(&src.db).await.values().any(|t| !t.is_empty()),
        "M4: text vectors (fake embedder) exist before the backup"
    );
    plant_transcript(&src, "DJI_20261125075231_0002_D.MP4").await;
    let voices_before = plant_voices(
        &src,
        &[
            "DJI_20261125075231_0002_D.MP4",
            "DJI_20261124160000_0003_D.MP4",
        ],
    )
    .await;
    let faces_before = plant_faces(
        &src,
        &[
            "DJI_20261125075231_0002_D.MP4",
            "DJI_20261124160000_0003_D.MP4",
        ],
    )
    .await;
    let curation_before = plant_curation(
        &src,
        &[
            "DJI_20261125075231_0002_D.MP4",
            "DJI_20261124160000_0003_D.MP4",
        ],
    )
    .await;
    let fts_before = fts_hits(&src.db, "moving").await;
    assert_eq!(fts_before.len(), 1, "planted line is searchable");
    let (rc, remote, store) = folder_remote(&src.config_dir, dir.path(), "dailies-test").await;
    let c = ctx(&src, &remote);
    let r = upload::run_cycle(&c, &fast_opts()).await.unwrap();
    assert_eq!(r.failed, 0);
    // M7: one original evicted (only in the backup now), one clip pinned.
    let evicted_id = evict(&src, &remote, EVICTED_CLIP).await;
    assert_eq!(
        src.scalar(&format!(
            "SELECT count(*) FROM clip_files WHERE clip_id = {evicted_id} AND local_state = 'evicted'"
        ))
        .await,
        2,
        "original + AAC"
    );
    sqlx::query("UPDATE clips SET pinned = 1 WHERE original_name = ?1")
        .bind(PINNED_CLIP)
        .execute(src.db.pool())
        .await
        .unwrap();
    let lib = library::run_library_backup(&c, &LibraryBackupOptions::new(&src.config_dir))
        .await
        .unwrap();
    assert!(
        lib.vector_snapshot.is_some(),
        "M4: the first library backup includes a vectors snapshot"
    );

    // A clip uploaded after the last snapshot (ingest + upload, no new snapshot).
    std::fs::rename(&held, &late).unwrap();
    let s = src.ingest(&card, &tools).await;
    assert_eq!(s.clips_new, 1);
    let r = upload::run_cycle(&c, &fast_opts()).await.unwrap();
    assert!(r.uploaded >= 1 && r.failed == 0, "{r:?}");
    // Its proxy and thumbnails are made locally (no new library backup, so the remote
    // holds neither).
    src.run_stages().await;
    let late_path: String = sqlx::query_scalar(
        "SELECT f.path FROM clip_files f JOIN clips c ON c.id = f.clip_id WHERE c.original_name = 'DJI_20261125090100_0005_D.MP4' AND f.role = 'original'",
    )
    .fetch_one(src.db.pool())
    .await
    .unwrap();
    assert!(
        store.join(format!("{late_path}.json")).is_file(),
        "late clip's sidecar uploaded by the cycle"
    );

    // A file deleted from the remote.
    let deleted: String = sqlx::query_scalar("SELECT path FROM clip_files WHERE name = ?1")
        .bind(DELETED)
        .fetch_one(src.db.pool())
        .await
        .unwrap();
    std::fs::remove_file(store.join(&deleted)).unwrap();
    // M2: a proxy lost from the backup (it is re-encoded from the restored original).
    let lost_proxy: String = sqlx::query_scalar(
        "SELECT f.path FROM clip_files f JOIN clips c ON c.id = f.clip_id WHERE c.original_name = ?1 AND f.role = 'proxy'",
    )
    .bind(PROXY_LOST_CLIP)
    .fetch_one(src.db.pool())
    .await
    .unwrap();
    std::fs::remove_file(store.join("library").join(&lost_proxy)).unwrap();
    assert!(
        store.join("library").join(&audio_rel).is_file(),
        "kept audio is in the library backup"
    );
    rc.shutdown().await;

    // Restore into a fresh library + config dir.
    let t = Instant::now();
    let dst = restore_into(
        &dir.path().join("dst"),
        &dir.path().join("dailies-test-store"),
        Some(tools.clone()),
    )
    .await;
    let rep = &dst.report;
    eprintln!("restore: {:.1}s {rep:#?}", t.elapsed().as_secs_f64());
    assert_eq!(rep.snapshot, lib.snapshot.path);
    assert!(
        rep.vector_snapshot.is_some(),
        "M4: vectors restored from their snapshot"
    );
    assert!(rep.manifest_found);
    assert_eq!(rep.not_in_drive, vec![deleted.clone()]);
    assert_eq!(rep.clips_added, 1);
    assert!(
        rep.unknown_ingested.contains(&late_path),
        "{:?}",
        rep.unknown_ingested
    );
    assert!(rep.unknown_skipped.is_empty());
    assert!(
        rep.download_failures.is_empty(),
        "{:?}",
        rep.download_failures
    );
    assert_eq!(rep.originals_left_in_drive, 0);
    assert_eq!(rep.luts, 1);
    assert!(
        dst.library
            .luts_dir()
            .join("DLog2_to_Rec709.cube")
            .is_file()
    );

    // M2: proxies and audio came back byte for byte (except the lost proxy), thumbnails
    // were not restored and their outputs were dropped for regeneration.
    assert_eq!(rep.derived_missing, vec![lost_proxy.clone()]);
    assert_eq!(rep.regenerate as i64, clips_at_snapshot);
    let late_derived: Vec<String> = sqlx::query_scalar(
        "SELECT f.path FROM clip_files f JOIN clips c ON c.id = f.clip_id WHERE c.original_name = 'DJI_20261125090100_0005_D.MP4' AND f.role IN ('proxy', 'audio')",
    )
    .fetch_all(src.db.pool())
    .await
    .unwrap();
    assert_eq!(
        late_derived.len(),
        2,
        "the late clip has a proxy and kept audio"
    );
    let mut except = late_derived.clone();
    except.push(lost_proxy.clone());
    let restored = check_derived_restored(&src, &dst, &except).await;
    assert_eq!(
        restored as i64,
        2 * clips_at_snapshot - 1,
        "proxies minus the lost one, plus every clip's kept audio (M3)"
    );
    // M3: the transcript came back in the DB snapshot and is searchable again.
    assert_eq!(fts_hits(&dst.db, "moving").await, fts_before);
    let dsite = Site {
        config_dir: dst.config_dir.clone(),
        library: dst.library.clone(),
        db: dst.db.clone(),
    };
    assert_eq!(
        thumbs_on_disk(&dsite).await,
        (0, 0),
        "thumbnails are not restored"
    );
    let lost_state: String =
        sqlx::query_scalar("SELECT local_state FROM clip_files WHERE path = ?1")
            .bind(&lost_proxy)
            .fetch_one(dst.db.pool())
            .await
            .unwrap();
    assert_eq!(lost_state, "missing");

    // The reconciler regenerates: thumbnails for every clip, the lost proxy, the late
    // clip's proxy; restored proxies are not re-encoded.
    let last_job = dsite.scalar("SELECT coalesce(max(id), 0) FROM jobs").await;
    dsite.run_stages().await;
    let clips_now = dsite.scalar("SELECT count(*) FROM clips").await;
    assert_eq!(
        thumbs_on_disk(&dsite).await,
        (clips_now as usize, clips_now)
    );
    let reencoded: Vec<String> = sqlx::query_scalar(
        "SELECT c.original_name FROM jobs j JOIN clips c ON c.id = j.clip_id
         WHERE j.kind = 'proxy' AND j.id > ?1 ORDER BY c.original_name",
    )
    .bind(last_job)
    .fetch_all(dst.db.pool())
    .await
    .unwrap();
    assert!(
        reencoded.len() <= 2 && reencoded.contains(&PROXY_LOST_CLIP.to_string()),
        "only the lost and the late clip's proxies are encoded: {reencoded:?}"
    );
    assert!(dst.library.join_relative(&lost_proxy).unwrap().is_file());

    // DB contents match (natural keys; see compare.rs for what is excluded and why).
    let diffs = compare_dbs(&src.db, &dst.db).await;
    assert!(
        diffs.is_empty(),
        "{} difference(s):\n{}",
        diffs.len(),
        diffs.join("\n")
    );
    assert_eq!(table_counts(&src.db).await, table_counts(&dst.db).await);
    // M5: the same voices are the same people, and the naming can still be undone.
    let who: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT c.original_name || '/' || s.local_label, p.name FROM speaker_tracks s
         JOIN clips c ON c.id = s.clip_id LEFT JOIN people p ON p.id = s.person_id ORDER BY 1",
    )
    .fetch_all(dst.db.pool())
    .await
    .unwrap();
    assert_eq!(who, voices_before);
    let naming: i64 =
        sqlx::query_scalar("SELECT id FROM audit_log WHERE action = 'voice.name_cluster'")
            .fetch_one(dst.db.pool())
            .await
            .unwrap();
    // P6: the same faces are the same people after the restore; their crops (frames/ is
    // not backed up) are rendered again from the restored proxies; the face naming can be
    // undone on the restored library.
    let faces_after: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT c.original_name || '@' || f.t0, p.name FROM face_tracks f
         JOIN clips c ON c.id = f.clip_id LEFT JOIN people p ON p.id = f.person_id ORDER BY 1",
    )
    .fetch_all(dst.db.pool())
    .await
    .unwrap();
    assert_eq!(faces_after, faces_before);
    let face_clips: Vec<i64> = sqlx::query_scalar("SELECT DISTINCT clip_id FROM face_tracks")
        .fetch_all(dst.db.pool())
        .await
        .unwrap();
    let mut crops = 0;
    for c in face_clips {
        crops += dailies_ai::faces::stage::ensure_thumbs(
            &common::stage_config(),
            &dst.db,
            &dst.library,
            c,
        )
        .await
        .unwrap();
    }
    assert_eq!(
        crops,
        faces_before.len(),
        "every face crop re-rendered after the restore"
    );
    let face_naming: i64 =
        sqlx::query_scalar("SELECT id FROM audit_log WHERE action = 'face.name_cluster'")
            .fetch_one(dst.db.pool())
            .await
            .unwrap();
    let faces_svc = dailies_ai::Faces::new(&Default::default());
    faces_svc
        .undo(&dst.db, face_naming, dailies_ai::voices::Actor::Ui)
        .await
        .unwrap();
    assert_eq!(
        dsite
            .scalar("SELECT count(*) FROM face_tracks WHERE person_id IS NOT NULL")
            .await,
        0,
        "face naming undone after restore"
    );
    let v = dailies_ai::voices::Voices::new(&Default::default());
    v.undo(&dst.db, naming, dailies_ai::voices::Actor::Ui)
        .await
        .unwrap();
    assert_eq!(
        dsite
            .scalar("SELECT count(*) FROM speaker_tracks WHERE person_id IS NOT NULL")
            .await,
        0,
        "undo after restore"
    );
    // M6: tags, ratings and collections came back, and an agent's tagging can still be
    // undone on the restored library.
    assert_eq!(curation_of(&dsite).await, curation_before);
    let tagging: i64 = sqlx::query_scalar(
        "SELECT id FROM audit_log WHERE action = 'tag.add' AND actor = 'mcp' AND undone_at IS NULL",
    )
    .fetch_one(dst.db.pool())
    .await
    .unwrap();
    dailies_core::curation::undo(&dst.db, tagging, dailies_core::audit::Actor::Ui)
        .await
        .unwrap();
    assert_eq!(
        dsite
            .scalar("SELECT count(*) FROM clip_tags WHERE source = 'agent'")
            .await,
        0,
        "agent tagging undone after restore"
    );
    // M8: the agent's reorder of the sequence can be undone on the restored library.
    let reorder: i64 = sqlx::query_scalar(
        "SELECT id FROM audit_log WHERE action = 'sequence.reorder' AND undone_at IS NULL",
    )
    .fetch_one(dst.db.pool())
    .await
    .unwrap();
    dailies_core::sequences::undo(&dst.db, reorder, dailies_core::audit::Actor::Ui)
        .await
        .unwrap();
    let first: String = sqlx::query_scalar(
        "SELECT c.original_name FROM sequence_items i JOIN clips c ON c.id = i.clip_id
         ORDER BY i.position LIMIT 1",
    )
    .fetch_one(dst.db.pool())
    .await
    .unwrap();
    assert_eq!(
        first, "DJI_20261125075231_0002_D.MP4",
        "reorder undone after restore"
    );
    // M4: captions answer the same keyword query, and every scene vector came back from
    // the vectors snapshot (or, for the late clip, was made again) with the same values.
    let cap_src = caption_hits(&src.db, "train").await;
    assert!(!cap_src.is_empty(), "fake captions mention a train");
    assert_eq!(caption_hits(&dst.db, "train").await, cap_src);
    let (vs, vd) = (vectors(&src.db).await, vectors(&dst.db).await);
    let vdiffs = compare_vectors(&vs, &vd);
    assert!(vdiffs.is_empty(), "{}", vdiffs.join("\n"));
    let n_vec: usize = vd.values().map(|t| t.len()).sum();
    eprintln!("vectors compared: {n_vec} in {} tables", vd.len());
    assert!(n_vec > 0);

    // M7: the evicted original came back from the backup (verified, present), the log of
    // its eviction and the pin are in the restored DB (compared above with TABLES).
    assert_eq!(
        dsite
            .scalar("SELECT count(*) FROM storage_log WHERE action = 'evict'")
            .await,
        2
    );
    assert_eq!(
        dsite
            .scalar(&format!(
                "SELECT pinned FROM clips WHERE original_name = '{PINNED_CLIP}'"
            ))
            .await,
        1
    );
    // Originals: bytes, mtime, state, verified rows (the evicted one included).
    let (n, bytes) = check_originals(&src, &dst, remote.id(), std::slice::from_ref(&deleted)).await;
    assert_eq!(n as i64, src.scalar(CARD_FILES_SQL).await - 1);
    eprintln!("restored {n} files, {bytes} bytes");

    // Config came back with this machine's library root.
    let cfg = dailies_core::Config::load_or_init(&dst.config_dir).unwrap();
    assert_eq!(cfg.library_root, dst.library.root());
    assert_eq!(
        cfg.timezone, "America/Los_Angeles",
        "restored from the backup"
    );
    assert_eq!(cfg.backup.rclone_remote, "dailies-test:Dailies");

    // Backing up the restored library uploads nothing (all adopted/verified already); the
    // lost LRF is not re-uploaded from nowhere.
    let (rc2, remote2) = same_folder_remote(
        &dst.config_dir,
        &dir.path().join("dailies-test-store"),
        "dailies-test",
    )
    .await;
    let r = upload::run_cycle(&ctx(&dsite, &remote2), &fast_opts())
        .await
        .unwrap();
    assert_eq!((r.uploaded, r.failed), (0, 0), "{r:?}");
    let counts = verify::counts(&dst.db, remote2.id()).await.unwrap();
    assert_eq!(
        counts.files_pending, 0,
        "missing files don't count as pending"
    );
    rc2.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn restore_refuses_a_library_with_clips_and_an_empty_remote() {
    let (Some(_), Some(tools)) = (rclone_exe(), tools()) else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let src = Site::new(&dir.path().join("src")).await;
    let (rc, remote, _store) = folder_remote(&src.config_dir, dir.path(), "dailies-test").await;
    // Nothing backed up yet: explain the same-client rule.
    let (cfg, lib) = Site::bare(&dir.path().join("empty"));
    match restore::restore(&cfg, &lib, &remote, None, &RestoreOptions::default()).await {
        Err(RestoreError::NothingInRemote { .. }) => {}
        other => panic!("{other:?}"),
    }
    // A library that already has clips is never overwritten.
    let card = dir.path().join("card");
    copy_tree(&fake_card(), &card);
    src.ingest(&card, &tools).await;
    let c = ctx(&src, &remote);
    upload::run_cycle(&c, &fast_opts()).await.unwrap();
    library::run_library_backup(&c, &LibraryBackupOptions::new(&src.config_dir))
        .await
        .unwrap();
    src.db.close().await;
    match restore::restore(
        &src.config_dir,
        &src.library,
        &remote,
        None,
        &RestoreOptions::default(),
    )
    .await
    {
        Err(RestoreError::NotEmpty(_)) => {}
        other => panic!("{other:?}"),
    }
    // A corrupted snapshot is refused rather than restored.
    let (cfg, lib) = Site::bare(&dir.path().join("dst"));
    let snap = remote.list("library/db").await.unwrap();
    let s = snap.iter().find(|e| e.path.contains("/library-")).unwrap();
    let p = dir.path().join("dailies-test-store/Dailies").join(&s.path);
    let mut b = std::fs::read(&p).unwrap();
    let last = b.len() - 1;
    b[last] ^= 0xff;
    std::fs::write(&p, b).unwrap();
    // (A local remote rehashes the bytes; Drive would report the MD5 of what was uploaded,
    // and the download check below catches a mismatch either way.)
    let r = restore::restore(&cfg, &lib, &remote, None, &RestoreOptions::default()).await;
    assert!(r.is_err(), "{r:?}");
    rc.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn older_snapshot_is_migrated_on_restore() {
    let Some(_) = rclone_exe() else { return };
    let dir = tempfile::tempdir().unwrap();
    // A schema-2 library (as Phase 2 left it): only migrations 0001 and 0002 applied.
    let mig = dir.path().join("mig");
    std::fs::create_dir_all(&mig).unwrap();
    let src_mig = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../dailies-core/migrations");
    for f in ["0001_init.sql", "0002_ingest.sql"] {
        std::fs::copy(src_mig.join(f), mig.join(f)).unwrap();
    }
    let old = dir.path().join("old.sqlite");
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            sqlx::sqlite::SqliteConnectOptions::new()
                .filename(&old)
                .create_if_missing(true),
        )
        .await
        .unwrap();
    sqlx::migrate::Migrator::new(mig.as_path())
        .await
        .unwrap()
        .run(&pool)
        .await
        .unwrap();
    let bytes = b"original bytes of a clip";
    let md5 = dailies_backup::md5_bytes(bytes);
    let xxh = {
        let p = dir.path().join("x.bin");
        std::fs::write(&p, bytes).unwrap();
        xxh3_file(&p).unwrap().0
    };
    let rel = "originals/2026/2026-11-24/DJI_20261124154044_0001_D.MP4";
    sqlx::query("INSERT INTO clips (id, original_name, ingested_at, local_date) VALUES (1, 'DJI_20261124154044_0001_D.MP4', 1, '2026-11-24')")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO clip_files (clip_id, role, name, path, size, mtime, xxh3, md5) VALUES (1, 'original', 'DJI_20261124154044_0001_D.MP4', ?1, ?2, 1764000000000, ?3, ?4)")
        .bind(rel)
        .bind(bytes.len() as i64)
        .bind(&xxh)
        .bind(&md5)
        .execute(&pool)
        .await
        .unwrap();
    let raw = dir.path().join("snap.sqlite");
    sqlx::query("VACUUM INTO ?1")
        .bind(raw.to_string_lossy().into_owned())
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
    // Put it in a remote as the only snapshot, with its original.
    let store = dir.path().join("dailies-test-store/Dailies");
    std::fs::create_dir_all(store.join("library/db")).unwrap();
    let out =
        std::fs::File::create(store.join("library/db/library-20261101T030000000Z.sqlite.zst"))
            .unwrap();
    zstd_compress(&raw, out);
    let o = store.join(rel);
    std::fs::create_dir_all(o.parent().unwrap()).unwrap();
    std::fs::write(&o, bytes).unwrap();

    let dst = restore_into(
        &dir.path().join("dst"),
        &dir.path().join("dailies-test-store"),
        None,
    )
    .await;
    let rep = &dst.report;
    assert!(!rep.manifest_found);
    assert_eq!(rep.snapshot_schema, 2);
    assert_eq!(rep.schema_now, restore::schema_now());
    assert!(rep.schema_now >= 3);
    assert_eq!(
        library::schema_version(&dst.db).await.unwrap(),
        rep.schema_now
    );
    assert_eq!(rep.clips, 1);
    assert_eq!(rep.originals_downloaded, 1);
    let state: String = sqlx::query_scalar("SELECT local_state FROM clip_files WHERE path = ?1")
        .bind(rel)
        .fetch_one(dst.db.pool())
        .await
        .unwrap();
    assert_eq!(state, "present");
    assert_eq!(
        std::fs::read(dst.library.join_relative(rel).unwrap()).unwrap(),
        bytes
    );
}

fn zstd_compress(src: &Path, out: std::fs::File) {
    // Same format the app writes (zstd stream); done via the library's own helper path:
    // decompress(compress(x)) is covered by the snapshot tests.
    let mut input = std::fs::File::open(src).unwrap();
    let mut enc = zstd_encoder(out);
    std::io::copy(&mut input, &mut enc).unwrap();
    enc.finish().unwrap();
}

fn zstd_encoder(out: std::fs::File) -> zstd::stream::Encoder<'static, std::fs::File> {
    zstd::stream::Encoder::new(out, 3).unwrap()
}

/// The real card (2.2 GB, read-only): ingest, back up, snapshot, restore, compare.
#[tokio::test(flavor = "multi_thread")]
async fn real_fixture_card_round_trip() {
    let Some(root) = std::env::var_os("DAILIES_FIXTURES") else {
        eprintln!("DAILIES_FIXTURES not set; skipping");
        return;
    };
    let (Some(_), Some(tools)) = (rclone_exe(), tools()) else {
        eprintln!("rclone/exiftool/ffprobe not found; skipping");
        return;
    };
    let card = PathBuf::from(root).join("pocket4p-2026-11-24");
    let before = tree_fingerprint(&card);
    let dir = tempfile::tempdir().unwrap();
    let mut times = BTreeMap::new();
    let src = Site::new(&dir.path().join("src")).await;
    let t = Instant::now();
    let s = src.ingest(&card, &tools).await;
    times.insert("1 ingest", t.elapsed().as_secs_f64());
    let t = Instant::now();
    src.run_stages().await;
    times.insert(
        "1b stages (telemetry, proxy, thumbs, audio, transcribe, diarize, M4 vision with a fake VLM)",
        t.elapsed().as_secs_f64(),
    );
    let (rc, remote, _store) = folder_remote(&src.config_dir, dir.path(), "dailies-test").await;
    let c = ctx(&src, &remote);
    let t = Instant::now();
    let up = upload::run_cycle(&c, &fast_opts()).await.unwrap();
    times.insert("2 upload+verify+audit", t.elapsed().as_secs_f64());
    assert_eq!(up.failed, 0, "{up:?}");
    let t = Instant::now();
    let lib = library::run_library_backup(&c, &LibraryBackupOptions::new(&src.config_dir))
        .await
        .unwrap();
    times.insert("3 library backup", t.elapsed().as_secs_f64());
    rc.shutdown().await;
    let t = Instant::now();
    let dst = restore_into(
        &dir.path().join("dst"),
        &dir.path().join("dailies-test-store"),
        Some(tools),
    )
    .await;
    times.insert("4 restore", t.elapsed().as_secs_f64());
    let rep = &dst.report;
    let dsite = Site {
        config_dir: dst.config_dir.clone(),
        library: dst.library.clone(),
        db: dst.db.clone(),
    };
    let proxies_restored = check_derived_restored(&src, &dst, &[]).await;
    assert_eq!(
        thumbs_on_disk(&dsite).await,
        (0, 0),
        "thumbnails are not restored"
    );
    let t = Instant::now();
    dsite.run_stages().await;
    times.insert("5 thumbnails regenerated", t.elapsed().as_secs_f64());
    let n_clips = dsite.scalar("SELECT count(*) FROM clips").await;
    assert_eq!(thumbs_on_disk(&dsite).await, (n_clips as usize, n_clips));
    let diffs = compare_dbs(&src.db, &dst.db).await;
    let (n, bytes) = check_originals(&src, &dst, remote.id(), &[]).await;
    // M3: Whisper's transcripts (0016, 0017) came back and are searchable.
    let fts_src = fts_hits(&src.db, "microphone").await;
    let fts_dst = fts_hits(&dst.db, "microphone").await;
    eprintln!("FTS 'microphone': {fts_src:?}");
    assert_eq!(fts_src, fts_dst);
    if common::ai_available(&common::stage_config()) {
        assert!(!fts_src.is_empty(), "0017 says 'microphone'");
    }
    // M4: scenes, (fake) captions, events and days came back in the DB snapshot, the
    // vectors in theirs.
    assert!(rep.vector_snapshot.is_some());
    let (vs, vd) = (vectors(&src.db).await, vectors(&dst.db).await);
    let vdiffs = compare_vectors(&vs, &vd);
    let n_vec: usize = vd.values().map(|t| t.len()).sum();
    eprintln!(
        "vectors compared: {n_vec} in {} tables, {} differences",
        vd.len(),
        vdiffs.len()
    );
    assert!(vdiffs.is_empty(), "{}", vdiffs.join("\n"));
    assert!(n_vec > 0);
    assert_eq!(
        caption_hits(&dst.db, "street").await,
        caption_hits(&src.db, "street").await
    );
    eprintln!("\n=== real card round trip ===");
    eprintln!(
        "ingest: {} clips, {} files copied, {} bytes",
        s.clips_new, s.files_copied, s.bytes_copied
    );
    eprintln!(
        "upload: {} files, {} bytes, {:.1} MB/s; audit ok {}",
        up.uploaded,
        up.bytes_uploaded,
        up.speed_bps / 1e6,
        up.audit.as_ref().map(|a| a.ok).unwrap_or(0)
    );
    eprintln!(
        "library: snapshot {} ({} bytes), {} sidecars, {} config files",
        lib.snapshot.path,
        lib.snapshot.size,
        lib.sidecars_uploaded + lib.sidecars_unchanged,
        lib.manifest.config_files.len()
    );
    eprintln!(
        "restore: {} clips, {} known files, {} in Drive, {} downloaded ({} bytes), not in Drive: {:?}, unknown: {:?}",
        rep.clips,
        rep.files_known,
        rep.files_in_drive,
        rep.originals_downloaded,
        rep.bytes_downloaded,
        rep.not_in_drive,
        rep.unknown_ingested
    );
    eprintln!("tables: {:?}", table_counts(&dst.db).await);
    eprintln!("originals verified after restore: {n} files, {bytes} bytes");
    eprintln!(
        "proxies + kept audio restored byte for byte: {proxies_restored}; thumbnails regenerated: {n_clips}; derived missing: {:?}",
        rep.derived_missing
    );
    eprintln!("timings (s): {times:?}");
    eprintln!("DB differences: {}", diffs.len());
    for d in &diffs {
        eprintln!("  {d}");
    }
    assert!(diffs.is_empty());
    assert!(rep.not_in_drive.is_empty() && rep.download_failures.is_empty());
    assert!(rep.derived_missing.is_empty());
    assert_eq!(
        proxies_restored as i64,
        2 * n_clips,
        "proxies and kept audio (M3)"
    );
    assert_eq!(
        tree_fingerprint(&card),
        before,
        "the fixture card was modified"
    );
}

/// (relative path, size, mtime) of every file: proves the read-only card wasn't touched.
fn tree_fingerprint(root: &Path) -> Vec<(String, u64, std::time::SystemTime)> {
    let mut out = Vec::new();
    fn walk(root: &Path, d: &Path, out: &mut Vec<(String, u64, std::time::SystemTime)>) {
        for e in std::fs::read_dir(d).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(root, &p, out);
            } else {
                let m = e.metadata().unwrap();
                out.push((
                    p.strip_prefix(root).unwrap().to_string_lossy().into_owned(),
                    m.len(),
                    m.modified().unwrap(),
                ));
            }
        }
    }
    walk(root, root, &mut out);
    out.sort();
    out
}

/// M7 (P9-T4/T5): a library with evicted clips restored **without** downloading originals:
/// every card file the backup holds is `evicted` with a verified row, the storage log came
/// back, and "Download original" on the restored library brings one clip back byte for
/// byte. Local rclone folder remote; no stages needed.
#[tokio::test(flavor = "multi_thread")]
async fn evicted_clips_survive_a_restore() {
    let (Some(_), Some(tools)) = (rclone_exe(), tools()) else {
        eprintln!("rclone/exiftool/ffprobe not found; skipping");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let src = Site::new(&dir.path().join("src")).await;
    let card = dir.path().join("card");
    copy_tree(&fake_card(), &card);
    src.ingest(&card, &tools).await;
    let (rc, remote, _store) = folder_remote(&src.config_dir, dir.path(), "dailies-test").await;
    let c = ctx(&src, &remote);
    assert_eq!(upload::run_cycle(&c, &fast_opts()).await.unwrap().failed, 0);
    let evicted = evict(&src, &remote, EVICTED_CLIP).await;
    let rows: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT path, xxh3, size FROM clip_files WHERE clip_id = ?1 AND local_state = 'evicted' ORDER BY path",
    )
    .bind(evicted)
    .fetch_all(src.db.pool())
    .await
    .unwrap();
    assert_eq!(rows.len(), 2);
    for (path, _, _) in &rows {
        assert!(!src.library.join_relative(path).unwrap().exists());
    }
    library::run_library_backup(&c, &LibraryBackupOptions::new(&src.config_dir))
        .await
        .unwrap();
    rc.shutdown().await;

    let (config_dir, lib) = Site::bare(&dir.path().join("dst"));
    let (rc2, remote2) = same_folder_remote(
        &config_dir,
        &dir.path().join("dailies-test-store"),
        "dailies-test",
    )
    .await;
    let opts = RestoreOptions {
        download_originals: false,
        ..Default::default()
    };
    let rep = restore::restore(&config_dir, &lib, &remote2, Some(tools.clone()), &opts)
        .await
        .unwrap();
    assert!(rep.not_in_drive.is_empty(), "{rep:?}");
    let db = Db::open(&lib).await.unwrap();
    let dst = Site {
        config_dir,
        library: lib,
        db,
    };
    let card_files = dst.scalar(CARD_FILES_SQL).await;
    assert_eq!(
        dst.scalar(
            "SELECT count(*) FROM clip_files f JOIN backups b ON b.file_id = f.id AND b.verified_at IS NOT NULL
             WHERE f.local_state = 'evicted' AND f.role IN ('original','lrf','aac','thm','scr','other')"
        )
        .await,
        card_files,
        "every card file is in the backup only, with a verified row"
    );
    assert_eq!(
        dst.scalar("SELECT count(*) FROM storage_log WHERE action = 'evict'")
            .await,
        2
    );
    let diffs = compare_dbs(&src.db, &dst.db).await;
    assert!(diffs.is_empty(), "{}", diffs.join("\n"));

    // "Download original" on the restored library.
    let id: i64 = sqlx::query_scalar("SELECT id FROM clips WHERE original_name = ?1")
        .bind(EVICTED_CLIP)
        .fetch_one(dst.db.pool())
        .await
        .unwrap();
    let r = dailies_backup::storage::rehydrate(
        &ctx(&dst, &remote2),
        &[id],
        &dailies_backup::storage::SystemDisk,
        0,
    )
    .await
    .unwrap();
    assert_eq!((r.files_downloaded, r.failures.len()), (2, 0), "{r:?}");
    for (path, xxh3, size) in &rows {
        let (h, n) = xxh3_file(&dst.library.join_relative(path).unwrap()).unwrap();
        assert_eq!((&h, n as i64), (xxh3, *size), "{path}");
        let st: String = sqlx::query_scalar("SELECT local_state FROM clip_files WHERE path = ?1")
            .bind(path)
            .fetch_one(dst.db.pool())
            .await
            .unwrap();
        assert_eq!(st, "present");
    }
    // And the restored library can evict it again (fresh re-check, the DB guard holds).
    evict(&dst, &remote2, EVICTED_CLIP).await;
    rc2.shutdown().await;
}

/// D78: a clip in Recently deleted and a clip whose footage was deleted survive a restore
/// as they were: the first is still in the bin with its files, the second is still a
/// tombstone (card files in the backup only, its original not downloaded), the delete log
/// came back (compared with `TABLES`), re-importing the card on the restored library
/// skips both, and the purged clip can be brought back from the backup there.
#[tokio::test(flavor = "multi_thread")]
async fn deleted_clips_survive_a_restore() {
    let (Some(_), Some(tools)) = (rclone_exe(), tools()) else {
        eprintln!("rclone/exiftool/ffprobe not found; skipping");
        return;
    };
    use dailies_core::audit::Actor;
    const TRASHED: &str = "DJI_20261124160000_0003_D.MP4";
    const PURGED: &str = "DJI_20261125090000_0004_D.MP4";
    let dir = tempfile::tempdir().unwrap();
    let src = Site::new(&dir.path().join("src")).await;
    let card = dir.path().join("card");
    copy_tree(&fake_card(), &card);
    src.ingest(&card, &tools).await;
    let (rc, remote, _store) = folder_remote(&src.config_dir, dir.path(), "dailies-test").await;
    let c = ctx(&src, &remote);
    assert_eq!(upload::run_cycle(&c, &fast_opts()).await.unwrap().failed, 0);
    let id_of = |name: &'static str, db: Db| async move {
        sqlx::query_scalar::<_, i64>("SELECT id FROM clips WHERE original_name = ?1")
            .bind(name)
            .fetch_one(db.pool())
            .await
            .unwrap()
    };
    let (t, p) = (
        id_of(TRASHED, src.db.clone()).await,
        id_of(PURGED, src.db.clone()).await,
    );
    dailies_core::trash::soft_delete(&src.db, &[t, p], Actor::Ui)
        .await
        .unwrap();
    let check = dailies_backup::purge::check_backups(&src.db, Some(&remote), &[p])
        .await
        .unwrap();
    assert!(check.unbacked(&[p]).is_empty(), "{check:?}");
    let out = dailies_backup::purge::purge_clip(&src.db, &src.library, Some(remote.id()), p, None)
        .await
        .unwrap();
    assert!(
        matches!(out, dailies_backup::purge::PurgeOutcome::Purged { .. }),
        "{out:?}"
    );
    let purged_rows: Vec<(String, String, i64)> =
        sqlx::query_as("SELECT path, xxh3, size FROM clip_files WHERE clip_id = ?1 ORDER BY path")
            .bind(p)
            .fetch_all(src.db.pool())
            .await
            .unwrap();
    assert!(!purged_rows.is_empty());
    library::run_library_backup(&c, &LibraryBackupOptions::new(&src.config_dir))
        .await
        .unwrap();
    rc.shutdown().await;

    let dst = restore_into(
        &dir.path().join("dst"),
        &dir.path().join("dailies-test-store"),
        Some(tools.clone()),
    )
    .await;
    assert!(dst.report.not_in_drive.is_empty(), "{:?}", dst.report);
    let dsite = Site {
        config_dir: dst.config_dir.clone(),
        library: dst.library.clone(),
        db: dst.db.clone(),
    };
    let diffs = compare_dbs(&src.db, &dst.db).await;
    assert!(diffs.is_empty(), "{}", diffs.join("\n"));
    let (t2, p2) = (
        id_of(TRASHED, dst.db.clone()).await,
        id_of(PURGED, dst.db.clone()).await,
    );
    let state = |id: i64| {
        let db = dst.db.clone();
        async move {
            sqlx::query_scalar::<_, Option<String>>("SELECT deleted_state FROM clips WHERE id = ?1")
                .bind(id)
                .fetch_one(db.pool())
                .await
                .unwrap()
        }
    };
    assert_eq!(state(t2).await.as_deref(), Some("trash"));
    assert_eq!(state(p2).await.as_deref(), Some("purged"));
    // The bin's clip has its original back; the purged clip's footage stayed in the backup.
    let t_orig: String =
        sqlx::query_scalar("SELECT path FROM clip_files WHERE clip_id = ?1 AND role = 'original'")
            .bind(t2)
            .fetch_one(dst.db.pool())
            .await
            .unwrap();
    assert!(dst.library.join_relative(&t_orig).unwrap().is_file());
    for (path, _, _) in &purged_rows {
        assert!(!dst.library.join_relative(path).unwrap().exists(), "{path}");
        let (st, verified): (String, i64) = sqlx::query_as(
            "SELECT f.local_state, (SELECT count(*) FROM backups b WHERE b.file_id = f.id AND b.verified_at IS NOT NULL)
             FROM clip_files f WHERE f.path = ?1",
        )
        .bind(path)
        .fetch_one(dst.db.pool())
        .await
        .unwrap();
        assert_eq!((st.as_str(), verified), ("evicted", 1), "{path}");
    }
    assert_eq!(
        dsite
            .scalar("SELECT count(*) FROM storage_log WHERE action = 'delete'")
            .await,
        src.scalar("SELECT count(*) FROM storage_log WHERE action = 'delete'")
            .await
    );
    // The tombstones came back: the card imported again skips both deleted clips.
    let again = dsite.ingest(&card, &tools).await;
    assert_eq!(again.clips_new, 0, "{again:?}");
    assert_eq!(again.clips_deleted_skipped, 2, "{again:?}");

    // "Restore from backup" on the restored library: download, then back in the library.
    let (rc2, remote2) = same_folder_remote(
        &dst.config_dir,
        &dir.path().join("dailies-test-store"),
        "dailies-test",
    )
    .await;
    let r = dailies_backup::storage::rehydrate(
        &ctx(&dsite, &remote2),
        &[p2],
        &dailies_backup::storage::SystemDisk,
        0,
    )
    .await
    .unwrap();
    assert!(r.failures.is_empty(), "{r:?}");
    for (path, xxh3, size) in &purged_rows {
        let (h, n) = xxh3_file(&dst.library.join_relative(path).unwrap()).unwrap();
        assert_eq!((&h, n as i64), (xxh3, *size), "{path}");
    }
    sqlx::query("UPDATE clips SET deleted_state = NULL, deleted_at = NULL WHERE id = ?1")
        .bind(p2)
        .execute(dst.db.pool())
        .await
        .unwrap();
    rc2.shutdown().await;
}
