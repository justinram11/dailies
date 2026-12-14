//! Library comparison for the restore round-trip (P9-T7). **Extend this at every
//! milestone**: add a [`TableSpec`] for each table the milestone fills (segments, people,
//! collections...) to [`TABLES`], and a file check for each derived folder that is
//! restored (proxies, audio).
#![allow(dead_code)]

use std::collections::BTreeMap;

use dailies_core::Db;
use sqlx::Row;

/// How to compare one table between the source and the restored DB.
pub struct TableSpec {
    pub table: &'static str,
    /// SQL expression (table alias `t`) giving a natural key that survives a restore
    /// (ids of rows re-created on restore differ).
    pub key: &'static str,
    /// Columns that legitimately differ (row ids, local state, re-ingest time).
    pub exclude: &'static [&'static str],
    /// Columns compared through an expression instead (foreign keys → natural keys).
    pub map: &'static [(&'static str, &'static str)],
}

const CLIP_NAME: &str = "(SELECT original_name FROM clips c WHERE c.id = t.clip_id)";
/// Derived files (proxy/audio) may be regenerated rather than restored (a proxy missing
/// from the backup, a clip ingested after the snapshot), so their bytes legitimately
/// differ; `roundtrip.rs` checks restored ones byte for byte separately.
const DERIVED_XXH3: &str = "CASE WHEN t.role IN ('proxy', 'audio') THEN NULL ELSE t.xxh3 END";
const DERIVED_MD5: &str = "CASE WHEN t.role IN ('proxy', 'audio') THEN NULL ELSE t.md5 END";
const DERIVED_SIZE: &str = "CASE WHEN t.role IN ('proxy', 'audio') THEN NULL ELSE t.size END";
const DERIVED_MTIME: &str = "CASE WHEN t.role IN ('proxy', 'audio') THEN NULL ELSE t.mtime END";
const TRACK_LABEL: &str =
    "(SELECT local_label FROM speaker_tracks s WHERE s.id = t.speaker_track_id)";
const PERSON_NAME: &str = "(SELECT name FROM people p WHERE p.id = t.person_id)";
/// A voice cluster by its first member track (clip name / label); ids differ for clusters
/// re-made after a restore.
const CLUSTER_KEY: &str = "(SELECT min(c.original_name || '/' || s.local_label) FROM speaker_tracks s JOIN clips c ON c.id = s.clip_id WHERE s.voice_cluster_id = t.id)";
const TRACK_CLUSTER: &str = "(SELECT min(c.original_name || '/' || s.local_label) FROM speaker_tracks s JOIN clips c ON c.id = s.clip_id WHERE s.voice_cluster_id = t.voice_cluster_id)";
const AUDIT_KEY: &str = "(SELECT a.at || '/' || a.action FROM audit_log a WHERE a.id = t.audit_id)";
/// A face track by clip, start and width (ids differ for tracks re-made after a restore).
const FACE_KEY: &str = "(SELECT c.original_name || '@' || printf('%.3f', f.t0) || '/' || printf('%.1f', f.max_w) FROM face_tracks f JOIN clips c ON c.id = f.clip_id WHERE f.id = t.face_track_id)";
const DET_TRACK_KEY: &str = "(SELECT c.original_name || '@' || printf('%.3f', f.t0) || '/' || printf('%.1f', f.max_w) FROM face_tracks f JOIN clips c ON c.id = f.clip_id WHERE f.id = t.track_id)";
/// A face cluster by its first member track.
const FACE_CLUSTER_KEY: &str = "(SELECT min(c.original_name || '@' || printf('%.3f', f.t0)) FROM face_tracks f JOIN clips c ON c.id = f.clip_id WHERE f.cluster_id = t.id)";
const TRACK_FACE_CLUSTER: &str = "(SELECT min(c.original_name || '@' || printf('%.3f', f.t0)) FROM face_tracks f JOIN clips c ON c.id = f.clip_id WHERE f.cluster_id = t.cluster_id)";
const SPEAKER_KEY: &str = "(SELECT c.original_name || '/' || s.local_label FROM speaker_tracks s JOIN clips c ON c.id = s.clip_id WHERE s.id = t.speaker_track_id)";
const CARD_KEY: &str = "(SELECT coalesce(serial, '') || '|' || coalesce(volume_label, '') FROM cards k WHERE k.id = t.card_id)";

