//! Optional card cleanup (P10-T6): clear a card's clip files once **every** clip on it is
//! verified here and in the backup. Off by default (`ingest.offer_card_cleanup`); the
//! service adds the double confirmation (a one-time token from the plan, then the card's
//! label typed back).
//!
//! What "verified" means, checked fresh, right before anything is deleted:
//! - every media file the card holds now (as the source profile scans it: clips, their
//!   LRF/AAC/THM/SCR, unclassified DCIM files) is catalogued for **this card** with the
//!   same relative path, size and modification time: a clip shot after the import, or a
//!   changed file, blocks the cleanup;
//! - each catalogued file is `present` in the library with its catalogued size, and its
//!   xxh3-128 recomputed now equals the hash taken from the card at ingest;
//! - each file has a verified backup row and passes [`verify::recheck`] against the
//!   remote now (exists, not trashed, MD5 and size equal); every card file of each clip
//!   is verified ([`verify::clip_is_backed_up`]).
//!
//! It deletes exactly those files on the card (never the library, never anything the
//! catalogue doesn't know, never the camera's own index or system folders). It is not a
//! format. Each file is re-`stat`ed just before its delete and skipped if it changed.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use dailies_core::Db;
use dailies_ingest::source::{self, CardFile};
use serde::Serialize;
use sqlx::Row;

