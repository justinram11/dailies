//! rclone driver (D8): a supervised `rclone rcd` for transfers and listings, plus the
//! non-interactive `rclone config` state machine and `rclone authorize` for setup (P9-T1).
//!
//! `rcd` listens on `127.0.0.1` with a random port, user and password per start, and never
//! serves files. Calls go through [`Rclone::call`], which only accepts an **allowlist** of
//! rc methods: nothing that syncs, moves or purges is reachable (safety rule 2), and
//! `operations/deletefile` is refused for anything under `originals/`.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::Mutex;

use dailies_core::sidecar::no_console_window;

/// rc methods Dailies may call. Everything else is refused before it reaches rclone.
pub const ALLOWED_METHODS: &[&str] = &[
    "rc/noop",
    "core/version",
    "core/stats",
    "core/quit",
    "core/bwlimit",
    "job/status",
    "job/stop",
    "operations/about",
    "operations/fsinfo",
    "operations/stat",
    "operations/list",
    "operations/copyfile",
    // Guarded below: never under `originals/`. Used for snapshot retention and the
    // explicit proxy prune only.
    "operations/deletefile",
    // Additive directory copy (proxies/, audio/, restore). `sync/sync`, `sync/move`,
    // `sync/bisync`, `operations/purge`, `operations/delete`, `operations/movefile`,
    // `operations/rmdirs` and `operations/cleanup` are deliberately absent.
    "sync/copy",
];

#[derive(Debug, Clone, thiserror::Error)]
pub enum RcError {
    #[error("rclone call {0} is not allowed")]
    Refused(String),
    #[error("could not run rclone: {0}")]
    Spawn(String),
    #[error("rclone rc transport: {0}")]
    Transport(String),
    #[error("rclone {method} failed ({status}): {message}")]
    Rclone {
        method: String,
        status: u16,
        message: String,
    },
}

impl RcError {
    pub fn message(&self) -> String {
        match self {
            RcError::Rclone { message, .. } => message.clone(),
            other => other.to_string(),
        }
    }
    pub fn is_not_found(&self) -> bool {
        let m = self.message().to_ascii_lowercase();
        matches!(self, RcError::Rclone { status: 404, .. })
            || m.contains("directory not found")
            || m.contains("object not found")
            || m.contains("file not found")
    }
}

/// Is an error message about OAuth / credentials (token revoked, expired, bad client)?
pub fn is_auth_error(message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    [
        "invalid_grant",
        "invalid_client",
        "unauthorized_client",
        "token has been expired or revoked",
        "couldn't fetch token",
        "oauth2: cannot fetch token",
        "oauth2: token expired",
        "empty token found",
        "failed to create oauth client",
        "401 unauthorized",
        "error 401",
        "insufficient authentication scopes",
    ]
    .iter()
    .any(|n| m.contains(n))
}

/// Is an error message about the remote being full?
pub fn is_quota_error(message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    m.contains("storagequotaexceeded")
        || m.contains("quota exceeded")
        || m.contains("quotaexceeded")
}

#[derive(Debug, Clone)]
pub struct RcloneOptions {
    pub exe: PathBuf,
    /// rclone's config file (holds the token): `<config dir>/rclone/rclone.conf`.
    pub config_path: PathBuf,
    /// `--bwlimit` (timetable syntax allowed). Empty = none.
    pub bwlimit: String,
}

struct Daemon {
    child: Child,
    base: String,
    user: String,
    pass: String,
}

/// One supervised `rclone rcd`. Started lazily, restarted if it died.
pub struct Rclone {
    opts: RcloneOptions,
    daemon: Mutex<Option<Daemon>>,
    http: reqwest::Client,
}

/// A file or directory as rclone lists it.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct RcItem {
    pub path: String,
    pub name: String,
    pub size: i64,
    #[serde(default)]
    pub mod_time: Option<String>,
    pub is_dir: bool,
    #[serde(default)]
    pub hashes: Option<std::collections::BTreeMap<String, String>>,
}

