//! D78 in the service: deleting clips from the library.
//!
//! - `soft_delete_hides_everywhere_and_undo_restores`: a clip in Recently deleted is gone
//!   from the grid, the day view, search, People (cards, person page, face groups) and
//!   every MCP read tool, its collection and sequence items are hidden, it can't be
//!   curated; its files and rows are untouched; Undo and Restore bring it back, undoing
//!   the restore deletes it again. No MCP tool deletes or restores.
//! - `hard_delete_needs_the_typed_phrase_without_a_backup`: no backup connected → deleting
//!   the footage needs "delete N clips" typed back (wrong or missing → nothing happens);
//!   then exactly that clip's files go (a clip in the same day folder stays), its rows go,
//!   face and voice groups are recomputed (an emptied group disappears), collections and
//!   sequences drop the items, the tombstone stays, it's listed as not restorable.
//! - `reimport_skips_deleted_clips_and_import_anyway_brings_them_back` (ExifTool, ffprobe,
//!   ffmpeg): the fake card imported, one clip put in Recently deleted and one purged;
//!   importing the card again skips both and says so; "import anyway" brings the first
//!   back and copies the second's files from the card, verified byte for byte.

use std::path::{Path, PathBuf};
use std::time::Duration;

use dailies_core::Config;
use dailies_core::audit::Actor;
use dailies_core::sidecar::{self, Sidecar};
use dailies_service::trash::{self, TrashCtx};
use dailies_service::{Service, ServiceOptions, views};
use serde_json::{Value, json};

fn options(dir: &Path) -> ServiceOptions {
    let cfg_dir = dir.join("cfg");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::write(
        cfg_dir.join("config.toml"),
        format!(
            "library_root = {:?}\ntimezone = \"Asia/Taipei\"\n[ingest]\nauto_detect = false\n",
            dir.join("lib").to_str().unwrap()
        ),
    )
    .unwrap();
    let mut o = ServiceOptions::new(cfg_dir);
    o.http_port = Some(0);
    o
}

async fn n(svc: &Service, sql: &str) -> i64 {
    sqlx::query_scalar(sql)
        .fetch_one(svc.db().pool())
        .await
        .unwrap()
}

async fn exec(svc: &Service, sql: &str) {
    sqlx::query(sql).execute(svc.db().pool()).await.unwrap();
}

fn emb(v: &[f32]) -> Vec<u8> {
    dailies_ai::voices::encode(v)
}

/// A synthetic clip on 2026-11-21 with an original on disk (shared day folder), a proxy,
/// a sprite, face crops, a transcript line, a caption, a face track of `person` in
/// `face_cluster` and a speaker track in `voice_cluster`.
async fn plant_clip(
    svc: &Service,
    name: &str,
    hour: i64,
    words: &str,
    person: i64,
    face_cluster: i64,
    voice_cluster: i64,
) -> i64 {
    let db = svc.db().pool();
    let start = 1_795_219_200_000 + hour * 3_600_000; // 2026-11-21 (UTC+8 day)
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO clips (original_name, start_utc, tz_offset_min, local_date, duration_s, ingested_at)
         VALUES (?1, ?2, 480, '2026-11-21', 12.0, 0) RETURNING id",
    )
    .bind(format!("{name}.MP4"))
    .bind(start)
    .fetch_one(db)
    .await
    .unwrap();
    let lib = svc.library();
    let rel = format!("originals/2026/2026-11-21/{name}.MP4");
    let p = lib.join_relative(&rel).unwrap();
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(&p, format!("original bytes of {name}")).unwrap();
    std::fs::write(lib.proxy_path(id), b"proxy").unwrap();
    std::fs::write(lib.thumb_path(id), b"sprite").unwrap();
    std::fs::create_dir_all(lib.frames_dir(id).join("faces")).unwrap();
    std::fs::write(lib.frames_dir(id).join("faces").join("1.jpg"), b"face").unwrap();
    for (role, path, size) in [
        (
            "original",
            rel.clone(),
            std::fs::metadata(&p).unwrap().len() as i64,
        ),
        ("proxy", format!("proxies/{id}.mp4"), 5),
    ] {
        sqlx::query(
            "INSERT INTO clip_files (clip_id, role, name, path, size, mtime, xxh3, md5, local_state)
             VALUES (?1, ?2, ?3, ?4, ?5, 0, 'x', 'm', 'present')",
        )
        .bind(id)
        .bind(role)
        .bind(path.rsplit('/').next().unwrap())
        .bind(&path)
        .bind(size)
        .execute(db)
        .await
        .unwrap();
    }
    sqlx::query(
        "INSERT INTO transcript_lines (clip_id, t0, t1, text, low_conf, pipeline_version) VALUES (?1, 1, 3, ?2, 0, 'v')",
    )
    .bind(id)
    .bind(words)
    .execute(db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO segments (clip_id, idx, t0, t1, kind, caption, notable, pipeline_version)
         VALUES (?1, 0, 0, 12, 'scene', ?2, 1, 'v')",
    )
    .bind(id)
    .bind(format!("a scene: {words}"))
    .execute(db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO face_tracks (clip_id, t0, t1, detections, embedded, max_w, quality, embedding_mean, embedding_model,
                                  cluster_id, cluster_sim, person_id, person_source, pipeline_version)
         VALUES (?1, 0, 5, 10, 5, 90, 0.9, ?2, 'arcface', ?3, 1.0, ?4, 'face', 'v')",
    )
    .bind(id)
    .bind(emb(&[1.0, 0.0, 0.0]))
    .bind(face_cluster)
    .bind(person)
    .execute(db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO speaker_tracks (clip_id, local_label, embedding, embedding_model, speech_s, voice_cluster_id, pipeline_version)
         VALUES (?1, 'Speaker 1', ?2, 'eres2net', 3.0, ?3, 'v')",
    )
    .bind(id)
    .bind(emb(&[0.0, 1.0, 0.0]))
    .bind(voice_cluster)
    .execute(db)
    .await
    .unwrap();
    id
}

