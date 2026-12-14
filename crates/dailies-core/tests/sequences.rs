//! P11-T1: sequences: create, add (end and middle), remove, reorder, trim, rename, each one
//! audit row undone exactly once; refusals; nothing outside the sequence tables touched.

use dailies_core::audit::Actor;
use dailies_core::db::Db;
use dailies_core::layout::Library;
use dailies_core::sequences::{self, NewItem};

async fn setup() -> (tempfile::TempDir, Db, Vec<i64>) {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::new(dir.path().join("lib"));
    lib.create_tree().unwrap();
    let db = Db::open(&lib).await.unwrap();
    let mut ids = Vec::new();
    for (n, d) in [("A.MP4", Some(10.0)), ("B.MP4", Some(4.0)), ("C.MP4", None)] {
        ids.push(
            sqlx::query_scalar::<_, i64>(
                "INSERT INTO clips (original_name, duration_s, ingested_at) VALUES (?1, ?2, 0) RETURNING id",
            )
            .bind(n)
            .bind(d)
            .fetch_one(db.pool())
            .await
            .unwrap(),
        );
    }
    (dir, db, ids)
}

fn whole(c: i64) -> NewItem {
    NewItem {
        clip_id: c,
        ..Default::default()
    }
}

fn range(c: i64, a: f64, b: f64) -> NewItem {
    NewItem {
        clip_id: c,
        t0: Some(a),
        t1: Some(b),
        note: None,
    }
}

async fn order(db: &Db, s: i64) -> Vec<(i64, f64, f64)> {
    let (_, items) = sequences::sequence(db, s).await.unwrap().unwrap();
    items.iter().map(|i| (i.clip_id, i.t0, i.t1)).collect()
}

async fn n(db: &Db, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(db.pool()).await.unwrap()
}

#[tokio::test]
async fn build_edit_and_undo_a_sequence() {
    let (_d, db, c) = setup().await;
    let (s, cr) = sequences::create_sequence(&db, "  Saturday   recap ", None, Actor::Mcp)
        .await
        .unwrap();
    let (info, items) = sequences::sequence(&db, s).await.unwrap().unwrap();
    assert_eq!(info.title, "Saturday recap");
    assert!(items.is_empty());

    // Whole clip + a range, appended.
    let (ids, add) = sequences::add_items(
        &db,
        s,
        &[whole(c[0]), range(c[1], 1.0, 3.5)],
        None,
        Actor::Mcp,
    )
    .await
    .unwrap();
    assert_eq!((ids.len(), add.changed), (2, 2));
    assert_eq!(order(&db, s).await, [(c[0], 0.0, 10.0), (c[1], 1.0, 3.5)]);
    let (info, items) = sequences::sequence(&db, s).await.unwrap().unwrap();
    assert_eq!((info.items, info.duration_s), (2, 12.5));
    assert_eq!(items[1].record_in, 10.0);
    assert_eq!(items[0].clip_name, "A.MP4");

    // Insert in the middle: the later item moves; undo puts it back.
    let (mid, ins) = sequences::add_items(&db, s, &[range(c[1], 0.0, 1.0)], Some(1), Actor::Mcp)
        .await
        .unwrap();
    assert_eq!(
        order(&db, s).await,
        [(c[0], 0.0, 10.0), (c[1], 0.0, 1.0), (c[1], 1.0, 3.5)]
    );
    sequences::undo(&db, ins.audit_id, Actor::Mcp)
        .await
        .unwrap();
    assert_eq!(order(&db, s).await, [(c[0], 0.0, 10.0), (c[1], 1.0, 3.5)]);
    assert!(
        sequences::undo(&db, ins.audit_id, Actor::Mcp)
            .await
            .unwrap_err()
            .to_string()
            .contains("already undone")
    );
    let _ = mid;

    // Reorder (a full permutation), undo.
    let ro = sequences::reorder(&db, s, &[ids[1], ids[0]], Actor::Mcp)
        .await
        .unwrap();
    assert_eq!(order(&db, s).await, [(c[1], 1.0, 3.5), (c[0], 0.0, 10.0)]);
    sequences::undo(&db, ro.audit_id, Actor::Ui).await.unwrap();
    assert_eq!(order(&db, s).await, [(c[0], 0.0, 10.0), (c[1], 1.0, 3.5)]);

    // Trim + note, undo.
    let tr = sequences::update_item(&db, ids[0], Some(2.0), Some(6.0), Some("smile"), Actor::Mcp)
        .await
        .unwrap();
    assert_eq!(tr.changed, 1);
    let (_, items) = sequences::sequence(&db, s).await.unwrap().unwrap();
    assert_eq!(
        (items[0].t0, items[0].t1, items[0].note.as_deref()),
        (2.0, 6.0, Some("smile"))
    );
    sequences::undo(&db, tr.audit_id, Actor::Mcp).await.unwrap();
    let (_, items) = sequences::sequence(&db, s).await.unwrap().unwrap();
    assert_eq!(
        (items[0].t0, items[0].t1, items[0].note.clone()),
        (0.0, 10.0, None)
    );

    // Rename, undo.
    let rn = sequences::rename_sequence(&db, s, "Recap v2", Actor::Mcp)
        .await
        .unwrap();
    sequences::undo(&db, rn.audit_id, Actor::Mcp).await.unwrap();
    assert_eq!(
        sequences::list_sequences(&db).await.unwrap()[0].title,
        "Saturday recap"
    );

    // Remove, undo brings back the same item ids and places.
    let rm = sequences::remove_items(&db, s, &[ids[0]], Actor::Mcp)
        .await
        .unwrap();
    assert_eq!(order(&db, s).await, [(c[1], 1.0, 3.5)]);
    assert_eq!(sequences::clip_sequences(&db, c[0]).await.unwrap(), []);
    sequences::undo(&db, rm.audit_id, Actor::Mcp).await.unwrap();
    assert_eq!(order(&db, s).await, [(c[0], 0.0, 10.0), (c[1], 1.0, 3.5)]);
    let (_, items) = sequences::sequence(&db, s).await.unwrap().unwrap();
    assert_eq!(items[0].item_id, ids[0]);

    // Undoing the creation is refused while it has items; once emptied, it goes.
    assert!(
        sequences::undo(&db, cr.audit_id, Actor::Mcp)
            .await
            .unwrap_err()
            .to_string()
            .contains("has 2 item(s)")
    );
    sequences::undo(&db, add.audit_id, Actor::Mcp)
        .await
        .unwrap();
    sequences::undo(&db, cr.audit_id, Actor::Mcp).await.unwrap();
    assert_eq!(n(&db, "SELECT count(*) FROM sequences").await, 0);
    // Every change has one row, every undo one more; clips untouched.
    assert_eq!(
        n(
            &db,
            "SELECT count(*) FROM audit_log WHERE action LIKE 'sequence.%'"
        )
        .await,
        7
    );
    assert_eq!(
        n(&db, "SELECT count(*) FROM audit_log WHERE action = 'undo'").await,
        7
    );
    assert_eq!(n(&db, "SELECT count(*) FROM clips").await, 3);
}

