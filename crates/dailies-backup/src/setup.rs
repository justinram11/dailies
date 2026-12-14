//! "Connect Google Drive" (P9-T1, D18).
//!
//! The app drives rclone's non-interactive config state machine:
//! `rclone config create dailies-gdrive drive scope=drive.file client_id=… client_secret=…
//! config_is_local=false --non-interactive` answers with a `config_token` question that
//! carries an `rclone authorize "drive" "<blob>"` command; the app runs that (browser
//! sign-in, rclone listens on `127.0.0.1:53682` for Google's redirect), feeds the token back
//! with `--continue`, and answers any further questions with their defaults. The token
//! stays in rclone's config file under the app config dir (`rclone/rclone.conf`).
//!
//! **The client is chosen once.** With `drive.file`, Drive only shows an app the files
//! created by the same OAuth client ID, so the client ID and scope are recorded in the
//! config and the manifest, and switching client while a backup exists is refused unless
//! the user moves to the full `drive` scope and confirms.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use dailies_core::config::BackupConfig;
use dailies_core::{Config, Db};
use serde::{Deserialize, Serialize};

use crate::rclone::{self, RcError, Rclone, RcloneOptions};
use crate::remote::{RcloneRemote, Remote};

pub const DRIVE_REMOTE: &str = "dailies-gdrive";
pub const BASE_FOLDER: &str = "Dailies";
/// `client_id` recorded when rclone's shared client is used.
pub const RCLONE_SHARED_CLIENT: &str = "rclone-default";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum DriveScope {
    /// Only files this client created (D18 default; non-sensitive, no Google review).
    #[default]
    #[serde(rename = "drive.file")]
    DriveFile,
    /// The whole Drive (needed only to move to another client and still see old files).
    #[serde(rename = "drive")]
    Drive,
}

