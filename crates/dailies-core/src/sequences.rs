//! Sequences (P11-T1): ordered cut lists of clip ranges that agents and the user build, then
//! export (FCPXML / OTIO / EDL), render or hand to DaVinci Resolve (`dailies-edit`).
//!
//! Same rules as [`crate::curation`] (D60, D61): the Sequences page and the MCP tools call
//! these functions; every change is one `audit_log` row (`sequence.*`) that [`undo`]
//! reverses once; nothing here touches media. Items are ranges `t0`–`t1` in seconds on the
//! clip's video timeline (a whole clip is stored as `0`–`duration_s`), ordered by
//! `position`. A sequence is only deleted by undoing its creation while it is empty.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;
use serde_json::{Value, json};
use sqlx::{Row, SqliteConnection};

use crate::Db;
use crate::audit::{self, Actor};
use crate::curation::{Change, clean_name};
use crate::db::now_ms;

/// Audit actions this module records (and [`undo`] reverses).
pub const ACTIONS: &[&str] = &[
    "sequence.create",
    "sequence.rename",
    "sequence.add",
    "sequence.remove",
    "sequence.reorder",
    "sequence.trim",
];

/// Most items one sequence may hold / one call may add.
pub const MAX_ITEMS: usize = 1000;
/// Longest note kept on an item.
pub const MAX_NOTE: usize = 500;
/// A range may end this far past the clip's catalogued duration (container rounding).
const END_SLACK_S: f64 = 0.05;

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct SequenceInfo {
    pub sequence_id: i64,
    pub title: String,
    pub note: Option<String>,
    pub items: i64,
    /// Sum of the item lengths, seconds.
    pub duration_s: f64,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct SequenceItem {
    pub item_id: i64,
    pub clip_id: i64,
    pub position: i64,
    pub t0: f64,
    pub t1: f64,
    pub note: Option<String>,
    /// The clip's file name and local date, for display.
    pub clip_name: String,
    pub local_date: Option<String>,
    pub clip_duration_s: Option<f64>,
    /// Where this item starts on the sequence timeline, seconds.
    pub record_in: f64,
}

/// An item to add: a whole clip (`t0`/`t1` both `None`) or a range.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct NewItem {
    pub clip_id: i64,
    pub t0: Option<f64>,
    pub t1: Option<f64>,
    pub note: Option<String>,
}

fn clean_note(n: Option<&str>) -> anyhow::Result<Option<String>> {
    let Some(n) = n.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    anyhow::ensure!(
        n.chars().count() <= MAX_NOTE,
        "notes are at most {MAX_NOTE} characters"
    );
    Ok(Some(n.to_owned()))
}

async fn check_sequence(tx: &mut SqliteConnection, id: i64) -> anyhow::Result<String> {
    let t: Option<String> = sqlx::query_scalar("SELECT title FROM sequences WHERE id = ?1")
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
    t.ok_or_else(|| anyhow::anyhow!("no sequence {id}"))
}

async fn touch(tx: &mut SqliteConnection, id: i64) -> anyhow::Result<()> {
    sqlx::query("UPDATE sequences SET updated_at = ?1 WHERE id = ?2")
        .bind(now_ms())
        .bind(id)
        .execute(&mut *tx)
        .await?;
    Ok(())
}

/// The clip's catalogued duration (seconds); refuses an unknown clip.
async fn clip_duration(tx: &mut SqliteConnection, clip: i64) -> anyhow::Result<Option<f64>> {
    let r: Option<Option<f64>> =
        sqlx::query_scalar("SELECT duration_s FROM clips WHERE id = ?1 AND deleted_at IS NULL")
            .bind(clip)
            .fetch_optional(&mut *tx)
            .await?;
    r.ok_or_else(|| anyhow::anyhow!("no clip {clip}"))
}

/// Resolve and check one item's range against its clip.
async fn range_of(tx: &mut SqliteConnection, it: &NewItem) -> anyhow::Result<(f64, f64)> {
    let dur = clip_duration(tx, it.clip_id).await?;
    let (t0, t1) = match (it.t0, it.t1) {
        (None, None) => match dur {
            Some(d) if d > 0.0 => (0.0, d),
            _ => anyhow::bail!("clip {} has no known duration; give t0 and t1", it.clip_id),
        },
        (Some(a), Some(b)) => (a, b),
        (Some(a), None) => match dur {
            Some(d) => (a, d),
            None => anyhow::bail!("clip {} has no known duration; give t1 too", it.clip_id),
        },
        (None, Some(b)) => (0.0, b),
    };
    anyhow::ensure!(
        t0.is_finite() && t1.is_finite() && t0 >= 0.0 && t1 > t0,
        "a range needs 0 <= t0 < t1 (clip {}, got {t0}..{t1})",
        it.clip_id
    );
    if let Some(d) = dur {
        anyhow::ensure!(
            t1 <= d + END_SLACK_S,
            "clip {} is {d:.3} s long; t1 = {t1} is past its end",
            it.clip_id
        );
        return Ok((t0, t1.min(d)));
    }
    Ok((t0, t1))
}

