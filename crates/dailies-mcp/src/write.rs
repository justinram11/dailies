//! The guarded write tools (P8-T3). Each calls the same service function the app does
//! (People facade, [`dailies_core::curation`], the audited colour override), records one
//! `audit_log` row with actor `mcp` and returns its `audit_id` so the agent (or the user)
//! can `undo` it. No tool here deletes media, and `person.forget` is not offered at all.

use dailies_core::audit::Actor;
use dailies_core::curation::{self, ItemRange};
use serde_json::{Value, json};

use crate::changes;
use crate::read::ToolError;
use crate::{
    AddToCollectionArgs, ClipsTagsArgs, CollectionArgs, CreateCollectionArgs, ListChangesArgs,
    McpContext, MergePeopleArgs, RatingArgs, RemoveFromCollectionArgs, SetColorProfileArgs,
    SetPersonNameArgs, UndoArgs,
};

type R = Result<Value, ToolError>;

const ACTOR: Actor = Actor::Mcp;

/// Service errors: a missing id is "not found", a refused value is "invalid"; database
/// and I/O failures stay internal.
fn refused(e: anyhow::Error) -> ToolError {
    if e.downcast_ref::<sqlx::Error>().is_some() || e.downcast_ref::<std::io::Error>().is_some() {
        return ToolError::Internal(e);
    }
    let msg = format!("{e:#}");
    if msg.starts_with("no ") {
        ToolError::NotFound(msg)
    } else {
        ToolError::Invalid(msg)
    }
}

fn done(audit_id: i64, mut extra: Value, next: Vec<String>) -> Value {
    let mut steps = next;
    steps.push(format!(
        "undo({{\"audit_id\": {audit_id}}}) reverts this change"
    ));
    if let Value::Object(m) = &mut extra {
        m.insert("ok".into(), json!(true));
        m.insert("audit_id".into(), json!(audit_id));
        m.insert("next_steps".into(), json!(steps));
    }
    extra
}

async fn person_name(ctx: &McpContext, id: i64) -> Result<Option<String>, ToolError> {
    let n: Option<Option<String>> = sqlx::query_scalar("SELECT name FROM people WHERE id = ?1")
        .bind(id)
        .fetch_optional(ctx.db.pool())
        .await?;
    match n {
        Some(n) => Ok(n),
        None => Err(ToolError::NotFound(format!(
            "no person {id}; list_people lists them"
        ))),
    }
}

pub async fn set_person_name(ctx: &McpContext, a: SetPersonNameArgs) -> R {
    let old = person_name(ctx, a.person_id).await?;
    let o = ctx
        .people
        .rename_person(&ctx.db, a.person_id, &a.name, ACTOR)
        .await
        .map_err(refused)?;
    let new = person_name(ctx, a.person_id).await?;
    Ok(done(
        o.audit_id,
        json!({"person_id": a.person_id, "old_name": old, "name": new}),
        vec![format!(
            "get_person({{\"id\": {}}}) shows where they appear",
            a.person_id
        )],
    ))
}

pub async fn merge_people(ctx: &McpContext, a: MergePeopleArgs) -> R {
    if a.keep_person_id == a.merge_person_id {
        return Err(ToolError::Invalid(
            "keep_person_id and merge_person_id are the same person".into(),
        ));
    }
    let keep = person_name(ctx, a.keep_person_id).await?;
    let gone = person_name(ctx, a.merge_person_id).await?;
    let o = ctx
        .people
        .merge_people(&ctx.db, a.keep_person_id, a.merge_person_id, ACTOR)
        .await
        .map_err(refused)?;
    Ok(done(
        o.audit_id,
        json!({
            "person_id": a.keep_person_id,
            "name": keep,
            "merged_person_id": a.merge_person_id,
            "merged_name": gone,
        }),
        vec![format!(
            "get_person({{\"id\": {}}}) shows the merged appearances",
            a.keep_person_id
        )],
    ))
}

pub async fn tag_clip(ctx: &McpContext, a: ClipsTagsArgs) -> R {
    let c = curation::tag_clips(&ctx.db, &a.clip_ids, &a.tags, ACTOR)
        .await
        .map_err(refused)?;
    Ok(done(
        c.audit_id,
        json!({"clip_ids": a.clip_ids, "tags": a.tags, "added": c.changed}),
        vec![format!(
            "search({{\"query\": \"\", \"filters\": {{\"tags\": {}}}}}) lists the tagged clips",
            json!(a.tags)
        )],
    ))
}

