//! "Export diagnostics bundle" (P10-T5): one zip a user can attach to a bug report.
//!
//! Contains: the app's own logs and crash reports (secrets redacted line by line), the
//! tails of the sidecar logs (lines shortened), `config.toml` and the rclone remote
//! definitions with every secret replaced, versions (app, OS, sidecars, schema, models
//! present), DB statistics (row counts, sizes, job states and errors, stage versions,
//! backup counts) and the last integrity report.
//!
//! Never contains: media (originals, proxies, audio, thumbnails), face crops or keyframes
//! (`frames/`), transcripts, captions, names of people, the API token, the OAuth token or
//! client secret, the DB itself.

use std::io::Write;
use std::path::{Path, PathBuf};

use dailies_core::{Config, Db, Library};
use serde::Serialize;
use serde_json::json;

/// Keys whose values are secrets wherever they appear (TOML, rclone.conf, JSON, logs).
const SECRET_KEYS: &[&str] = &[
    "token",
    "access_token",
    "refresh_token",
    "client_secret",
    "password",
    "password2",
    "service_account_credentials",
    "api_token",
    "media_token",
    "client_id",
    "secret",
];
pub const REDACTED: &str = "(redacted)";
/// At most this much of each log file goes in (its newest part).
const MAX_LOG_BYTES: u64 = 4 * 1024 * 1024;
/// Sidecar logs: only the newest lines, each shortened.
const SIDECAR_TAIL_LINES: usize = 300;
const SIDECAR_LINE_CHARS: usize = 240;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BundleReport {
    pub path: PathBuf,
    pub bytes: u64,
    pub entries: Vec<String>,
}

/// Inputs that don't come from the DB.
pub struct BundleInputs<'a> {
    pub config_dir: &'a Path,
    pub library: &'a Library,
    pub db: &'a Db,
    pub app_version: &'a str,
    /// Extra facts the host knows (sidecar versions, queue state), merged into
    /// `versions.json`.
    pub extra: serde_json::Value,
}

