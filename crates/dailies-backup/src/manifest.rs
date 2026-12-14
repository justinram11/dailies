//! `Dailies/library/manifest.json` (P9-T3): what a restore needs to know before it trusts
//! anything else: app and schema version, the OAuth client and scope (D18), the snapshots
//! and config files with their MD5s, and the models to re-download.

use serde::{Deserialize, Serialize};

use crate::remote::{Remote, RemoteEntry};

pub const MANIFEST_PATH: &str = "library/manifest.json";
pub const FORMAT: u32 = 1;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Manifest {
    pub format: u32,
    pub app_version: String,
    /// Highest applied migration of the library DB in the newest snapshot.
    pub schema_version: i64,
    pub created_at: i64,
    pub remote: RemoteInfo,
    pub library: LibraryCounts,
    /// Newest first.
    pub snapshots: Vec<FileRef>,
    pub config_files: Vec<FileRef>,
    pub models: Vec<ModelRef>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct RemoteInfo {
    /// rclone backend type (`drive`).
    pub r#type: String,
    /// OAuth client ID the backup was written with (D18).
    pub client_id: String,
    pub scope: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct LibraryCounts {
    pub clips: i64,
    pub files: i64,
    pub bytes: i64,
    pub files_verified: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileRef {
    /// Relative to the remote base.
    pub path: String,
    pub kind: String,
    pub size: u64,
    pub md5: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelRef {
    pub name: String,
    pub url: Option<String>,
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Validation {
    pub checked: usize,
    pub problems: Vec<String>,
}

impl Validation {
    pub fn ok(&self) -> bool {
        self.problems.is_empty()
    }
}

/// Check every file the manifest lists against the remote: there, same size, same MD5.
pub async fn validate(m: &Manifest, remote: &dyn Remote) -> anyhow::Result<Validation> {
    let mut v = Validation::default();
    let mut listing: Vec<RemoteEntry> = remote.list("library").await?;
    listing.sort_by(|a, b| a.path.cmp(&b.path));
    for f in m.snapshots.iter().chain(&m.config_files) {
        v.checked += 1;
        match listing.iter().find(|e| e.path == f.path) {
            None => v
                .problems
                .push(format!("{}: listed but not in the remote", f.path)),
            Some(e) if e.size != f.size => v.problems.push(format!(
                "{}: {} bytes, manifest says {}",
                f.path, e.size, f.size
            )),
            Some(e) => match &e.md5 {
                None => v
                    .problems
                    .push(format!("{}: remote reports no MD5", f.path)),
                Some(md5) if *md5 != f.md5 => v
                    .problems
                    .push(format!("{}: MD5 {md5}, manifest says {}", f.path, f.md5)),
                Some(_) => {}
            },
        }
    }
    if m.format > FORMAT {
        v.problems.push(format!(
            "manifest format {} is newer than this app understands ({FORMAT})",
            m.format
        ));
    }
    Ok(v)
}

/// Read the manifest from the remote (download to a temp file). `None` = no manifest.
pub async fn fetch(
    remote: &dyn Remote,
    tmp_dir: &std::path::Path,
) -> anyhow::Result<Option<Manifest>> {
    if remote.stat(MANIFEST_PATH).await?.is_none() {
        return Ok(None);
    }
    std::fs::create_dir_all(tmp_dir)?;
    let dest = tmp_dir.join(format!("manifest-{}.json", std::process::id()));
    remote.download(MANIFEST_PATH, &dest, &|_| {}).await?;
    let bytes = std::fs::read(&dest)?;
    let _ = std::fs::remove_file(&dest);
    Ok(Some(serde_json::from_slice(&bytes)?))
}