pub async fn untag_clip(ctx: &McpContext, a: ClipsTagsArgs) -> R {
    let c = curation::untag_clips(&ctx.db, &a.clip_ids, &a.tags, ACTOR)
        .await
        .map_err(refused)?;
    Ok(done(
        c.audit_id,
        json!({"clip_ids": a.clip_ids, "tags": a.tags, "removed": c.changed}),
        vec![],
    ))
}

pub async fn set_rating(ctx: &McpContext, a: RatingArgs) -> R {
    let c = curation::set_rating(&ctx.db, &a.clip_ids, a.rating, ACTOR)
        .await
        .map_err(refused)?;
    Ok(done(
        c.audit_id,
        json!({"clip_ids": a.clip_ids, "rating": a.rating, "changed": c.changed}),
        vec!["search with filters.min_rating finds the best-rated clips".into()],
    ))
}

pub async fn list_tags(ctx: &McpContext) -> R {
    let tags = curation::list_tags(&ctx.db).await?;
    Ok(json!({
        "tags": tags.iter().map(|t| json!({"name": t.name, "clips": t.clips})).collect::<Vec<_>>(),
        "next_steps": ["search({\"query\": \"\", \"filters\": {\"tags\": [\"<name>\"]}}) lists a tag's clips"],
    }))
}

pub async fn list_collections(ctx: &McpContext) -> R {
    let cols = curation::list_collections(&ctx.db).await?;
    Ok(json!({
        "collections": cols.iter().map(|c| json!({
            "collection_id": c.collection_id, "name": c.name, "kind": c.kind, "items": c.items,
        })).collect::<Vec<_>>(),
        "next_steps": [
            "get_collection({\"collection_id\": N}) lists its clips",
            "create_collection({\"name\": \"...\"}) then add_to_collection to make a new one",
        ],
    }))
}

pub async fn get_collection(ctx: &McpContext, a: CollectionArgs) -> R {
    let Some((info, items)) = curation::collection(&ctx.db, a.collection_id).await? else {
        return Err(ToolError::NotFound(format!(
            "no collection {}; list_collections lists them",
            a.collection_id
        )));
    };
    let mut out = Vec::new();
    for it in &items {
        type ClipRow = (String, Option<String>, Option<i64>, Option<i64>);
        let row: Option<ClipRow> = sqlx::query_as(
            "SELECT original_name, local_date, start_utc, tz_offset_min FROM clips WHERE id = ?1",
        )
        .bind(it.clip_id)
        .fetch_optional(ctx.db.pool())
        .await?;
        let mut o = json!({"clip_id": it.clip_id, "position": it.position});
        if let Some((name, date, start, tz)) = row {
            o["clip"] = json!(name);
            o["date"] = json!(date);
            o["at"] = json!(crate::fmt::local_iso(
                start.map(|s| s + (it.t0.unwrap_or(0.0) * 1000.0) as i64),
                tz
            ));
        }
        if let (Some(t0), Some(t1)) = (it.t0, it.t1) {
            o["t0"] = json!(crate::fmt::secs(t0));
            o["t1"] = json!(crate::fmt::secs(t1));
            o["timecode"] = json!(crate::fmt::timecode(t0));
        }
        out.push(o);
    }
    Ok(json!({
        "collection_id": info.collection_id,
        "name": info.name,
        "kind": info.kind,
        "items": out,
        "next_steps": ["get_clip / get_frames on an item's clip_id (and t0) to look closer"],
    }))
}

pub async fn create_collection(ctx: &McpContext, a: CreateCollectionArgs) -> R {
    let (cid, c) = curation::create_collection(&ctx.db, &a.name, ACTOR)
        .await
        .map_err(refused)?;
    Ok(done(
        c.audit_id,
        json!({"collection_id": cid, "name": curation::clean_name(&a.name).unwrap_or_default()}),
        vec![format!(
            "add_to_collection({{\"collection_id\": {cid}, \"items\": [{{\"clip_id\": N}}]}}) adds clips"
        )],
    ))
}

pub async fn add_to_collection(ctx: &McpContext, a: AddToCollectionArgs) -> R {
    let items: Vec<ItemRange> = a
        .items
        .iter()
        .map(|i| ItemRange {
            clip_id: i.clip_id,
            t0: i.t0,
            t1: i.t1,
        })
        .collect();
    let c = curation::add_to_collection(&ctx.db, a.collection_id, &items, ACTOR)
        .await
        .map_err(refused)?;
    Ok(done(
        c.audit_id,
        json!({"collection_id": a.collection_id, "added": c.changed}),
        vec![format!(
            "get_collection({{\"collection_id\": {}}}) shows it",
            a.collection_id
        )],
    ))
}

