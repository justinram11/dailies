//! Recent changes and undo across every audited action (P8-T3): people (`person.*`,
//! `face.*`, `voice.*`, `link.*`, through the People facade), curation (`tag.*`,
//! `rating.set`, `collection.*`, [`dailies_core::curation`]) and the colour profile override
//! (`color.set_profile`, [`dailies_ingest::ingest`]); sequences (`sequence.*`,
//! [`dailies_core::sequences`], P11-T1). The service's `undo` uses the same
//! dispatcher, so the UI and MCP undo identically.

use std::collections::BTreeMap;

use dailies_ai::faces::people::SharedPeople;
use dailies_core::Db;
use dailies_core::audit::Actor;
use serde::Serialize;
use serde_json::Value;
use sqlx::Row;

/// Undo one audited action; returns the `undo` row's id. `person.forget` (which deletes
/// data on purpose) and `undo` rows themselves can't be undone.
pub async fn undo(
    db: &Db,
    people: &SharedPeople,
    scheduler: &dailies_jobs::Scheduler,
    audit_id: i64,
    actor: Actor,
) -> anyhow::Result<i64> {
    let row: Option<(String, Option<i64>)> =
        sqlx::query_as("SELECT action, undone_at FROM audit_log WHERE id = ?1")
            .bind(audit_id)
            .fetch_optional(db.pool())
            .await?;
    let Some((action, undone)) = row else {
        anyhow::bail!("no audit entry {audit_id}; list_changes lists them")
    };
    anyhow::ensure!(
        undone.is_none(),
        "audit entry {audit_id} ({action}) is already undone"
    );
    match action.as_str() {
        "undo" => anyhow::bail!("audit entry {audit_id} is an undo; make the change again instead"),
        "person.forget" => {
            anyhow::bail!("forgetting a person deleted their data on purpose and can't be undone")
        }
        "color.set_profile" => {
            dailies_ingest::ingest::undo_color_profile(db, scheduler, audit_id, actor).await
        }
        a if dailies_core::curation::ACTIONS.contains(&a) => {
            dailies_core::curation::undo(db, audit_id, actor).await
        }
        a if dailies_core::sequences::ACTIONS.contains(&a) => {
            dailies_core::sequences::undo(db, audit_id, actor).await
        }
        a if dailies_core::trash::ACTIONS.contains(&a) => {
            dailies_core::trash::undo(db, audit_id, actor).await
        }
        a if a == dailies_core::trash::PURGE_ACTION => {
            anyhow::bail!(
                "deleting footage from this computer can't be undone; restore the clips from the backup in Recently deleted"
            )
        }
        a if ["person.", "face.", "voice.", "link."]
            .iter()
            .any(|p| a.starts_with(p)) =>
        {
            people.undo(db, audit_id, actor).await?;
            // The people undo records its own `undo` row; return it.
            Ok(
                sqlx::query_scalar("SELECT undone_by FROM audit_log WHERE id = ?1")
                    .bind(audit_id)
                    .fetch_one(db.pool())
                    .await?,
            )
        }
        other => anyhow::bail!("audit entry {audit_id} ({other}) can't be undone"),
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ChangeRow {
    pub audit_id: i64,
    /// Unix ms.
    pub at: i64,
    pub actor: String,
    pub action: String,
    pub summary: String,
    pub undone: bool,
    pub undoable: bool,
}

/// Recent audited changes, newest first (`undo` rows excluded), optionally by one actor.
/// Returns `(total, rows)`.
pub async fn list(
    db: &Db,
    actor: Option<&str>,
    limit: i64,
    offset: i64,
) -> anyhow::Result<(i64, Vec<ChangeRow>)> {
    let total: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE action != 'undo' AND (?1 IS NULL OR actor = ?1)",
    )
    .bind(actor)
    .fetch_one(db.pool())
    .await?;
    let rows = sqlx::query(
        "SELECT id, at, actor, action, before_json, after_json, undone_at FROM audit_log
         WHERE action != 'undo' AND (?1 IS NULL OR actor = ?1)
         ORDER BY id DESC LIMIT ?2 OFFSET ?3",
    )
    .bind(actor)
    .bind(limit)
    .bind(offset)
    .fetch_all(db.pool())
    .await?;
    let names: BTreeMap<i64, Option<String>> =
        sqlx::query_as::<_, (i64, Option<String>)>("SELECT id, name FROM people")
            .fetch_all(db.pool())
            .await?
            .into_iter()
            .collect();
    let collections: BTreeMap<i64, String> =
        sqlx::query_as::<_, (i64, String)>("SELECT id, name FROM collections")
            .fetch_all(db.pool())
            .await?
            .into_iter()
            .collect();
    let sequences = dailies_core::sequences::titles(db).await?;
    let out = rows
        .iter()
        .map(|r| {
            let action: String = r.get("action");
            let parse = |c: &str| {
                r.get::<Option<String>, _>(c)
                    .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                    .unwrap_or(Value::Null)
            };
            let (b, a) = (parse("before_json"), parse("after_json"));
            let undone = r.get::<Option<i64>, _>("undone_at").is_some();
            ChangeRow {
                audit_id: r.get("id"),
                at: r.get("at"),
                actor: r.get("actor"),
                summary: summary(&action, &b, &a, &names, &collections, &sequences),
                undoable: !undone
                    && action != "person.forget"
                    && action != dailies_core::trash::PURGE_ACTION,
                undone,
                action,
            }
        })
        .collect();
    Ok((total, out))
}

fn count(v: &Value) -> usize {
    v.as_array().map_or(0, Vec::len)
}

fn summary(
    action: &str,
    b: &Value,
    a: &Value,
    names: &BTreeMap<i64, Option<String>>,
    collections: &BTreeMap<i64, String>,
    sequences: &BTreeMap<i64, String>,
) -> String {
    let who = |v: &Value| {
        v.as_i64()
            .and_then(|p| names.get(&p).cloned().flatten())
            .unwrap_or_else(|| "someone".into())
    };
    let coll = |v: &Value| {
        v.as_i64()
            .and_then(|c| collections.get(&c).cloned())
            .map(|n| format!("\u{201c}{n}\u{201d}"))
            .unwrap_or_else(|| format!("collection {}", v))
    };
    let seq = |v: &Value| {
        v.as_i64()
            .and_then(|c| sequences.get(&c).cloned())
            .map(|n| format!("sequence \u{201c}{n}\u{201d}"))
            .unwrap_or_else(|| format!("sequence {}", v))
    };
    let tags = |v: &Value| {
        v.as_array()
            .map(|t| {
                t.iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default()
    };
    match action {
        "tag.add" => format!(
            "Tagged {} clip(s) {} ({} new tag link(s))",
            count(&a["clip_ids"]),
            tags(&a["tags"]),
            count(&a["added"])
        ),
        "tag.remove" => format!(
            "Removed tag(s) {} from {} clip(s)",
            tags(&a["tags"]),
            count(&b["removed"])
        ),
        "rating.set" => match a["rating"].as_i64() {
            Some(r) => format!("Rated {} clip(s) {r} star(s)", count(&a["clip_ids"])),
            None => format!("Cleared the rating of {} clip(s)", count(&a["clip_ids"])),
        },
        "collection.create" => format!(
            "Created collection \u{201c}{}\u{201d}",
            a["name"].as_str().unwrap_or("")
        ),
        "collection.add" => format!(
            "Added {} item(s) to {}",
            count(&a["added"]),
            coll(&a["collection_id"])
        ),
        "collection.remove" => format!(
            "Removed {} item(s) from {}",
            count(&b["removed"]),
            coll(&a["collection_id"])
        ),
        "sequence.create" => format!(
            "Created sequence \u{201c}{}\u{201d}",
            a["title"].as_str().unwrap_or("")
        ),
        "sequence.rename" => format!(
            "Renamed sequence \u{201c}{}\u{201d} to \u{201c}{}\u{201d}",
            b["title"].as_str().unwrap_or(""),
            a["title"].as_str().unwrap_or("")
        ),
        "sequence.add" => format!(
            "Added {} item(s) to {}",
            count(&a["added"]),
            seq(&a["sequence_id"])
        ),
        "sequence.remove" => format!(
            "Removed {} item(s) from {}",
            count(&b["removed"]),
            seq(&a["sequence_id"])
        ),
        "sequence.reorder" => format!("Reordered {}", seq(&a["sequence_id"])),
        "sequence.trim" => format!(
            "Trimmed an item of {} to {:.2}\u{2013}{:.2} s",
            seq(&a["sequence_id"]),
            a["t0"].as_f64().unwrap_or(0.0),
            a["t1"].as_f64().unwrap_or(0.0)
        ),
        "clip.delete" => format!(
            "Moved {} clip(s) to Recently deleted",
            count(&a["clip_ids"])
        ),
        "clip.restore" => format!(
            "Restored {} clip(s) from Recently deleted",
            count(&a["clip_ids"])
        ),
        "clip.restore_backup" => format!(
            "Brought back {} clip(s) from the backup",
            count(&a["clip_ids"])
        ),
        "clip.purge" => format!(
            "Deleted the footage of {} clip(s) from this computer (the backup copy is kept)",
            count(&a["clip_ids"])
        ),
        "color.set_profile" => format!(
            "Set the colour profile of {} clip(s) to {}",
            count(&a["clip_ids"]),
            a["profile"].as_str().unwrap_or("?")
        ),
        "person.rename" => format!(
            "Renamed {} to {}",
            b["name"].as_str().unwrap_or("someone"),
            a["name"].as_str().unwrap_or("")
        ),
        "person.merge" => format!(
            "Merged {} into {}",
            b["name"].as_str().unwrap_or("someone"),
            who(&a["person_id"])
        ),
        "person.forget" => "Forgot a person (their face and voice data was deleted)".into(),
        "face.name_cluster" => format!("Named a face group {}", who(&a["person_id"])),
        "voice.name_cluster" => format!("Named a voice {}", who(&a["person_id"])),
        "link.confirm" => format!("Linked a face and a voice as {}", who(&a["person_id"])),
        other => other.replace(['.', '_'], " "),
    }
}