use crate::remote::ErrorKind;
use crate::upload::Ctx;
use crate::verify::{self, CARD_ROLES_SQL};

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CleanupFile {
    pub file_id: i64,
    pub clip_id: Option<i64>,
    pub role: String,
    /// Relative to the card root, `/`-separated.
    pub card_path: String,
    /// Library-relative.
    pub library_path: String,
    pub size: u64,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CleanupPlan {
    pub card_id: i64,
    pub root: PathBuf,
    pub label: Option<String>,
    pub clips: usize,
    pub files: Vec<CleanupFile>,
    pub bytes: u64,
    /// Why it can't be cleared (empty = it can).
    pub blockers: Vec<String>,
    /// Files on the card the profile ignores (system folders, the camera's index); they
    /// stay.
    pub left_alone: usize,
}

impl CleanupPlan {
    pub fn ok(&self) -> bool {
        self.blockers.is_empty() && !self.files.is_empty()
    }
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CleanupReport {
    pub deleted: usize,
    pub bytes: u64,
    /// Files skipped at the last moment (changed on the card) or that failed to delete.
    pub skipped: Vec<String>,
}

/// Test hooks.
#[derive(Default)]
pub struct CleanupFaults {
    /// Called after the checks pass and before the first delete (tests change things).
    pub before_delete: Option<Box<dyn Fn() + Send + Sync>>,
}

fn rel_key(s: &str) -> String {
    s.replace('\\', "/").to_ascii_lowercase()
}

/// Every check, fresh. `card_id` is the card the library knows; `root` where it is
/// mounted now.
pub async fn plan(ctx: &Ctx<'_>, card_id: i64, root: &Path) -> anyhow::Result<CleanupPlan> {
    let db = ctx.db;
    let mut p = CleanupPlan {
        card_id,
        root: root.to_owned(),
        ..Default::default()
    };
    p.label = sqlx::query_scalar("SELECT volume_label FROM cards WHERE id = ?1")
        .bind(card_id)
        .fetch_optional(db.pool())
        .await?
        .flatten();
    // 1. The root is a card, not the library (or a folder around it).
    let root_c = std::fs::canonicalize(root)
        .map_err(|e| anyhow::anyhow!("{} is not reachable: {e}", root.display()))?;
    let lib_c = std::fs::canonicalize(ctx.library.root())?;
    if root_c.starts_with(&lib_c) || lib_c.starts_with(&root_c) {
        p.blockers
            .push("that folder is (or contains) the library; refusing".into());
        return Ok(p);
    }
    // 2. What is on the card now, as the importer sees it.
    let Some(profile) = source::detect(root, true) else {
        p.blockers
            .push("no camera media found on this volume".into());
        return Ok(p);
    };
    let scan = profile.scan(root)?;
    p.left_alone = scan.ignored.len();
    let mut on_card: Vec<(String, CardFile)> = Vec::new();
    for g in &scan.clips {
        for (_, f) in g.files() {
            on_card.push((f.rel.clone(), f.clone()));
        }
    }
    for (_, f) in &scan.unclassified {
        on_card.push((f.rel.clone(), f.clone()));
    }
    // 3. Catalogued files of this card, by card path.
    let rows = sqlx::query(&format!(
        "SELECT id, clip_id, role, source_path, path, size, mtime, xxh3, local_state
         FROM clip_files WHERE card_id = ?1 AND role IN {CARD_ROLES_SQL} AND source_path IS NOT NULL"
    ))
    .bind(card_id)
    .fetch_all(db.pool())
    .await?;
    let mut by_rel: BTreeMap<String, Vec<sqlx::sqlite::SqliteRow>> = BTreeMap::new();
    for r in rows {
        let k = rel_key(&r.get::<String, _>("source_path"));
        by_rel.entry(k).or_default().push(r);
    }
    let mut unknown = Vec::new();
    let mut clips: BTreeSet<i64> = BTreeSet::new();
    for (rel, f) in &on_card {
        // The newest import of this path with the same size and mtime (a reused card
        // can have had an older file at the same name).
        let hit = by_rel.get(&rel_key(rel)).and_then(|v| {
            v.iter().rev().find(|r| {
                r.get::<i64, _>("size") as u64 == f.size
                    && r.get::<Option<i64>, _>("mtime")
                        .is_none_or(|m| (m - f.mtime_ms).abs() <= 2000)
            })
        });
        let Some(r) = hit else {
            unknown.push(rel.clone());
            continue;
        };
        let cf = CleanupFile {
            file_id: r.get("id"),
            clip_id: r.get("clip_id"),
            role: r.get("role"),
            card_path: rel.clone(),
            library_path: r.get("path"),
            size: f.size,
        };
        if let Some(c) = cf.clip_id {
            clips.insert(c);
        }
        let state: String = r.get("local_state");
        if state != "present" {
            p.blockers.push(format!(
                "{rel}: the library copy is {state} (only in the backup); keep the card"
            ));
        }
        let xxh3: Option<String> = r.get("xxh3");
        p.files.push(cf);
        if state == "present" {
            // Local copy, hashed now.
            let lp = ctx
                .library
                .join_relative(&p.files.last().unwrap().library_path)?;
            let want = xxh3.unwrap_or_default();
            let size = f.size;
            let got =
                tokio::task::spawn_blocking(move || dailies_ingest::copy::xxh3_file(&lp)).await?;
            match got {
                Ok((h, n)) if n == size && h.eq_ignore_ascii_case(&want) => {}
                Ok(_) => p
                    .blockers
                    .push(format!("{rel}: the library copy differs from the card")),
                Err(e) => p
                    .blockers
                    .push(format!("{rel}: the library copy can't be read ({e})")),
            }
        }
    }
    if !unknown.is_empty() {
        p.blockers.push(format!(
            "{} file(s) on the card are not imported yet (e.g. {}); import the card first",
            unknown.len(),
            unknown[0]
        ));
    }
    p.clips = clips.len();
    p.bytes = p.files.iter().map(|f| f.size).sum();
    if p.files.is_empty() && p.blockers.is_empty() {
        p.blockers.push("nothing on this card to clear".into());
        return Ok(p);
    }
    // 4. The backup, asked now.
    let remote_id = ctx.remote.id().to_owned();
    for f in &p.files.clone() {
        let observed = match ctx.remote.stat(&f.library_path).await {
            Ok(o) => o,
            Err(e) if e.kind == ErrorKind::NotFound => None,
            Err(e) => {
                p.blockers.push(format!(
                    "the backup couldn't be checked ({}); try again later",
                    e.message
                ));
                return Ok(p);
            }
        };
        let v = verify::recheck(db, f.file_id, &remote_id, observed.as_ref()).await?;
        if !v.is_verified() {
            p.blockers.push(format!(
                "{}: not verified in the backup ({v:?}); it will be uploaded again",
                f.card_path
            ));
        }
    }
    for c in &clips {
        if !verify::clip_is_backed_up(db, *c, &remote_id).await? {
            p.blockers.push(format!(
                "clip {c}: not every file of it is verified in the backup"
            ));
        }
    }
    Ok(p)
}

/// Run every check again and, only if all pass, delete the card's catalogued files.
pub async fn clear(
    ctx: &Ctx<'_>,
    card_id: i64,
    root: &Path,
    faults: Option<&CleanupFaults>,
) -> anyhow::Result<CleanupReport> {
    let p = plan(ctx, card_id, root).await?;
    anyhow::ensure!(
        p.ok(),
        "the card can't be cleared: {}",
        if p.blockers.is_empty() {
            "nothing to clear".to_owned()
        } else {
            p.blockers.join("; ")
        }
    );
    if let Some(h) = faults.and_then(|f| f.before_delete.as_ref()) {
        h();
    }
    let mut rep = CleanupReport::default();
    for f in &p.files {
        let abs = card_path(root, &f.card_path)?;
        // Same file as checked? (size from the scan a moment ago)
        match std::fs::metadata(&abs) {
            Ok(m) if m.is_file() && m.len() == f.size => {}
            _ => {
                rep.skipped
                    .push(format!("{} (changed on the card)", f.card_path));
                continue;
            }
        }
        match std::fs::remove_file(&abs) {
            Ok(()) => {
                rep.deleted += 1;
                rep.bytes += f.size;
            }
            Err(e) => rep.skipped.push(format!("{} ({e})", f.card_path)),
        }
    }
    tracing::info!(card_id, root = %root.display(), deleted = rep.deleted, bytes = rep.bytes, skipped = rep.skipped.len(), "card cleared");
    Ok(rep)
}

/// `root/rel`, refusing anything that leaves the card.
fn card_path(root: &Path, rel: &str) -> anyhow::Result<PathBuf> {
    let mut p = root.to_owned();
    for part in rel.split('/') {
        anyhow::ensure!(
            !part.is_empty() && part != "." && part != ".." && !part.contains(['\\', ':']),
            "unsafe card path {rel:?}"
        );
        p.push(part);
    }
    Ok(p)
}

/// Cards the library knows, with the folder/volume each was last imported from.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KnownCard {
    pub card_id: i64,
    pub label: Option<String>,
    pub serial: Option<String>,
    pub last_root: Option<String>,
    pub clips: i64,
}

pub async fn known_cards(db: &Db) -> anyhow::Result<Vec<KnownCard>> {
    let rows = sqlx::query(
        "SELECT c.id, c.volume_label, c.serial,
                (SELECT source_root FROM ingests i WHERE i.card_id = c.id ORDER BY i.id DESC LIMIT 1) AS root,
                (SELECT count(*) FROM clips k WHERE k.card_id = c.id) AS clips
         FROM cards c ORDER BY c.id",
    )
    .fetch_all(db.pool())
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| KnownCard {
            card_id: r.get("id"),
            label: r.get("volume_label"),
            serial: r.get("serial"),
            last_root: r.get("root"),
            clips: r.get("clips"),
        })
        .collect())
}