/// M1: clips, metadata, files (with hashes), cards, raw metadata, telemetry, stage outputs.
/// M2: proxies (restored from the backup) and thumbs (regenerated from the proxies, D12).
/// M3: kept-audio facts, transcripts (lines, words, per-clip summary) and speakers (tracks
/// with their embeddings, turns); speaker links are compared by label, not row id.
/// M4: scenes and captions, transcript chunks, events, event clips, days; vectors are
/// compared separately ([`vectors`], [`compare_vectors`]).
/// M5: people, voice clusters, voice refs and candidates, the re-cluster state, the audit
/// log; speaker tracks' clusters and people are compared by natural key. P6: face tracks
/// and detections, face clusters, face exemplars and candidates, the face re-cluster
/// state, face–voice evidence and rejected link questions (face crops are not backed up:
/// `frames/` is regenerated).
/// M6: tags, clip tags (with their source), collections and their items, saved searches;
/// clip ratings ride on `clips`.
/// M7: the storage log (evictions and downloads, by path/action/time); `clips.pinned`
/// ("keep original on this computer") rides on `clips`; `clip_files.local_state` stays
/// excluded (an evicted original is downloaded again by the restore when there is room).
/// M8: sequences and their items (clip ranges in order, notes); `edit_outputs` (files
/// written outside the library, machine-specific paths) and `edit_signals` (derived,
/// recomputed on demand) are not compared.
/// D78 (delete): `clips.deleted_at` / `deleted_state` ride on `clips` (a clip in Recently
/// deleted and a purged tombstone come back as they were); the `delete` / `restore` rows
/// of `storage_log` are compared with the rest of the log.
pub const TABLES: &[TableSpec] = &[
    TableSpec {
        table: "cards",
        key: "coalesce(t.serial, '') || '|' || coalesce(t.volume_label, '')",
        exclude: &["id"],
        map: &[],
    },
    TableSpec {
        table: "clips",
        key: "t.original_name",
        exclude: &["id", "ingested_at"],
        map: &[("card_id", CARD_KEY)],
    },
    TableSpec {
        table: "clip_files",
        key: "t.path",
        exclude: &["id", "local_state", "ingested_at"],
        map: &[
            ("clip_id", CLIP_NAME),
            ("card_id", CARD_KEY),
            ("xxh3", DERIVED_XXH3),
            ("md5", DERIVED_MD5),
            ("size", DERIVED_SIZE),
            ("mtime", DERIVED_MTIME),
        ],
    },
    TableSpec {
        table: "clip_raw_metadata",
        key: CLIP_NAME,
        exclude: &[],
        map: &[("clip_id", CLIP_NAME)],
    },
    TableSpec {
        table: "telemetry",
        key: "(SELECT original_name FROM clips c WHERE c.id = t.clip_id) || '@' || t.t",
        exclude: &[],
        map: &[("clip_id", CLIP_NAME)],
    },
    TableSpec {
        table: "stage_outputs",
        key: "(SELECT original_name FROM clips c WHERE c.id = t.clip_id) || '/' || t.stage",
        exclude: &["produced_at"],
        map: &[("clip_id", CLIP_NAME)],
    },
    TableSpec {
        table: "proxies",
        key: CLIP_NAME,
        // Encode time and the encoder plan that happened to work are per machine/run.
        exclude: &["encode_s", "encoder"],
        map: &[("clip_id", CLIP_NAME)],
    },
    TableSpec {
        table: "thumbs",
        key: CLIP_NAME,
        exclude: &[],
        map: &[("clip_id", CLIP_NAME)],
    },
    TableSpec {
        table: "audio_tracks",
        key: CLIP_NAME,
        exclude: &[],
        map: &[("clip_id", CLIP_NAME)],
    },
    TableSpec {
        table: "transcripts",
        key: CLIP_NAME,
        // Wall time of the run, per machine.
        exclude: &["transcribe_s"],
        map: &[("clip_id", CLIP_NAME)],
    },
    TableSpec {
        table: "speaker_tracks",
        key: "(SELECT original_name FROM clips c WHERE c.id = t.clip_id) || '/' || t.local_label",
        exclude: &["id"],
        map: &[
            ("clip_id", CLIP_NAME),
            ("voice_cluster_id", TRACK_CLUSTER),
            ("person_id", PERSON_NAME),
        ],
    },
    TableSpec {
        table: "speaker_turns",
        key: "(SELECT original_name FROM clips c WHERE c.id = t.clip_id) || '@' || printf('%.3f', t.t0) || '/' || coalesce((SELECT local_label FROM speaker_tracks s WHERE s.id = t.speaker_track_id), '')",
        exclude: &["id"],
        map: &[("clip_id", CLIP_NAME), ("speaker_track_id", TRACK_LABEL)],
    },
    TableSpec {
        table: "transcript_lines",
        key: "(SELECT original_name FROM clips c WHERE c.id = t.clip_id) || '@' || printf('%.3f', t.t0) || '#' || coalesce(t.channel, '')",
        exclude: &["id"],
        map: &[("clip_id", CLIP_NAME), ("speaker_track_id", TRACK_LABEL)],
    },
    TableSpec {
        table: "transcript_words",
        key: "(SELECT original_name FROM clips c WHERE c.id = t.clip_id) || '@' || printf('%.3f', t.t0) || '#' || coalesce(t.channel, '') || t.word",
        exclude: &["id"],
        map: &[("clip_id", CLIP_NAME), ("speaker_track_id", TRACK_LABEL)],
    },
    // M4: scenes with their keyframes (compared by frame index: paths carry the clip id,
    // and frames/ is not backed up) and captions, transcript chunks, events (by day and
    // start), their clips, and the day summaries with highlights (clip ids → names).
    TableSpec {
        table: "segments",
        key: "(SELECT original_name FROM clips c WHERE c.id = t.clip_id) || '@' || printf('%.3f', t.t0)",
        exclude: &["id", "keyframe_path"],
        map: &[
            ("clip_id", CLIP_NAME),
            (
                "keyframes_json",
                "(SELECT group_concat(json_extract(value, '$.frame')) FROM json_each(t.keyframes_json))",
            ),
        ],
    },
    TableSpec {
        table: "transcript_chunks",
        key: "(SELECT original_name FROM clips c WHERE c.id = t.clip_id) || '@' || printf('%.3f', t.t0)",
        exclude: &["id"],
        map: &[("clip_id", CLIP_NAME)],
    },
    TableSpec {
        table: "events",
        key: "coalesce(t.local_date, '') || '@' || t.t_start_utc",
        exclude: &["id"],
        map: &[],
    },
    TableSpec {
        table: "event_clips",
        key: EVENT_CLIP_KEY,
        exclude: &[],
        map: &[("clip_id", CLIP_NAME), ("event_id", EVENT_KEY)],
    },
    TableSpec {
        table: "days",
        key: "t.date",
        // When the day was last rebuilt is per machine/run.
        exclude: &["updated_at"],
        map: &[
            (
                "highlight_clip_ids",
                "(SELECT group_concat(c.original_name) FROM json_each(t.highlight_clip_ids) j JOIN clips c ON c.id = j.value)",
            ),
            (
                "highlights_json",
                "(SELECT group_concat(c.original_name || '@' || json_extract(j.value, '$.t0') || ':' || coalesce(json_extract(j.value, '$.caption'), '')) FROM json_each(t.highlights_json) j JOIN clips c ON c.id = json_extract(j.value, '$.clip_id'))",
            ),
        ],
    },
    // M5 (P4-T4): people, voice clusters (by their first member track), voice refs,
    // candidates, the per-model re-cluster state and the audit log the links are undone
    // from.
    TableSpec {
        table: "people",
        key: "coalesce(t.name, '') || '#' || t.created_at",
        exclude: &["id"],
        map: &[],
    },
    TableSpec {
        table: "voice_clusters",
        key: CLUSTER_KEY,
        exclude: &["id", "updated_at"],
        map: &[("person_id", PERSON_NAME)],
    },
    TableSpec {
        table: "person_voice_refs",
        key: "(SELECT name FROM people p WHERE p.id = t.person_id) || '/' || coalesce((SELECT original_name FROM clips c WHERE c.id = t.clip_id), '') || '/' || t.kind || '@' || coalesce(printf('%.3f', t.t0), '')",
        exclude: &["id"],
        map: &[
            ("person_id", PERSON_NAME),
            ("clip_id", CLIP_NAME),
            ("speaker_track_id", TRACK_LABEL),
            ("audit_id", AUDIT_KEY),
        ],
    },
    TableSpec {
        table: "voice_candidates",
        key: "(SELECT c.original_name || '/' || s.local_label FROM speaker_tracks s JOIN clips c ON c.id = s.clip_id WHERE s.id = t.speaker_track_id) || '/' || (SELECT name FROM people p WHERE p.id = t.person_id)",
        exclude: &[],
        map: &[
            ("speaker_track_id", TRACK_LABEL),
            ("person_id", PERSON_NAME),
        ],
    },
    TableSpec {
        table: "voice_state",
        key: "t.embedding_model",
        exclude: &[],
        map: &[],
    },
    TableSpec {
        table: "audit_log",
        // Two actions can share a millisecond (the M6 curation plants do): add who and what.
        key: "t.at || '/' || t.action || '/' || t.actor || '/' || coalesce(t.after_json, '')",
        exclude: &["id"],
        map: &[(
            "undone_by",
            "(SELECT a.at || '/' || a.action FROM audit_log a WHERE a.id = t.undone_by)",
        )],
    },
    // M5 (P6): faces.
    TableSpec {
        table: "face_clusters",
        key: FACE_CLUSTER_KEY,
        exclude: &["id", "updated_at"],
        map: &[
            ("person_id", PERSON_NAME),
            (
                "cover_track",
                "(SELECT c.original_name || '@' || printf('%.3f', f.t0) FROM face_tracks f JOIN clips c ON c.id = f.clip_id WHERE f.id = t.cover_track)",
            ),
        ],
    },
    TableSpec {
        table: "face_tracks",
        key: "(SELECT original_name FROM clips c WHERE c.id = t.clip_id) || '@' || printf('%.3f', t.t0) || '/' || printf('%.1f', t.max_w)",
        exclude: &["id", "best_thumb"],
        map: &[
            ("clip_id", CLIP_NAME),
            ("cluster_id", TRACK_FACE_CLUSTER),
            ("person_id", PERSON_NAME),
        ],
    },
    TableSpec {
        table: "face_detections",
        key: "(SELECT c.original_name || '@' || printf('%.3f', f.t0) || '/' || printf('%.1f', f.max_w) FROM face_tracks f JOIN clips c ON c.id = f.clip_id WHERE f.id = t.track_id) || '#' || printf('%.3f', t.t)",
        exclude: &["id"],
        map: &[("track_id", DET_TRACK_KEY)],
    },
    TableSpec {
        table: "person_face_refs",
        key: "(SELECT name FROM people p WHERE p.id = t.person_id) || '/' || coalesce((SELECT original_name FROM clips c WHERE c.id = t.clip_id), '') || '/' || t.kind || '@' || coalesce(printf('%.3f', t.t), '')",
        exclude: &["id"],
        map: &[
            ("person_id", PERSON_NAME),
            ("clip_id", CLIP_NAME),
            ("face_track_id", FACE_KEY),
            ("audit_id", AUDIT_KEY),
        ],
    },
    TableSpec {
        table: "face_candidates",
        key: "(SELECT c.original_name || '@' || printf('%.3f', f.t0) || '/' || printf('%.1f', f.max_w) FROM face_tracks f JOIN clips c ON c.id = f.clip_id WHERE f.id = t.face_track_id) || '/' || (SELECT name FROM people p WHERE p.id = t.person_id)",
        exclude: &[],
        map: &[("face_track_id", FACE_KEY), ("person_id", PERSON_NAME)],
    },
    TableSpec {
        table: "face_state",
        key: "t.embedding_model",
        exclude: &[],
        map: &[],
    },
    TableSpec {
        table: "face_voice_evidence",
        key: "(SELECT c.original_name || '@' || printf('%.3f', f.t0) || '/' || printf('%.1f', f.max_w) FROM face_tracks f JOIN clips c ON c.id = f.clip_id WHERE f.id = t.face_track_id) || '/' || (SELECT c.original_name || '/' || s.local_label FROM speaker_tracks s JOIN clips c ON c.id = s.clip_id WHERE s.id = t.speaker_track_id)",
        exclude: &[],
        map: &[
            ("face_track_id", FACE_KEY),
            ("speaker_track_id", SPEAKER_KEY),
            ("clip_id", CLIP_NAME),
        ],
    },
    TableSpec {
        table: "link_rejections",
        key: "(SELECT min(c.original_name || '@' || printf('%.3f', f.t0)) FROM face_tracks f JOIN clips c ON c.id = f.clip_id WHERE f.cluster_id = t.face_cluster_id) || '/' || (SELECT min(c.original_name || '/' || s.local_label) FROM speaker_tracks s JOIN clips c ON c.id = s.clip_id WHERE s.voice_cluster_id = t.voice_cluster_id)",
        exclude: &[],
        map: &[
            (
                "face_cluster_id",
                "(SELECT min(c.original_name || '@' || printf('%.3f', f.t0)) FROM face_tracks f JOIN clips c ON c.id = f.clip_id WHERE f.cluster_id = t.face_cluster_id)",
            ),
            (
                "voice_cluster_id",
                "(SELECT min(c.original_name || '/' || s.local_label) FROM speaker_tracks s JOIN clips c ON c.id = s.clip_id WHERE s.voice_cluster_id = t.voice_cluster_id)",
            ),
            ("audit_id", AUDIT_KEY),
        ],
    },
    // M6 (P8-T3): the user's and agents' curation.
    TableSpec {
        table: "tags",
        key: "t.name",
        exclude: &["id"],
        map: &[],
    },
    TableSpec {
        table: "clip_tags",
        key: "(SELECT original_name FROM clips c WHERE c.id = t.clip_id) || '/' || (SELECT name FROM tags g WHERE g.id = t.tag_id)",
        exclude: &[],
        map: &[
            ("clip_id", CLIP_NAME),
            ("tag_id", "(SELECT name FROM tags g WHERE g.id = t.tag_id)"),
        ],
    },
    TableSpec {
        table: "collections",
        key: "t.name || '@' || t.created_at",
        exclude: &["id"],
        map: &[],
    },
    TableSpec {
        table: "collection_items",
        key: "(SELECT k.name || '@' || k.created_at FROM collections k WHERE k.id = t.collection_id) || '#' || t.position",
        exclude: &[],
        map: &[
            ("clip_id", CLIP_NAME),
            (
                "collection_id",
                "(SELECT k.name || '@' || k.created_at FROM collections k WHERE k.id = t.collection_id)",
            ),
        ],
    },
    // M8 (P11-T1): sequences.
    TableSpec {
        table: "sequences",
        key: "t.title || '@' || t.created_at",
        exclude: &["id"],
        map: &[],
    },
    TableSpec {
        table: "sequence_items",
        key: "(SELECT q.title || '@' || q.created_at FROM sequences q WHERE q.id = t.sequence_id) || '#' || t.position",
        exclude: &["id"],
        map: &[
            ("clip_id", CLIP_NAME),
            (
                "sequence_id",
                "(SELECT q.title || '@' || q.created_at FROM sequences q WHERE q.id = t.sequence_id)",
            ),
        ],
    },
    TableSpec {
        table: "saved_searches",
        key: "t.name || '@' || t.created_at",
        exclude: &["id"],
        map: &[],
    },
    TableSpec {
        table: "storage_log",
        key: "t.path || '/' || t.action || '@' || t.at",
        exclude: &["id"],
        map: &[
            ("clip_id", CLIP_NAME),
            (
                "file_id",
                "(SELECT f.path FROM clip_files f WHERE f.id = t.file_id)",
            ),
        ],
    },
];

