//! Curation (P8-T3): the user's own tags, star ratings and collections on clips. The same
//! functions back the clip detail panel and the MCP write tools; every change is one
//! `audit_log` row (see [`crate::audit`]) and can be undone once with [`undo`].
//!
//! Tables (migration 0001, indexes in 0009): `tags` (names are unique ignoring case),
//! `clip_tags` (with `source`: `user` from the UI, `agent` from MCP), `clips.rating`
//! (0–5, `NULL` = unrated), `collections` (manual lists; `smart` is reserved) and
//! `collection_items` (a clip, optionally a `t0`–`t1` range, at a `position`).
//!
//! Nothing here deletes media: untagging, unrating and removing from a collection only
//! touch these rows; a collection is only deleted by undoing its creation while empty.

use std::collections::BTreeSet;

use serde::Serialize;
use serde_json::{Value, json};
use sqlx::{Row, SqliteConnection};

use crate::Db;
use crate::audit::{self, Actor};
use crate::db::now_ms;

/// Longest tag / collection name kept.
pub const MAX_NAME: usize = 64;
/// Most clips one call may change.
pub const MAX_CLIPS: usize = 500;

/// Audit actions this module records (and [`undo`] reverses).
pub const ACTIONS: &[&str] = &[
    "tag.add",
    "tag.remove",
    "rating.set",
    "collection.create",
    "collection.add",
    "collection.remove",
];

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Change {
    pub audit_id: i64,
    /// Rows actually changed (an already-present tag is not counted).
    pub changed: usize,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct TagInfo {
    pub tag_id: i64,
    pub name: String,
    pub clips: i64,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct CollectionInfo {
    pub collection_id: i64,
    pub name: String,
    pub kind: String,
    pub items: i64,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct CollectionItem {
    pub clip_id: i64,
    pub position: i64,
    pub t0: Option<f64>,
    pub t1: Option<f64>,
}

/// What the clip detail panel shows for one clip.
#[derive(Debug, Clone, Serialize, PartialEq, Default)]
pub struct ClipCuration {
    pub rating: Option<i64>,
    pub tags: Vec<String>,
    /// `(collection_id, name)`.
    pub collections: Vec<(i64, String)>,
}

/// A range to add to a collection (`t0`/`t1` seconds from clip start, both or neither).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ItemRange {
    pub clip_id: i64,
    pub t0: Option<f64>,
    pub t1: Option<f64>,
}

/// Trim and collapse whitespace; empty and over-long names are refused.
pub fn clean_name(s: &str) -> anyhow::Result<String> {
    let n = s.split_whitespace().collect::<Vec<_>>().join(" ");
    anyhow::ensure!(!n.is_empty(), "a name is needed");
    anyhow::ensure!(
        n.chars().count() <= MAX_NAME,
        "names are at most {MAX_NAME} characters"
    );
    Ok(n)
}

fn source_of(actor: Actor) -> &'static str {
    match actor {
        Actor::Ui => "user",
        Actor::Mcp => "agent",
        Actor::System => "auto",
    }
}

/// Unique clip ids, all of which must exist.
async fn check_clips(tx: &mut SqliteConnection, clips: &[i64]) -> anyhow::Result<Vec<i64>> {
    let ids: Vec<i64> = clips
        .iter()
        .copied()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    anyhow::ensure!(!ids.is_empty(), "give at least one clip");
    anyhow::ensure!(ids.len() <= MAX_CLIPS, "at most {MAX_CLIPS} clips per call");
    for &c in &ids {
        // Clips in Recently deleted (or whose footage was deleted) can't be curated (D78).
        let n: i64 =
            sqlx::query_scalar("SELECT count(*) FROM clips WHERE id = ?1 AND deleted_at IS NULL")
                .bind(c)
                .fetch_one(&mut *tx)
                .await?;
        anyhow::ensure!(n == 1, "no clip {c}");
    }
    Ok(ids)
}

fn clean_tags(tags: &[String]) -> anyhow::Result<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    for t in tags {
        let n = clean_name(t)?;
        if !out.iter().any(|o| o.eq_ignore_ascii_case(&n)) {
            out.push(n);
        }
    }
    anyhow::ensure!(!out.is_empty(), "give at least one tag");
    Ok(out)
}