async fn plant_cluster(svc: &Service, table: &str, model: &str, tracks: i64) -> i64 {
    sqlx::query_scalar(&format!(
        "INSERT INTO {table} (embedding_model, centroid, tracks, clips, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?3, 0, 0) RETURNING id"
    ))
    .bind(model)
    .bind(emb(&[1.0, 0.0, 0.0]))
    .bind(tracks)
    .fetch_one(svc.db().pool())
    .await
    .unwrap()
}

struct Planted {
    a: i64,
    b: i64,
    person: i64,
    face_cluster: i64,
    voice_a: i64,
    voice_b: i64,
    collection: i64,
    sequence: i64,
}

async fn plant(svc: &Service) -> Planted {
    let person: i64 =
        sqlx::query_scalar("INSERT INTO people (name, created_at) VALUES ('Nora', 0) RETURNING id")
            .fetch_one(svc.db().pool())
            .await
            .unwrap();
    let face_cluster = plant_cluster(svc, "face_clusters", "arcface", 2).await;
    let voice_a = plant_cluster(svc, "voice_clusters", "eres2net", 1).await;
    let voice_b = plant_cluster(svc, "voice_clusters", "eres2net", 1).await;
    let a = plant_clip(
        svc,
        "DJI_A",
        1,
        "the giraffe ate my sandwich",
        person,
        face_cluster,
        voice_a,
    )
    .await;
    let b = plant_clip(
        svc,
        "DJI_B",
        2,
        "a quiet walk by the river",
        person,
        face_cluster,
        voice_b,
    )
    .await;
    let ev: i64 = sqlx::query_scalar(
        "INSERT INTO events (title, summary, t_start_utc, t_end_utc, local_date) VALUES ('Zoo', 's', 0, 1, '2026-11-21') RETURNING id",
    )
    .fetch_one(svc.db().pool())
    .await
    .unwrap();
    exec(
        svc,
        &format!("INSERT INTO event_clips (event_id, clip_id) VALUES ({ev}, {a}), ({ev}, {b})"),
    )
    .await;
    sqlx::query("INSERT INTO days (date, summary, highlights_json) VALUES ('2026-11-21', 'A day', ?1)")
        .bind(json!([{"clip_id": a, "t0": 0.0, "t1": 5.0, "caption": "giraffe", "reason": "notable"}, {"clip_id": b, "t0": 0.0, "t1": 5.0, "caption": "river", "reason": "notable"}]).to_string())
        .execute(svc.db().pool())
        .await
        .unwrap();
    let db = svc.db();
    let (collection, _) = dailies_core::curation::create_collection(db, "Picks", Actor::Ui)
        .await
        .unwrap();
    dailies_core::curation::add_to_collection(
        db,
        collection,
        &[a, b].map(|clip_id| dailies_core::curation::ItemRange {
            clip_id,
            t0: None,
            t1: None,
        }),
        Actor::Ui,
    )
    .await
    .unwrap();
    let (sequence, _) = dailies_core::sequences::create_sequence(db, "Cut", None, Actor::Ui)
        .await
        .unwrap();
    dailies_core::sequences::add_items(
        db,
        sequence,
        &[a, b].map(|clip_id| dailies_core::sequences::NewItem {
            clip_id,
            t0: None,
            t1: None,
            note: None,
        }),
        None,
        Actor::Ui,
    )
    .await
    .unwrap();
    dailies_core::curation::tag_clips(db, &[a], &["zoo".into()], Actor::Ui)
        .await
        .unwrap();
    Planted {
        a,
        b,
        person,
        face_cluster,
        voice_a,
        voice_b,
        collection,
        sequence,
    }
}

