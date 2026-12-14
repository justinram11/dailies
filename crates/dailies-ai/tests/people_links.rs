//! Phase 6 faces, people and joint identity on planted embeddings (no models needed, so this
//! always runs in CI): incremental face clusters with the "two faces on screen are two
//! people" rule, naming once and the name reaching every face of the cluster, strangers,
//! photos and tiny faces never named, a child growing up (a new appearance confirmed),
//! merge / split / ignore / hide and their undo, face–voice link questions from lip and mic
//! evidence, the camera operator never linked to whoever they film, confirming a link so
//! the voice off camera is named too, person merge and rename, and "forget this person".

use std::path::Path;

use dailies_ai::faces::{Faces, People, joint};
use dailies_ai::sherpa::normalize;
use dailies_ai::voices::{Actor, EnrolSource, PersonTarget, Voices, encode};
use dailies_core::{Db, Library};

async fn open(dir: &Path) -> (Library, Db) {
    let lib = Library::new(dir.join("lib"));
    lib.create_tree().unwrap();
    let db = Db::open(&lib).await.unwrap();
    (lib, db)
}

const DAY_MS: i64 = 24 * 3600 * 1000;

async fn add_clip(db: &Db, name: &str, day: i64, setup: &str) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO clips (original_name, start_utc, local_date, audio_setup, duration_s, ingested_at)
         VALUES (?1, ?2, ?3, ?4, 30, 0) RETURNING id",
    )
    .bind(name)
    .bind(day * DAY_MS)
    .bind(format!("2026-01-{:02}", 1 + day % 28))
    .bind(setup)
    .fetch_one(db.pool())
    .await
    .unwrap()
}

/// A unit vector of 16 dims near `axis`, nudged by `jitter` along another axis.
fn face_vec(axis: usize, jitter: f32, k: usize) -> Vec<f32> {
    let mut v = vec![0.0f32; 16];
    v[axis] = 1.0;
    v[(axis + 3 + k % 4) % 16] += jitter;
    normalize(v)
}

#[derive(Default, Clone)]
struct Face {
    quality: f64,
    small: bool,
    suspect: Option<&'static str>,
    /// Mouth activity per 0.5 s sample over [t0, t1): high inside `talks`, low outside.
    talks: Vec<(f64, f64)>,
}

async fn add_face(db: &Db, clip: i64, t0: f64, t1: f64, emb: Option<&[f32]>, f: Face) -> i64 {
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO face_tracks (clip_id, t0, t1, detections, embedded, max_w, quality, small, suspect,
            best_t, best_frame, best_bbox, embedding_mean, embedding_model, pipeline_version)
         VALUES (?1, ?2, ?3, 4, 4, ?4, ?5, ?6, ?7, ?2, 0, '[100,100,120,140]', ?8, ?9, 'planted') RETURNING id",
    )
    .bind(clip)
    .bind(t0)
    .bind(t1)
    .bind(if f.small { 20.0 } else { 120.0 })
    .bind(if f.quality > 0.0 { f.quality } else { 0.7 })
    .bind(f.small as i64)
    .bind(f.suspect)
    .bind(emb.map(encode))
    .bind(emb.map(|_| "test-face"))
    .fetch_one(db.pool())
    .await
    .unwrap();
    let mut t = t0 + 0.25;
    let mut k = 0;
    while t < t1 {
        let talking = f.talks.iter().any(|(a, b)| t >= *a && t < *b);
        let m = if talking {
            9.0 + (k % 3) as f64
        } else {
            1.0 + (k % 2) as f64 * 0.5
        };
        sqlx::query(
            "INSERT INTO face_detections (track_id, t, frame, bbox, score, quality, mouth)
             VALUES (?1, ?2, 0, '[100,100,120,140]', 0.8, 0.7, ?3)",
        )
        .bind(id)
        .bind(t)
        .bind(m)
        .execute(db.pool())
        .await
        .unwrap();
        t += 0.5;
        k += 1;
    }
    id
}