/// Create an empty sequence; returns `(sequence_id, change)`.
pub async fn create_sequence(
    db: &Db,
    title: &str,
    note: Option<&str>,
    actor: Actor,
) -> anyhow::Result<(i64, Change)> {
    let title = clean_name(title)?;
    let note = clean_note(note)?;
    let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
    let now = now_ms();
    let sid: i64 = sqlx::query_scalar(
        "INSERT INTO sequences (title, note, created_at, updated_at) VALUES (?1, ?2, ?3, ?3) RETURNING id",
    )
    .bind(&title)
    .bind(&note)
    .bind(now)
    .fetch_one(&mut *tx)
    .await?;
    let id = audit::record(
        &mut tx,
        actor,
        "sequence.create",
        &json!({}),
        &json!({"sequence_id": sid, "title": title}),
    )
    .await?;
    tx.commit().await?;
    Ok((
        sid,
        Change {
            audit_id: id,
            changed: 1,
        },
    ))
}

/// Rename a sequence.
pub async fn rename_sequence(
    db: &Db,
    sequence: i64,
    title: &str,
    actor: Actor,
) -> anyhow::Result<Change> {
    let title = clean_name(title)?;
    let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
    let old = check_sequence(&mut tx, sequence).await?;
    sqlx::query("UPDATE sequences SET title = ?1 WHERE id = ?2")
        .bind(&title)
        .bind(sequence)
        .execute(&mut *tx)
        .await?;
    touch(&mut tx, sequence).await?;
    let id = audit::record(
        &mut tx,
        actor,
        "sequence.rename",
        &json!({"title": old}),
        &json!({"sequence_id": sequence, "title": title}),
    )
    .await?;
    tx.commit().await?;
    Ok(Change {
        audit_id: id,
        changed: usize::from(old != title),
    })
}

/// Current `(item_id, position)` of a sequence, in order.
async fn order(tx: &mut SqliteConnection, sequence: i64) -> anyhow::Result<Vec<(i64, i64)>> {
    Ok(sqlx::query_as(
        "SELECT id, position FROM sequence_items WHERE sequence_id = ?1
           AND clip_id IN (SELECT id FROM clips WHERE deleted_at IS NULL) ORDER BY position, id",
    )
    .bind(sequence)
    .fetch_all(&mut *tx)
    .await?)
}

/// Add items to a sequence, in the order given, at the end or before the item now at
/// index `at` (0-based). Returns the new item ids with the change.
pub async fn add_items(
    db: &Db,
    sequence: i64,
    items: &[NewItem],
    at: Option<usize>,
    actor: Actor,
) -> anyhow::Result<(Vec<i64>, Change)> {
    anyhow::ensure!(!items.is_empty(), "give at least one item");
    anyhow::ensure!(
        items.len() <= MAX_ITEMS,
        "at most {MAX_ITEMS} items per call"
    );
    let notes: Vec<Option<String>> = items
        .iter()
        .map(|i| clean_note(i.note.as_deref()))
        .collect::<anyhow::Result<_>>()?;
    let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
    check_sequence(&mut tx, sequence).await?;
    let mut ranges = Vec::with_capacity(items.len());
    for it in items {
        ranges.push(range_of(&mut tx, it).await?);
    }
    let current = order(&mut tx, sequence).await?;
    anyhow::ensure!(
        current.len() + items.len() <= MAX_ITEMS,
        "a sequence holds at most {MAX_ITEMS} items"
    );
    // Renumber 0..n with a gap of items.len() at the insertion point; remember the old
    // positions of anything that moved, for undo.
    let at = at.unwrap_or(current.len()).min(current.len());
    let mut shifted: Vec<[i64; 2]> = Vec::new();
    for (i, (id, pos)) in current.iter().enumerate() {
        let want = if i < at {
            i as i64
        } else {
            (i + items.len()) as i64
        };
        if want != *pos {
            sqlx::query("UPDATE sequence_items SET position = ?1 WHERE id = ?2")
                .bind(want)
                .bind(id)
                .execute(&mut *tx)
                .await?;
            shifted.push([*id, *pos]);
        }
    }
    let mut added = Vec::new();
    for (k, (it, (t0, t1))) in items.iter().zip(ranges).enumerate() {
        let iid: i64 = sqlx::query_scalar(
            "INSERT INTO sequence_items (sequence_id, clip_id, t0, t1, position, note)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6) RETURNING id",
        )
        .bind(sequence)
        .bind(it.clip_id)
        .bind(t0)
        .bind(t1)
        .bind((at + k) as i64)
        .bind(&notes[k])
        .fetch_one(&mut *tx)
        .await?;
        added.push(iid);
    }
    touch(&mut tx, sequence).await?;
    let id = audit::record(
        &mut tx,
        actor,
        "sequence.add",
        &json!({"shifted": shifted}),
        &json!({"sequence_id": sequence, "added": added, "at": at}),
    )
    .await?;
    tx.commit().await?;
    let n = added.len();
    Ok((
        added,
        Change {
            audit_id: id,
            changed: n,
        },
    ))
}

