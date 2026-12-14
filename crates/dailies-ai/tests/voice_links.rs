//! P4-T4 voice clusters and person links on planted embeddings (no models needed, so this
//! always runs in CI): incremental assignment, the in-clip cannot-link, the operator
//! suggestion and enrolment, naming a cluster, candidates below the threshold, a new card,
//! a `diarize` re-run (new track ids), a full re-cluster keeping ids, reject / merge and
//! their undo. The same flow on real embeddings of synthetic voices is in `voices.rs`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use dailies_ai::sherpa::normalize;
use dailies_ai::voices::{Actor, EnrolSource, PersonTarget, Voices, encode};
use dailies_core::{Db, Library};
use sqlx::Row;

async fn open(dir: &Path) -> (Library, Db) {
    let lib = Library::new(dir.join("lib"));
    lib.create_tree().unwrap();
    let db = Db::open(&lib).await.unwrap();
    (lib, db)
}

const DAY_MS: i64 = 24 * 3600 * 1000;

async fn add_clip(db: &Db, name: &str, start_utc: i64, setup: &str) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO clips (original_name, start_utc, audio_setup, duration_s, ingested_at)
         VALUES (?1, ?2, ?3, 20, 0) RETURNING id",
    )
    .bind(name)
    .bind(start_utc)
    .bind(setup)
    .fetch_one(db.pool())
    .await
    .unwrap()
}

/// A unit vector near `axis` (of 8 dims), nudged by `jitter` along another axis.
fn voice_vec(axis: usize, jitter: f32, k: usize) -> Vec<f32> {
    let mut v = vec![0.0f32; 8];
    v[axis] = 1.0;
    v[(axis + 1 + k % 3) % 8] += jitter;
    normalize(v)
}

async fn add_track(db: &Db, clip: i64, label: &str, emb: &[f32], speech: f64, level: f64) -> i64 {
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO speaker_tracks (clip_id, local_label, embedding, embedding_model, speech_s, level_db, pipeline_version)
         VALUES (?1, ?2, ?3, 'test-emb', ?4, ?5, 'planted') RETURNING id",
    )
    .bind(clip)
    .bind(label)
    .bind(encode(emb))
    .bind(speech)
    .bind(level)
    .fetch_one(db.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO speaker_turns (clip_id, speaker_track_id, t0, t1) VALUES (?1, ?2, 1.0, ?3)",
    )
    .bind(clip)
    .bind(id)
    .bind(1.0 + speech)
    .execute(db.pool())
    .await
    .unwrap();
    id
}

async fn cluster_of(db: &Db, track: i64) -> Option<i64> {
    sqlx::query_scalar("SELECT voice_cluster_id FROM speaker_tracks WHERE id = ?1")
        .bind(track)
        .fetch_one(db.pool())
        .await
        .unwrap()
}

async fn person_of(db: &Db, track: i64) -> Option<i64> {
    sqlx::query_scalar("SELECT person_id FROM speaker_tracks WHERE id = ?1")
        .bind(track)
        .fetch_one(db.pool())
        .await
        .unwrap()
}

async fn count(db: &Db, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(db.pool()).await.unwrap()
}

/// Three voices (axes 0, 1, 2) and a stranger (axis 5) over six clips of two voices each;
/// voice 0 is in most clips and the loudest (the operator). Returns (track, voice, clip).
async fn plant_library(db: &Db) -> Vec<(i64, usize, i64)> {
    let mut out = Vec::new();
    let layout: [&[usize]; 6] = [&[0, 1], &[0, 2], &[1, 2], &[0, 1], &[0, 5], &[0, 2]];
    for (c, voices) in layout.iter().enumerate() {
        let clip = add_clip(db, &format!("C{c}.MP4"), c as i64 * DAY_MS, "builtin").await;
        for (k, &v) in voices.iter().enumerate() {
            let emb = voice_vec(v, 0.25, c + k);
            let level = if v == 0 { -18.0 } else { -30.0 };
            let t = add_track(db, clip, &format!("Speaker {}", k + 1), &emb, 6.0, level).await;
            out.push((t, v, clip));
        }
    }
    out
}