const EVENT_KEY: &str = "(SELECT coalesce(e.local_date, '') || '@' || e.t_start_utc FROM events e WHERE e.id = t.event_id)";
const EVENT_CLIP_KEY: &str = "(SELECT coalesce(e.local_date, '') || '@' || e.t_start_utc FROM events e WHERE e.id = t.event_id) || '/' || (SELECT original_name FROM clips c WHERE c.id = t.clip_id)";

/// Vectors (M4), from `vec.*`: `table → (natural key of the row's segment/chunk → vector)`.
/// Rowids are segment/chunk ids, which differ for rows re-created after a restore.
pub async fn vectors(db: &Db) -> BTreeMap<String, BTreeMap<String, Vec<f32>>> {
    let tables: Vec<(String, String)> = sqlx::query_as("SELECT name, kind FROM vec.vec_tables")
        .fetch_all(db.pool())
        .await
        .unwrap();
    let mut out = BTreeMap::new();
    for (t, kind) in tables {
        let src = if kind == "transcript_chunk" {
            "transcript_chunks"
        } else {
            "segments"
        };
        let rows: Vec<(String, Vec<u8>)> = sqlx::query_as(&format!(
            "SELECT (SELECT original_name FROM clips c WHERE c.id = s.clip_id) || '@' || printf('%.3f', s.t0),
                    v.embedding
             FROM vec.{t} v JOIN main.{src} s ON s.id = v.rowid"
        ))
        .fetch_all(db.pool())
        .await
        .unwrap();
        let orphans: i64 = sqlx::query_scalar(&format!(
            "SELECT count(*) FROM vec.{t} WHERE rowid NOT IN (SELECT id FROM main.{src})"
        ))
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(orphans, 0, "{t}: vectors without a row");
        let m: BTreeMap<String, Vec<f32>> = rows
            .into_iter()
            .map(|(k, b)| {
                let v = b
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|x| f32::from_le_bytes(*x))
                    .collect();
                (k, v)
            })
            .collect();
        out.insert(t, m);
    }
    out
}