/// MCP over the local HTTP endpoint (JSON-RPC).
struct Mcp {
    client: reqwest::Client,
    url: String,
    token: String,
}

impl Mcp {
    async fn new(svc: &Service) -> Mcp {
        let m = Mcp {
            client: reqwest::Client::builder().no_proxy().build().unwrap(),
            url: svc.mcp_url(),
            token: svc.api_token().to_owned(),
        };
        m.rpc(
            "initialize",
            json!({"protocolVersion": "2025-06-18", "capabilities": {},
                   "clientInfo": {"name": "test", "version": "1"}}),
        )
        .await;
        m
    }

    async fn rpc(&self, method: &str, params: Value) -> Value {
        let v: Value = self
            .client
            .post(&self.url)
            .bearer_auth(&self.token)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .header("MCP-Protocol-Version", "2025-06-18")
            .body(
                json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).to_string(),
            )
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(v.get("error").is_none(), "{method}: {v}");
        v["result"].clone()
    }

    /// `(is_error, parsed first text block)`.
    async fn call(&self, tool: &str, args: Value) -> (bool, Value) {
        let r = self
            .rpc("tools/call", json!({"name": tool, "arguments": args}))
            .await;
        let text = r["content"][0]["text"].as_str().unwrap_or_default();
        (
            r["isError"].as_bool().unwrap_or(false),
            serde_json::from_str(text).unwrap_or_else(|_| json!(text)),
        )
    }
}

fn ids(v: &Value, key: &str) -> Vec<i64> {
    v[key]
        .as_array()
        .map(|a| a.iter().filter_map(|x| x["clip_id"].as_i64()).collect())
        .unwrap_or_default()
}

/// What every reader shows for the planted day, as `(where, clip ids)` pairs.
async fn visible(svc: &Service, mcp: &Mcp, p: &Planted) -> Vec<(&'static str, Vec<i64>)> {
    let mut out = Vec::new();
    let mut grid: Vec<i64> = views::library(svc.db(), "")
        .await
        .unwrap()
        .iter()
        .map(|c| c.id)
        .collect();
    grid.sort();
    out.push(("grid", grid));
    let day = views::day(svc.db(), "", "2026-11-21").await.unwrap();
    out.push(("day clips", day.clips.iter().map(|c| c.id).collect()));
    let mut lines: Vec<i64> = day.lines.iter().map(|l| l.clip_id).collect();
    lines.dedup();
    out.push(("day lines", lines));
    out.push((
        "day highlights",
        day.highlights.iter().map(|h| h.clip_id).collect(),
    ));
    let found: Vec<i64> = svc
        .search(&dailies_search::SearchRequest::new("giraffe"))
        .await
        .unwrap()
        .moments
        .iter()
        .map(|m| m.clip_id)
        .collect();
    out.push(("search giraffe", found));
    let page = svc
        .people()
        .person(svc.db(), p.person)
        .await
        .unwrap()
        .unwrap();
    out.push((
        "person appearances",
        page.appearances.iter().map(|a| a.clip_id).collect(),
    ));
    out.push((
        "person faces",
        page.faces.iter().map(|f| f.clip_id).collect(),
    ));
    let members = svc
        .people()
        .faces
        .cluster_members(svc.db(), p.face_cluster)
        .await
        .unwrap();
    out.push(("face group", members.iter().map(|f| f.clip_id).collect()));
    let (_, v) = mcp.call("list_clips", json!({})).await;
    out.push(("mcp list_clips", ids(&v, "clips")));
    let (_, v) = mcp.call("get_day", json!({"date": "2026-11-21"})).await;
    out.push(("mcp get_day", ids(&v, "clips")));
    let (_, v) = mcp.call("search", json!({"query": "giraffe"})).await;
    out.push(("mcp search", ids(&v, "moments")));
    let (_, v) = mcp
        .call("get_collection", json!({"collection_id": p.collection}))
        .await;
    out.push(("mcp collection", ids(&v, "items")));
    let (_, v) = mcp
        .call("get_sequence", json!({"sequence_id": p.sequence}))
        .await;
    out.push(("mcp sequence", ids(&v, "items")));
    let (_, v) = mcp.call("get_person", json!({"id": p.person})).await;
    out.push(("mcp person", ids(&v, "appearances")));
    out
}