impl RcItem {
    pub fn md5(&self) -> Option<String> {
        self.hashes
            .as_ref()
            .and_then(|h| h.get("md5"))
            .filter(|s| !s.is_empty())
            .map(|s| s.to_ascii_lowercase())
    }
}

/// Transfer progress of an async rc job.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Progress {
    pub bytes: u64,
    pub total_bytes: u64,
    pub speed: f64,
}

impl Rclone {
    pub fn new(opts: RcloneOptions) -> Self {
        Self {
            opts,
            daemon: Mutex::new(None),
            http: reqwest::Client::builder()
                .no_proxy()
                .build()
                .expect("http client"),
        }
    }

    pub fn options(&self) -> &RcloneOptions {
        &self.opts
    }

    /// Running daemon's (base url, user, pass); start or restart it as needed.
    async fn endpoint(&self) -> Result<(String, String, String), RcError> {
        let mut guard = self.daemon.lock().await;
        if let Some(d) = guard.as_mut() {
            match d.child.try_wait() {
                Ok(None) => return Ok((d.base.clone(), d.user.clone(), d.pass.clone())),
                _ => {
                    tracing::warn!("rclone rcd exited; restarting");
                    *guard = None;
                }
            }
        }
        let d = self.spawn().await?;
        let out = (d.base.clone(), d.user.clone(), d.pass.clone());
        *guard = Some(d);
        Ok(out)
    }

