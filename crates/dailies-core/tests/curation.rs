//! P8-T3: tags, ratings and collections, each change audited and undoable once, refusals
//! for bad input, and nothing outside the curation tables touched.

use dailies_core::audit::Actor;
use dailies_core::curation::{self, ItemRange};
use dailies_core::db::Db;
use dailies_core::layout::Library;

async fn setup() -> (tempfile::TempDir, Db, Vec<i64>) {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::new(dir.path().join("lib"));
    lib.create_tree().unwrap();
    let db = Db::open(&lib).await.unwrap();
    let mut ids = Vec::new();
    for n in ["A.MP4", "B.MP4", "C.MP4"] {
        ids.push(
            sqlx::query_scalar::<_, i64>(
                "INSERT INTO clips (original_name, ingested_at) VALUES (?1, 0) RETURNING id",
            )
            .bind(n)
            .fetch_one(db.pool())
            .await
            .unwrap(),
        );
    }
    (dir, db, ids)
}

async fn n(db: &Db, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(db.pool()).await.unwrap()
}

#[tokio::test]
async fn tags_add_remove_undo() {
    let (_d, db, c) = setup().await;
    let t = curation::tag_clips(
        &db,
        &[c[0], c[1], c[0]],
        &[" beach ".into(), "Kids".into(), "BEACH".into()],
        Actor::Mcp,
    )
    .await
    .unwrap();
    assert_eq!(t.changed, 4, "duplicates in the call collapse");
    assert_eq!(n(&db, "SELECT count(*) FROM tags").await, 2);
    assert_eq!(
        n(&db, "SELECT count(*) FROM clip_tags WHERE source = 'agent'").await,
        4
    );
    let again = curation::tag_clips(&db, &[c[0]], &["beach".into()], Actor::Ui)
        .await
        .unwrap();
    assert_eq!(again.changed, 0);
    let cur = curation::clip_curation(&db, c[0]).await.unwrap();
    assert_eq!(cur.tags, ["beach", "Kids"]);
    let tags = curation::list_tags(&db).await.unwrap();
    assert_eq!((tags[0].clips, tags[1].clips), (2, 2));

    let rm = curation::untag_clips(&db, &[c[0]], &["kids".into()], Actor::Mcp)
        .await
        .unwrap();
    assert_eq!(rm.changed, 1);
    curation::undo(&db, rm.audit_id, Actor::Mcp).await.unwrap();
    assert_eq!(
        curation::clip_curation(&db, c[0]).await.unwrap().tags,
        ["beach", "Kids"]
    );
    assert!(
        curation::undo(&db, rm.audit_id, Actor::Mcp)
            .await
            .unwrap_err()
            .to_string()
            .contains("already undone")
    );
    // Undoing the first tagging removes its links and the tags it created.
    curation::undo(&db, t.audit_id, Actor::Mcp).await.unwrap();
    assert_eq!(n(&db, "SELECT count(*) FROM clip_tags").await, 0);
    assert_eq!(n(&db, "SELECT count(*) FROM tags").await, 0);
    let undo_rows = n(
        &db,
        "SELECT count(*) FROM audit_log WHERE action = 'undo' AND actor = 'mcp'",
    )
    .await;
    assert_eq!(undo_rows, 2);

    // Refusals.
    for (clips, tags) in [
        (vec![], vec!["x".to_string()]),
        (vec![c[0]], vec![]),
        (vec![c[0]], vec!["   ".to_string()]),
        (vec![c[0]], vec!["x".repeat(65)]),
        (vec![999], vec!["x".to_string()]),
    ] {
        assert!(
            curation::tag_clips(&db, &clips, &tags, Actor::Mcp)
                .await
                .is_err()
        );
    }
    assert_eq!(
        n(&db, "SELECT count(*) FROM clip_tags").await,
        0,
        "a refused call changes nothing"
    );
}