#[tokio::test(flavor = "multi_thread")]
async fn soft_delete_hides_everywhere_and_undo_restores() {
    let dir = tempfile::tempdir().unwrap();
    let svc = Service::start(options(dir.path())).await.unwrap();
    let p = plant(&svc).await;
    let cx = TrashCtx::of(&svc);
    let mcp = Mcp::new(&svc).await;

    let before = visible(&svc, &mcp, &p).await;
    for (what, v) in &before {
        if *what == "search giraffe" || *what == "mcp search" {
            assert_eq!(v, &vec![p.a], "{what}");
        } else {
            assert!(v.contains(&p.a) && v.contains(&p.b), "{what}: {v:?}");
        }
    }
    // No MCP tool deletes or restores clips (D60).
    let tools = mcp.rpc("tools/list", json!({})).await;
    for t in tools["tools"].as_array().unwrap() {
        let name = t["name"].as_str().unwrap();
        assert!(
            !["delete", "restore", "purge", "trash"]
                .iter()
                .any(|w| name.contains(w)),
            "{name}"
        );
    }
    let (err, _) = mcp.call("get_clip", json!({"clip_id": p.a})).await;
    assert!(!err);
    let files_before = n(&svc, "SELECT count(*) FROM clip_files").await;

    // Soft delete A.
    let out = trash::delete(&cx, &[p.a], false, None, Actor::Ui)
        .await
        .unwrap();
    assert_eq!(out.deleted, vec![p.a]);
    assert!(out.purged.is_empty());
    let audit = out.audit_id.expect("undoable");
    let after = visible(&svc, &mcp, &p).await;
    for (what, v) in &after {
        assert!(
            !v.contains(&p.a),
            "{what} still shows the deleted clip: {v:?}"
        );
        if *what != "search giraffe" && *what != "mcp search" {
            assert!(v.contains(&p.b), "{what} lost the other clip: {v:?}");
        }
    }
    let (err, _) = mcp.call("get_clip", json!({"clip_id": p.a})).await;
    assert!(err, "MCP get_clip returns a deleted clip");
    let (err, _) = mcp.call("get_transcript", json!({"clip_id": p.a})).await;
    assert!(err);
    let (_, v) = mcp.call("list_people", json!({})).await;
    let nora = v["people"]
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["person_id"] == p.person)
        .unwrap()
        .clone();
    assert_eq!(nora["clips"], 1, "{nora}");
    let card = svc.people().overview(svc.db()).await.unwrap();
    assert_eq!(
        card.people
            .iter()
            .find(|c| c.person_id == p.person)
            .unwrap()
            .clips,
        1
    );
    // An unnamed voice group whose only member is in the bin is hidden from People.
    let vc: Vec<i64> = svc
        .voices()
        .clusters(svc.db(), 1)
        .await
        .unwrap()
        .iter()
        .map(|c| c.cluster_id)
        .collect();
    assert!(
        !vc.contains(&p.voice_a) && vc.contains(&p.voice_b),
        "{vc:?}"
    );
    // It can't be tagged (or added anywhere) while deleted.
    assert!(
        dailies_core::curation::tag_clips(svc.db(), &[p.a], &["x".into()], Actor::Mcp)
            .await
            .is_err()
    );
    let (err, _) = mcp
        .call("tag_clip", json!({"clip_ids": [p.a], "tags": ["x"]}))
        .await;
    assert!(err);
    // Nothing was touched on disk or in the rows.
    assert_eq!(
        n(&svc, "SELECT count(*) FROM clip_files").await,
        files_before
    );
    assert!(svc.library().proxy_path(p.a).is_file());
    assert_eq!(
        n(
            &svc,
            &format!("SELECT count(*) FROM segments WHERE clip_id = {}", p.a)
        )
        .await,
        1
    );
    // Recently deleted lists it, restorable, with its thumbnail data.
    let del = trash::list_deleted(&cx).await.unwrap();
    assert_eq!(del.len(), 1);
    assert_eq!(del[0].clip.id, p.a);
    assert!(del[0].restorable && !del[0].restore_needs_download);

    // Undo brings it back everywhere.
    svc.undo(audit, Actor::Ui).await.unwrap();
    assert_eq!(visible(&svc, &mcp, &p).await, before);
    assert!(trash::list_deleted(&cx).await.unwrap().is_empty());

    // Delete again, restore from Recently deleted, undo the restore (back in the bin).
    trash::delete(&cx, &[p.a, p.b], false, None, Actor::Ui)
        .await
        .unwrap();
    assert!(views::library(svc.db(), "").await.unwrap().is_empty());
    let r = trash::restore(&cx, &[p.a], Actor::Ui).await.unwrap();
    assert_eq!(r.restored, vec![p.a]);
    assert!(r.from_backup.is_empty());
    let lib: Vec<i64> = views::library(svc.db(), "")
        .await
        .unwrap()
        .iter()
        .map(|c| c.id)
        .collect();
    assert_eq!(lib, vec![p.a]);
    svc.undo(r.audit_id.unwrap(), Actor::Ui).await.unwrap();
    assert!(views::library(svc.db(), "").await.unwrap().is_empty());
    // MCP can't undo the app's delete (only its own changes).
    let (err, _) = mcp.call("undo", json!({"audit_id": audit})).await;
    assert!(err);
    // The delete shows in the change history.
    let (_, rows) = dailies_mcp::changes::list(svc.db(), None, 20, 0)
        .await
        .unwrap();
    assert!(rows.iter().any(|r| r.action == "clip.delete" && r.undoable));
    svc.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn hard_delete_needs_the_typed_phrase_without_a_backup() {
    let dir = tempfile::tempdir().unwrap();
    let svc = Service::start(options(dir.path())).await.unwrap();
    let p = plant(&svc).await;
    let cx = TrashCtx::of(&svc);
    let lib = svc.library().clone();
    let a_orig = lib
        .join_relative("originals/2026/2026-11-21/DJI_A.MP4")
        .unwrap();
    let b_orig = lib
        .join_relative("originals/2026/2026-11-21/DJI_B.MP4")
        .unwrap();

    let plan = trash::plan(&cx, &[p.a], true).await.unwrap();
    assert!(!plan.backup_connected);
    assert_eq!(plan.unbacked, vec![p.a]);
    assert_eq!(plan.confirm_phrase.as_deref(), Some("delete 1 clip"));
    assert!(plan.frees_bytes > 0);
    // A soft-delete plan asks for nothing.
    let soft = trash::plan(&cx, &[p.a, p.b], false).await.unwrap();
    assert!(soft.confirm_phrase.is_none());

    // No phrase, a wrong one: refused, nothing changed.
    for typed in [None, Some("delete"), Some("delete 2 clips")] {
        let e = trash::delete(&cx, &[p.a], true, typed, Actor::Ui).await;
        assert!(e.is_err(), "{typed:?}");
        assert!(format!("{:#}", e.unwrap_err()).contains("only copy"));
        assert!(a_orig.is_file());
        assert_eq!(
            dailies_core::trash::state(svc.db(), p.a).await.unwrap(),
            Some(dailies_core::trash::ClipState::Live)
        );
    }
    // Typed (case and spaces don't matter).
    let out = trash::delete(&cx, &[p.a], true, Some("  Delete 1 CLIP "), Actor::Ui)
        .await
        .unwrap();
    assert_eq!(out.purged, vec![p.a], "{out:?}");
    assert!(out.deleted.is_empty());
    assert!(out.freed_bytes > 0);

    // Exactly A's files went; B in the same day folder stays.
    assert!(!a_orig.exists());
    assert!(!lib.proxy_path(p.a).exists());
    assert!(!lib.thumb_path(p.a).exists());
    assert!(!lib.frames_dir(p.a).exists());
    assert!(b_orig.is_file());
    assert!(lib.proxy_path(p.b).is_file());
    assert!(lib.thumb_path(p.b).is_file());
    assert!(lib.frames_dir(p.b).join("faces").join("1.jpg").is_file());
    // Tombstone: the row and its original (missing: there was no backup).
    assert_eq!(
        n(
            &svc,
            &format!(
                "SELECT count(*) FROM clips WHERE id = {} AND deleted_state = 'purged'",
                p.a
            )
        )
        .await,
        1
    );
    assert_eq!(
        n(&svc, &format!("SELECT count(*) FROM clip_files WHERE clip_id = {} AND role = 'original' AND local_state = 'missing'", p.a)).await,
        1
    );
    // Derived rows, collection and sequence items, tags gone; B's stay.
    for t in [
        "transcript_lines",
        "segments",
        "face_tracks",
        "speaker_tracks",
        "collection_items",
        "sequence_items",
        "clip_tags",
        "event_clips",
    ] {
        assert_eq!(
            n(
                &svc,
                &format!("SELECT count(*) FROM {t} WHERE clip_id = {}", p.a)
            )
            .await,
            0,
            "{t}"
        );
    }
    let (_, items) = dailies_core::sequences::sequence(svc.db(), p.sequence)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        items.iter().map(|i| i.clip_id).collect::<Vec<_>>(),
        vec![p.b]
    );
    let (_, items) = dailies_core::curation::collection(svc.db(), p.collection)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        items.iter().map(|i| i.clip_id).collect::<Vec<_>>(),
        vec![p.b]
    );
    // Groups recomputed: the face group has one member left, the voice group of A is gone.
    let (tracks, clips): (i64, i64) =
        sqlx::query_as("SELECT tracks, clips FROM face_clusters WHERE id = ?1")
            .bind(p.face_cluster)
            .fetch_one(svc.db().pool())
            .await
            .unwrap();
    assert_eq!((tracks, clips), (1, 1));
    assert_eq!(
        n(
            &svc,
            &format!(
                "SELECT count(*) FROM voice_clusters WHERE id = {}",
                p.voice_a
            )
        )
        .await,
        0
    );
    assert_eq!(
        n(
            &svc,
            &format!("SELECT tracks FROM voice_clusters WHERE id = {}", p.voice_b)
        )
        .await,
        1
    );
    // Audited (not undoable) and logged per file.
    let (_, rows) = dailies_mcp::changes::list(svc.db(), None, 20, 0)
        .await
        .unwrap();
    let purge = rows.iter().find(|r| r.action == "clip.purge").unwrap();
    assert!(!purge.undoable);
    assert!(svc.undo(purge.audit_id, Actor::Ui).await.is_err());
    assert!(
        n(
            &svc,
            &format!(
                "SELECT count(*) FROM storage_log WHERE action = 'delete' AND clip_id = {}",
                p.a
            )
        )
        .await
            >= 4
    );
    // Recently deleted: footage deleted, no backup → not restorable from here.
    let del = trash::list_deleted(&cx).await.unwrap();
    assert_eq!(del.len(), 1);
    assert_eq!(del[0].deleted_state, dailies_core::trash::ClipState::Purged);
    assert!(!del[0].restorable);
    let r = trash::restore(&cx, &[p.a], Actor::Ui).await.unwrap();
    assert!(r.restored.is_empty() && r.failed.len() == 1, "{r:?}");

    // Over the local API the same refusal holds (409), and nothing is deleted.
    let c = reqwest::Client::builder().no_proxy().build().unwrap();
    let resp = c
        .post(format!("{}/clips/delete", svc.base_url()))
        .bearer_auth(svc.api_token())
        .json(&json!({"clips": [p.b], "purge": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 409);
    assert!(b_orig.is_file());
    let resp = c
        .get(format!("{}/clips/deleted", svc.base_url()))
        .bearer_auth(svc.api_token())
        .send()
        .await
        .unwrap();
    let v: Value = resp.json().await.unwrap();
    assert_eq!(v.as_array().unwrap().len(), 1);
    assert_eq!(v[0]["deletedState"], "purged");
    svc.shutdown().await;
}

fn have_tools() -> bool {
    let c = Config::default();
    [Sidecar::ExifTool, Sidecar::Ffprobe, Sidecar::Ffmpeg]
        .iter()
        .all(|s| sidecar::locate(*s, &c).is_ok())
}

fn fake_card() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../dailies-ingest/tests/fixtures/fake-card")
}