#[tokio::test]
async fn clusters_are_incremental_and_links_are_undoable() {
    let dir = tempfile::tempdir().unwrap();
    let (_lib, db) = open(dir.path()).await;
    let voices = Voices::new(&Default::default());
    let tracks = plant_library(&db).await;
    let clips: BTreeSet<i64> = tracks.iter().map(|t| t.2).collect();
    for c in &clips {
        voices.process_clip(&db, *c).await.unwrap();
    }
    // One cluster per voice (the clip's two tracks never share one).
    let mut by_voice: BTreeMap<usize, BTreeSet<i64>> = BTreeMap::new();
    for (t, v, _) in &tracks {
        by_voice
            .entry(*v)
            .or_default()
            .insert(cluster_of(&db, *t).await.unwrap());
    }
    for (v, cs) in &by_voice {
        assert_eq!(cs.len(), 1, "voice {v} in clusters {cs:?}");
    }
    let all: BTreeSet<i64> = by_voice.values().flatten().copied().collect();
    assert_eq!(all.len(), 4, "four voices, four clusters");
    let first = |v: usize| *by_voice[&v].iter().next().unwrap();
    let (c0, c1, c2) = (first(0), first(1), first(2));

    // The operator is suggested from the voice alone (frequent, loud, built-in mic), and
    // only enrolled by an action.
    let s = voices
        .suggest_operator(&db)
        .await
        .unwrap()
        .expect("a suggestion");
    assert_eq!(s.cluster_id, c0, "{s:?}");
    assert_eq!(count(&db, "SELECT count(*) FROM people").await, 0);
    let op = voices
        .enrol_operator(
            &db,
            EnrolSource::Cluster(c0),
            PersonTarget::New { name: "Me".into() },
            Actor::Ui,
        )
        .await
        .unwrap();
    let me = op.person_id.unwrap();
    assert!(voices.suggest_operator(&db).await.unwrap().is_none());
    assert_eq!(
        count(&db, "SELECT count(*) FROM people WHERE is_operator = 1").await,
        1
    );
    for (t, v, _) in &tracks {
        assert_eq!(person_of(&db, *t).await == Some(me), *v == 0, "track {t}");
    }

    // Name voice 1's cluster: its tracks get the name, nothing else does.
    let named = voices
        .name_cluster(
            &db,
            c1,
            PersonTarget::New {
                name: "Priya".into(),
            },
            Actor::Ui,
        )
        .await
        .unwrap();
    let priya = named.person_id.unwrap();
    assert!(named.person_created && named.refs_added == 3, "{named:?}");
    for (t, v, _) in &tracks {
        let p = person_of(&db, *t).await;
        match v {
            0 => assert_eq!(p, Some(me)),
            1 => assert_eq!(p, Some(priya)),
            _ => assert_eq!(p, None, "voice {v} stays unknown"),
        }
    }
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM audit_log WHERE action LIKE 'voice.%'"
        )
        .await,
        2
    );
    let cl = voices.clusters(&db, 1).await.unwrap();
    let c1s = cl.iter().find(|c| c.cluster_id == c1).unwrap();
    assert_eq!(c1s.person_name.as_deref(), Some("Priya"));
    assert_eq!(c1s.assigned_tracks, 3);
    assert!(c1s.sample.is_some());

    // A new card a year later: incremental, same ids, the names follow.
    let clip = add_clip(&db, "N1.MP4", 400 * DAY_MS, "builtin").await;
    let a = add_track(&db, clip, "Speaker 1", &voice_vec(1, 0.3, 7), 5.0, -25.0).await;
    let b = add_track(&db, clip, "Speaker 2", &voice_vec(2, 0.3, 8), 5.0, -26.0).await;
    // A voice between Priya and someone new: a candidate, never a name.
    let mut mid = vec![0.0f32; 8];
    mid[1] = 0.55;
    mid[6] = 0.83;
    let m = add_track(&db, clip, "Speaker 3", &normalize(mid), 5.0, -26.0).await;
    let r = voices.process_clip(&db, clip).await.unwrap();
    assert!(!r.full_recluster, "{r:?}");
    assert_eq!(cluster_of(&db, a).await, Some(c1));
    assert_eq!(cluster_of(&db, b).await, Some(c2));
    assert_eq!(person_of(&db, a).await, Some(priya));
    assert_eq!(person_of(&db, b).await, None);
    assert_eq!(person_of(&db, m).await, None, "never below the threshold");
    let cands = voices.candidates(&db, m).await.unwrap();
    assert!(
        !cands.is_empty() && cands.iter().all(|c| !c.assigned && c.score < 0.6),
        "{cands:?}"
    );
    assert_eq!(cands[0].evidence["decision"], "below_threshold");
    let ca = voices.candidates(&db, a).await.unwrap();
    assert!(ca[0].assigned && ca[0].person_id == priya, "{ca:?}");
    assert_eq!(ca[0].evidence["decision"], "assigned");
    assert_eq!(ca[0].evidence["cluster_person"], true);

    // A diarize re-run re-makes the clip's tracks (new ids): links come back from refs.
    sqlx::query("DELETE FROM speaker_tracks WHERE clip_id = ?1")
        .bind(clip)
        .execute(db.pool())
        .await
        .unwrap();
    let a2 = add_track(&db, clip, "Speaker 1", &voice_vec(1, 0.3, 7), 5.0, -25.0).await;
    voices.process_clip(&db, clip).await.unwrap();
    assert_eq!(person_of(&db, a2).await, Some(priya));
    assert_eq!(cluster_of(&db, a2).await, Some(c1));

    // A full re-cluster is deterministic and keeps the ids.
    let snap = |db: Db| async move {
        sqlx::query_as::<_, (i64, Option<i64>, Option<i64>)>(
            "SELECT id, voice_cluster_id, person_id FROM speaker_tracks ORDER BY id",
        )
        .fetch_all(db.pool())
        .await
        .unwrap()
    };
    let before = snap(db.clone()).await;
    let rep = voices.recluster(&db).await.unwrap();
    assert_eq!(rep.len(), 1);
    assert_eq!(before, snap(db.clone()).await, "{rep:?}");

    // Reject one of Priya's tracks: it loses the name; undo brings it back.
    let t0 = tracks.iter().find(|t| t.1 == 1).unwrap().0;
    let rej = voices
        .reject_track(&db, t0, priya, Actor::Ui)
        .await
        .unwrap();
    assert_eq!(person_of(&db, t0).await, None);
    assert_eq!(
        voices.candidates(&db, t0).await.unwrap()[0].evidence["decision"],
        "negative"
    );
    voices.undo(&db, rej.audit_id, Actor::Ui).await.unwrap();
    assert_eq!(person_of(&db, t0).await, Some(priya));

    // Undo the naming: Priya's refs and the person go, her tracks are unknown again.
    voices.undo(&db, named.audit_id, Actor::Ui).await.unwrap();
    assert!(voices.undo(&db, named.audit_id, Actor::Ui).await.is_err());
    assert_eq!(
        count(
            &db,
            &format!("SELECT count(*) FROM people WHERE id = {priya}")
        )
        .await,
        0
    );
    for (t, v, _) in &tracks {
        assert_eq!(
            person_of(&db, *t).await,
            (*v == 0).then_some(me),
            "track {t}"
        );
    }
    assert_eq!(
        count(&db, "SELECT count(*) FROM audit_log WHERE action = 'undo'").await,
        2
    );

    // A manual merge and its undo.
    let mg = voices.merge_clusters(&db, c1, c2, Actor::Ui).await.unwrap();
    let t2 = tracks.iter().find(|t| t.1 == 2).unwrap().0;
    assert_eq!(cluster_of(&db, t2).await, Some(c1));
    voices.undo(&db, mg.audit_id, Actor::Ui).await.unwrap();
    assert_eq!(
        cluster_of(&db, t2).await,
        Some(c2),
        "split back under its old id"
    );
    let pv = voices.person_voice(&db, me).await.unwrap();
    assert!(pv.refs.len() >= 3 && pv.clusters == vec![c0], "{pv:?}");
}