/// Compare two [`vectors`] results: same tables, same rows, each pair of vectors with a
/// cosine of at least 0.999 (vectors of a clip re-made after the restore come from a
/// re-encoded proxy). Returns readable differences.
pub fn compare_vectors(
    a: &BTreeMap<String, BTreeMap<String, Vec<f32>>>,
    b: &BTreeMap<String, BTreeMap<String, Vec<f32>>>,
) -> Vec<String> {
    let mut diffs = Vec::new();
    for (t, ra) in a {
        let Some(rb) = b.get(t) else {
            diffs.push(format!("vec.{t} missing after restore"));
            continue;
        };
        for (k, va) in ra {
            match rb.get(k) {
                None => diffs.push(format!("vec.{t}: {k} missing after restore")),
                Some(vb) => {
                    let cos: f32 = va.iter().zip(vb).map(|(x, y)| x * y).sum();
                    if va.len() != vb.len() || cos < 0.999 {
                        diffs.push(format!("vec.{t}: {k} differs (cosine {cos:.4})"));
                    }
                }
            }
        }
        for k in rb.keys() {
            if !ra.contains_key(k) {
                diffs.push(format!("vec.{t}: {k} appeared after restore"));
            }
        }
    }
    for t in b.keys() {
        if !a.contains_key(t) {
            diffs.push(format!("vec.{t} appeared after restore"));
        }
    }
    diffs
}

