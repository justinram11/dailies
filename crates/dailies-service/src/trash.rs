//! Deleting clips (D78) for the app, the local API and `dailiesd`: "Remove N clips from
//! the library" moves them to Recently deleted ([`dailies_core::trash`], undoable), and
//! "Also delete the footage from this computer" deletes their local files too
//! ([`dailies_backup::purge`], not undoable; the backup copy is always kept).
//!
//! Hard delete of a clip whose footage is not verified in the backup **right now** (or with
//! no backup connected) needs the confirmation phrase typed back ([`confirm_phrase`]); the
//! service re-checks the backup at delete time, never trusting the plan the dialog showed.
//! Not exposed over MCP (D60).

use std::collections::{BTreeSet, HashSet};

use dailies_backup::purge::PurgeOutcome;
use dailies_core::audit::{self, Actor};
use dailies_core::trash::{self, ClipState};
use dailies_jobs::priority;
use serde::Serialize;
use serde_json::json;

use crate::views::{self, LIB_SELECT_ANY, LibRow, LibraryClip};
use crate::{BackupHandle, Service};

/// The phrase typed to delete `n` clips that have no verified backup copy.
pub fn confirm_phrase(n: usize) -> String {
    if n == 1 {
        "delete 1 clip".into()
    } else {
        format!("delete {n} clips")
    }
}

