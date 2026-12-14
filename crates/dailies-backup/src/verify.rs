//! The one place that marks a file backed up (safety rule 3, per file).
//!
//! [`record_if_verified`] writes a `backups` row with `verified_at` only when the remote's
//! own report of the file has an MD5 and size equal to the ones computed from the card at
//! ingest (P2-T2). The DB enforces the same rule with triggers (migration 0003), so a bug
//! elsewhere can't sneak a verified row in either.

use dailies_core::Db;
use dailies_core::db::now_ms;
use serde::Serialize;
use sqlx::Row;

use crate::remote::RemoteEntry;

/// Roles copied from the card: uploaded, verified and (later) evicted per file.
/// `thm`/`scr` are tiny camera thumbnails; they are backed up and count towards "backed
/// up" too, so a clip is only "safe" when everything that came off the card is.
pub const CARD_ROLES: &[&str] = &["original", "lrf", "aac", "thm", "scr", "other"];
pub const CARD_ROLES_SQL: &str = "('original','lrf','aac','thm','scr','other')";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum Verdict {
    Verified,
    /// Not on the remote.
    Missing,
    /// The remote reported no MD5 (e.g. a backend without hashes): never trusted.
    NoRemoteHash,
    /// The catalogue has no MD5 for this file: can't be verified.
    NoLocalHash,
    Mismatch {
        remote_md5: Option<String>,
        remote_size: u64,
    },
    /// The entry is for another path than the file's.
    WrongPath,
}

impl Verdict {
    pub fn is_verified(&self) -> bool {
        *self == Verdict::Verified
    }
}

/// Compare a remote report with a file's catalogue hashes (pure; no DB).
pub fn judge(
    file_path: &str,
    file_md5: Option<&str>,
    file_size: u64,
    observed: Option<&RemoteEntry>,
) -> Verdict {
    let Some(e) = observed else {
        return Verdict::Missing;
    };
    if e.path != file_path {
        return Verdict::WrongPath;
    }
    let Some(want) = file_md5
        .map(str::to_ascii_lowercase)
        .filter(|s| s.len() == 32)
    else {
        return Verdict::NoLocalHash;
    };
    let Some(got) = e.md5.as_deref().map(str::to_ascii_lowercase) else {
        return Verdict::NoRemoteHash;
    };
    if got != want || e.size != file_size {
        return Verdict::Mismatch {
            remote_md5: Some(got),
            remote_size: e.size,
        };
    }
    Verdict::Verified
}

/// Judge `observed` for `file_id` on `remote`; on success upsert a verified `backups`
/// row, otherwise remove any row for that file and remote (it is no longer trustworthy).
pub async fn record_if_verified(
    db: &Db,
    file_id: i64,
    remote: &str,
    observed: Option<&RemoteEntry>,
    uploaded_now: bool,
) -> anyhow::Result<Verdict> {
    let row = sqlx::query("SELECT path, md5, size FROM clip_files WHERE id = ?1")
        .bind(file_id)
        .fetch_optional(db.pool())
        .await?;
    let Some(row) = row else {
        anyhow::bail!("clip_files row {file_id} not found");
    };
    let path: String = row.get("path");
    let md5: Option<String> = row.get("md5");
    let size: i64 = row.get("size");
    let v = judge(&path, md5.as_deref(), size as u64, observed);
    let now = now_ms();
    if v.is_verified() {
        let e = observed.expect("verified implies observed");
        sqlx::query(
            "INSERT INTO backups (file_id, remote, remote_path, remote_md5, remote_size,
                                  uploaded_at, verified_at, checked_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)
             ON CONFLICT (file_id, remote) DO UPDATE SET
                remote_path = excluded.remote_path, remote_md5 = excluded.remote_md5,
                remote_size = excluded.remote_size,
                uploaded_at = coalesce(excluded.uploaded_at, backups.uploaded_at),
                verified_at = excluded.verified_at, checked_at = excluded.checked_at",
        )
        .bind(file_id)
        .bind(remote)
        .bind(&e.path)
        .bind(e.md5.as_deref().map(str::to_ascii_lowercase))
        .bind(e.size as i64)
        .bind(uploaded_now.then_some(now))
        .bind(now)
        .execute(db.pool())
        .await?;
        sqlx::query("DELETE FROM backup_attempts WHERE file_id = ?1 AND remote = ?2")
            .bind(file_id)
            .bind(remote)
            .execute(db.pool())
            .await?;
    } else {
        clear(db, file_id, remote).await?;
    }
    Ok(v)
}