/// A speaker track with turns `turns`; `channel` makes it close-miked.
async fn add_voice(
    db: &Db,
    clip: i64,
    label: &str,
    emb: &[f32],
    turns: &[(f64, f64)],
    channel: Option<i64>,
) -> i64 {
    let speech: f64 = turns.iter().map(|(a, b)| b - a).sum();
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO speaker_tracks (clip_id, local_label, embedding, embedding_model, speech_s, level_db, channel, pipeline_version)
         VALUES (?1, ?2, ?3, 'test-voice', ?4, -20, ?5, 'planted') RETURNING id",
    )
    .bind(clip)
    .bind(label)
    .bind(encode(emb))
    .bind(speech)
    .bind(channel)
    .fetch_one(db.pool())
    .await
    .unwrap();
    for (a, b) in turns {
        sqlx::query(
            "INSERT INTO speaker_turns (clip_id, speaker_track_id, t0, t1) VALUES (?1, ?2, ?3, ?4)",
        )
        .bind(clip)
        .bind(id)
        .bind(a)
        .bind(b)
        .execute(db.pool())
        .await
        .unwrap();
    }
    id
}

async fn person_of(db: &Db, face: i64) -> Option<i64> {
    sqlx::query_scalar("SELECT person_id FROM face_tracks WHERE id = ?1")
        .bind(face)
        .fetch_one(db.pool())
        .await
        .unwrap()
}

async fn cluster_of(db: &Db, face: i64) -> Option<i64> {
    sqlx::query_scalar("SELECT cluster_id FROM face_tracks WHERE id = ?1")
        .bind(face)
        .fetch_one(db.pool())
        .await
        .unwrap()
}

async fn count(db: &Db, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(db.pool()).await.unwrap()
}