/// Caption hits for `q` as `(clip name, scene t0)`: segment_fts must answer the same after
/// a restore (M4).
pub async fn caption_hits(db: &Db, q: &str) -> Vec<(String, f64)> {
    sqlx::query_as(
        "SELECT c.original_name, s.t0 FROM segment_fts f
         JOIN segments s ON s.id = f.rowid JOIN clips c ON c.id = s.clip_id
         WHERE segment_fts MATCH ?1 ORDER BY c.original_name, s.t0",
    )
    .bind(q)
    .fetch_all(db.pool())
    .await
    .unwrap()
}

/// `key → row as JSON` for one table.
pub async fn table_rows(db: &Db, spec: &TableSpec) -> BTreeMap<String, serde_json::Value> {
    let cols = sqlx::query(&format!("PRAGMA table_info({})", spec.table))
        .fetch_all(db.pool())
        .await
        .unwrap();
    let mut parts = Vec::new();
    for c in cols {
        let name: String = c.get("name");
        let ty: String = c.get("type");
        if spec.exclude.contains(&name.as_str()) {
            continue;
        }
        let expr = match spec.map.iter().find(|(n, _)| *n == name) {
            Some((_, e)) => e.to_string(),
            None if ty.eq_ignore_ascii_case("BLOB") => format!("hex(t.{name})"),
            None => format!("t.{name}"),
        };
        parts.push(format!("'{name}', {expr}"));
    }
    let sql = format!(
        "SELECT {} AS k, json_object({}) AS j FROM {} t",
        spec.key,
        parts.join(", "),
        spec.table
    );
    let rows = sqlx::query(&sql).fetch_all(db.pool()).await.unwrap();
    let mut out = BTreeMap::new();
    for r in rows {
        let k: Option<String> = r.get("k");
        let j: String = r.get("j");
        let mut v: serde_json::Value = serde_json::from_str(&j).unwrap();
        if spec.table == "clip_raw_metadata" {
            normalize_raw_metadata(&mut v);
        }
        let k = k.unwrap_or_else(|| "<null key>".into());
        assert!(
            out.insert(k.clone(), v).is_none(),
            "{}: duplicate key {k}",
            spec.table
        );
    }
    out
}