#[tokio::test]
async fn ratings_set_clear_undo() {
    let (_d, db, c) = setup().await;
    let a = curation::set_rating(&db, &[c[0], c[1]], Some(4), Actor::Mcp)
        .await
        .unwrap();
    assert_eq!(a.changed, 2);
    let b = curation::set_rating(&db, &[c[0]], None, Actor::Ui)
        .await
        .unwrap();
    assert_eq!(
        curation::clip_curation(&db, c[0]).await.unwrap().rating,
        None
    );
    curation::undo(&db, b.audit_id, Actor::Ui).await.unwrap();
    assert_eq!(
        curation::clip_curation(&db, c[0]).await.unwrap().rating,
        Some(4)
    );
    curation::undo(&db, a.audit_id, Actor::Mcp).await.unwrap();
    assert_eq!(
        n(&db, "SELECT count(*) FROM clips WHERE rating IS NOT NULL").await,
        0
    );
    assert!(
        curation::set_rating(&db, &[c[0]], Some(6), Actor::Mcp)
            .await
            .is_err()
    );
    assert!(
        curation::set_rating(&db, &[c[0]], Some(-1), Actor::Mcp)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn collections_add_remove_undo() {
    let (_d, db, c) = setup().await;
    let (cid, made) = curation::create_collection(&db, " Beach  day ", Actor::Mcp)
        .await
        .unwrap();
    let whole = |clip_id| ItemRange {
        clip_id,
        t0: None,
        t1: None,
    };
    let add = curation::add_to_collection(
        &db,
        cid,
        &[
            whole(c[2]),
            ItemRange {
                clip_id: c[0],
                t0: Some(1.5),
                t1: Some(4.0),
            },
            whole(c[2]),
        ],
        Actor::Mcp,
    )
    .await
    .unwrap();
    assert_eq!(add.changed, 2, "the same whole clip once");
    let (info, items) = curation::collection(&db, cid).await.unwrap().unwrap();
    assert_eq!(info.name, "Beach day");
    assert_eq!(
        items.iter().map(|i| (i.clip_id, i.t0)).collect::<Vec<_>>(),
        [(c[2], None), (c[0], Some(1.5))],
        "in the order given"
    );
    assert!(
        curation::undo(&db, made.audit_id, Actor::Mcp)
            .await
            .unwrap_err()
            .to_string()
            .contains("item(s)"),
        "a collection with items isn't deleted by undo"
    );
    let rm = curation::remove_from_collection(&db, cid, &[c[2]], Actor::Mcp)
        .await
        .unwrap();
    assert_eq!(rm.changed, 1);
    curation::undo(&db, rm.audit_id, Actor::Mcp).await.unwrap();
    assert_eq!(
        curation::collection(&db, cid)
            .await
            .unwrap()
            .unwrap()
            .1
            .len(),
        2
    );
    assert_eq!(
        curation::clip_curation(&db, c[2])
            .await
            .unwrap()
            .collections,
        [(cid, "Beach day".to_string())]
    );
    // Undo the add, then the creation: the collection is gone, the clips are not.
    curation::undo(&db, add.audit_id, Actor::Mcp).await.unwrap();
    curation::undo(&db, made.audit_id, Actor::Mcp)
        .await
        .unwrap();
    assert!(curation::collection(&db, cid).await.unwrap().is_none());
    assert_eq!(n(&db, "SELECT count(*) FROM clips").await, 3);

    // Refusals.
    let (cid, _) = curation::create_collection(&db, "x", Actor::Mcp)
        .await
        .unwrap();
    for items in [
        vec![ItemRange {
            clip_id: c[0],
            t0: Some(2.0),
            t1: None,
        }],
        vec![ItemRange {
            clip_id: c[0],
            t0: Some(3.0),
            t1: Some(2.0),
        }],
        vec![whole(999)],
        vec![],
    ] {
        assert!(
            curation::add_to_collection(&db, cid, &items, Actor::Mcp)
                .await
                .is_err()
        );
    }
    assert!(
        curation::add_to_collection(&db, 777, &[whole(c[0])], Actor::Mcp)
            .await
            .unwrap_err()
            .to_string()
            .contains("no collection 777")
    );
    assert!(
        curation::create_collection(&db, " ", Actor::Mcp)
            .await
            .is_err()
    );
    // Other audit entries are not curation actions.
    let mut conn = db.pool().acquire().await.unwrap();
    let other = dailies_core::audit::record(
        &mut conn,
        Actor::Ui,
        "person.rename",
        &serde_json::json!({}),
        &serde_json::json!({}),
    )
    .await
    .unwrap();
    drop(conn);
    assert!(
        curation::undo(&db, other, Actor::Ui)
            .await
            .unwrap_err()
            .to_string()
            .contains("not a curation action")
    );
}