/// Re-check a file that already has a verified row against what the remote reports **now**
/// (P9-T4, right before an eviction). On success only `checked_at` (and the remote's own
/// facts, which the 0003 triggers check against the file) are refreshed, so the 0010
/// eviction guard sees a fresh check; `verified_at` keeps the original verification time.
/// On any other verdict the row is removed and the file's retry state reset, so the
/// upload worker re-uploads it on its next cycle (the local copy is still here).
pub async fn recheck(
    db: &Db,
    file_id: i64,
    remote: &str,
    observed: Option<&RemoteEntry>,
) -> anyhow::Result<Verdict> {
    let row = sqlx::query("SELECT path, md5, size FROM clip_files WHERE id = ?1")
        .bind(file_id)
        .fetch_optional(db.pool())
        .await?;
    let Some(row) = row else {
        anyhow::bail!("clip_files row {file_id} not found");
    };
    let path: String = row.get("path");
    let md5: Option<String> = row.get("md5");
    let size: i64 = row.get("size");
    let v = judge(&path, md5.as_deref(), size as u64, observed);
    if v.is_verified() {
        let e = observed.expect("verified implies observed");
        let n = sqlx::query(
            "UPDATE backups SET remote_path = ?3, remote_md5 = ?4, remote_size = ?5, checked_at = ?6
             WHERE file_id = ?1 AND remote = ?2 AND verified_at IS NOT NULL",
        )
        .bind(file_id)
        .bind(remote)
        .bind(&e.path)
        .bind(e.md5.as_deref().map(str::to_ascii_lowercase))
        .bind(e.size as i64)
        .bind(now_ms())
        .execute(db.pool())
        .await?
        .rows_affected();
        if n == 0 {
            // No verified row to refresh: not backed up as far as we know.
            return Ok(Verdict::Missing);
        }
    } else {
        clear(db, file_id, remote).await?;
        sqlx::query("DELETE FROM backup_attempts WHERE file_id = ?1 AND remote = ?2")
            .bind(file_id)
            .bind(remote)
            .execute(db.pool())
            .await?;
    }
    Ok(v)
}

/// Forget a file's backup on `remote` (it went missing or changed there).
pub async fn clear(db: &Db, file_id: i64, remote: &str) -> anyhow::Result<()> {
    sqlx::query("DELETE FROM backups WHERE file_id = ?1 AND remote = ?2")
        .bind(file_id)
        .bind(remote)
        .execute(db.pool())
        .await?;
    Ok(())
}