    async fn spawn(&self) -> Result<Daemon, RcError> {
        if let Some(dir) = self.opts.config_path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let user = "dailies".to_owned();
        let pass = dailies_core::fsutil::random_token();
        let mut cmd = Command::new(&self.opts.exe);
        cmd.arg("--config")
            .arg(&self.opts.config_path)
            .args(["rcd", "--rc-addr", "127.0.0.1:0", "--rc-user", &user])
            // In the environment, not on the command line, where `ps` would show it.
            .env("RCLONE_RC_PASS", &pass)
            .args([
                "--rc-job-expire-duration",
                "1h",
                "--low-level-retries",
                "10",
                "--log-level",
                "NOTICE",
            ]);
        if !self.opts.bwlimit.trim().is_empty() {
            cmd.arg("--bwlimit").arg(self.opts.bwlimit.trim());
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        no_console_window(&mut cmd);
        let mut child = cmd
            .spawn()
            .map_err(|e| RcError::Spawn(format!("{}: {e}", self.opts.exe.display())))?;
        let stderr = child.stderr.take().expect("piped stderr");
        let mut lines = BufReader::new(stderr).lines();
        let (tx, rx) = tokio::sync::oneshot::channel::<String>();
        tokio::spawn(async move {
            let mut tx = Some(tx);
            while let Ok(Some(line)) = lines.next_line().await {
                if let Some(t) = tx.take() {
                    if let Some(addr) = parse_serving_line(&line) {
                        let _ = t.send(addr);
                        continue;
                    }
                    tx = Some(t);
                }
                tracing::info!(target: "dailies::rclone", "{line}");
            }
        });
        let base = tokio::time::timeout(Duration::from_secs(20), rx)
            .await
            .map_err(|_| RcError::Spawn("rclone rcd did not start within 20 s".into()))?
            .map_err(|_| RcError::Spawn("rclone rcd exited at start".into()))?;
        tracing::info!(%base, "rclone rcd started");
        Ok(Daemon {
            child,
            base,
            user,
            pass,
        })
    }

    /// Call an rc method (must be in [`ALLOWED_METHODS`]).
    pub async fn call(&self, method: &str, body: Value) -> Result<Value, RcError> {
        guard_call(method, &body)?;
        let (base, user, pass) = self.endpoint().await?;
        let url = format!("{}/{}", base.trim_end_matches('/'), method);
        let resp = self
            .http
            .post(&url)
            .basic_auth(user, Some(pass))
            .json(&body)
            .send()
            .await
            .map_err(|e| RcError::Transport(e.to_string()))?;
        let status = resp.status().as_u16();
        let v: Value = resp
            .json()
            .await
            .map_err(|e| RcError::Transport(e.to_string()))?;
        if status >= 400 {
            return Err(RcError::Rclone {
                method: method.to_owned(),
                status,
                message: v["error"].as_str().unwrap_or("unknown error").to_owned(),
            });
        }
        Ok(v)
    }

    /// Run a long call as an rc job and poll it, reporting transfer progress.
    pub async fn call_job(
        &self,
        method: &str,
        mut body: Value,
        progress: &(dyn Fn(Progress) + Send + Sync),
    ) -> Result<Value, RcError> {
        body["_async"] = json!(true);
        let started = self.call(method, body).await?;
        let id = started["jobid"]
            .as_i64()
            .ok_or_else(|| RcError::Transport("no jobid in async answer".into()))?;
        let group = format!("job/{id}");
        loop {
            tokio::time::sleep(Duration::from_millis(250)).await;
            let st = match self.call("job/status", json!({ "jobid": id })).await {
                Ok(v) => v,
                Err(e) => {
                    // A restarted daemon forgets its jobs: report as a transport error so
                    // the caller retries the whole transfer.
                    return Err(RcError::Transport(format!("job {id} lost: {e}")));
                }
            };
            if let Ok(s) = self.call("core/stats", json!({ "group": group })).await {
                progress(Progress {
                    bytes: s["bytes"].as_u64().unwrap_or(0),
                    total_bytes: s["totalBytes"].as_u64().unwrap_or(0),
                    speed: s["speed"].as_f64().unwrap_or(0.0),
                });
            }
            if st["finished"].as_bool() == Some(true) {
                if st["success"].as_bool() == Some(true) {
                    return Ok(st["output"].clone());
                }
                return Err(RcError::Rclone {
                    method: method.to_owned(),
                    status: 500,
                    message: st["error"].as_str().unwrap_or("job failed").to_owned(),
                });
            }
        }
    }

    /// `operations/stat` with MD5. `Ok(None)` = not there.
    pub async fn stat(&self, fs: &str, remote: &str) -> Result<Option<RcItem>, RcError> {
        let r = self
            .call(
                "operations/stat",
                json!({ "fs": fs, "remote": remote,
                        "opt": { "showHash": true, "hashTypes": ["md5"] } }),
            )
            .await;
        match r {
            Ok(v) if v["item"].is_null() => Ok(None),
            Ok(v) => serde_json::from_value(v["item"].clone())
                .map(Some)
                .map_err(|e| RcError::Transport(format!("stat answer: {e}"))),
            Err(e) if e.is_not_found() => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Recursive file listing (with MD5) under `dir`. A missing directory lists as empty.
    pub async fn list(&self, fs: &str, dir: &str, with_hash: bool) -> Result<Vec<RcItem>, RcError> {
        let mut opt = json!({ "recurse": true, "filesOnly": true });
        if with_hash {
            opt["showHash"] = json!(true);
            opt["hashTypes"] = json!(["md5"]);
        }
        match self
            .call(
                "operations/list",
                json!({ "fs": fs, "remote": dir, "opt": opt }),
            )
            .await
        {
            Ok(v) => serde_json::from_value(v["list"].clone())
                .map_err(|e| RcError::Transport(format!("list answer: {e}"))),
            Err(e) if e.is_not_found() => Ok(Vec::new()),
            Err(e) => Err(e),
        }
    }

    /// Stop the daemon (asks politely, then kills).
    pub async fn shutdown(&self) {
        let d = self.daemon.lock().await.take();
        if let Some(mut d) = d {
            let _ = self
                .http
                .post(format!("{}/core/quit", d.base.trim_end_matches('/')))
                .basic_auth(&d.user, Some(&d.pass))
                .json(&json!({}))
                .timeout(Duration::from_secs(2))
                .send()
                .await;
            if tokio::time::timeout(Duration::from_secs(3), d.child.wait())
                .await
                .is_err()
            {
                let _ = d.child.kill().await;
            }
        }
    }

    /// Kill the daemon without warning (tests: a crash or a dropped network mid-upload).
    pub async fn kill_daemon(&self) {
        if let Some(d) = self.daemon.lock().await.as_mut() {
            let _ = d.child.kill().await;
        }
    }

    // ---- `rclone config` (P9-T1) -------------------------------------------------------

    /// Run `rclone config create|update NAME ... --non-interactive` and return the next
    /// question (or `None` when the remote is complete).
    pub async fn config_step(
        &self,
        name: &str,
        backend: &str,
        params: &[(&str, &str)],
        cont: Option<(&str, &str)>,
    ) -> Result<Option<ConfigQuestion>, RcError> {
        let mut cmd = self.cli();
        if cont.is_some() {
            cmd.args(["config", "update", name]);
        } else {
            cmd.args(["config", "create", name, backend]);
        }
        for (k, v) in params {
            cmd.arg(format!("{k}={v}"));
        }
        cmd.arg("--non-interactive");
        if let Some((state, result)) = cont {
            cmd.arg("--continue")
                .arg("--state")
                .arg(state)
                .arg("--result")
                .arg(result);
        }
        let out = cmd
            .output()
            .await
            .map_err(|e| RcError::Spawn(e.to_string()))?;
        if !out.status.success() {
            return Err(RcError::Rclone {
                method: "config".into(),
                status: 500,
                message: redact(&String::from_utf8_lossy(&out.stderr)),
            });
        }
        parse_config_answer(&String::from_utf8_lossy(&out.stdout))
    }

    /// Delete a remote definition from rclone's config (used when a connect is abandoned).
    pub async fn config_delete(&self, name: &str) -> Result<(), RcError> {
        let out = self
            .cli()
            .args(["config", "delete", name])
            .output()
            .await
            .map_err(|e| RcError::Spawn(e.to_string()))?;
        if out.status.success() {
            Ok(())
        } else {
            Err(RcError::Rclone {
                method: "config delete".into(),
                status: 500,
                message: redact(&String::from_utf8_lossy(&out.stderr)),
            })
        }
    }

    /// `rclone authorize <backend> <blob>`: the browser OAuth flow. rclone listens on
    /// `127.0.0.1:53682` for Google's redirect. `on_url` gets the sign-in link (rclone also
    /// opens it in the default browser unless `open_browser` is false). Returns what rclone
    /// prints between its paste markers (the token), which is never logged.
    pub async fn authorize(
        &self,
        backend: &str,
        blob: &str,
        open_browser: bool,
        on_url: &(dyn Fn(&str) + Send + Sync),
        timeout: Duration,
    ) -> Result<String, RcError> {
        let mut cmd = self.cli();
        cmd.args(["authorize", backend, blob]);
        if !open_browser {
            cmd.arg("--auth-no-open-browser");
        }
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = cmd.spawn().map_err(|e| RcError::Spawn(e.to_string()))?;
        let stderr = child.stderr.take().expect("piped");
        let mut stdout = child.stdout.take().expect("piped");
        let read_out = tokio::spawn(async move {
            let mut s = String::new();
            let _ = tokio::io::AsyncReadExt::read_to_string(&mut stdout, &mut s).await;
            s
        });
        let mut lines = BufReader::new(stderr).lines();
        let mut errors = String::new();
        let work = async {
            while let Ok(Some(line)) = lines.next_line().await {
                if let Some(url) = parse_auth_url(&line) {
                    on_url(&url);
                } else if line.contains("ERROR") || line.contains("Failed") {
                    errors.push_str(&redact(&line));
                    errors.push('\n');
                }
            }
            child.wait().await
        };
        let status = tokio::time::timeout(timeout, work)
            .await
            .map_err(|_| RcError::Transport("sign-in timed out".into()))?
            .map_err(|e| RcError::Spawn(e.to_string()))?;
        let out = read_out.await.unwrap_or_default();
        if !status.success() {
            return Err(RcError::Rclone {
                method: "authorize".into(),
                status: 500,
                message: if errors.is_empty() {
                    "sign-in failed".into()
                } else {
                    errors
                },
            });
        }
        parse_paste(&out).ok_or_else(|| RcError::Transport("no token in rclone's answer".into()))
    }

    fn cli(&self) -> Command {
        let mut cmd = Command::new(&self.opts.exe);
        cmd.arg("--config").arg(&self.opts.config_path);
        cmd.stdin(Stdio::null()).kill_on_drop(true);
        no_console_window(&mut cmd);
        cmd
    }
}

/// Refuse anything outside the allowlist, and deletes under `originals/`.
fn guard_call(method: &str, body: &Value) -> Result<(), RcError> {
    if !ALLOWED_METHODS.contains(&method) {
        return Err(RcError::Refused(method.to_owned()));
    }
    if method == "operations/deletefile" {
        let remote = body["remote"].as_str().unwrap_or("");
        let norm = remote.replace('\\', "/");
        let allowed = (norm.starts_with("library/db/") || norm.starts_with("library/proxies/"))
            && !norm.contains("..");
        if !allowed {
            return Err(RcError::Refused(format!("{method} {remote}")));
        }
    }
    if method == "sync/copy" {
        // Additive only: refuse the flags that would turn a copy into a deleting sync.
        let cfg = &body["_config"];
        for bad in ["DeleteMode", "MaxDelete", "BackupDir"] {
            if !cfg[bad].is_null() {
                return Err(RcError::Refused(format!("{method} with {bad}")));
            }
        }
    }
    Ok(())
}

/// `... Serving remote control on http://127.0.0.1:62699/` → `http://127.0.0.1:62699/`.
pub fn parse_serving_line(line: &str) -> Option<String> {
    let i = line.find("Serving remote control on ")?;
    let url = line[i + "Serving remote control on ".len()..].trim();
    url.starts_with("http://127.0.0.1:").then(|| url.to_owned())
}

/// `... Please go to the following link: http://127.0.0.1:53682/auth?state=...`.
pub fn parse_auth_url(line: &str) -> Option<String> {
    let i = line.find("http://127.0.0.1:53682/auth")?;
    Some(line[i..].split_whitespace().next()?.to_owned())
}

/// Text between rclone's `--->` and `<---End paste` markers.
pub fn parse_paste(out: &str) -> Option<String> {
    let start = out.find("--->")? + 4;
    let end = out[start..].find("<---End paste")? + start;
    let t = out[start..end].trim();
    (!t.is_empty()).then(|| t.to_owned())
}

/// A question from rclone's non-interactive config state machine.
#[derive(Debug, Clone, PartialEq)]
pub struct ConfigQuestion {
    pub state: String,
    pub name: String,
    pub help: String,
    pub default: String,
    pub error: String,
}

impl ConfigQuestion {
    /// The base64 blob in `rclone authorize "drive" "<blob>"` from the token question.
    pub fn authorize_blob(&self) -> Option<String> {
        let i = self.help.find("rclone authorize \"")?;
        let rest = &self.help[i..];
        let parts: Vec<&str> = rest.split('"').collect();
        // rclone authorize "drive" "<blob>"  →  ["rclone authorize ", "drive", " ", "<blob>", ...]
        parts
            .get(3)
            .map(|s| s.to_string())
            .filter(|s| !s.is_empty())
    }
}

/// Parse the JSON rclone prints for `--non-interactive`. Empty state = done.
pub fn parse_config_answer(stdout: &str) -> Result<Option<ConfigQuestion>, RcError> {
    let t = stdout.trim();
    if t.is_empty() {
        return Ok(None);
    }
    let v: Value = serde_json::from_str(t)
        .map_err(|e| RcError::Transport(format!("unexpected rclone config output: {e}")))?;
    let state = v["State"].as_str().unwrap_or("").to_owned();
    if state.is_empty() {
        let err = v["Error"].as_str().unwrap_or("");
        if !err.is_empty() {
            return Err(RcError::Rclone {
                method: "config".into(),
                status: 500,
                message: err.to_owned(),
            });
        }
        return Ok(None);
    }
    let opt = &v["Option"];
    let default = match &opt["Default"] {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    };
    Ok(Some(ConfigQuestion {
        state,
        name: opt["Name"].as_str().unwrap_or("").to_owned(),
        help: opt["Help"].as_str().unwrap_or("").to_owned(),
        default,
        error: v["Error"].as_str().unwrap_or("").to_owned(),
    }))
}

/// Strip anything that looks like a token or secret from rclone output before logging it.
pub fn redact(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for word in s.split_inclusive(char::is_whitespace) {
        let w = word.trim();
        let lw = w.to_ascii_lowercase();
        if lw.contains("access_token")
            || lw.contains("refresh_token")
            || lw.contains("client_secret")
            || lw.contains("token=")
            || (w.len() > 40
                && w.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_.=/+".contains(c)))
        {
            out.push_str("[redacted]");
            out.push_str(&word[word.trim_end().len()..]);
        } else {
            out.push_str(word);
        }
    }
    out
}

/// rclone's config path for an app config dir.
pub fn config_path(config_dir: &Path) -> PathBuf {
    config_dir.join("rclone").join("rclone.conf")
}

/// Make rclone's config readable only by this user. On Windows the file lives under the
/// user profile (`%APPDATA%`), whose ACL already excludes other users; on Unix it is
/// chmod 600.
pub fn restrict_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// Render one section of an rclone config file **without** its token and client secret
/// (what goes into `library/config/rclone-remote.conf`, P9-T3).
pub fn remote_definition_without_secrets(conf_text: &str, name: &str) -> Option<String> {
    let mut out = String::new();
    let mut inside = false;
    let mut found = false;
    for line in conf_text.lines() {
        let t = line.trim();
        if t.starts_with('[') && t.ends_with(']') {
            inside = &t[1..t.len() - 1] == name;
            if inside {
                found = true;
                out.push_str(t);
                out.push('\n');
            }
            continue;
        }
        if !inside || t.is_empty() {
            continue;
        }
        let key = t
            .split('=')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if matches!(
            key.as_str(),
            "token" | "client_secret" | "password" | "password2" | "service_account_credentials"
        ) {
            out.push_str(&format!("{key} = (not backed up)\n"));
        } else {
            out.push_str(t);
            out.push('\n');
        }
    }
    found.then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowlist_refuses_deleting_calls() {
        for m in [
            "sync/sync",
            "sync/move",
            "sync/bisync",
            "operations/purge",
            "operations/delete",
            "operations/movefile",
            "operations/rmdirs",
            "operations/cleanup",
            "config/delete",
            "core/command",
        ] {
            assert!(
                matches!(guard_call(m, &json!({})), Err(RcError::Refused(_))),
                "{m} must be refused"
            );
        }
        assert!(guard_call("operations/copyfile", &json!({})).is_ok());
        assert!(
            guard_call(
                "operations/deletefile",
                &json!({"remote": "library/db/library-20261124T000000Z.sqlite.zst"})
            )
            .is_ok()
        );
        for bad in [
            "originals/2026/2026-11-24/DJI_0001.MP4",
            "library/db/../../originals/x.MP4",
            "library/manifest.json",
            "",
        ] {
            assert!(
                guard_call("operations/deletefile", &json!({ "remote": bad })).is_err(),
                "{bad}"
            );
        }
        assert!(guard_call("sync/copy", &json!({"_config": {"DeleteMode": 1}})).is_err());
    }

    #[test]
    fn parses_rclone_output() {
        assert_eq!(
            parse_serving_line(
                "2026/11/24 19:44:45 NOTICE: Serving remote control on http://127.0.0.1:62699/"
            )
            .as_deref(),
            Some("http://127.0.0.1:62699/")
        );
        assert_eq!(
            parse_auth_url(
                "2026/11/24 19:45:58 NOTICE: Please go to the following link: http://127.0.0.1:53682/auth?state=abc"
            )
            .as_deref(),
            Some("http://127.0.0.1:53682/auth?state=abc")
        );
        assert_eq!(
            parse_paste(
                "Paste the following into your remote machine --->\n{\"a\":1}\n<---End paste\n"
            )
            .as_deref(),
            Some("{\"a\":1}")
        );
        // Captured from rclone 1.76 (`config create ... config_is_local=false --non-interactive`).
        let q = parse_config_answer(
            r#"{"State":"*oauth-authorize,teamdrive,oauth,","Option":{"Name":"config_token","Help":"Execute the following on the machine with the web browser (same rclone\nversion recommended):\n\n\trclone authorize \"drive\" \"eyJjbGllbnRfaWQiOiJ4In0\"\n\nThen paste the result.\n","Default":"","Required":true,"Type":"string"},"Error":"","Result":""}"#,
        )
        .unwrap()
        .unwrap();
        assert_eq!(q.name, "config_token");
        assert_eq!(q.state, "*oauth-authorize,teamdrive,oauth,");
        assert_eq!(
            q.authorize_blob().as_deref(),
            Some("eyJjbGllbnRfaWQiOiJ4In0")
        );
        let q = parse_config_answer(
            r#"{"State":"x","Option":{"Name":"config_change_team_drive","Default":false}}"#,
        )
        .unwrap()
        .unwrap();
        assert_eq!(q.default, "false");
        assert_eq!(
            parse_config_answer(r#"{"State":"","Error":""}"#).unwrap(),
            None
        );
        assert_eq!(parse_config_answer("").unwrap(), None);
    }

    #[test]
    fn classifies_errors() {
        assert!(is_auth_error(
            "couldn't fetch token: invalid_grant: maybe token expired? - try refreshing with \"rclone config reconnect gdrive:\""
        ));
        assert!(is_auth_error(
            "oauth2: \"invalid_grant\" \"Token has been expired or revoked.\""
        ));
        assert!(!is_auth_error("connection reset by peer"));
        assert!(is_quota_error(
            "googleapi: Error 403: The user's Drive storage quota has been exceeded., storageQuotaExceeded"
        ));
    }

    #[test]
    fn remote_definition_drops_secrets() {
        let conf = "[other]\ntype = local\n\n[dailies-gdrive]\ntype = drive\nscope = drive.file\nclient_id = 123.apps.googleusercontent.com\nclient_secret = GOCSPX-abc\ntoken = {\"access_token\":\"ya29\"}\n";
        let d = remote_definition_without_secrets(conf, "dailies-gdrive").unwrap();
        assert!(d.contains("client_id = 123.apps.googleusercontent.com"));
        assert!(d.contains("scope = drive.file"));
        assert!(!d.contains("GOCSPX"));
        assert!(!d.contains("ya29"));
        assert!(!d.contains("type = local"));
        assert!(remote_definition_without_secrets(conf, "nope").is_none());
    }

    #[test]
    fn redacts_tokens() {
        let r = redact(
            "token = {\"access_token\":\"ya29.a0AfH6SMBxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\"} ok",
        );
        assert!(!r.contains("ya29"), "{r}");
        assert!(r.ends_with("ok"));
    }
}