pub async fn remove_from_collection(ctx: &McpContext, a: RemoveFromCollectionArgs) -> R {
    let c = curation::remove_from_collection(&ctx.db, a.collection_id, &a.clip_ids, ACTOR)
        .await
        .map_err(refused)?;
    Ok(done(
        c.audit_id,
        json!({"collection_id": a.collection_id, "removed": c.changed}),
        vec![],
    ))
}

pub async fn set_color_profile(ctx: &McpContext, a: SetColorProfileArgs) -> R {
    let Some(p) = dailies_ingest::color::Profile::parse(a.profile.trim()) else {
        return Err(ToolError::Invalid(format!(
            "unknown profile {:?}: use dlog, dlog2, hlg, rec709 or unknown",
            a.profile
        )));
    };
    let id =
        dailies_ingest::ingest::apply_color_profile(&ctx.db, &ctx.scheduler, &a.clip_ids, p, ACTOR)
            .await
            .map_err(refused)?;
    Ok(done(
        id,
        json!({
            "clip_ids": a.clip_ids,
            "profile": p.as_str(),
            "reprocessing": dailies_ingest::ingest::COLOR_DEPENDENT_STAGES,
        }),
        vec!["library_stats shows the re-processing backlog; get_clip shows a clip's processing state".into()],
    ))
}

pub async fn list_changes(ctx: &McpContext, a: ListChangesArgs) -> R {
    let actor = match a.actor.as_deref().map(str::trim) {
        None | Some("") | Some("mcp") => Some("mcp"),
        Some("ui") => Some("ui"),
        Some("system") => Some("system"),
        Some("all") => None,
        Some(o) => {
            return Err(ToolError::Invalid(format!(
                "`actor` is mcp (default), ui, system or all, got {o:?}"
            )));
        }
    };
    let limit = a.limit.unwrap_or(20).clamp(1, 200) as i64;
    let offset = a.offset.unwrap_or(0) as i64;
    let (total, rows) = changes::list(&ctx.db, actor, limit, offset).await?;
    let returned = rows.len();
    let next = offset + returned as i64;
    Ok(json!({
        "total": total,
        "offset": offset,
        "next_offset": if returned > 0 && next < total { json!(next) } else { Value::Null },
        "changes": rows.iter().map(|r| {
            let mut o = json!({
                "audit_id": r.audit_id,
                "at": crate::fmt::local_iso(Some(r.at), Some(local_offset_min(r.at))),
                "actor": r.actor,
                "action": r.action,
                "summary": r.summary,
            });
            if r.undone { o["undone"] = json!(true); }
            // Only the agent's own changes can be undone over MCP.
            o["undoable"] = json!(r.undoable && r.actor == "mcp");
            o
        }).collect::<Vec<_>>(),
        "next_steps": ["undo({\"audit_id\": N}) reverts one of your changes"],
    }))
}

/// This machine's UTC offset at `ms` (audit times are machine times, not clip times).
fn local_offset_min(ms: i64) -> i64 {
    use chrono::{Local, TimeZone};
    Local
        .timestamp_millis_opt(ms)
        .single()
        .map(|t| i64::from(t.offset().local_minus_utc()) / 60)
        .unwrap_or(0)
}

pub async fn undo(ctx: &McpContext, a: UndoArgs) -> R {
    let row: Option<(String, String)> =
        sqlx::query_as("SELECT actor, action FROM audit_log WHERE id = ?1")
            .bind(a.audit_id)
            .fetch_optional(ctx.db.pool())
            .await?;
    let Some((actor, action)) = row else {
        return Err(ToolError::NotFound(format!(
            "no change {}; list_changes lists your recent changes",
            a.audit_id
        )));
    };
    if actor != "mcp" {
        return Err(ToolError::Invalid(format!(
            "change {} ({action}) was made in the app ({actor}), not over MCP; the user can undo it there",
            a.audit_id
        )));
    }
    let undo_id = changes::undo(&ctx.db, &ctx.people, &ctx.scheduler, a.audit_id, ACTOR)
        .await
        .map_err(refused)?;
    Ok(json!({
        "ok": true,
        "undone_audit_id": a.audit_id,
        "action": action,
        "undo_audit_id": undo_id,
        "next_steps": ["list_changes shows what is left"],
    }))
}