/// A clip is backed up when **every** card file of it has a verified row on `remote`.
pub async fn clip_is_backed_up(db: &Db, clip_id: i64, remote: &str) -> anyhow::Result<bool> {
    let (total, verified): (i64, i64) = sqlx::query_as(&format!(
        "SELECT count(*),
                count(b.file_id)
         FROM clip_files f
         LEFT JOIN backups b ON b.file_id = f.id AND b.remote = ?2 AND b.verified_at IS NOT NULL
         WHERE f.clip_id = ?1 AND f.role IN {CARD_ROLES_SQL}"
    ))
    .bind(clip_id)
    .bind(remote)
    .fetch_one(db.pool())
    .await?;
    Ok(total > 0 && total == verified)
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct BackupCounts {
    pub files_total: i64,
    pub files_verified: i64,
    pub files_pending: i64,
    pub files_failing: i64,
    pub bytes_total: i64,
    pub bytes_pending: i64,
    pub clips_total: i64,
    pub clips_backed_up: i64,
}

/// Counts for the status line (and P9-T6).
pub async fn counts(db: &Db, remote: &str) -> anyhow::Result<BackupCounts> {
    let r = sqlx::query(&format!(
        "SELECT count(*) AS files_total,
                coalesce(sum(f.size), 0) AS bytes_total,
                count(b.file_id) AS files_verified,
                coalesce(sum(CASE WHEN b.file_id IS NULL THEN f.size ELSE 0 END), 0) AS bytes_pending,
                count(CASE WHEN b.file_id IS NULL AND a.attempts > 0 THEN 1 END) AS files_failing
         FROM clip_files f
         LEFT JOIN backups b ON b.file_id = f.id AND b.remote = ?1 AND b.verified_at IS NOT NULL
         LEFT JOIN backup_attempts a ON a.file_id = f.id AND a.remote = ?1
         WHERE f.role IN {CARD_ROLES_SQL} AND f.local_state != 'missing'"
    ))
    .bind(remote)
    .fetch_one(db.pool())
    .await?;
    let files_total: i64 = r.get("files_total");
    let files_verified: i64 = r.get("files_verified");
    let (clips_total, clips_backed_up): (i64, i64) = sqlx::query_as(&format!(
        "SELECT count(*), coalesce(sum(ok), 0) FROM (
            SELECT c.id, (count(f.id) > 0 AND count(f.id) = count(b.file_id)) AS ok
            FROM clips c
            JOIN clip_files f ON f.clip_id = c.id AND f.role IN {CARD_ROLES_SQL}
            LEFT JOIN backups b ON b.file_id = f.id AND b.remote = ?1 AND b.verified_at IS NOT NULL
            WHERE c.source_profile != 'demo'
            GROUP BY c.id)"
    ))
    .bind(remote)
    .fetch_one(db.pool())
    .await?;
    Ok(BackupCounts {
        files_total,
        files_verified,
        files_pending: files_total - files_verified,
        files_failing: r.get("files_failing"),
        bytes_total: r.get("bytes_total"),
        bytes_pending: r.get("bytes_pending"),
        clips_total,
        clips_backed_up,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e(path: &str, size: u64, md5: Option<&str>) -> RemoteEntry {
        RemoteEntry {
            path: path.into(),
            size,
            md5: md5.map(Into::into),
        }
    }

    const M: &str = "b1946ac92492d2347c6235b4d2611184";

    #[test]
    fn judge_is_strict() {
        let p = "originals/2026/2026-11-24/a.MP4";
        assert_eq!(
            judge(p, Some(M), 6, Some(&e(p, 6, Some(M)))),
            Verdict::Verified
        );
        // Case of the remote's hex doesn't matter.
        assert_eq!(
            judge(p, Some(M), 6, Some(&e(p, 6, Some(&M.to_uppercase())))),
            Verdict::Verified
        );
        assert_eq!(judge(p, Some(M), 6, None), Verdict::Missing);
        assert_eq!(
            judge(p, Some(M), 6, Some(&e(p, 6, None))),
            Verdict::NoRemoteHash
        );
        assert_eq!(
            judge(p, None, 6, Some(&e(p, 6, Some(M)))),
            Verdict::NoLocalHash
        );
        assert_eq!(
            judge(p, Some(""), 6, Some(&e(p, 6, Some("")))),
            Verdict::NoLocalHash
        );
        assert!(matches!(
            judge(p, Some(M), 6, Some(&e(p, 7, Some(M)))),
            Verdict::Mismatch { .. }
        ));
        assert!(matches!(
            judge(
                p,
                Some(M),
                6,
                Some(&e(p, 6, Some("00000000000000000000000000000000")))
            ),
            Verdict::Mismatch { .. }
        ));
        assert_eq!(
            judge(p, Some(M), 6, Some(&e("originals/other.MP4", 6, Some(M)))),
            Verdict::WrongPath
        );
    }
}