/// Add tags to clips (tags are created as needed; names match ignoring case).
pub async fn tag_clips(
    db: &Db,
    clips: &[i64],
    tags: &[String],
    actor: Actor,
) -> anyhow::Result<Change> {
    let tags = clean_tags(tags)?;
    let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
    let clips = check_clips(&mut tx, clips).await?;
    let mut created = Vec::new();
    let mut tag_ids = Vec::new();
    for t in &tags {
        let id: Option<i64> = sqlx::query_scalar("SELECT id FROM tags WHERE name = ?1")
            .bind(t)
            .fetch_optional(&mut *tx)
            .await?;
        let id = match id {
            Some(id) => id,
            None => {
                let id: i64 =
                    sqlx::query_scalar("INSERT INTO tags (name) VALUES (?1) RETURNING id")
                        .bind(t)
                        .fetch_one(&mut *tx)
                        .await?;
                created.push(id);
                id
            }
        };
        tag_ids.push(id);
    }
    let mut added: Vec<[i64; 2]> = Vec::new();
    for &c in &clips {
        for &t in &tag_ids {
            let r = sqlx::query(
                "INSERT OR IGNORE INTO clip_tags (clip_id, tag_id, source) VALUES (?1, ?2, ?3)",
            )
            .bind(c)
            .bind(t)
            .bind(source_of(actor))
            .execute(&mut *tx)
            .await?;
            if r.rows_affected() > 0 {
                added.push([c, t]);
            }
        }
    }
    let id = audit::record(
        &mut tx,
        actor,
        "tag.add",
        &json!({"created_tags": created}),
        &json!({"tags": tags, "clip_ids": clips, "added": added}),
    )
    .await?;
    tx.commit().await?;
    Ok(Change {
        audit_id: id,
        changed: added.len(),
    })
}

/// Remove tags from clips (the tag names stay, for other clips and for undo).
pub async fn untag_clips(
    db: &Db,
    clips: &[i64],
    tags: &[String],
    actor: Actor,
) -> anyhow::Result<Change> {
    let tags = clean_tags(tags)?;
    let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
    let clips = check_clips(&mut tx, clips).await?;
    let mut removed: Vec<Value> = Vec::new();
    for t in &tags {
        let Some(tid) = sqlx::query_scalar::<_, i64>("SELECT id FROM tags WHERE name = ?1")
            .bind(t)
            .fetch_optional(&mut *tx)
            .await?
        else {
            continue;
        };
        for &c in &clips {
            let src: Option<String> = sqlx::query_scalar(
                "DELETE FROM clip_tags WHERE clip_id = ?1 AND tag_id = ?2 RETURNING source",
            )
            .bind(c)
            .bind(tid)
            .fetch_optional(&mut *tx)
            .await?;
            if let Some(src) = src {
                removed.push(json!([c, tid, src]));
            }
        }
    }
    let id = audit::record(
        &mut tx,
        actor,
        "tag.remove",
        &json!({"removed": removed}),
        &json!({"tags": tags, "clip_ids": clips}),
    )
    .await?;
    tx.commit().await?;
    Ok(Change {
        audit_id: id,
        changed: removed.len(),
    })
}

/// Set (0–5 stars) or clear (`None`) clips' rating.
pub async fn set_rating(
    db: &Db,
    clips: &[i64],
    rating: Option<i64>,
    actor: Actor,
) -> anyhow::Result<Change> {
    if let Some(r) = rating {
        anyhow::ensure!((0..=5).contains(&r), "a rating is 0 to 5 stars, got {r}");
    }
    let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
    let clips = check_clips(&mut tx, clips).await?;
    let mut before: Vec<Value> = Vec::new();
    let mut changed = 0;
    for &c in &clips {
        let old: Option<i64> = sqlx::query_scalar("SELECT rating FROM clips WHERE id = ?1")
            .bind(c)
            .fetch_one(&mut *tx)
            .await?;
        before.push(json!([c, old]));
        if old != rating {
            changed += 1;
        }
        sqlx::query("UPDATE clips SET rating = ?1 WHERE id = ?2")
            .bind(rating)
            .bind(c)
            .execute(&mut *tx)
            .await?;
    }
    let id = audit::record(
        &mut tx,
        actor,
        "rating.set",
        &json!({"ratings": before}),
        &json!({"rating": rating, "clip_ids": clips}),
    )
    .await?;
    tx.commit().await?;
    Ok(Change {
        audit_id: id,
        changed,
    })
}