/// Whether `typed` confirms deleting `n` unbacked clips (case and outer spaces ignored).
pub fn confirms(typed: Option<&str>, n: usize) -> bool {
    typed.is_some_and(|t| {
        let t = t.split_whitespace().collect::<Vec<_>>().join(" ");
        !t.is_empty() && t.eq_ignore_ascii_case(&confirm_phrase(n))
    })
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeletePlanClip {
    pub id: i64,
    pub original_name: String,
    pub local_date: Option<String>,
    pub start_utc: Option<i64>,
    pub duration_s: Option<f64>,
    /// `live`, `trash` or `purged`.
    pub state: ClipState,
    pub backed_up: bool,
    pub original_state: Option<String>,
    /// Bytes of this clip's files on this computer (what a hard delete frees).
    pub local_bytes: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeletePlan {
    pub purge: bool,
    pub clips: Vec<DeletePlanClip>,
    pub backup_connected: bool,
    /// The remote was asked just now (only for a hard delete).
    pub checked_remote: bool,
    pub remote_error: Option<String>,
    /// Clips whose footage is not verified in the backup right now.
    pub unbacked: Vec<i64>,
    /// What to type to delete the footage of `unbacked` (hard delete only).
    pub confirm_phrase: Option<String>,
    pub frees_bytes: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Skipped {
    pub clip_id: i64,
    pub reason: String,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteOutcome {
    /// The soft delete's audit row (undo brings the clips back); `None` for a hard delete
    /// whose clips were all already in Recently deleted.
    pub audit_id: Option<i64>,
    /// Moved to Recently deleted.
    pub deleted: Vec<i64>,
    /// Footage deleted from this computer.
    pub purged: Vec<i64>,
    pub skipped: Vec<Skipped>,
    pub freed_bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeletedClip {
    #[serde(flatten)]
    pub clip: LibraryClip,
    pub deleted_at: i64,
    /// `trash` or `purged`.
    pub deleted_state: ClipState,
    /// Every card file has a verified backup row (as last checked).
    pub backed_up: bool,
    /// Can come back: from Recently deleted (files here), or from the backup.
    pub restorable: bool,
    /// Restoring downloads the original from the backup first.
    pub restore_needs_download: bool,
    pub download_bytes: i64,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreOutcome {
    pub audit_id: Option<i64>,
    /// Back in the library.
    pub restored: Vec<i64>,
    /// Of those, the ones whose footage was downloaded from the backup (reprocessing queued).
    pub from_backup: Vec<i64>,
    pub failed: Vec<Skipped>,
}

/// What deleting needs from the service (the app, the local API and `dailiesd` share it).
#[derive(Clone)]
pub struct TrashCtx {
    pub db: dailies_core::Db,
    pub config_dir: std::path::PathBuf,
    pub backup: BackupHandle,
    pub scheduler: dailies_jobs::Scheduler,
    pub people: dailies_ai::faces::people::SharedPeople,
}

impl TrashCtx {
    pub fn of(svc: &Service) -> Self {
        Self {
            db: svc.db().clone(),
            config_dir: svc.config_dir().to_owned(),
            backup: svc.backup().clone(),
            scheduler: svc.scheduler().clone(),
            people: svc.people().clone(),
        }
    }
}

fn remote_of(cx: &TrashCtx) -> String {
    dailies_core::Config::load_or_init(&cx.config_dir)
        .map(|c| c.backup.rclone_remote)
        .unwrap_or_default()
}

fn unique(ids: &[i64]) -> Vec<i64> {
    ids.iter()
        .copied()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

type PlanRow = (
    i64,
    String,
    Option<String>,
    Option<i64>,
    Option<f64>,
    Option<String>,
    Option<String>,
    i64,
);

/// What the delete dialog shows: the clips, whether each is backed up (re-checked against
/// the remote now for a hard delete), what to type for the ones that aren't.
pub async fn plan(cx: &TrashCtx, clip_ids: &[i64], purge: bool) -> anyhow::Result<DeletePlan> {
    let ids = unique(clip_ids);
    anyhow::ensure!(!ids.is_empty(), "give at least one clip");
    anyhow::ensure!(
        ids.len() <= trash::MAX_CLIPS,
        "at most {} clips",
        trash::MAX_CLIPS
    );
    let remote = remote_of(cx);
    let mut clips = Vec::new();
    for &id in &ids {
        let r: Option<PlanRow> = sqlx::query_as(
            "SELECT c.id, c.original_name, c.local_date, c.start_utc, c.duration_s, c.deleted_state,
                (SELECT local_state FROM clip_files f WHERE f.clip_id = c.id AND f.role = 'original' LIMIT 1),
                (SELECT coalesce(sum(size), 0) FROM clip_files f WHERE f.clip_id = c.id AND f.local_state = 'present')
             FROM clips c WHERE c.id = ?1",
        )
        .bind(id)
        .fetch_optional(cx.db.pool())
        .await?;
        let Some((id, name, date, start, dur, st, orig, bytes)) = r else {
            anyhow::bail!("no clip {id}");
        };
        let backed_up = !remote.is_empty()
            && dailies_backup::verify::clip_is_backed_up(&cx.db, id, &remote).await?;
        clips.push(DeletePlanClip {
            id,
            original_name: name,
            local_date: date,
            start_utc: start,
            duration_s: dur,
            state: ClipState::from_db(st.as_deref()),
            backed_up,
            original_state: orig,
            local_bytes: bytes,
        });
    }
    let (mut checked_remote, mut remote_error) = (false, None);
    if purge {
        let todo: Vec<i64> = clips
            .iter()
            .filter(|c| c.state != ClipState::Purged)
            .map(|c| c.id)
            .collect();
        let check = cx.backup.check_backups(&todo).await?;
        checked_remote = check.checked_remote;
        remote_error = check.remote_error.clone();
        for c in &mut clips {
            if let Some(b) = check.backed_up.get(&c.id) {
                c.backed_up = *b;
            }
        }
    }
    let unbacked: Vec<i64> = clips
        .iter()
        .filter(|c| !c.backed_up && c.state != ClipState::Purged)
        .map(|c| c.id)
        .collect();
    Ok(DeletePlan {
        purge,
        frees_bytes: if purge {
            clips.iter().map(|c| c.local_bytes).sum()
        } else {
            0
        },
        backup_connected: !remote.is_empty(),
        checked_remote,
        remote_error,
        confirm_phrase: (purge && !unbacked.is_empty()).then(|| confirm_phrase(unbacked.len())),
        unbacked,
        clips,
    })
}

/// Remove clips from the library (soft), and with `purge` delete their footage from this
/// computer too. `confirm_unbacked` must be [`confirm_phrase`] for the number of clips
/// whose backup isn't verified right now (re-checked here), else nothing is deleted.
pub async fn delete(
    cx: &TrashCtx,
    clip_ids: &[i64],
    purge: bool,
    confirm_unbacked: Option<&str>,
    actor: Actor,
) -> anyhow::Result<DeleteOutcome> {
    let ids = unique(clip_ids);
    anyhow::ensure!(!ids.is_empty(), "give at least one clip");
    let mut out = DeleteOutcome::default();
    let mut only_copy_ok: HashSet<i64> = HashSet::new();
    if purge {
        // Fresh check, not the dialog's: refuse unless the typed phrase covers exactly
        // the clips that are the only copy now.
        let live_or_trash: Vec<i64> = {
            let mut v = Vec::new();
            for &c in &ids {
                match trash::state(&cx.db, c).await? {
                    None => anyhow::bail!("no clip {c}"),
                    Some(ClipState::Purged) => out.skipped.push(Skipped {
                        clip_id: c,
                        reason: "its footage was already deleted".into(),
                    }),
                    Some(_) => v.push(c),
                }
            }
            v
        };
        let check = cx.backup.check_backups(&live_or_trash).await?;
        let unbacked = check.unbacked(&live_or_trash);
        if !unbacked.is_empty() {
            anyhow::ensure!(
                confirms(confirm_unbacked, unbacked.len()),
                "{} of these clips {} not in your backup{}, so this would delete the only copy. Type \u{201c}{}\u{201d} to confirm.",
                unbacked.len(),
                if unbacked.len() == 1 { "is" } else { "are" },
                check
                    .remote_error
                    .as_deref()
                    .map(|e| format!(" (the backup couldn't be checked: {e})"))
                    .unwrap_or_default(),
                confirm_phrase(unbacked.len())
            );
            only_copy_ok.extend(unbacked);
        }
        if live_or_trash.is_empty() {
            return Ok(out);
        }
        let soft = to_trash(cx, &live_or_trash, actor).await?;
        out.audit_id = soft.0;
        out.deleted = soft.1;
        let results = cx.backup.purge(&live_or_trash, &only_copy_ok).await?;
        for (c, o) in results {
            match o {
                PurgeOutcome::Purged { bytes } => {
                    out.purged.push(c);
                    out.freed_bytes += bytes;
                }
                PurgeOutcome::Skipped { reason } => {
                    out.skipped.push(Skipped { clip_id: c, reason })
                }
            }
        }
        if !out.purged.is_empty() {
            let mut tx = cx.db.pool().begin_with("BEGIN IMMEDIATE").await?;
            audit::record(
                &mut tx,
                actor,
                trash::PURGE_ACTION,
                &json!({"clip_ids": ids, "only_copy": only_copy_ok.iter().collect::<BTreeSet<_>>()}),
                &json!({"clip_ids": out.purged, "freed_bytes": out.freed_bytes}),
            )
            .await?;
            tx.commit().await?;
            // Face and voice groups that lost members are recomputed (empty ones go).
            cx.people.faces.refresh_after_delete(&cx.db).await?;
            cx.people.voices.refresh_after_delete(&cx.db).await?;
        }
        // Clips purged in this call were not "moved to Recently deleted" for the user.
        out.deleted.retain(|c| !out.purged.contains(c));
    } else {
        let (audit_id, changed) = to_trash(cx, &ids, actor).await?;
        out.audit_id = audit_id;
        out.deleted = changed;
    }
    rebuild_days(cx, &ids).await?;
    Ok(out)
}

/// Soft-delete the live ones among `ids`; `(audit id, changed)` (no row when none changed
/// in a hard delete of clips already in the bin).
async fn to_trash(
    cx: &TrashCtx,
    ids: &[i64],
    actor: Actor,
) -> anyhow::Result<(Option<i64>, Vec<i64>)> {
    let mut live = Vec::new();
    for &c in ids {
        match trash::state(&cx.db, c).await? {
            Some(ClipState::Live) => live.push(c),
            Some(_) => {}
            None => anyhow::bail!("no clip {c}"),
        }
    }
    if live.is_empty() {
        return Ok((None, Vec::new()));
    }
    let ch = trash::soft_delete(&cx.db, &live, actor).await?;
    Ok((Some(ch.audit_id), ch.clip_ids))
}

/// Bring clips back: from Recently deleted as they were (undoable), or, when their
/// footage was deleted, by downloading it from the backup again (then every stage runs
/// again for them).
pub async fn restore(
    cx: &TrashCtx,
    clip_ids: &[i64],
    actor: Actor,
) -> anyhow::Result<RestoreOutcome> {
    let ids = unique(clip_ids);
    anyhow::ensure!(!ids.is_empty(), "give at least one clip");
    let mut out = RestoreOutcome::default();
    let (mut soft, mut hard) = (Vec::new(), Vec::new());
    for &c in &ids {
        match trash::state(&cx.db, c).await? {
            None => anyhow::bail!("no clip {c}"),
            Some(ClipState::Live) => out.failed.push(Skipped {
                clip_id: c,
                reason: "it is in the library".into(),
            }),
            Some(ClipState::Trash) => soft.push(c),
            Some(ClipState::Purged) => hard.push(c),
        }
    }
    if !soft.is_empty() {
        let ch = trash::restore(&cx.db, &soft, actor).await?;
        out.audit_id = Some(ch.audit_id);
        out.restored.extend(ch.clip_ids);
    }
    if !hard.is_empty() {
        let rep = cx.backup.rehydrate(&hard).await;
        let failures = match &rep {
            Ok(r) => r.failures.clone(),
            Err(e) => vec![format!("{e:#}")],
        };
        for c in hard {
            // The DB guard lets a purged clip back only with its original on disk.
            let r = sqlx::query(
                "UPDATE clips SET deleted_at = NULL, deleted_state = NULL WHERE id = ?1 AND deleted_state = 'purged'",
            )
            .bind(c)
            .execute(cx.db.pool())
            .await;
            match r {
                Ok(r) if r.rows_affected() == 1 => {
                    out.restored.push(c);
                    out.from_backup.push(c);
                }
                _ => out.failed.push(Skipped {
                    clip_id: c,
                    reason: if failures.is_empty() {
                        "its original couldn't be downloaded from the backup".into()
                    } else {
                        format!(
                            "couldn't download it from the backup: {}",
                            failures.join("; ")
                        )
                    },
                }),
            }
        }
        if !out.from_backup.is_empty() {
            let mut tx = cx.db.pool().begin_with("BEGIN IMMEDIATE").await?;
            audit::record(
                &mut tx,
                actor,
                "clip.restore_backup",
                &json!({}),
                &json!({"clip_ids": out.from_backup}),
            )
            .await?;
            tx.commit().await?;
        }
    }
    after_restore(cx, &out.restored).await?;
    Ok(out)
}

/// After clips came back (restore, undo of a delete): their stages and days run again.
pub async fn after_restore(cx: &TrashCtx, clips: &[i64]) -> anyhow::Result<()> {
    for &c in clips {
        cx.scheduler.reconcile_clip(c, priority::BACKFILL).await?;
    }
    rebuild_days(cx, clips).await?;
    cx.scheduler.kick();
    Ok(())
}

/// The days of `clips` are rebuilt (events and highlights without deleted clips, or with
/// restored ones): the newest live clip of each day re-runs its `day` stage.
pub async fn rebuild_days(cx: &TrashCtx, clips: &[i64]) -> anyhow::Result<()> {
    let mut dates: BTreeSet<String> = BTreeSet::new();
    for &c in clips {
        if let Some(Some(d)) =
            sqlx::query_scalar::<_, Option<String>>("SELECT local_date FROM clips WHERE id = ?1")
                .bind(c)
                .fetch_optional(cx.db.pool())
                .await?
        {
            dates.insert(d);
        }
    }
    for d in dates {
        let newest: Option<i64> = sqlx::query_scalar(
            "SELECT c.id FROM clips c JOIN stage_outputs o ON o.clip_id = c.id AND o.stage = 'day'
             WHERE c.local_date = ?1 AND c.deleted_at IS NULL ORDER BY c.start_utc DESC, c.id DESC LIMIT 1",
        )
        .bind(&d)
        .fetch_optional(cx.db.pool())
        .await?;
        if let Some(c) = newest {
            dailies_jobs::queue::invalidate_stages(&cx.db, c, &[dailies_core::stage_names::DAY])
                .await?;
            cx.scheduler.reconcile_clip(c, priority::BACKFILL).await?;
        }
    }
    cx.scheduler.kick();
    Ok(())
}

/// Recently deleted: every deleted clip, most recently deleted first, in the grid's shape
/// (a purged clip has no proxy or thumbnails any more).
pub async fn list_deleted(cx: &TrashCtx) -> anyhow::Result<Vec<DeletedClip>> {
    let remote = remote_of(cx);
    let rows: Vec<LibRow> = sqlx::query_as(&format!(
        "{LIB_SELECT_ANY} AND c.deleted_at IS NOT NULL ORDER BY c.deleted_at DESC, c.id DESC"
    ))
    .fetch_all(cx.db.pool())
    .await?;
    let clips = views::decorate(&cx.db, &remote, rows).await?;
    let mut out = Vec::with_capacity(clips.len());
    for clip in clips {
        let (at, st): (i64, Option<String>) =
            sqlx::query_as("SELECT deleted_at, deleted_state FROM clips WHERE id = ?1")
                .bind(clip.id)
                .fetch_one(cx.db.pool())
                .await?;
        let state = ClipState::from_db(st.as_deref());
        let backed_up = !remote.is_empty()
            && dailies_backup::verify::clip_is_backed_up(&cx.db, clip.id, &remote).await?;
        let (need, bytes): (i64, i64) = sqlx::query_as(&format!(
            "SELECT count(*), coalesce(sum(size), 0) FROM clip_files f
             WHERE f.clip_id = ?1 AND f.role IN {} AND f.local_state = 'evicted'
               AND EXISTS (SELECT 1 FROM backups b WHERE b.file_id = f.id AND b.remote = ?2
                           AND b.verified_at IS NOT NULL)",
            dailies_backup::verify::CARD_ROLES_SQL
        ))
        .bind(clip.id)
        .bind(&remote)
        .fetch_one(cx.db.pool())
        .await?;
        let orig_in_backup: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM clip_files f JOIN backups b ON b.file_id = f.id
                AND b.remote = ?2 AND b.verified_at IS NOT NULL
             WHERE f.clip_id = ?1 AND f.role = 'original')",
        )
        .bind(clip.id)
        .bind(&remote)
        .fetch_one(cx.db.pool())
        .await?;
        let purged = state == ClipState::Purged;
        out.push(DeletedClip {
            clip,
            deleted_at: at,
            deleted_state: state,
            backed_up,
            restorable: !purged || (!remote.is_empty() && orig_in_backup),
            restore_needs_download: purged && need > 0,
            download_bytes: if purged { bytes } else { 0 },
        });
    }
    Ok(out)
}
