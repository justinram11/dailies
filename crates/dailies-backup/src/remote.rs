//! The remote as the backup logic sees it: a base (`dailies-gdrive:Dailies`) and paths
//! relative to it that mirror the library (`originals/...`, `library/...`).
//!
//! [`RcloneRemote`] is the real implementation; tests wrap it to inject faults (a remote
//! that lies about MD5s, drops uploads, loses its token).

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::rclone::{Progress, RcError, Rclone, is_auth_error, is_quota_error};

/// A file on the remote, path relative to the base with `/`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteEntry {
    pub path: String,
    pub size: u64,
    /// Lowercase hex, as the remote reports it. `None` = the remote reported no MD5.
    pub md5: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    NotFound,
    /// Token revoked/expired, bad client (alert: P9-T6).
    Auth,
    Quota,
    /// Couldn't reach rclone or the remote; retry later.
    Transient,
    /// The call was refused by a safety guard.
    Refused,
    Other,
}

#[derive(Debug, Clone, thiserror::Error)]
#[error("{message}")]
pub struct RemoteError {
    pub kind: ErrorKind,
    pub message: String,
}

impl RemoteError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

impl From<RcError> for RemoteError {
    fn from(e: RcError) -> Self {
        let message = e.message();
        let kind = match &e {
            RcError::Refused(_) => ErrorKind::Refused,
            RcError::Spawn(_) | RcError::Transport(_) => ErrorKind::Transient,
            RcError::Rclone { .. } if is_auth_error(&message) => ErrorKind::Auth,
            RcError::Rclone { .. } if is_quota_error(&message) => ErrorKind::Quota,
            RcError::Rclone { .. } if e.is_not_found() => ErrorKind::NotFound,
            RcError::Rclone { .. } => ErrorKind::Other,
        };
        RemoteError { kind, message }
    }
}

/// Remote quota (from `about`). Fields are `None` when the backend doesn't say.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct About {
    pub total: Option<u64>,
    pub used: Option<u64>,
    pub free: Option<u64>,
}

pub type ProgressFn<'a> = &'a (dyn Fn(Progress) + Send + Sync);

#[async_trait]
pub trait Remote: Send + Sync {
    /// `remote:base`, stored in `backups.remote`.
    fn id(&self) -> &str;
    /// Upload one local file to `rel` (copy, never sync; replaces a different file there).
    async fn upload(
        &self,
        local: &Path,
        rel: &str,
        progress: ProgressFn<'_>,
    ) -> Result<(), RemoteError>;
    /// One file, with its MD5 as the remote reports it.
    async fn stat(&self, rel: &str) -> Result<Option<RemoteEntry>, RemoteError>;
    /// Every file under `dir` (recursive), with MD5s. Missing dir = empty.
    async fn list(&self, dir: &str) -> Result<Vec<RemoteEntry>, RemoteError>;
    /// Download `rel` to the local path `dest` (overwrites `dest`).
    async fn download(
        &self,
        rel: &str,
        dest: &Path,
        progress: ProgressFn<'_>,
    ) -> Result<(), RemoteError>;
    /// Additive copy of a local directory to `dir` (never deletes remote files).
    async fn copy_dir_up(&self, local: &Path, dir: &str) -> Result<(), RemoteError>;
    /// Additive copy of a remote directory into a local one.
    async fn copy_dir_down(&self, dir: &str, local: &Path) -> Result<(), RemoteError>;
    /// Delete one remote file. Only `library/db/` snapshots and explicitly pruned
    /// `library/proxies/` files; everything else is refused.
    async fn delete_file(&self, rel: &str) -> Result<(), RemoteError>;
    /// Quota and, as a side effect, a token check (forces an OAuth refresh on Drive).
    async fn about(&self) -> Result<About, RemoteError>;
}

/// Paths the backup may delete (snapshot retention, explicit proxy prune).
pub fn deletable(rel: &str) -> bool {
    let n = rel.replace('\\', "/");
    !n.contains("..")
        && ((n.starts_with("library/db/") && n.ends_with(".sqlite.zst"))
            || n.starts_with("library/proxies/"))
}

/// The real remote, through `rclone rcd`.
pub struct RcloneRemote {
    pub rclone: Arc<Rclone>,
    /// `name:base`, e.g. `dailies-gdrive:Dailies`.
    pub base: String,
}

impl RcloneRemote {
    pub fn new(rclone: Arc<Rclone>, base: impl Into<String>) -> Self {
        Self {
            rclone,
            base: base.into(),
        }
    }

    /// rclone fs string for a local directory (forward slashes are fine on Windows).
    fn local_fs(p: &Path) -> String {
        p.to_string_lossy().replace('\\', "/")
    }

    fn rel_of(&self, item_path: &str, dir: &str) -> String {
        // rclone list paths are relative to the fs root, which here is the base, but some
        // backends answer relative to the listed dir; normalise to base-relative.
        let p = item_path.trim_start_matches('/');
        if dir.is_empty() || p.starts_with(&format!("{}/", dir.trim_end_matches('/'))) {
            p.to_owned()
        } else {
            format!("{}/{}", dir.trim_end_matches('/'), p)
        }
    }
}