/// Create a manual collection; returns `(collection_id, change)`.
pub async fn create_collection(db: &Db, name: &str, actor: Actor) -> anyhow::Result<(i64, Change)> {
    let name = clean_name(name)?;
    let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
    let cid: i64 = sqlx::query_scalar(
        "INSERT INTO collections (name, kind, created_at) VALUES (?1, 'manual', ?2) RETURNING id",
    )
    .bind(&name)
    .bind(now_ms())
    .fetch_one(&mut *tx)
    .await?;
    let id = audit::record(
        &mut tx,
        actor,
        "collection.create",
        &json!({}),
        &json!({"collection_id": cid, "name": name}),
    )
    .await?;
    tx.commit().await?;
    Ok((
        cid,
        Change {
            audit_id: id,
            changed: 1,
        },
    ))
}

async fn check_collection(tx: &mut SqliteConnection, id: i64) -> anyhow::Result<String> {
    let row: Option<(String, String)> =
        sqlx::query_as("SELECT name, kind FROM collections WHERE id = ?1")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some((name, kind)) = row else {
        anyhow::bail!("no collection {id}")
    };
    anyhow::ensure!(kind == "manual", "collection {id} is a smart collection");
    Ok(name)
}

/// Append clips (or ranges of clips) to a collection, in the order given. A clip already
/// there with the same range is not added twice.
pub async fn add_to_collection(
    db: &Db,
    collection: i64,
    items: &[ItemRange],
    actor: Actor,
) -> anyhow::Result<Change> {
    for it in items {
        match (it.t0, it.t1) {
            (None, None) => {}
            (Some(a), Some(b)) => anyhow::ensure!(
                a >= 0.0 && b > a,
                "a range needs 0 <= t0 < t1 (clip {})",
                it.clip_id
            ),
            _ => anyhow::bail!("give both t0 and t1, or neither (clip {})", it.clip_id),
        }
    }
    let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
    check_collection(&mut tx, collection).await?;
    let ids: Vec<i64> = items.iter().map(|i| i.clip_id).collect();
    check_clips(&mut tx, &ids).await?;
    let mut pos: i64 = sqlx::query_scalar(
        "SELECT coalesce(max(position), -1) FROM collection_items WHERE collection_id = ?1",
    )
    .bind(collection)
    .fetch_one(&mut *tx)
    .await?;
    let mut added: Vec<Value> = Vec::new();
    for it in items {
        let dup: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM collection_items WHERE collection_id = ?1 AND clip_id = ?2
               AND t0 IS ?3 AND t1 IS ?4",
        )
        .bind(collection)
        .bind(it.clip_id)
        .bind(it.t0)
        .bind(it.t1)
        .fetch_one(&mut *tx)
        .await?;
        if dup > 0 {
            continue;
        }
        pos += 1;
        sqlx::query(
            "INSERT INTO collection_items (collection_id, clip_id, position, t0, t1) VALUES (?1, ?2, ?3, ?4, ?5)",
        )
        .bind(collection)
        .bind(it.clip_id)
        .bind(pos)
        .bind(it.t0)
        .bind(it.t1)
        .execute(&mut *tx)
        .await?;
        added.push(json!([it.clip_id, pos]));
    }
    let id = audit::record(
        &mut tx,
        actor,
        "collection.add",
        &json!({}),
        &json!({"collection_id": collection, "added": added}),
    )
    .await?;
    tx.commit().await?;
    Ok(Change {
        audit_id: id,
        changed: added.len(),
    })
}

/// Take clips out of a collection (every range of them). The clips themselves are untouched.
pub async fn remove_from_collection(
    db: &Db,
    collection: i64,
    clips: &[i64],
    actor: Actor,
) -> anyhow::Result<Change> {
    let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
    check_collection(&mut tx, collection).await?;
    let clips = check_clips(&mut tx, clips).await?;
    let mut removed: Vec<Value> = Vec::new();
    for &c in &clips {
        let rows = sqlx::query(
            "DELETE FROM collection_items WHERE collection_id = ?1 AND clip_id = ?2
             RETURNING position, t0, t1",
        )
        .bind(collection)
        .bind(c)
        .fetch_all(&mut *tx)
        .await?;
        for r in rows {
            removed.push(json!([
                c,
                r.get::<i64, _>("position"),
                r.get::<Option<f64>, _>("t0"),
                r.get::<Option<f64>, _>("t1")
            ]));
        }
    }
    let id = audit::record(
        &mut tx,
        actor,
        "collection.remove",
        &json!({"removed": removed}),
        &json!({"collection_id": collection, "clip_ids": clips}),
    )
    .await?;
    tx.commit().await?;
    Ok(Change {
        audit_id: id,
        changed: removed.len(),
    })
}