#[tokio::test(flavor = "multi_thread")]
async fn reimport_skips_deleted_clips_and_import_anyway_brings_them_back() {
    if !have_tools() {
        eprintln!("exiftool/ffprobe/ffmpeg not found; skipping");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let svc = Service::start(options(dir.path())).await.unwrap();
    let card = fake_card();
    let first = svc.ingest().ingest_path(&card, false).await.unwrap();
    assert_eq!(first.state, "done");
    svc.scheduler()
        .wait_idle(Duration::from_secs(600))
        .await
        .unwrap();
    let ids = first.new_clip_ids.clone();
    assert!(ids.len() >= 2);
    let (x, y) = (ids[0], ids[1]);
    let cx = TrashCtx::of(&svc);
    trash::delete(&cx, &[x], false, None, Actor::Ui)
        .await
        .unwrap();
    let out = trash::delete(&cx, &[y], true, Some("delete 1 clip"), Actor::Ui)
        .await
        .unwrap();
    assert_eq!(out.purged, vec![y], "{out:?}");
    let (y_path, y_xxh3): (String, String) = sqlx::query_as(
        "SELECT path, xxh3 FROM clip_files WHERE clip_id = ?1 AND role = 'original'",
    )
    .bind(y)
    .fetch_one(svc.db().pool())
    .await
    .unwrap();
    let clips_before = n(&svc, "SELECT count(*) FROM clips").await;

    // The same card again: both skipped and reported, nothing re-added.
    let again = svc.ingest().ingest_path(&card, false).await.unwrap();
    assert_eq!(again.clips_new, 0, "{again:?}");
    assert_eq!(again.clips_deleted_skipped, 2, "{again:?}");
    let mut skipped = again.deleted_skipped_ids.clone();
    skipped.sort();
    assert_eq!(skipped, vec![x.min(y), x.max(y)]);
    assert_eq!(n(&svc, "SELECT count(*) FROM clips").await, clips_before);
    assert!(!svc.library().join_relative(&y_path).unwrap().exists());
    // Hashing every file ("verify card fully") finds them too.
    let full = svc.ingest().ingest_path(&card, true).await.unwrap();
    assert_eq!(full.clips_deleted_skipped, 2, "{full:?}");
    assert_eq!(full.clips_new, 0);

    // Import anyway: X back as it was, Y's original copied from the card and verified.
    let rx = svc.ingest().request_with(&card, false, true).unwrap();
    let anyway = rx.await.unwrap().unwrap();
    assert_eq!(anyway.clips_undeleted, 2, "{anyway:?}");
    assert_eq!(anyway.clips_deleted_skipped, 0);
    assert_eq!(anyway.clips_new, 0);
    for c in [x, y] {
        assert_eq!(
            dailies_core::trash::state(svc.db(), c).await.unwrap(),
            Some(dailies_core::trash::ClipState::Live)
        );
    }
    let p = svc.library().join_relative(&y_path).unwrap();
    let (h, _) = dailies_ingest::copy::xxh3_file(&p).unwrap();
    assert_eq!(h, y_xxh3, "restored byte for byte");
    assert_eq!(
        n(&svc, &format!("SELECT count(*) FROM storage_log WHERE action = 'restore' AND clip_id = {y}")).await,
        n(&svc, &format!("SELECT count(*) FROM clip_files WHERE clip_id = {y} AND local_state = 'present' AND role NOT IN ('proxy', 'audio')")).await
    );
    // Y is processed again (its proxy and thumbnails come back).
    svc.scheduler()
        .wait_idle(Duration::from_secs(600))
        .await
        .unwrap();
    assert!(svc.library().proxy_path(y).is_file() || svc.library().thumb_path(y).is_file());
    let grid: Vec<i64> = views::library(svc.db(), "")
        .await
        .unwrap()
        .iter()
        .map(|c| c.id)
        .collect();
    assert!(grid.contains(&x) && grid.contains(&y));
    svc.shutdown().await;
}