/// Take items out of a sequence (the clips are untouched).
pub async fn remove_items(
    db: &Db,
    sequence: i64,
    item_ids: &[i64],
    actor: Actor,
) -> anyhow::Result<Change> {
    let ids: BTreeSet<i64> = item_ids.iter().copied().collect();
    anyhow::ensure!(!ids.is_empty(), "give at least one item_id");
    let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
    check_sequence(&mut tx, sequence).await?;
    let mut removed: Vec<Value> = Vec::new();
    for &iid in &ids {
        let r = sqlx::query(
            "DELETE FROM sequence_items WHERE id = ?1 AND sequence_id = ?2
             RETURNING clip_id, t0, t1, position, note",
        )
        .bind(iid)
        .bind(sequence)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(r) = r else {
            anyhow::bail!("no item {iid} in sequence {sequence}");
        };
        removed.push(json!([
            iid,
            r.get::<i64, _>("clip_id"),
            r.get::<f64, _>("t0"),
            r.get::<f64, _>("t1"),
            r.get::<i64, _>("position"),
            r.get::<Option<String>, _>("note"),
        ]));
    }
    touch(&mut tx, sequence).await?;
    let id = audit::record(
        &mut tx,
        actor,
        "sequence.remove",
        &json!({"removed": removed}),
        &json!({"sequence_id": sequence, "item_ids": ids}),
    )
    .await?;
    tx.commit().await?;
    Ok(Change {
        audit_id: id,
        changed: removed.len(),
    })
}

/// Put a sequence's items in a new order. `item_ids` lists every item exactly once.
pub async fn reorder(
    db: &Db,
    sequence: i64,
    item_ids: &[i64],
    actor: Actor,
) -> anyhow::Result<Change> {
    let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
    check_sequence(&mut tx, sequence).await?;
    let current = order(&mut tx, sequence).await?;
    let have: BTreeSet<i64> = current.iter().map(|(i, _)| *i).collect();
    let want: BTreeSet<i64> = item_ids.iter().copied().collect();
    anyhow::ensure!(
        want.len() == item_ids.len(),
        "an item_id is listed twice; list every item once"
    );
    if let Some(x) = want.difference(&have).next() {
        anyhow::bail!("no item {x} in sequence {sequence}");
    }
    anyhow::ensure!(
        want == have,
        "list every item of the sequence once ({} items, got {}); get_sequence lists them",
        have.len(),
        want.len()
    );
    let mut changed = 0;
    for (i, iid) in item_ids.iter().enumerate() {
        let r = sqlx::query(
            "UPDATE sequence_items SET position = ?1 WHERE id = ?2 AND position IS NOT ?1",
        )
        .bind(i as i64)
        .bind(iid)
        .execute(&mut *tx)
        .await?;
        changed += r.rows_affected() as usize;
    }
    touch(&mut tx, sequence).await?;
    let id = audit::record(
        &mut tx,
        actor,
        "sequence.reorder",
        &json!({"order": current}),
        &json!({"sequence_id": sequence, "item_ids": item_ids}),
    )
    .await?;
    tx.commit().await?;
    Ok(Change {
        audit_id: id,
        changed,
    })
}