/// Undo one curation action (see [`ACTIONS`]); returns the `undo` row's id.
pub async fn undo(db: &Db, audit_id: i64, actor: Actor) -> anyhow::Result<i64> {
    let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
    let (action, before, after) = audit::row(&mut tx, audit_id).await?;
    let ints = |v: &Value| -> Vec<i64> {
        v.as_array()
            .map(|a| a.iter().filter_map(Value::as_i64).collect())
            .unwrap_or_default()
    };
    let mut changed = 0usize;
    match action.as_str() {
        "tag.add" => {
            for p in after["added"].as_array().into_iter().flatten() {
                changed += sqlx::query("DELETE FROM clip_tags WHERE clip_id = ?1 AND tag_id = ?2")
                    .bind(p[0].as_i64())
                    .bind(p[1].as_i64())
                    .execute(&mut *tx)
                    .await?
                    .rows_affected() as usize;
            }
            for t in ints(&before["created_tags"]) {
                sqlx::query(
                    "DELETE FROM tags WHERE id = ?1 AND NOT EXISTS (SELECT 1 FROM clip_tags WHERE tag_id = ?1)",
                )
                .bind(t)
                .execute(&mut *tx)
                .await?;
            }
        }
        "tag.remove" => {
            for p in before["removed"].as_array().into_iter().flatten() {
                changed += sqlx::query(
                    "INSERT OR IGNORE INTO clip_tags (clip_id, tag_id, source)
                     SELECT ?1, ?2, ?3 WHERE EXISTS (SELECT 1 FROM clips WHERE id = ?1)
                       AND EXISTS (SELECT 1 FROM tags WHERE id = ?2)",
                )
                .bind(p[0].as_i64())
                .bind(p[1].as_i64())
                .bind(p[2].as_str().unwrap_or("user"))
                .execute(&mut *tx)
                .await?
                .rows_affected() as usize;
            }
        }
        "rating.set" => {
            for p in before["ratings"].as_array().into_iter().flatten() {
                changed += sqlx::query("UPDATE clips SET rating = ?1 WHERE id = ?2")
                    .bind(p[1].as_i64())
                    .bind(p[0].as_i64())
                    .execute(&mut *tx)
                    .await?
                    .rows_affected() as usize;
            }
        }
        "collection.create" => {
            let cid = after["collection_id"].as_i64().unwrap_or_default();
            let items: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM collection_items WHERE collection_id = ?1",
            )
            .bind(cid)
            .fetch_one(&mut *tx)
            .await?;
            anyhow::ensure!(
                items == 0,
                "collection {cid} has {items} item(s); remove them (or undo adding them) first"
            );
            changed = sqlx::query("DELETE FROM collections WHERE id = ?1")
                .bind(cid)
                .execute(&mut *tx)
                .await?
                .rows_affected() as usize;
        }
        "collection.add" => {
            let cid = after["collection_id"].as_i64();
            for p in after["added"].as_array().into_iter().flatten() {
                changed += sqlx::query(
                    "DELETE FROM collection_items WHERE collection_id = ?1 AND clip_id = ?2 AND position = ?3",
                )
                .bind(cid)
                .bind(p[0].as_i64())
                .bind(p[1].as_i64())
                .execute(&mut *tx)
                .await?
                .rows_affected() as usize;
            }
        }
        "collection.remove" => {
            let cid = after["collection_id"].as_i64();
            for p in before["removed"].as_array().into_iter().flatten() {
                changed += sqlx::query(
                    "INSERT OR IGNORE INTO collection_items (collection_id, clip_id, position, t0, t1)
                     SELECT ?1, ?2, ?3, ?4, ?5 WHERE EXISTS (SELECT 1 FROM collections WHERE id = ?1)
                       AND EXISTS (SELECT 1 FROM clips WHERE id = ?2)",
                )
                .bind(cid)
                .bind(p[0].as_i64())
                .bind(p[1].as_i64())
                .bind(p[2].as_f64())
                .bind(p[3].as_f64())
                .execute(&mut *tx)
                .await?
                .rows_affected() as usize;
            }
        }
        other => anyhow::bail!("audit entry {audit_id} ({other}) is not a curation action"),
    }
    let id = audit::mark_undone(&mut tx, actor, audit_id, &action, 0, changed).await?;
    tx.commit().await?;
    Ok(id)
}

