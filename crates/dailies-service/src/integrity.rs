//! Library integrity check (P10-T5): DB consistency, a hash audit of the local originals,
//! and orphan detection. It only **reports**; nothing here deletes, moves or rewrites a
//! file or a row.
//!
//! - `PRAGMA integrity_check` on `library.sqlite` and the attached `vectors.sqlite`, plus
//!   `PRAGMA foreign_key_check`.
//! - Every card file (`original`, `lrf`, `aac`, `thm`, `scr`, `other`) marked `present`
//!   must be on disk with its catalogued size; with `full`, its xxh3-128 is recomputed and
//!   compared with the hash taken from the card at ingest (P2-T2). Evicted files are not
//!   expected on disk.
//! - Derived files (`proxy`, `audio` rows) must be on disk too.
//! - Orphans: files under `originals/`, `proxies/`, `audio/` that no `clip_files` row
//!   names, sprites in `thumbs/` and folders in `frames/` of clips that no longer exist.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Instant;

use dailies_core::{Db, Library};
use serde::{Deserialize, Serialize};
use sqlx::Row;

pub const LAST_REPORT_FILE: &str = "integrity-last.json";

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IntegrityOptions {
    /// Re-hash every local card file (reads every original: minutes per 100 GB).
    pub full: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FileIssue {
    pub file_id: i64,
    pub clip_id: Option<i64>,
    pub role: String,
    pub path: String,
    pub problem: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IntegrityReport {
    pub started_at: i64,
    pub elapsed_s: f64,
    pub full: bool,
    /// `["ok"]` when healthy, else SQLite's messages (capped).
    pub db_check: Vec<String>,
    pub vectors_check: Vec<String>,
    pub foreign_key_violations: i64,
    pub files_checked: u64,
    pub bytes_hashed: u64,
    /// Card files that are missing, have the wrong size, or (full) the wrong hash.
    pub card_file_issues: Vec<FileIssue>,
    /// Proxies / kept audio the catalogue lists but the disk doesn't have.
    pub derived_missing: Vec<FileIssue>,
    /// Library-relative paths of files nothing in the DB refers to.
    pub orphans: Vec<String>,
    pub orphan_bytes: u64,
    pub ok: bool,
}

/// Progress for the UI: (files done, files total, current path).
pub type ProgressFn<'a> = &'a (dyn Fn(u64, u64, &str) + Send + Sync);

pub async fn check(
    db: &Db,
    library: &Library,
    opts: IntegrityOptions,
    progress: ProgressFn<'_>,
) -> anyhow::Result<IntegrityReport> {
    let t0 = Instant::now();
    let mut r = IntegrityReport {
        started_at: dailies_core::db::now_ms(),
        full: opts.full,
        ..Default::default()
    };
    r.db_check = pragma_lines(db, "PRAGMA main.integrity_check(50)").await?;
    r.vectors_check = pragma_lines(db, "PRAGMA vec.integrity_check(50)")
        .await
        .unwrap_or_else(|e| vec![format!("could not check: {e}")]);
    r.foreign_key_violations = sqlx::query("PRAGMA main.foreign_key_check")
        .fetch_all(db.pool())
        .await?
        .len() as i64;

    let rows = sqlx::query(
        "SELECT id, clip_id, role, path, size, xxh3, local_state FROM clip_files ORDER BY id",
    )
    .fetch_all(db.pool())
    .await?;
    let total = rows.len() as u64;
    let mut known: HashSet<String> = HashSet::with_capacity(rows.len());
    for (i, row) in rows.iter().enumerate() {
        let id: i64 = row.get("id");
        let clip_id: Option<i64> = row.get("clip_id");
        let role: String = row.get("role");
        let rel: String = row.get("path");
        let size: i64 = row.get("size");
        let xxh3: Option<String> = row.get("xxh3");
        let state: String = row.get("local_state");
        known.insert(rel.to_ascii_lowercase());
        progress(i as u64, total, &rel);
        let issue = |problem: String| FileIssue {
            file_id: id,
            clip_id,
            role: role.clone(),
            path: rel.clone(),
            problem,
        };
        let Ok(abs) = library.join_relative(&rel) else {
            r.card_file_issues
                .push(issue("path is not inside the library".into()));
            continue;
        };
        let derived = role == "proxy" || role == "audio";
        if state != "present" {
            continue; // evicted (in the backup only) or missing (known gone)
        }
        r.files_checked += 1;
        let meta = std::fs::metadata(&abs);
        let problem = match &meta {
            Err(_) => Some("not on disk".to_owned()),
            Ok(m) if !derived && m.len() as i64 != size => {
                Some(format!("size {} on disk, {} catalogued", m.len(), size))
            }
            Ok(_) => None,
        };
        if let Some(p) = problem {
            if derived {
                r.derived_missing.push(issue(p));
            } else {
                r.card_file_issues.push(issue(p));
            }
            continue;
        }
        if opts.full && !derived {
            let want = xxh3.clone();
            let path = abs.clone();
            let got =
                tokio::task::spawn_blocking(move || dailies_ingest::copy::xxh3_file(&path)).await?;
            match (got, want) {
                (Ok((h, n)), Some(w)) => {
                    r.bytes_hashed += n;
                    if !h.eq_ignore_ascii_case(&w) {
                        r.card_file_issues
                            .push(issue("content differs from the card (xxh3)".into()));
                    }
                }
                (Ok((_, n)), None) => {
                    r.bytes_hashed += n;
                    r.card_file_issues
                        .push(issue("no hash in the catalogue to compare".into()));
                }
                (Err(e), _) => r.card_file_issues.push(issue(format!("unreadable: {e}"))),
            }
        }
    }
    progress(total, total, "");

    // Orphans.
    let clip_ids: HashSet<i64> = sqlx::query_scalar("SELECT id FROM clips")
        .fetch_all(db.pool())
        .await?
        .into_iter()
        .collect();
    let root = library.root().to_owned();
    for dir in ["originals", "proxies", "audio"] {
        for (rel, size) in walk(&root, &root.join(dir)) {
            if !known.contains(&rel.to_ascii_lowercase()) && !is_temp(&rel) {
                r.orphan_bytes += size;
                r.orphans.push(rel);
            }
        }
    }
    for (rel, size) in walk(&root, &root.join("thumbs")) {
        let stem = Path::new(&rel)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        if let Ok(id) = stem.parse::<i64>()
            && !clip_ids.contains(&id)
        {
            r.orphan_bytes += size;
            r.orphans.push(rel);
        }
    }
    if let Ok(rd) = std::fs::read_dir(root.join("frames")) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if let Ok(id) = name.parse::<i64>()
                && !clip_ids.contains(&id)
            {
                let size: u64 = walk(&root, &e.path()).iter().map(|(_, s)| s).sum();
                r.orphan_bytes += size;
                r.orphans.push(format!("frames/{name}/"));
            }
        }
    }
    r.orphans.sort();
    r.ok = r.db_check == ["ok"]
        && (r.vectors_check == ["ok"])
        && r.foreign_key_violations == 0
        && r.card_file_issues.is_empty()
        && r.derived_missing.is_empty();
    r.elapsed_s = t0.elapsed().as_secs_f64();
    // Kept for the diagnostics bundle and the Settings page.
    let _ = dailies_core::fsutil::write_atomic(
        &library.logs_dir().join(LAST_REPORT_FILE),
        serde_json::to_string_pretty(&r)
            .unwrap_or_default()
            .as_bytes(),
    );
    Ok(r)
}

pub fn last_report(library: &Library) -> Option<IntegrityReport> {
    let text = std::fs::read_to_string(library.logs_dir().join(LAST_REPORT_FILE)).ok()?;
    serde_json::from_str(&text).ok()
}

async fn pragma_lines(db: &Db, sql: &str) -> anyhow::Result<Vec<String>> {
    let rows = sqlx::query(sql).fetch_all(db.pool()).await?;
    Ok(rows
        .iter()
        .map(|r| r.try_get::<String, _>(0).unwrap_or_default())
        .collect())
}

fn is_temp(rel: &str) -> bool {
    rel.ends_with(".part") || rel.contains("/.")
}

/// Every file under `dir`, as (library-relative path with `/`, size).
fn walk(root: &Path, dir: &Path) -> Vec<(String, u64)> {
    let mut out = Vec::new();
    let mut stack: Vec<PathBuf> = vec![dir.to_owned()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                stack.push(p);
            } else if ft.is_file()
                && let Ok(rel) = p.strip_prefix(root)
            {
                let rel = rel
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy())
                    .collect::<Vec<_>>()
                    .join("/");
                out.push((rel, e.metadata().map(|m| m.len()).unwrap_or(0)));
            }
        }
    }
    out
}