#[tokio::test]
async fn refusals() {
    let (_d, db, c) = setup().await;
    let (s, _) = sequences::create_sequence(&db, "x", None, Actor::Ui)
        .await
        .unwrap();
    let err = |r: anyhow::Result<_>| format!("{:#}", r.map(|_: ()| ()).unwrap_err());
    let add = |items: Vec<NewItem>| {
        let db = db.clone();
        async move {
            sequences::add_items(&db, s, &items, None, Actor::Mcp)
                .await
                .map(|_| ())
        }
    };
    assert!(
        sequences::create_sequence(&db, "  ", None, Actor::Ui)
            .await
            .is_err()
    );
    assert!(err(add(vec![]).await).contains("at least one"));
    assert!(err(add(vec![whole(999)]).await).contains("no clip 999"));
    assert!(err(add(vec![whole(c[2])]).await).contains("no known duration"));
    assert!(err(add(vec![range(c[0], 5.0, 5.0)]).await).contains("0 <= t0 < t1"));
    assert!(err(add(vec![range(c[0], -1.0, 2.0)]).await).contains("0 <= t0 < t1"));
    assert!(err(add(vec![range(c[1], 1.0, 9.0)]).await).contains("past its end"));
    // A range on a clip without a duration is fine.
    add(vec![range(c[2], 1.0, 2.0)]).await.unwrap();
    // Just past the end is container rounding: clamped.
    add(vec![range(c[1], 3.0, 4.03)]).await.unwrap();
    let (_, items) = sequences::sequence(&db, s).await.unwrap().unwrap();
    assert_eq!(items[1].t1, 4.0);
    assert!(
        sequences::add_items(&db, 77, &[whole(c[0])], None, Actor::Mcp)
            .await
            .unwrap_err()
            .to_string()
            .contains("no sequence 77")
    );
    let ids: Vec<i64> = items.iter().map(|i| i.item_id).collect();
    let ro = |v: Vec<i64>| {
        let db = db.clone();
        async move { sequences::reorder(&db, s, &v, Actor::Mcp).await.map(|_| ()) }
    };
    assert!(err(ro(vec![ids[0]]).await).contains("list every item"));
    assert!(err(ro(vec![ids[0], ids[0]]).await).contains("twice"));
    assert!(err(ro(vec![ids[0], 4242]).await).contains("no item 4242"));
    assert!(
        sequences::remove_items(&db, s, &[4242], Actor::Mcp)
            .await
            .is_err()
    );
    assert!(
        sequences::update_item(&db, ids[1], Some(3.5), Some(3.0), None, Actor::Mcp)
            .await
            .is_err()
    );
    // A failed call changes nothing and records nothing.
    assert_eq!(
        n(
            &db,
            "SELECT count(*) FROM audit_log WHERE action LIKE 'sequence.%'"
        )
        .await,
        3
    );
}