#[tokio::test]
async fn short_tracks_never_start_clusters_and_stale_clusters_refresh() {
    let dir = tempfile::tempdir().unwrap();
    let (_lib, db) = open(dir.path()).await;
    let voices = Voices::new(&Default::default());
    let c = add_clip(&db, "A.MP4", 0, "builtin").await;
    let short = add_track(&db, c, "Speaker 1", &voice_vec(3, 0.1, 0), 0.8, -30.0).await;
    let long = add_track(&db, c, "Speaker 2", &voice_vec(4, 0.1, 0), 4.0, -30.0).await;
    voices.process_clip(&db, c).await.unwrap();
    assert_eq!(cluster_of(&db, short).await, None);
    let cl = cluster_of(&db, long).await.unwrap();
    // The clip is deleted: its cluster goes on the next run.
    sqlx::query("DELETE FROM clips WHERE id = ?1")
        .bind(c)
        .execute(db.pool())
        .await
        .unwrap();
    let c2 = add_clip(&db, "B.MP4", 0, "builtin").await;
    let t = add_track(&db, c2, "Speaker 1", &voice_vec(4, 0.1, 1), 4.0, -30.0).await;
    voices.process_clip(&db, c2).await.unwrap();
    assert_eq!(
        count(
            &db,
            &format!("SELECT count(*) FROM voice_clusters WHERE id = {cl}")
        )
        .await,
        0
    );
    assert!(cluster_of(&db, t).await.is_some());
    let row = sqlx::query("SELECT tracks, clips FROM voice_clusters")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!((row.get::<i64, _>(0), row.get::<i64, _>(1)), (1, 1));
}