/// Change an item's range (trim) and/or note. `None` keeps the current value; an empty
/// note clears it.
pub async fn update_item(
    db: &Db,
    item_id: i64,
    t0: Option<f64>,
    t1: Option<f64>,
    note: Option<&str>,
    actor: Actor,
) -> anyhow::Result<Change> {
    let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
    let r =
        sqlx::query("SELECT sequence_id, clip_id, t0, t1, note FROM sequence_items WHERE id = ?1")
            .bind(item_id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some(r) = r else {
        anyhow::bail!("no sequence item {item_id}")
    };
    let (sid, clip): (i64, i64) = (r.get("sequence_id"), r.get("clip_id"));
    let (o0, o1, onote): (f64, f64, Option<String>) = (r.get("t0"), r.get("t1"), r.get("note"));
    let (n0, n1) = range_of(
        &mut tx,
        &NewItem {
            clip_id: clip,
            t0: Some(t0.unwrap_or(o0)),
            t1: Some(t1.unwrap_or(o1)),
            note: None,
        },
    )
    .await?;
    let nnote = match note {
        Some(n) => clean_note(Some(n))?,
        None => onote.clone(),
    };
    sqlx::query("UPDATE sequence_items SET t0 = ?1, t1 = ?2, note = ?3 WHERE id = ?4")
        .bind(n0)
        .bind(n1)
        .bind(&nnote)
        .bind(item_id)
        .execute(&mut *tx)
        .await?;
    touch(&mut tx, sid).await?;
    let changed = usize::from(n0 != o0 || n1 != o1 || nnote != onote);
    let id = audit::record(
        &mut tx,
        actor,
        "sequence.trim",
        &json!({"item_id": item_id, "t0": o0, "t1": o1, "note": onote}),
        &json!({"sequence_id": sid, "item_id": item_id, "t0": n0, "t1": n1, "note": nnote}),
    )
    .await?;
    tx.commit().await?;
    Ok(Change {
        audit_id: id,
        changed,
    })
}

/// Undo one sequence action (see [`ACTIONS`]); returns the `undo` row's id.
pub async fn undo(db: &Db, audit_id: i64, actor: Actor) -> anyhow::Result<i64> {
    let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
    let (action, before, after) = audit::row(&mut tx, audit_id).await?;
    let sid = after["sequence_id"].as_i64().unwrap_or_default();
    let mut changed = 0usize;
    let set_pos = async |tx: &mut SqliteConnection, pairs: &Value| -> anyhow::Result<usize> {
        let mut n = 0;
        for p in pairs.as_array().into_iter().flatten() {
            n += sqlx::query(
                "UPDATE sequence_items SET position = ?1 WHERE id = ?2 AND sequence_id = ?3",
            )
            .bind(p[1].as_i64())
            .bind(p[0].as_i64())
            .bind(sid)
            .execute(&mut *tx)
            .await?
            .rows_affected() as usize;
        }
        Ok(n)
    };
    match action.as_str() {
        "sequence.create" => {
            let items: i64 =
                sqlx::query_scalar("SELECT count(*) FROM sequence_items WHERE sequence_id = ?1")
                    .bind(sid)
                    .fetch_one(&mut *tx)
                    .await?;
            anyhow::ensure!(
                items == 0,
                "sequence {sid} has {items} item(s); remove them (or undo adding them) first"
            );
            sqlx::query("UPDATE edit_outputs SET sequence_id = NULL WHERE sequence_id = ?1")
                .bind(sid)
                .execute(&mut *tx)
                .await?;
            changed = sqlx::query("DELETE FROM sequences WHERE id = ?1")
                .bind(sid)
                .execute(&mut *tx)
                .await?
                .rows_affected() as usize;
        }
        "sequence.rename" => {
            changed = sqlx::query("UPDATE sequences SET title = ?1 WHERE id = ?2")
                .bind(before["title"].as_str())
                .bind(sid)
                .execute(&mut *tx)
                .await?
                .rows_affected() as usize;
        }
        "sequence.add" => {
            for iid in after["added"].as_array().into_iter().flatten() {
                changed +=
                    sqlx::query("DELETE FROM sequence_items WHERE id = ?1 AND sequence_id = ?2")
                        .bind(iid.as_i64())
                        .bind(sid)
                        .execute(&mut *tx)
                        .await?
                        .rows_affected() as usize;
            }
            set_pos(&mut tx, &before["shifted"]).await?;
        }
        "sequence.remove" => {
            for r in before["removed"].as_array().into_iter().flatten() {
                changed += sqlx::query(
                    "INSERT OR IGNORE INTO sequence_items (id, sequence_id, clip_id, t0, t1, position, note)
                     SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7
                     WHERE EXISTS (SELECT 1 FROM sequences WHERE id = ?2)
                       AND EXISTS (SELECT 1 FROM clips WHERE id = ?3)",
                )
                .bind(r[0].as_i64())
                .bind(sid)
                .bind(r[1].as_i64())
                .bind(r[2].as_f64())
                .bind(r[3].as_f64())
                .bind(r[4].as_i64())
                .bind(r[5].as_str())
                .execute(&mut *tx)
                .await?
                .rows_affected() as usize;
            }
        }
        "sequence.reorder" => {
            changed = set_pos(&mut tx, &before["order"]).await?;
        }
        "sequence.trim" => {
            changed =
                sqlx::query("UPDATE sequence_items SET t0 = ?1, t1 = ?2, note = ?3 WHERE id = ?4")
                    .bind(before["t0"].as_f64())
                    .bind(before["t1"].as_f64())
                    .bind(before["note"].as_str())
                    .bind(before["item_id"].as_i64())
                    .execute(&mut *tx)
                    .await?
                    .rows_affected() as usize;
        }
        other => anyhow::bail!("audit entry {audit_id} ({other}) is not a sequence action"),
    }
    if action != "sequence.create" {
        touch(&mut tx, sid).await?;
    }
    let id = audit::mark_undone(&mut tx, actor, audit_id, &action, 0, changed).await?;
    tx.commit().await?;
    Ok(id)
}

// ---- reads ----

/// Every sequence, most recently changed first.
pub async fn list_sequences(db: &Db) -> anyhow::Result<Vec<SequenceInfo>> {
    let rows = sqlx::query(
        "SELECT s.id, s.title, s.note, s.created_at, s.updated_at,
            (SELECT count(*) FROM sequence_items i WHERE i.sequence_id = s.id
               AND i.clip_id IN (SELECT id FROM clips WHERE deleted_at IS NULL)) AS n,
            (SELECT coalesce(sum(i.t1 - i.t0), 0.0) FROM sequence_items i WHERE i.sequence_id = s.id
               AND i.clip_id IN (SELECT id FROM clips WHERE deleted_at IS NULL)) AS d
         FROM sequences s ORDER BY s.updated_at DESC, s.id DESC",
    )
    .fetch_all(db.pool())
    .await?;
    Ok(rows
        .iter()
        .map(|r| SequenceInfo {
            sequence_id: r.get("id"),
            title: r.get("title"),
            note: r.get("note"),
            items: r.get("n"),
            duration_s: r.get("d"),
            created_at: r.get("created_at"),
            updated_at: r.get("updated_at"),
        })
        .collect())
}

/// One sequence with its items in order, or `None`.
pub async fn sequence(
    db: &Db,
    id: i64,
) -> anyhow::Result<Option<(SequenceInfo, Vec<SequenceItem>)>> {
    let Some(info) = list_sequences(db)
        .await?
        .into_iter()
        .find(|s| s.sequence_id == id)
    else {
        return Ok(None);
    };
    let rows = sqlx::query(
        "SELECT i.id, i.clip_id, i.position, i.t0, i.t1, i.note, c.original_name, c.local_date, c.duration_s
         FROM sequence_items i JOIN clips c ON c.id = i.clip_id
         WHERE i.sequence_id = ?1 AND c.deleted_at IS NULL ORDER BY i.position, i.id",
    )
    .bind(id)
    .fetch_all(db.pool())
    .await?;
    let mut at = 0.0;
    let items = rows
        .iter()
        .map(|r| {
            let (t0, t1): (f64, f64) = (r.get("t0"), r.get("t1"));
            let it = SequenceItem {
                item_id: r.get("id"),
                clip_id: r.get("clip_id"),
                position: r.get("position"),
                t0,
                t1,
                note: r.get("note"),
                clip_name: r.get("original_name"),
                local_date: r.get("local_date"),
                clip_duration_s: r.get("duration_s"),
                record_in: at,
            };
            at += t1 - t0;
            it
        })
        .collect();
    Ok(Some((info, items)))
}

/// Sequences a clip is used in: `(sequence_id, title)`.
pub async fn clip_sequences(db: &Db, clip: i64) -> anyhow::Result<Vec<(i64, String)>> {
    Ok(sqlx::query_as(
        "SELECT DISTINCT s.id, s.title FROM sequence_items i JOIN sequences s ON s.id = i.sequence_id
         WHERE i.clip_id = ?1 ORDER BY s.title COLLATE NOCASE",
    )
    .bind(clip)
    .fetch_all(db.pool())
    .await?)
}

/// Titles by id, for change summaries.
pub async fn titles(db: &Db) -> anyhow::Result<BTreeMap<i64, String>> {
    Ok(
        sqlx::query_as::<_, (i64, String)>("SELECT id, title FROM sequences")
            .fetch_all(db.pool())
            .await?
            .into_iter()
            .collect(),
    )
}