/// Write the bundle to `out_dir/dailies-diagnostics-<UTC>.zip`.
pub async fn export(inputs: &BundleInputs<'_>, out_dir: &Path) -> anyhow::Result<BundleReport> {
    std::fs::create_dir_all(out_dir)?;
    let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%SZ");
    let path = out_dir.join(format!("dailies-diagnostics-{stamp}.zip"));
    let mut entries: Vec<(String, Vec<u8>)> = Vec::new();

    // Config, redacted.
    let cfg_path = inputs.config_dir.join(dailies_core::config::CONFIG_FILE);
    if let Ok(text) = std::fs::read_to_string(&cfg_path) {
        entries.push(("config/config.toml".into(), redact_text(&text).into_bytes()));
    }
    let rclone = inputs.config_dir.join("rclone").join("rclone.conf");
    if let Ok(text) = std::fs::read_to_string(&rclone) {
        entries.push(("config/rclone.conf".into(), redact_text(&text).into_bytes()));
    }
    for name in [crate::SERVICE_INFO_FILE, crate::LAUNCH_INFO_FILE] {
        if let Ok(text) = std::fs::read_to_string(inputs.config_dir.join(name)) {
            entries.push((format!("config/{name}"), redact_text(&text).into_bytes()));
        }
    }

    // Logs.
    let logs = inputs.library.logs_dir();
    let mut names: Vec<String> = std::fs::read_dir(&logs)
        .map(|rd| {
            rd.flatten()
                .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    for name in names {
        let p = logs.join(&name);
        let own = name.starts_with("dailies") || name.starts_with("crash-");
        if own && (name.ends_with(".log") || name.contains(".log.")) {
            let text = read_tail(&p, MAX_LOG_BYTES);
            entries.push((format!("logs/{name}"), redact_text(&text).into_bytes()));
        } else if name.ends_with(".log") {
            // Sidecar logs (llama-server, whisper-server): the tail, shortened lines.
            let text = read_tail(&p, MAX_LOG_BYTES);
            let lines: Vec<&str> = text.lines().collect();
            let start = lines.len().saturating_sub(SIDECAR_TAIL_LINES);
            let mut out = String::new();
            for l in &lines[start..] {
                let l: String = l.chars().take(SIDECAR_LINE_CHARS).collect();
                out.push_str(&redact_line(&l));
                out.push('\n');
            }
            entries.push((format!("logs/{name}"), out.into_bytes()));
        } else if name == crate::integrity::LAST_REPORT_FILE
            && let Ok(text) = std::fs::read_to_string(&p)
        {
            entries.push(("integrity-last.json".into(), text.into_bytes()));
        }
    }

    // Versions and DB stats.
    let mut versions = json!({
        "app": inputs.app_version,
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "family": std::env::consts::FAMILY,
        "createdAt": chrono::Utc::now().to_rfc3339(),
        "models": models_present(inputs),
    });
    if let (Some(v), Some(extra)) = (versions.as_object_mut(), inputs.extra.as_object()) {
        for (k, x) in extra {
            v.insert(k.clone(), x.clone());
        }
    }
    entries.push((
        "versions.json".into(),
        serde_json::to_vec_pretty(&versions)?,
    ));
    entries.push((
        "db-stats.json".into(),
        serde_json::to_vec_pretty(&db_stats(inputs.db, inputs.library).await)?,
    ));
    entries.push((
        "README.txt".into(),
        b"Dailies diagnostics bundle. Contains logs (secrets redacted), redacted config, versions and\n\
database statistics. It contains no footage, no proxies or thumbnails, no face crops,\n\
no transcripts or captions, no names of people and no tokens or client secrets.\n"
            .to_vec(),
    ));

    // Write the zip (to a temp name, then rename).
    let tmp = path.with_extension("zip.part");
    {
        let f = std::fs::File::create(&tmp)?;
        let mut z = zip::ZipWriter::new(f);
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for (name, bytes) in &entries {
            z.start_file(name.as_str(), opts)?;
            z.write_all(bytes)?;
        }
        z.finish()?;
    }
    std::fs::rename(&tmp, &path)?;
    let bytes = std::fs::metadata(&path)?.len();
    tracing::info!(path = %path.display(), bytes, "diagnostics bundle written");
    Ok(BundleReport {
        path,
        bytes,
        entries: entries.into_iter().map(|(n, _)| n).collect(),
    })
}

/// Model files present (names and sizes only).
fn models_present(inputs: &BundleInputs<'_>) -> serde_json::Value {
    let cfg = Config::load_or_init(inputs.config_dir).unwrap_or_default();
    let dir = cfg.models_dir();
    let mut out = Vec::new();
    for e in dailies_core::models::catalog() {
        let p = cfg.model_path(Path::new(e.path));
        out.push(json!({
            "id": e.id,
            "path": e.path,
            "present": p.is_file(),
            "bytes": std::fs::metadata(&p).map(|m| m.len()).ok(),
        }));
    }
    json!({ "dir": dir, "files": out })
}

async fn db_stats(db: &Db, library: &Library) -> serde_json::Value {
    let mut tables = serde_json::Map::new();
    for schema in ["main", "vec"] {
        let names: Vec<String> = sqlx::query_scalar(&format!(
            "SELECT name FROM {schema}.sqlite_master WHERE type = 'table'
             AND name NOT LIKE 'sqlite_%' AND name NOT LIKE '%_fts_%' ORDER BY name"
        ))
        .fetch_all(db.pool())
        .await
        .unwrap_or_default();
        for n in names {
            let c: Option<i64> =
                sqlx::query_scalar(&format!("SELECT count(*) FROM {schema}.\"{n}\""))
                    .fetch_one(db.pool())
                    .await
                    .ok();
            tables.insert(format!("{schema}.{n}"), json!(c));
        }
    }
    let q = |sql: &'static str| async move {
        sqlx::query_as::<_, (String, String, i64)>(sql)
            .fetch_all(db.pool())
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|(a, b, n)| json!([a, b, n]))
            .collect::<Vec<_>>()
    };
    let jobs =
        q("SELECT kind, state, count(*) FROM jobs GROUP BY kind, state ORDER BY kind, state").await;
    let outputs = q(
        "SELECT stage, pipeline_version, count(*) FROM stage_outputs GROUP BY stage, pipeline_version ORDER BY stage",
    )
    .await;
    let files = q(
        "SELECT role, local_state, count(*) FROM clip_files GROUP BY role, local_state ORDER BY role",
    )
    .await;
    // Recent errors: stage and message only (messages can hold library paths, which are
    // the user's own; they never hold transcript text).
    let errors: Vec<serde_json::Value> = sqlx::query_as::<_, (String, String, Option<String>)>(
        "SELECT kind, state, last_error FROM jobs WHERE last_error IS NOT NULL
         ORDER BY coalesce(finished_at, created_at) DESC LIMIT 30",
    )
    .fetch_all(db.pool())
    .await
    .unwrap_or_default()
    .into_iter()
    .map(|(k, s, e)| {
        json!({
            "kind": k,
            "state": s,
            "error": e.map(|e| redact_line(&e.chars().take(400).collect::<String>())),
        })
    })
    .collect();
    let alerts: Vec<serde_json::Value> = sqlx::query_as::<_, (String, i64, i64)>(
        "SELECT kind, first_at, last_at FROM backup_alerts",
    )
    .fetch_all(db.pool())
    .await
    .unwrap_or_default()
    .into_iter()
    .map(|(k, f, l)| json!({"kind": k, "firstAt": f, "lastAt": l}))
    .collect();
    let migrations: Option<i64> =
        sqlx::query_scalar("SELECT max(version) FROM _sqlx_migrations WHERE success")
            .fetch_one(db.pool())
            .await
            .ok()
            .flatten();
    let size = |p: PathBuf| std::fs::metadata(p).map(|m| m.len()).ok();
    let db_path = library.db_path();
    json!({
        "schemaVersion": migrations,
        "files": {
            "library.sqlite": size(db_path.clone()),
            "library.sqlite-wal": size(PathBuf::from(format!("{}-wal", db_path.display()))),
            "vectors.sqlite": size(library.vectors_path()),
        },
        "tables": tables,
        "jobs": jobs,
        "stageOutputs": outputs,
        "clipFiles": files,
        "recentErrors": errors,
        "backupAlerts": alerts,
        "freeSpace": dailies_ingest::copy::disk_space(library.root()).ok(),
    })
}