fn split_parent(p: &Path) -> Result<(String, String), RemoteError> {
    let parent = p
        .parent()
        .ok_or_else(|| RemoteError::new(ErrorKind::Other, format!("no parent: {}", p.display())))?;
    let name = p
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| RemoteError::new(ErrorKind::Other, format!("bad name: {}", p.display())))?;
    Ok((RcloneRemote::local_fs(parent), name.to_owned()))
}

#[async_trait]
impl Remote for RcloneRemote {
    fn id(&self) -> &str {
        &self.base
    }

    async fn upload(
        &self,
        local: &Path,
        rel: &str,
        progress: ProgressFn<'_>,
    ) -> Result<(), RemoteError> {
        let (src_fs, src_name) = split_parent(local)?;
        self.rclone
            .call_job(
                "operations/copyfile",
                json!({
                    "srcFs": src_fs, "srcRemote": src_name,
                    "dstFs": self.base, "dstRemote": rel,
                    "_config": { "CheckSum": true },
                }),
                progress,
            )
            .await?;
        Ok(())
    }

    async fn stat(&self, rel: &str) -> Result<Option<RemoteEntry>, RemoteError> {
        Ok(self
            .rclone
            .stat(&self.base, rel)
            .await?
            .filter(|i| !i.is_dir)
            .map(|i| RemoteEntry {
                path: rel.to_owned(),
                size: i.size.max(0) as u64,
                md5: i.md5(),
            }))
    }

    async fn list(&self, dir: &str) -> Result<Vec<RemoteEntry>, RemoteError> {
        Ok(self
            .rclone
            .list(&self.base, dir, true)
            .await?
            .into_iter()
            .filter(|i| !i.is_dir)
            .map(|i| RemoteEntry {
                path: self.rel_of(&i.path, dir),
                size: i.size.max(0) as u64,
                md5: i.md5(),
            })
            .collect())
    }

    async fn download(
        &self,
        rel: &str,
        dest: &Path,
        progress: ProgressFn<'_>,
    ) -> Result<(), RemoteError> {
        let (dst_fs, dst_name) = split_parent(dest)?;
        std::fs::create_dir_all(dest.parent().expect("has parent"))
            .map_err(|e| RemoteError::new(ErrorKind::Other, e.to_string()))?;
        self.rclone
            .call_job(
                "operations/copyfile",
                json!({
                    "srcFs": self.base, "srcRemote": rel,
                    "dstFs": dst_fs, "dstRemote": dst_name,
                }),
                progress,
            )
            .await?;
        Ok(())
    }

    async fn copy_dir_up(&self, local: &Path, dir: &str) -> Result<(), RemoteError> {
        if !local.is_dir() {
            return Ok(());
        }
        let dst = format!("{}/{}", self.base.trim_end_matches('/'), dir);
        self.rclone
            .call_job(
                "sync/copy",
                json!({ "srcFs": Self::local_fs(local), "dstFs": dst,
                        "_config": { "CheckSum": true } }),
                &|_| {},
            )
            .await?;
        Ok(())
    }

    async fn copy_dir_down(&self, dir: &str, local: &Path) -> Result<(), RemoteError> {
        std::fs::create_dir_all(local)
            .map_err(|e| RemoteError::new(ErrorKind::Other, e.to_string()))?;
        if self.list(dir).await?.is_empty() {
            return Ok(());
        }
        let src = format!("{}/{}", self.base.trim_end_matches('/'), dir);
        self.rclone
            .call_job(
                "sync/copy",
                json!({ "srcFs": src, "dstFs": Self::local_fs(local),
                        "_config": { "CheckSum": true } }),
                &|_| {},
            )
            .await?;
        Ok(())
    }

    async fn delete_file(&self, rel: &str) -> Result<(), RemoteError> {
        if !deletable(rel) {
            return Err(RemoteError::new(
                ErrorKind::Refused,
                format!("refusing to delete {rel}"),
            ));
        }
        self.rclone
            .call(
                "operations/deletefile",
                json!({ "fs": self.base, "remote": rel }),
            )
            .await?;
        Ok(())
    }

    async fn about(&self) -> Result<About, RemoteError> {
        // `about` needs the remote root (`name:`), and the base folder may not exist yet.
        let root = match self.base.find(':') {
            Some(i) => self.base[..=i].to_owned(),
            None => self.base.clone(),
        };
        let v = match self
            .rclone
            .call("operations/about", json!({ "fs": root }))
            .await
        {
            Ok(v) => v,
            // Backends without quota info (memory, crypt): reachable is all we learn.
            Err(e)
                if e.message().to_ascii_lowercase().contains("not supported")
                    || e.message().to_ascii_lowercase().contains("doesn't support") =>
            {
                tracing::debug!("about: {}", e.message());
                return Ok(About::default());
            }
            Err(e) => return Err(e.into()),
        };
        Ok(About {
            total: v["total"].as_u64(),
            used: v["used"].as_u64(),
            free: v["free"].as_u64(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_snapshots_and_proxies_are_deletable() {
        assert!(deletable("library/db/library-20261124T000000Z.sqlite.zst"));
        assert!(deletable("library/proxies/12.mp4"));
        assert!(!deletable("library/db/notes.txt"));
        assert!(!deletable("library/manifest.json"));
        assert!(!deletable("originals/2026/2026-11-24/DJI_0001.MP4"));
        assert!(!deletable("library/proxies/../../originals/x"));
        assert!(!deletable("library/config/config.toml"));
    }
}