/// Raw metadata of a clip re-ingested on restore (it was uploaded after the snapshot)
/// legitimately differs in where the file was read from: ExifTool's `System:` group
/// (directory, file access/creation times) and ffprobe's `filename`.
fn normalize_raw_metadata(v: &mut serde_json::Value) {
    let Some(s) = v.get_mut("json") else { return };
    let mut doc: serde_json::Value = match &*s {
        serde_json::Value::String(t) => serde_json::from_str(t).unwrap(),
        other => other.clone(),
    };
    if let Some(obj) = doc.get_mut("exiftool").and_then(|e| e.as_object_mut()) {
        obj.retain(|k, _| !k.starts_with("System:") && k != "SourceFile");
    }
    for key in ["ffprobe", "aac_ffprobe"] {
        if let Some(f) = doc
            .get_mut(key)
            .and_then(|f| f.get_mut("format"))
            .and_then(|f| f.as_object_mut())
        {
            f.remove("filename");
        }
    }
    *s = doc;
}

/// Compare every table in [`TABLES`]; returns readable differences.
pub async fn compare_dbs(src: &Db, dst: &Db) -> Vec<String> {
    let mut diffs = Vec::new();
    for spec in TABLES {
        let a = table_rows(src, spec).await;
        let b = table_rows(dst, spec).await;
        for (k, va) in &a {
            match b.get(k) {
                None => diffs.push(format!("{}: {k} missing after restore", spec.table)),
                Some(vb) if vb != va => {
                    let (oa, ob) = (va.as_object().unwrap(), vb.as_object().unwrap());
                    let cols: Vec<String> = oa
                        .keys()
                        .filter(|c| oa.get(*c) != ob.get(*c))
                        .map(|c| {
                            format!(
                                "{c}: {} → {}",
                                short(&oa[c]),
                                short(ob.get(c).unwrap_or(&serde_json::Value::Null))
                            )
                        })
                        .collect();
                    diffs.push(format!("{}: {k} differs: {}", spec.table, cols.join("; ")));
                }
                Some(_) => {}
            }
        }
        for k in b.keys() {
            if !a.contains_key(k) {
                diffs.push(format!("{}: {k} appeared after restore", spec.table));
            }
        }
    }
    diffs
}

fn short(v: &serde_json::Value) -> String {
    let s = v.to_string();
    if s.len() > 120 {
        format!("{}…", &s[..120])
    } else {
        s
    }
}

/// Full-text hits for `q` as `(clip name, line t0)`: the FTS index must answer the same
/// after a restore (M3).
pub async fn fts_hits(db: &Db, q: &str) -> Vec<(String, f64)> {
    sqlx::query_as(
        "SELECT c.original_name, l.t0 FROM transcript_fts f
         JOIN transcript_lines l ON l.id = f.rowid JOIN clips c ON c.id = l.clip_id
         WHERE transcript_fts MATCH ?1 ORDER BY c.original_name, l.t0",
    )
    .bind(q)
    .fetch_all(db.pool())
    .await
    .unwrap()
}

pub async fn table_counts(db: &Db) -> Vec<(&'static str, i64)> {
    let mut out = Vec::new();
    for spec in TABLES {
        let n: i64 = sqlx::query_scalar(&format!("SELECT count(*) FROM {}", spec.table))
            .fetch_one(db.pool())
            .await
            .unwrap();
        out.push((spec.table, n));
    }
    out
}