#[tokio::test]
async fn faces_people_and_links() {
    let dir = tempfile::tempdir().unwrap();
    let (lib, db) = open(dir.path()).await;
    let voices = Voices::new(&Default::default());
    let faces = Faces::new(&Default::default());
    let people = People::new(faces.clone(), voices.clone());

    // Nora (axis 0) and Leo (axis 1) together in clips 0..4, Nora alone in 4..6; a stranger
    // (axis 9) once; Nora's photo on a shelf (suspect); a face too small to embed.
    let mut nora = Vec::new();
    let mut leo: Vec<i64> = Vec::new();
    let mut clips = Vec::new();
    for c in 0..6 {
        let clip = add_clip(&db, &format!("C{c}.MP4"), c, "builtin").await;
        clips.push(clip);
        nora.push(
            add_face(
                &db,
                clip,
                0.0,
                10.0,
                Some(&face_vec(0, 0.35, c as usize)),
                Face::default(),
            )
            .await,
        );
        if c < 4 {
            // Leo talks at 3–5 s and 8–10 s (his mouth moves then; used by the joint part).
            let talks = vec![(3.0, 5.0), (8.0, 10.0)];
            leo.push(
                add_face(
                    &db,
                    clip,
                    2.0,
                    12.0,
                    Some(&face_vec(1, 0.35, c as usize)),
                    Face {
                        talks,
                        ..Default::default()
                    },
                )
                .await,
            );
        }
    }
    // A low-quality, side-on Nora (scores lower against her exemplars).
    let mia_side = add_face(
        &db,
        clips[5],
        15.0,
        18.0,
        Some(&normalize({
            let mut v = face_vec(0, 0.35, 9);
            v[12] = 1.8;
            v
        })),
        Face {
            quality: 0.15,
            ..Default::default()
        },
    )
    .await;
    let stranger = add_face(
        &db,
        clips[2],
        20.0,
        25.0,
        Some(&face_vec(9, 0.2, 1)),
        Face::default(),
    )
    .await;
    let photo = add_face(
        &db,
        clips[3],
        14.0,
        20.0,
        Some(&face_vec(0, 0.3, 2)),
        Face {
            suspect: Some("screen"),
            ..Default::default()
        },
    )
    .await;
    let tiny = add_face(
        &db,
        clips[1],
        0.0,
        5.0,
        None,
        Face {
            small: true,
            ..Default::default()
        },
    )
    .await;
    // Twins on screen together: alike, but two people.
    let twin_a = add_face(
        &db,
        clips[4],
        12.0,
        20.0,
        Some(&face_vec(4, 0.1, 0)),
        Face::default(),
    )
    .await;
    let twin_b = add_face(
        &db,
        clips[4],
        13.0,
        21.0,
        Some(&face_vec(4, 0.12, 1)),
        Face::default(),
    )
    .await;
    for c in &clips {
        faces.process_clip(&db, *c).await.unwrap();
    }
    let cm = cluster_of(&db, nora[0]).await.unwrap();
    let cl = cluster_of(&db, leo[0]).await.unwrap();
    for t in &nora {
        assert_eq!(cluster_of(&db, *t).await, Some(cm));
    }
    for t in &leo {
        assert_eq!(cluster_of(&db, *t).await, Some(cl));
    }
    assert_ne!(cm, cl);
    assert_ne!(cluster_of(&db, stranger).await, Some(cm));
    assert_eq!(
        cluster_of(&db, tiny).await,
        None,
        "small faces aren't clustered"
    );
    assert_ne!(
        cluster_of(&db, twin_a).await,
        cluster_of(&db, twin_b).await,
        "on screen together"
    );
    assert_eq!(count(&db, "SELECT count(*) FROM people").await, 0);
    assert!(faces.params().join > 0.0);

    // Name Nora once: every Nora face is named (also the low-quality one, by its cluster),
    // the photo, the stranger and the tiny face are not.
    let named = people
        .name_face_cluster(
            &db,
            cm,
            PersonTarget::New {
                name: "Nora".into(),
            },
            Actor::Ui,
        )
        .await
        .unwrap();
    let mia_id = named.person_id.unwrap();
    for t in &nora {
        assert_eq!(person_of(&db, *t).await, Some(mia_id), "face {t}");
    }
    let side_src: Option<String> =
        sqlx::query_scalar("SELECT person_source FROM face_tracks WHERE id = ?1")
            .bind(mia_side)
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(
        person_of(&db, mia_side).await,
        Some(mia_id),
        "low quality, but in Nora's cluster"
    );
    assert_eq!(side_src.as_deref(), Some("face_cluster"));
    for t in [stranger, photo, tiny] {
        assert_eq!(person_of(&db, t).await, None, "face {t} must stay unnamed");
    }
    for t in &leo {
        assert_eq!(person_of(&db, *t).await, None);
    }
    // Search sees her through face_tracks (with:Nora matches faces).
    assert_eq!(
        count(
            &db,
            &format!("SELECT count(DISTINCT clip_id) FROM face_tracks WHERE person_id = {mia_id}")
        )
        .await,
        6
    );

    // A year later Nora has grown: halfway to a new look. A candidate, not a name; the user
    // confirms it once and her later faces follow.
    let later = add_clip(&db, "L1.MP4", 400, "builtin").await;
    let grown = |k: usize| {
        let mut v = vec![0.0f32; 16];
        v[0] = 1.0;
        v[13] = 2.3;
        v[14] = 0.05 * k as f32;
        normalize(v)
    };
    let g1 = add_face(&db, later, 0.0, 6.0, Some(&grown(1)), Face::default()).await;
    faces.process_clip(&db, later).await.unwrap();
    assert_eq!(
        person_of(&db, g1).await,
        None,
        "below the threshold: a question, not a name"
    );
    let cands = faces.candidates(&db, g1).await.unwrap();
    assert_eq!(
        cands.first().map(|c| c.person_id),
        Some(mia_id),
        "{cands:?}"
    );
    let conf = people
        .faces
        .confirm_track(&db, g1, PersonTarget::Existing(mia_id), Actor::Ui)
        .await
        .unwrap();
    assert_eq!(person_of(&db, g1).await, Some(mia_id));
    let later2 = add_clip(&db, "L2.MP4", 410, "builtin").await;
    let g2 = add_face(&db, later2, 0.0, 6.0, Some(&grown(2)), Face::default()).await;
    faces.process_clip(&db, later2).await.unwrap();
    assert_eq!(
        person_of(&db, g2).await,
        Some(mia_id),
        "the new exemplar extends her"
    );
    // Undo the confirmation: the grown faces go back to unknown.
    people.undo(&db, conf.audit_id, Actor::Ui).await.unwrap();
    assert_eq!(person_of(&db, g1).await, None);
    assert_eq!(person_of(&db, g2).await, None);

    // Split a face out of Nora's cluster: it is not her any more; undo puts it back.
    let split = people
        .faces
        .split(&db, cm, &[nora[5]], Actor::Ui)
        .await
        .unwrap();
    assert_eq!(person_of(&db, nora[5]).await, None);
    assert_ne!(cluster_of(&db, nora[5]).await, Some(cm));
    people.undo(&db, split.audit_id, Actor::Ui).await.unwrap();
    assert_eq!(cluster_of(&db, nora[5]).await, Some(cm));
    assert_eq!(person_of(&db, nora[5]).await, Some(mia_id));

    // "Not a person" on the stranger's cluster, hide, and their undo.
    let sc = cluster_of(&db, stranger).await.unwrap();
    let ig = people
        .faces
        .set_ignored(&db, Some(sc), &[], true, Actor::Ui)
        .await
        .unwrap();
    assert!(
        faces
            .clusters(&db, 1, false)
            .await
            .unwrap()
            .iter()
            .all(|c| c.cluster_id != sc)
    );
    people.undo(&db, ig.audit_id, Actor::Ui).await.unwrap();
    let hd = people
        .faces
        .set_hidden(&db, sc, true, Actor::Ui)
        .await
        .unwrap();
    assert!(
        faces
            .clusters(&db, 1, false)
            .await
            .unwrap()
            .iter()
            .all(|c| c.cluster_id != sc)
    );
    people.undo(&db, hd.audit_id, Actor::Ui).await.unwrap();
    assert!(
        faces
            .clusters(&db, 1, false)
            .await
            .unwrap()
            .iter()
            .any(|c| c.cluster_id == sc)
    );

    // Merge the twins' clusters by hand (allowed: the user knows), undo splits them again.
    let (ta, tb) = (
        cluster_of(&db, twin_a).await.unwrap(),
        cluster_of(&db, twin_b).await.unwrap(),
    );
    let m = people
        .faces
        .merge_clusters(&db, ta, tb, Actor::Ui)
        .await
        .unwrap();
    assert_eq!(cluster_of(&db, twin_b).await, Some(ta));
    people.undo(&db, m.audit_id, Actor::Ui).await.unwrap();
    assert_eq!(cluster_of(&db, twin_b).await, Some(tb));

    // ---- joint face + voice identity ----
    // Leo talks on camera in clips 0..3 (his lips move with his voice); the operator (voice
    // axis 6) talks in every clip while Nora and Leo are filmed, lips still.
    let leo_voice = |k: usize| face_vec(2, 0.2, k);
    let op_voice = |k: usize| face_vec(6, 0.2, k);
    let mut leo_tracks = Vec::new();
    for (c, clip) in clips.iter().enumerate().take(4) {
        let talk = [(3.0, 5.0), (8.0, 10.0)];
        leo_tracks.push(add_voice(&db, *clip, "Speaker 1", &leo_voice(c), &talk, None).await);
        add_voice(
            &db,
            *clip,
            "Speaker 2",
            &op_voice(c),
            &[(0.5, 1.8), (6.0, 7.5)],
            None,
        )
        .await;
    }
    for (c, clip) in clips.iter().enumerate().skip(4) {
        add_voice(
            &db,
            *clip,
            "Speaker 1",
            &op_voice(c),
            &[(1.0, 4.0), (6.0, 9.0)],
            None,
        )
        .await;
    }
    // Leo heard off camera (no face) in one more clip.
    let off = add_clip(&db, "OFF.MP4", 7, "builtin").await;
    let leo_off = add_voice(&db, off, "Speaker 1", &leo_voice(9), &[(1.0, 6.0)], None).await;
    let all: Vec<i64> = clips.iter().copied().chain([off]).collect();
    for c in &all {
        voices.process_clip(&db, *c).await.unwrap();
        faces.process_clip(&db, *c).await.unwrap();
    }
    let lips: i64 = count(
        &db,
        "SELECT count(*) FROM face_voice_evidence WHERE kind = 'lips'",
    )
    .await;
    assert!(lips >= 4, "lip evidence in Leo's clips: {lips}");
    // Enrol the operator first: their voice never gets a face.
    let op_cluster: i64 = sqlx::query_scalar(
        "SELECT voice_cluster_id FROM speaker_tracks WHERE local_label = 'Speaker 2' LIMIT 1",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    voices
        .enrol_operator(
            &db,
            EnrolSource::Cluster(op_cluster),
            PersonTarget::New { name: "Me".into() },
            Actor::Ui,
        )
        .await
        .unwrap();
    let qs = joint::link_questions(&db, None).await.unwrap();
    let leo_vc: i64 =
        sqlx::query_scalar("SELECT voice_cluster_id FROM speaker_tracks WHERE id = ?1")
            .bind(leo_tracks[0])
            .fetch_one(db.pool())
            .await
            .unwrap();
    let proposed: Vec<_> = qs.iter().filter(|q| q.state == "proposed").collect();
    assert_eq!(proposed.len(), 1, "{qs:#?}");
    assert_eq!(
        (proposed[0].voice_cluster_id, proposed[0].face_cluster_id),
        (leo_vc, cl)
    );
    assert!(
        qs.iter().all(|q| q.voice_cluster_id != op_cluster),
        "the operator is never linked: {qs:#?}"
    );
    // Without the enrolment, the suggested operator is excluded too (and co-occurrence
    // alone never proposes).
    let qs2 = joint::link_questions(&db, Some(op_cluster)).await.unwrap();
    assert!(
        qs2.iter()
            .all(|q| q.voice_cluster_id != op_cluster || q.state == "weak")
    );

    // Confirm the link with a name: Leo's face and voice are one person, and his voice off
    // camera is attributed to him.
    let link = people
        .confirm_link(&db, cl, leo_vc, Some("Leo"), Actor::Ui)
        .await
        .unwrap();
    let leo_id = link.person_id.unwrap();
    assert_eq!(person_of(&db, leo[0]).await, Some(leo_id));
    let off_person: Option<i64> =
        sqlx::query_scalar("SELECT person_id FROM speaker_tracks WHERE id = ?1")
            .bind(leo_off)
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(off_person, Some(leo_id), "heard off camera");
    let page = people.person(&db, leo_id).await.unwrap().unwrap();
    assert_eq!(page.card.source, Some("seen + heard"));
    assert!(
        page.appearances
            .iter()
            .any(|a| a.clip_id == off && a.source == "heard")
    );
    assert!(page.often_with.iter().any(|o| o.person_id == mia_id));
    assert!(
        joint::link_questions(&db, None)
            .await
            .unwrap()
            .iter()
            .all(|q| q.state != "proposed")
    );
    let cast = people.clip_people(&db, clips[0]).await.unwrap();
    assert!(
        cast.iter()
            .any(|p| p.person_id == Some(leo_id) && p.source == "seen + heard")
    );
    // Undo the link: both namings go.
    people.undo(&db, link.audit_id, Actor::Ui).await.unwrap();
    assert_eq!(person_of(&db, leo[0]).await, None);
    assert_eq!(
        count(
            &db,
            &format!("SELECT count(*) FROM people WHERE id = {leo_id}")
        )
        .await,
        0
    );
    // Reject it instead: not asked again; undo asks again.
    let rj = people
        .reject_link(&db, cl, leo_vc, Actor::Ui)
        .await
        .unwrap();
    assert!(
        joint::link_questions(&db, None)
            .await
            .unwrap()
            .iter()
            .all(|q| q.state != "proposed")
    );
    people.undo(&db, rj.audit_id, Actor::Ui).await.unwrap();
    assert_eq!(
        joint::link_questions(&db, None)
            .await
            .unwrap()
            .iter()
            .filter(|q| q.state == "proposed")
            .count(),
        1
    );

    // Rename and merge people, with undo.
    let rn = people
        .rename_person(&db, mia_id, "Nora R.", Actor::Ui)
        .await
        .unwrap();
    people.undo(&db, rn.audit_id, Actor::Ui).await.unwrap();
    let n: Option<String> = sqlx::query_scalar("SELECT name FROM people WHERE id = ?1")
        .bind(mia_id)
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(n.as_deref(), Some("Nora"));
    let leo2 = people
        .name_face_cluster(&db, cl, PersonTarget::New { name: "Leo".into() }, Actor::Ui)
        .await
        .unwrap()
        .person_id
        .unwrap();
    let mg = people
        .merge_people(&db, mia_id, leo2, Actor::Ui)
        .await
        .unwrap();
    assert_eq!(
        count(
            &db,
            &format!("SELECT count(*) FROM people WHERE id = {leo2}")
        )
        .await,
        0,
        "merged"
    );
    assert!(
        count(
            &db,
            &format!("SELECT count(*) FROM face_tracks WHERE person_id = {mia_id}")
        )
        .await
            > 6
    );
    people.undo(&db, mg.audit_id, Actor::Ui).await.unwrap();
    assert_eq!(person_of(&db, leo[0]).await, Some(leo2), "merge undone");

    // The history lists what happened, newest first.
    let h = people.history(&db, 50).await.unwrap();
    assert!(h.len() >= 10);
    assert!(
        h.iter()
            .any(|a| a.action == "face.name_cluster" && a.summary.contains("Nora"))
    );

    // Forget Nora: exemplars and embeddings gone, faces anonymous and never named again.
    let rep = people
        .forget_person(&db, &lib, mia_id, Actor::Ui)
        .await
        .unwrap();
    assert!(rep.face_refs > 0 && rep.face_tracks >= 6, "{rep:?}");
    assert_eq!(
        count(
            &db,
            &format!("SELECT count(*) FROM people WHERE id = {mia_id}")
        )
        .await,
        0
    );
    assert_eq!(
        count(
            &db,
            &format!("SELECT count(*) FROM person_face_refs WHERE person_id = {mia_id}")
        )
        .await,
        0
    );
    for t in &nora {
        let e: Option<Vec<u8>> =
            sqlx::query_scalar("SELECT embedding_mean FROM face_tracks WHERE id = ?1")
                .bind(t)
                .fetch_one(db.pool())
                .await
                .unwrap();
        assert!(e.is_none(), "embedding deleted");
        assert_eq!(person_of(&db, *t).await, None);
    }
    assert!(
        people.undo(&db, rep.audit_id, Actor::Ui).await.is_err(),
        "forget can't be undone"
    );
    let o = people.overview(&db).await.unwrap();
    assert!(o.people.iter().all(|p| p.person_id != mia_id));
    assert!(!o.notice.is_empty());
}

/// Track ids of a cluster's faces as the group dialog lists them.
async fn members(faces: &Faces, db: &Db, cluster: i64) -> Vec<i64> {
    let mut v: Vec<i64> = faces
        .cluster_members(db, cluster)
        .await
        .unwrap()
        .iter()
        .map(|f| f.track_id)
        .collect();
    v.sort();
    v
}

/// Track ids under "Might be <name>" on a person's page.
async fn maybe_faces(people: &People, db: &Db, person: i64) -> Vec<i64> {
    people
        .person(db, person)
        .await
        .unwrap()
        .unwrap()
        .maybe_faces
        .iter()
        .map(|f| f.track_id)
        .collect()
}

/// The People group-dialog bugs from real use: three scooter fronts and the user's own face
/// in one group. "Selected are not a person" must take exactly the selected faces out of the
/// group (they stayed), "Remove selected from group" must move exactly the selected ones (the
/// remaining face is the user's), and an old library where ignored faces still sit in their
/// group is cleaned up.
#[tokio::test]
async fn group_actions_apply_to_exactly_the_selected_faces() {
    let dir = tempfile::tempdir().unwrap();
    let (_lib, db) = open(dir.path()).await;
    let faces = Faces::new(&Default::default());
    let people = People::new(faces.clone(), Voices::new(&Default::default()));
    let mut clips = Vec::new();
    let mut scooters = Vec::new();
    for c in 0..3 {
        let clip = add_clip(&db, &format!("S{c}.MP4"), c, "builtin").await;
        clips.push(clip);
        scooters.push(
            add_face(
                &db,
                clip,
                0.0,
                5.0,
                Some(&face_vec(7, 0.3, c as usize)),
                Face::default(),
            )
            .await,
        );
    }
    // The user, side-on: close enough to the scooters to land in their group.
    let me_vec = normalize({
        let mut v = vec![0.0f32; 16];
        v[7] = 0.75;
        v[8] = 1.0;
        v
    });
    let me = add_face(&db, clips[2], 10.0, 14.0, Some(&me_vec), Face::default()).await;
    for c in &clips {
        faces.process_clip(&db, *c).await.unwrap();
    }
    let k = cluster_of(&db, scooters[0]).await.unwrap();
    let mut all = scooters.clone();
    all.push(me);
    all.sort();
    assert_eq!(members(&faces, &db, k).await, all, "one group of four");

    // "Selected are not a person" on the three scooters: they leave the group at once.
    let ig = people
        .faces
        .set_ignored(&db, None, &scooters, true, Actor::Ui)
        .await
        .unwrap();
    assert_eq!(members(&faces, &db, k).await, vec![me]);
    for t in &scooters {
        assert_eq!(
            cluster_of(&db, *t).await,
            None,
            "ignored face {t} left its group"
        );
    }
    let g = faces.clusters(&db, 1, false).await.unwrap();
    let g = g
        .iter()
        .find(|c| c.cluster_id == k)
        .expect("the group stays");
    assert_eq!(g.tracks, 1);
    assert_eq!(g.faces.iter().map(|f| f.track_id).collect::<Vec<_>>(), [me]);
    // Undo puts them back, in the same group, as faces again.
    people.undo(&db, ig.audit_id, Actor::Ui).await.unwrap();
    assert_eq!(members(&faces, &db, k).await, all);
    assert_eq!(
        count(&db, "SELECT count(*) FROM face_tracks WHERE ignored = 1").await,
        0
    );

    // "Remove selected from group" on the scooters: exactly they move; the user stays.
    let sp = people
        .faces
        .split(&db, k, &scooters, Actor::Ui)
        .await
        .unwrap();
    assert_eq!(members(&faces, &db, k).await, vec![me]);
    let n = cluster_of(&db, scooters[0]).await.unwrap();
    assert_ne!(n, k);
    let mut s = scooters.clone();
    s.sort();
    assert_eq!(members(&faces, &db, n).await, s);
    people.undo(&db, sp.audit_id, Actor::Ui).await.unwrap();
    assert_eq!(members(&faces, &db, k).await, all);

    // A library from before the fix: ignored faces still in their group. The dialog and the
    // page don't show them, and the next people-stage run takes them out.
    sqlx::query("UPDATE face_tracks SET ignored = 1 WHERE id IN (?1, ?2, ?3)")
        .bind(scooters[0])
        .bind(scooters[1])
        .bind(scooters[2])
        .execute(db.pool())
        .await
        .unwrap();
    assert_eq!(members(&faces, &db, k).await, vec![me]);
    faces.process_clip(&db, clips[0]).await.unwrap();
    for t in &scooters {
        assert_eq!(cluster_of(&db, *t).await, None);
    }
    assert_eq!(members(&faces, &db, k).await, vec![me]);
}

/// "Yes, it's them" on a face shown at the same time as another face of that person (the
/// same face tracked twice): the derived "two faces on screen together are two people" rule
/// used to undo it at once, so the button did nothing. The user's word wins; saying "not
/// them" later takes it back; a multi-select is one change with one undo.
#[tokio::test]
async fn confirming_a_face_sticks_even_beside_another_face_of_them() {
    let dir = tempfile::tempdir().unwrap();
    let (_lib, db) = open(dir.path()).await;
    let faces = Faces::new(&Default::default());
    let people = People::new(faces.clone(), Voices::new(&Default::default()));
    let mut nora = Vec::new();
    let mut clips = Vec::new();
    for c in 0..3 {
        let clip = add_clip(&db, &format!("M{c}.MP4"), c, "builtin").await;
        clips.push(clip);
        nora.push(
            add_face(
                &db,
                clip,
                0.0,
                10.0,
                Some(&face_vec(0, 0.35, c as usize)),
                Face::default(),
            )
            .await,
        );
    }
    // Two short fragments of her face while her main track runs (clips 0 and 1).
    let frag = |k: usize| {
        normalize({
            let mut v = vec![0.0f32; 16];
            v[0] = 1.0;
            v[10] = 0.6;
            v[11] = 0.1 * k as f32;
            v
        })
    };
    let f0 = add_face(&db, clips[0], 4.0, 5.0, Some(&frag(0)), Face::default()).await;
    let f1 = add_face(&db, clips[1], 6.0, 7.0, Some(&frag(1)), Face::default()).await;
    for c in &clips {
        faces.process_clip(&db, *c).await.unwrap();
    }
    let cm = cluster_of(&db, nora[0]).await.unwrap();
    let mia_id = people
        .name_face_cluster(
            &db,
            cm,
            PersonTarget::New {
                name: "Nora".into(),
            },
            Actor::Ui,
        )
        .await
        .unwrap()
        .person_id
        .unwrap();
    assert_eq!(
        person_of(&db, f0).await,
        None,
        "on screen with her main track"
    );
    assert!(
        maybe_faces(&people, &db, mia_id).await.contains(&f0),
        "offered as 'Might be Nora'"
    );

    let ok = people
        .faces
        .confirm_track(&db, f0, PersonTarget::Existing(mia_id), Actor::Ui)
        .await
        .unwrap();
    assert_eq!(
        person_of(&db, f0).await,
        Some(mia_id),
        "the confirmation sticks"
    );
    assert_eq!(
        person_of(&db, nora[0]).await,
        Some(mia_id),
        "and takes nothing away"
    );
    assert!(!maybe_faces(&people, &db, mia_id).await.contains(&f0));

    // "Not them" later wins over the earlier "yes"; undoing it brings the yes back.
    let no = people
        .faces
        .reject_track(&db, f0, mia_id, Actor::Ui)
        .await
        .unwrap();
    assert_eq!(person_of(&db, f0).await, None);
    people.undo(&db, no.audit_id, Actor::Ui).await.unwrap();
    assert_eq!(person_of(&db, f0).await, Some(mia_id));
    people.undo(&db, ok.audit_id, Actor::Ui).await.unwrap();
    assert_eq!(person_of(&db, f0).await, None);

    // Several at once: one audit entry, one undo.
    let before = count(&db, "SELECT count(*) FROM audit_log").await;
    let both = people
        .faces
        .confirm_tracks(
            &db,
            &[f1, f0, f1],
            PersonTarget::Existing(mia_id),
            Actor::Ui,
        )
        .await
        .unwrap();
    assert_eq!(both.refs_added, 2);
    assert_eq!(
        count(&db, "SELECT count(*) FROM audit_log").await,
        before + 1
    );
    assert_eq!(person_of(&db, f0).await, Some(mia_id));
    assert_eq!(person_of(&db, f1).await, Some(mia_id));
    let h = people.history(&db, 1).await.unwrap();
    assert!(h[0].summary.contains("2 faces"), "{}", h[0].summary);
    people.undo(&db, both.audit_id, Actor::Ui).await.unwrap();
    assert_eq!(person_of(&db, f0).await, None);
    assert_eq!(person_of(&db, f1).await, None);
    let rej = people
        .faces
        .reject_tracks(&db, &[nora[1], nora[2]], mia_id, Actor::Ui)
        .await
        .unwrap();
    assert_eq!(person_of(&db, nora[1]).await, None);
    assert_eq!(person_of(&db, nora[2]).await, None);
    people.undo(&db, rej.audit_id, Actor::Ui).await.unwrap();
    assert_eq!(person_of(&db, nora[1]).await, Some(mia_id));
}