impl DriveScope {
    pub fn as_str(self) -> &'static str {
        match self {
            DriveScope::DriveFile => "drive.file",
            DriveScope::Drive => "drive",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum OAuthClient {
    /// The user's own Google Cloud OAuth client (Desktop app), published "In production".
    #[serde(rename_all = "camelCase")]
    Own {
        client_id: String,
        client_secret: String,
    },
    /// rclone's built-in client: no setup, heavily rate-limited. Offered, not recommended.
    RcloneShared,
}

impl OAuthClient {
    pub fn id(&self) -> &str {
        match self {
            OAuthClient::Own { client_id, .. } => client_id,
            OAuthClient::RcloneShared => RCLONE_SHARED_CLIENT,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ConnectDrive {
    pub client: OAuthClient,
    pub scope: DriveScope,
    /// The user confirmed moving to another client (only honoured with `DriveScope::Drive`).
    pub confirm_client_switch: bool,
    /// Let rclone open the sign-in page in the default browser (off in tests).
    pub open_browser: bool,
    /// Folder in Drive that holds everything. Default `Dailies`.
    pub folder: String,
    /// How long to wait for the user to finish signing in.
    pub sign_in_timeout: Duration,
}

impl ConnectDrive {
    pub fn new(client: OAuthClient) -> Self {
        Self {
            client,
            scope: DriveScope::DriveFile,
            confirm_client_switch: false,
            open_browser: true,
            folder: BASE_FOLDER.into(),
            sign_in_timeout: Duration::from_secs(15 * 60),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SetupError {
    #[error(
        "that doesn't look like a Google OAuth client ID (it ends in .apps.googleusercontent.com)"
    )]
    InvalidClientId,
    #[error("the client secret is missing")]
    MissingSecret,
    #[error(
        "a backup made with OAuth client {current} already exists. With the drive.file scope, a \
         different client ({new}) could not see it, so switching is refused. To switch anyway, \
         choose the full \"drive\" scope and confirm."
    )]
    ClientSwitchRefused { current: String, new: String },
    #[error("rclone: {0}")]
    Rclone(#[from] RcError),
    #[error("the connection was set up but Drive can't be reached with it: {0}")]
    NotVerified(String),
    #[error(
        "rclone asked an unexpected question ({0}); connect with `rclone config` instead (see docs/google-drive.md)"
    )]
    Unexpected(String),
    #[error(transparent)]
    Config(#[from] dailies_core::config::ConfigError),
}

/// Validate a client ID the user pasted.
pub fn valid_client_id(id: &str) -> bool {
    let id = id.trim();
    id.ends_with(".apps.googleusercontent.com")
        && id.len() > ".apps.googleusercontent.com".len()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.' || c == '_')
}

/// D18: refuse a client switch while a backup exists, unless the user moves to the full
/// `drive` scope and confirms.
pub fn check_client_switch(
    current: &BackupConfig,
    backup_exists: bool,
    new_client_id: &str,
    new_scope: DriveScope,
    confirmed: bool,
) -> Result<(), SetupError> {
    if !backup_exists
        || current.remote_type != "drive"
        || current.client_id.is_empty()
        || current.client_id == new_client_id
    {
        return Ok(());
    }
    if new_scope == DriveScope::Drive && confirmed {
        tracing::warn!(
            from = %current.client_id, to = %new_client_id,
            "OAuth client switched with the full drive scope (confirmed by the user)"
        );
        return Ok(());
    }
    Err(SetupError::ClientSwitchRefused {
        current: current.client_id.clone(),
        new: new_client_id.to_owned(),
    })
}

/// Has anything been backed up to the configured remote (verified files or library blobs)?
pub async fn backup_exists(db: &Db, cfg: &BackupConfig) -> anyhow::Result<bool> {
    if !cfg.is_configured() {
        return Ok(false);
    }
    let n: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM backups WHERE remote = ?1)
              + (SELECT count(*) FROM backup_blobs WHERE remote = ?1)",
    )
    .bind(&cfg.rclone_remote)
    .fetch_one(db.pool())
    .await?;
    Ok(n > 0)
}

pub fn rclone_for(config_dir: &Path, exe: PathBuf, bwlimit: &str) -> Rclone {
    let path = rclone::config_path(config_dir);
    Rclone::new(RcloneOptions {
        exe,
        config_path: path,
        bwlimit: bwlimit.to_owned(),
    })
}

/// Connect Google Drive and record the choice in `config.toml`. `on_url` receives the
/// sign-in link (show it in case the browser doesn't open).
pub async fn connect_drive(
    config_dir: &Path,
    rclone_exe: PathBuf,
    req: &ConnectDrive,
    backup_exists: bool,
    on_url: &(dyn Fn(&str) + Send + Sync),
) -> Result<BackupConfig, SetupError> {
    let mut cfg = Config::load_or_init(config_dir)?;
    let (id, secret) = match &req.client {
        OAuthClient::Own {
            client_id,
            client_secret,
        } => {
            if !valid_client_id(client_id) {
                return Err(SetupError::InvalidClientId);
            }
            if client_secret.trim().is_empty() {
                return Err(SetupError::MissingSecret);
            }
            (client_id.trim().to_owned(), client_secret.trim().to_owned())
        }
        OAuthClient::RcloneShared => (String::new(), String::new()),
    };
    check_client_switch(
        &cfg.backup,
        backup_exists,
        req.client.id(),
        req.scope,
        req.confirm_client_switch,
    )?;
    let rc = Arc::new(rclone_for(config_dir, rclone_exe, ""));
    let mut params: Vec<(&str, &str)> = vec![("scope", req.scope.as_str())];
    if !id.is_empty() {
        params.push(("client_id", &id));
        params.push(("client_secret", &secret));
    }
    params.push(("config_is_local", "false"));
    let mut q = rc.config_step(DRIVE_REMOTE, "drive", &params, None).await?;
    let mut steps = 0;
    while let Some(question) = q {
        steps += 1;
        if steps > 10 {
            return Err(SetupError::Unexpected(question.name));
        }
        let answer = if question.name == "config_token" {
            let blob = question
                .authorize_blob()
                .ok_or_else(|| SetupError::Unexpected("config_token without a blob".into()))?;
            rc.authorize(
                "drive",
                &blob,
                req.open_browser,
                on_url,
                req.sign_in_timeout,
            )
            .await?
        } else {
            if !question.error.is_empty() {
                tracing::warn!(question = %question.name, "rclone config: {}", rclone::redact(&question.error));
            }
            question.default.clone()
        };
        q = rc
            .config_step(
                DRIVE_REMOTE,
                "drive",
                &params,
                Some((&question.state, &answer)),
            )
            .await?;
    }
    rclone::restrict_permissions(&rclone::config_path(config_dir));
    let base = format!("{DRIVE_REMOTE}:{}", req.folder.trim_matches('/'));
    let remote = RcloneRemote::new(rc.clone(), base.clone());
    let check = remote.about().await;
    rc.shutdown().await;
    check.map_err(|e| SetupError::NotVerified(e.message))?;
    cfg.backup.rclone_remote = base;
    cfg.backup.remote_type = "drive".into();
    cfg.backup.client_id = req.client.id().to_owned();
    cfg.backup.scope = req.scope.as_str().to_owned();
    cfg.save(config_dir)?;
    tracing::info!(client = %cfg.backup.client_id, scope = %cfg.backup.scope, "Google Drive connected");
    Ok(cfg.backup)
}

/// Back up to a folder through an rclone `alias` remote (an external disk, a NAS share, or
/// a scratch folder in tests). Same code path as Drive from here on.
pub async fn connect_folder(
    config_dir: &Path,
    rclone_exe: PathBuf,
    remote_name: &str,
    folder: &Path,
) -> Result<BackupConfig, SetupError> {
    let mut cfg = Config::load_or_init(config_dir)?;
    std::fs::create_dir_all(folder).map_err(|e| SetupError::NotVerified(e.to_string()))?;
    let rc = rclone_for(config_dir, rclone_exe, "");
    let target = folder.to_string_lossy().replace('\\', "/");
    let q = rc
        .config_step(remote_name, "alias", &[("remote", &target)], None)
        .await?;
    if let Some(q) = q {
        return Err(SetupError::Unexpected(q.name));
    }
    rclone::restrict_permissions(&rclone::config_path(config_dir));
    cfg.backup.rclone_remote = format!("{remote_name}:{BASE_FOLDER}");
    cfg.backup.remote_type = "alias".into();
    cfg.backup.client_id = String::new();
    cfg.backup.scope = String::new();
    cfg.save(config_dir)?;
    Ok(cfg.backup)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drive_cfg(client: &str) -> BackupConfig {
        BackupConfig {
            rclone_remote: "dailies-gdrive:Dailies".into(),
            remote_type: "drive".into(),
            client_id: client.into(),
            scope: "drive.file".into(),
            ..Default::default()
        }
    }

    #[test]
    fn client_ids_are_checked() {
        assert!(valid_client_id(
            "123456789012-abcdefghijklmnopqrstuvwxyz012345.apps.googleusercontent.com"
        ));
        assert!(!valid_client_id(".apps.googleusercontent.com"));
        assert!(!valid_client_id("123-abc"));
        assert!(!valid_client_id("x y.apps.googleusercontent.com"));
    }

    #[test]
    fn switching_client_with_a_backup_is_refused() {
        let cur = drive_cfg("a.apps.googleusercontent.com");
        let b = "b.apps.googleusercontent.com";
        // No backup yet: anything goes.
        assert!(check_client_switch(&cur, false, b, DriveScope::DriveFile, false).is_ok());
        // Same client again (reconnect after a revoked token): fine.
        assert!(
            check_client_switch(
                &cur,
                true,
                "a.apps.googleusercontent.com",
                DriveScope::DriveFile,
                false
            )
            .is_ok()
        );
        // Another client while a backup exists: refused...
        assert!(matches!(
            check_client_switch(&cur, true, b, DriveScope::DriveFile, false),
            Err(SetupError::ClientSwitchRefused { .. })
        ));
        // ...also when confirmed but still drive.file, or full drive but not confirmed...
        assert!(check_client_switch(&cur, true, b, DriveScope::DriveFile, true).is_err());
        assert!(check_client_switch(&cur, true, b, DriveScope::Drive, false).is_err());
        assert!(
            check_client_switch(
                &cur,
                true,
                RCLONE_SHARED_CLIENT,
                DriveScope::DriveFile,
                false
            )
            .is_err()
        );
        // ...and allowed with the full drive scope plus confirmation.
        assert!(check_client_switch(&cur, true, b, DriveScope::Drive, true).is_ok());
        // A folder backup has no client to protect.
        let folder = BackupConfig {
            remote_type: "alias".into(),
            ..drive_cfg("")
        };
        assert!(check_client_switch(&folder, true, b, DriveScope::DriveFile, false).is_ok());
    }
}