/// The last `max` bytes of a file, from a line start.
fn read_tail(p: &Path, max: u64) -> String {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(p) else {
        return String::new();
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let start = len.saturating_sub(max);
    let _ = f.seek(SeekFrom::Start(start));
    let mut buf = Vec::new();
    let _ = f.read_to_end(&mut buf);
    let text = String::from_utf8_lossy(&buf).into_owned();
    if start > 0 {
        match text.find('\n') {
            Some(i) => text[i + 1..].to_owned(),
            None => text,
        }
    } else {
        text
    }
}

/// Redact every line of a config / log text.
pub fn redact_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for l in text.lines() {
        out.push_str(&redact_line(l));
        out.push('\n');
    }
    out
}

/// Replace secret values in one line: `key = value` / `key: value` / `"key": "value"` for
/// the [`SECRET_KEYS`], `token=…` in URLs, `Bearer …`, and long hex/base64 runs (64+
/// characters, the shape of our API token).
pub fn redact_line(line: &str) -> String {
    let lower = line.to_ascii_lowercase();
    // Assignment forms: the whole value after the separator goes.
    for key in SECRET_KEYS {
        for pat in [
            format!("{key} ="),
            format!("{key}="),
            format!("\"{key}\":"),
            format!("{key}:"),
            format!("\"{key}\" ="),
        ] {
            if let Some(i) = find_key(&lower, &pat) {
                let cut = i + pat.len();
                // URL query parameter: only up to the next & or space.
                if pat.ends_with('=') && !pat.ends_with(" =") {
                    let rest = &line[cut..];
                    let end = rest
                        .find(['&', ' ', '"', '\'', ')', ','])
                        .unwrap_or(rest.len());
                    let redacted = format!("{}{}{}", &line[..cut], REDACTED, &rest[end..]);
                    return redact_line_tail(&redacted);
                }
                return format!("{} {REDACTED}", &line[..cut]);
            }
        }
    }
    redact_line_tail(line)
}

/// `key` must start at a word boundary (so `media_token=` doesn't hide inside a longer
/// identifier match only, and `my_token_count` is not a key).
fn find_key(lower: &str, pat: &str) -> Option<usize> {
    let mut from = 0;
    while let Some(i) = lower[from..].find(pat) {
        let at = from + i;
        let ok = at == 0
            || !lower.as_bytes()[at - 1].is_ascii_alphanumeric()
                && lower.as_bytes()[at - 1] != b'_';
        if ok {
            return Some(at);
        }
        from = at + 1;
    }
    None
}

fn redact_line_tail(line: &str) -> String {
    let mut s = line.to_owned();
    // Bearer tokens.
    if let Some(i) = s.to_ascii_lowercase().find("bearer ") {
        let start = i + 7;
        let end = s[start..]
            .find([' ', '"', '\'', ','])
            .map(|e| start + e)
            .unwrap_or(s.len());
        s = format!("{}{}{}", &s[..start], REDACTED, &s[end..]);
    }
    // Long token-shaped runs.
    let mut out = String::with_capacity(s.len());
    let mut run = String::new();
    let flush = |run: &mut String, out: &mut String| {
        if run.len() >= 64 {
            out.push_str(REDACTED);
        } else {
            out.push_str(run);
        }
        run.clear();
    };
    for c in s.chars() {
        if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '/' || c == '+' {
            run.push(c);
        } else {
            flush(&mut run, &mut out);
            out.push(c);
        }
    }
    flush(&mut run, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_assignments_urls_and_bearers() {
        assert_eq!(
            redact_line("token = {\"access_token\":\"ya29\"}"),
            "token = (redacted)"
        );
        assert_eq!(
            redact_line("client_secret=GOCSPX-abc"),
            "client_secret=(redacted)"
        );
        assert_eq!(
            redact_line("GET /media/proxies/1.mp4?token=abcdef&x=1 200"),
            "GET /media/proxies/1.mp4?token=(redacted)&x=1 200"
        );
        assert_eq!(
            redact_line("Authorization: Bearer s3cr3t-value"),
            "Authorization: Bearer (redacted)"
        );
        assert_eq!(
            redact_line("  \"api_token\": \"zzz\""),
            "  \"api_token\": (redacted)"
        );
        let long = "a".repeat(64);
        assert_eq!(redact_line(&format!("x {long} y")), "x (redacted) y");
        assert_eq!(
            redact_line("library_root = 'C:/x'"),
            "library_root = 'C:/x'"
        );
        assert_eq!(redact_line("my_token_count = 3"), "my_token_count = 3");
        assert_eq!(
            redact_line("client_id = \"123.apps.googleusercontent.com\""),
            "client_id = (redacted)"
        );
    }
}