// ---- reads ----

/// Every tag with how many clips carry it, most used first.
pub async fn list_tags(db: &Db) -> anyhow::Result<Vec<TagInfo>> {
    let rows: Vec<(i64, String, i64)> = sqlx::query_as(
        "SELECT t.id, t.name, (SELECT count(*) FROM clip_tags ct WHERE ct.tag_id = t.id
                AND ct.clip_id IN (SELECT id FROM clips WHERE deleted_at IS NULL)) AS n
         FROM tags t ORDER BY n DESC, t.name COLLATE NOCASE",
    )
    .fetch_all(db.pool())
    .await?;
    Ok(rows
        .into_iter()
        .map(|(tag_id, name, clips)| TagInfo {
            tag_id,
            name,
            clips,
        })
        .collect())
}

/// Every collection, newest first.
pub async fn list_collections(db: &Db) -> anyhow::Result<Vec<CollectionInfo>> {
    let rows = sqlx::query(
        "SELECT c.id, c.name, c.kind, c.created_at,
            (SELECT count(*) FROM collection_items i WHERE i.collection_id = c.id
               AND i.clip_id IN (SELECT id FROM clips WHERE deleted_at IS NULL)) AS n
         FROM collections c ORDER BY c.created_at DESC, c.id DESC",
    )
    .fetch_all(db.pool())
    .await?;
    Ok(rows
        .iter()
        .map(|r| CollectionInfo {
            collection_id: r.get("id"),
            name: r.get("name"),
            kind: r.get("kind"),
            items: r.get("n"),
            created_at: r.get("created_at"),
        })
        .collect())
}

/// One collection and its items in order, or `None`.
pub async fn collection(
    db: &Db,
    id: i64,
) -> anyhow::Result<Option<(CollectionInfo, Vec<CollectionItem>)>> {
    let Some(info) = list_collections(db)
        .await?
        .into_iter()
        .find(|c| c.collection_id == id)
    else {
        return Ok(None);
    };
    let items: Vec<(i64, i64, Option<f64>, Option<f64>)> = sqlx::query_as(
        "SELECT clip_id, position, t0, t1 FROM collection_items WHERE collection_id = ?1
           AND clip_id IN (SELECT id FROM clips WHERE deleted_at IS NULL) ORDER BY position, clip_id",
    )
    .bind(id)
    .fetch_all(db.pool())
    .await?;
    Ok(Some((
        info,
        items
            .into_iter()
            .map(|(clip_id, position, t0, t1)| CollectionItem {
                clip_id,
                position,
                t0,
                t1,
            })
            .collect(),
    )))
}

/// A clip's rating, tags and collections.
pub async fn clip_curation(db: &Db, clip: i64) -> anyhow::Result<ClipCuration> {
    let rating: Option<Option<i64>> = sqlx::query_scalar("SELECT rating FROM clips WHERE id = ?1")
        .bind(clip)
        .fetch_optional(db.pool())
        .await?;
    let tags: Vec<String> = sqlx::query_scalar(
        "SELECT t.name FROM clip_tags ct JOIN tags t ON t.id = ct.tag_id WHERE ct.clip_id = ?1
         ORDER BY t.name COLLATE NOCASE",
    )
    .bind(clip)
    .fetch_all(db.pool())
    .await?;
    let collections: Vec<(i64, String)> = sqlx::query_as(
        "SELECT DISTINCT c.id, c.name FROM collection_items i JOIN collections c ON c.id = i.collection_id
         WHERE i.clip_id = ?1 ORDER BY c.name COLLATE NOCASE",
    )
    .bind(clip)
    .fetch_all(db.pool())
    .await?;
    Ok(ClipCuration {
        rating: rating.flatten(),
        tags,
        collections,
    })
}
