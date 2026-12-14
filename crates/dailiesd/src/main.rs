//! `dailiesd`: the Dailies service without a window, for tests and CI (D9).
//!
//! ```text
//! dailiesd [--config-dir DIR] [--port N] [--demo]
//! dailiesd [--config-dir DIR] ingest <PATH> [--verify-full] [--wait]
//! dailiesd [--config-dir DIR] backup status|now
//! dailiesd [--config-dir DIR] backup connect-drive --client-id ID [--scope drive.file|drive]
//!          [--confirm-client-switch] [--no-browser]     (secret: $DAILIES_DRIVE_CLIENT_SECRET)
//! dailiesd [--config-dir DIR] backup connect-folder <PATH>
//! dailiesd [--config-dir DIR] restore [--snapshot NAME] [--no-originals]
//! dailiesd [--config-dir DIR] storage [status|check|enable [--yes]|disable|
//!          threshold <PERCENT> <GB>|download <clip>...|keep <clip>... [--off]]
//! dailiesd [--config-dir DIR] search "<query>" [--limit N] [--json]
//! dailiesd [--config-dir DIR] search-eval <queries.toml> [--library DIR] [--models DIR]
//!          [--k N] [--json]
//! dailiesd [--config-dir DIR] voices [list|members <cluster>|recluster|operator|
//!          name <cluster> <name>|enrol-operator <cluster> [<name>]|undo <audit_id>]
//! dailiesd [--config-dir DIR] people [list|person <id>|faces <cluster>|recluster|rematch|
//!          history|name-faces <cluster> <name>|undo <audit_id>]
//! dailiesd [--config-dir DIR] people-eval <labels.toml> [--library DIR] [--name-once] [--json]
//! dailiesd [--config-dir DIR] reprocess [stages|<stage>]
//! dailiesd [--config-dir DIR] integrity [--full]
//! dailiesd [--config-dir DIR] diagnostics [--out DIR]
//! dailiesd [--config-dir DIR] models [status|download <id>...|recommended|all]
//! ```
//! The first form prints `listening on http://127.0.0.1:N` once ready and runs until
//! Ctrl-C. `ingest` imports a card / camera volume / folder (the manual "Import folder…"
//! and the stand-in for plugging in a card): if the app or another `dailiesd` already owns
//! the library it asks that process over the local API, otherwise it runs the import
//! in-process. `--wait` also waits for the jobs of the new clips. Prints the summary JSON.
//!
//! `backup` (P9) shows the backup state or runs a cycle plus the library backup now (via the
//! running app if there is one), and connects the backup target: Google Drive with your own
//! OAuth client (browser sign-in; the client secret is read from the environment, never
//! from the command line), or a folder. `restore` rebuilds an empty library from the
//! connected backup (the app must not be running).
//!
//! `storage` (P9-T4..T6) shows free space, the threshold, whether eviction is on and what
//! it would remove next; `check` runs the storage check now (it evicts only if eviction is
//! on); `enable` previews what would be evicted first and switches eviction on only with
//! `--yes`; `disable` switches it off at once; `download` brings clips' originals back from
//! the backup (P9-T5); `keep` pins clips so their originals are never evicted. Through the
//! running app if there is one, else in-process.
//!
//! `search` (P7) runs a query against the library (through the running app if there is
//! one) and prints the moments, or the full response with `--json`.
//!
//! `search-eval` (P7) runs a query set (`crates/dailies-search/eval/example.toml` is
//! the format) keyword-only and hybrid on the library (or a copy given with `--library`,
//! models from the configured models folder or `--models`) and prints success@k, recall@k,
//! MRR and latency per mode plus each query's rank, as Markdown (or JSON). It opens the DB
//! in-process with the vector models; no LLM rewrite.
//!
//! `voices` (P4-T4) lists the voice clusters (JSON), a cluster's tracks, re-clusters
//! everything, shows the operator suggestion, names a cluster, enrols the operator or undoes
//! one of those by its audit id, on the library DB in-process (the app must not be running;
//! the People UI in P6 calls the same `dailies_ai::voices` API through the service).
//!
//! `reprocess` (P10-T3) lists the stages with their versions and progress, or bumps one
//! stage's reprocess generation so every clip is redone at background priority (stages
//! that read the original are refused). `integrity` (P10-T5) runs the library check
//! (`--full` re-hashes every local original) and prints the report; `diagnostics` writes
//! the redacted diagnostics zip (default: the Downloads folder). `models` (P10-T1) shows the
//! model catalogue and downloads files from their pinned official sources (resumable,
//! SHA-256 verified). The first three run in-process (the app must not be running).
//!
//! `people` (P6) shows the People overview (JSON), a person, a face group's faces, re-clusters
//! or re-matches the faces, lists recent people actions, names a face group or undoes an
//! action, in-process like `voices`. `people-eval` (P6-T6) scores the library against a
//! labelled people set (`crates/dailies-ai/eval/people-example.toml` is the format) and
//! prints precision / recall per person, false names on strangers and operator mistakes;
//! `--name-once` first names each labelled person once (on a copy of the DB, the library
//! is not changed).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use dailies_service::{SERVICE_INFO_FILE, Service, ServiceOptions, StartError, demo::DemoStage};

fn usage() -> ! {
    eprintln!(
        "usage: dailiesd [--config-dir DIR] [--port N] [--demo]\n       dailiesd [--config-dir DIR] ingest <PATH> [--verify-full] [--include-deleted] [--wait]\n       dailiesd [--config-dir DIR] backup status|now|connect-folder <PATH>\n       dailiesd [--config-dir DIR] backup connect-drive --client-id ID [--scope drive.file|drive] [--confirm-client-switch] [--no-browser]\n       dailiesd [--config-dir DIR] restore [--snapshot NAME] [--no-originals]
       dailiesd [--config-dir DIR] storage [status|check|enable [--yes]|disable|threshold <PERCENT> <GB>|download <clip>...|keep <clip>... [--off]]
       dailiesd [--config-dir DIR] clips list-deleted
       dailiesd [--config-dir DIR] clips delete <clip>... [--purge [--delete-only-copy]] [--yes]
       dailiesd [--config-dir DIR] clips restore <clip>...
       dailiesd [--config-dir DIR] search \"<query>\" [--limit N] [--json]
       dailiesd [--config-dir DIR] search-eval <queries.toml> [--library DIR] [--models DIR] [--k N] [--json]
       dailiesd [--config-dir DIR] voices [list|members <cluster>|recluster|operator|name <cluster> <name>|enrol-operator <cluster> [<name>]|undo <audit_id>]
       dailiesd [--config-dir DIR] people [list|person <id>|faces <cluster>|recluster|rematch|history|name-faces <cluster> <name>|undo <audit_id>]
       dailiesd [--config-dir DIR] people-eval <labels.toml> [--library DIR] [--name-once] [--json]
       dailiesd [--config-dir DIR] reprocess [stages|<stage>]
       dailiesd [--config-dir DIR] integrity [--full]
       dailiesd [--config-dir DIR] diagnostics [--out DIR]
       dailiesd [--config-dir DIR] models [status|download <id>...|recommended|all]"
    );
    std::process::exit(2);
}

struct IngestArgs {
    path: PathBuf,
    verify_full: bool,
    include_deleted: bool,
    wait: bool,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut config_dir: Option<PathBuf> = None;
    let mut port = None;
    let mut demo = false;
    let mut ingest: Option<IngestArgs> = None;
    let mut sub: Option<Vec<String>> = None;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--config-dir" => config_dir = Some(args.next().unwrap_or_else(|| usage()).into()),
            "--port" => {
                port = Some(
                    args.next()
                        .and_then(|p| p.parse().ok())
                        .unwrap_or_else(|| usage()),
                )
            }
            "--demo" => demo = true,
            "--version" => {
                println!("dailiesd {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "ingest" => {
                let path = args.next().unwrap_or_else(|| usage()).into();
                let mut ia = IngestArgs {
                    path,
                    verify_full: false,
                    include_deleted: false,
                    wait: false,
                };
                for a in args.by_ref() {
                    match a.as_str() {
                        "--verify-full" => ia.verify_full = true,
                        "--include-deleted" => ia.include_deleted = true,
                        "--wait" => ia.wait = true,
                        _ => usage(),
                    }
                }
                ingest = Some(ia);
            }
            "backup" | "restore" | "storage" | "clips" | "search" | "search-eval" | "voices"
            | "people" | "people-eval" | "reprocess" | "integrity" | "diagnostics" | "models" => {
                let mut v = vec![a.clone()];
                v.extend(args.by_ref());
                sub = Some(v);
            }
            _ => usage(),
        }
    }
    let config_dir = match config_dir {
        Some(d) => d,
        None => dailies_core::config::default_config_dir()?,
    };
    let (_, library) = dailies_core::bootstrap(&config_dir)?;
    let _log = dailies_service::logging::init(&library.logs_dir(), true)?;

    if let Some(ia) = ingest {
        return run_ingest(&config_dir, ia).await;
    }
    if let Some(v) = sub {
        if v[0] == "search" {
            return run_search(&config_dir, &v[1..]).await;
        }
        if v[0] == "storage" {
            return run_storage(&config_dir, &v[1..]).await;
        }
        if v[0] == "clips" {
            return run_clips(&config_dir, &v[1..]).await;
        }
        if v[0] == "search-eval" {
            return run_search_eval(&config_dir, &v[1..]).await;
        }
        if v[0] == "voices" {
            return run_voices(&config_dir, &v[1..]).await;
        }
        if v[0] == "people" {
            return run_people(&config_dir, &v[1..]).await;
        }
        if v[0] == "people-eval" {
            return run_people_eval(&config_dir, &v[1..]).await;
        }
        if v[0] == "models" {
            return run_models(&config_dir, &v[1..]).await;
        }
        if ["reprocess", "integrity", "diagnostics"].contains(&v[0].as_str()) {
            return run_maintenance(&config_dir, &v).await;
        }
        return run_backup(&config_dir, v).await;
    }

    let mut opts = ServiceOptions::new(config_dir.clone());
    opts.http_port = port;
    // Lets `dailies-mcp-stdio` start a headless service if no app has registered itself.
    if let Ok(exe) = std::env::current_exe() {
        opts.launcher = Some(dailies_service::Launcher {
            exe,
            args: vec!["--config-dir".into(), config_dir.display().to_string()],
            only_if_missing: true,
        });
    }
    if demo {
        opts.extra_stages.push(Arc::new(DemoStage::default()));
    }
    let svc = Service::start(opts).await?;
    println!("listening on {}", svc.base_url());
    tokio::signal::ctrl_c().await?;
    svc.shutdown().await;
    Ok(())
}

async fn run_ingest(config_dir: &Path, ia: IngestArgs) -> anyhow::Result<()> {
    let path = std::fs::canonicalize(&ia.path)
        .map_err(|e| anyhow::anyhow!("{}: {e}", ia.path.display()))?;
    // `canonicalize` gives `\\?\C:\...` on Windows; the service wants a plain path.
    let path = PathBuf::from(
        path.to_string_lossy()
            .trim_start_matches(r"\\?\")
            .to_owned(),
    );
    let mut opts = ServiceOptions::new(config_dir.to_owned());
    opts.http_port = Some(0);
    match Service::start(opts).await {
        Ok(svc) => {
            let r = match svc
                .ingest()
                .request_with(&path, ia.verify_full, ia.include_deleted)
            {
                Ok(rx) => rx
                    .await
                    .map_err(|_| dailies_service::IngestRequestError::Stopped)
                    .and_then(|r| r.map_err(dailies_service::IngestRequestError::Failed)),
                Err(e) => Err(e),
            };
            let out = match r {
                Ok(summary) => {
                    if ia.wait && !summary.new_clip_ids.is_empty() {
                        eprintln!(
                            "waiting for {} clip(s) to be processed…",
                            summary.new_clip_ids.len()
                        );
                        svc.scheduler()
                            .wait_idle(Duration::from_secs(24 * 3600))
                            .await?;
                    }
                    Ok(summary)
                }
                Err(e) => Err(e),
            };
            svc.shutdown().await;
            let summary = out?;
            println!("{}", serde_json::to_string_pretty(&summary)?);
            anyhow::ensure!(summary.state == "done", "ingest {}", summary.state);
            Ok(())
        }
        Err(StartError::AlreadyRunning(_)) => {
            // The app (or a dailiesd) owns the library: ask it.
            let info: serde_json::Value =
                serde_json::from_slice(&std::fs::read(config_dir.join(SERVICE_INFO_FILE))?)?;
            let port = info["port"]
                .as_u64()
                .ok_or_else(|| anyhow::anyhow!("no port in service.json"))?;
            let token = dailies_core::config::load_or_create_api_token(config_dir)?;
            let r = reqwest::Client::builder()
                .timeout(Duration::from_secs(24 * 3600))
                .build()?
                .post(format!("http://127.0.0.1:{port}/ingest"))
                .bearer_auth(token)
                .json(&serde_json::json!({
                    "path": path, "verifyFull": ia.verify_full, "includeDeleted": ia.include_deleted,
                }))
                .send()
                .await?;
            let status = r.status();
            let body = r.text().await?;
            println!("{body}");
            anyhow::ensure!(status.is_success(), "service answered {status}");
            Ok(())
        }
        Err(e) => Err(e.into()),
    }
}

/// Ask the process that owns the library over the local API.
async fn ask_running(
    config_dir: &Path,
    method: reqwest::Method,
    path: &str,
) -> anyhow::Result<String> {
    let info: serde_json::Value =
        serde_json::from_slice(&std::fs::read(config_dir.join(SERVICE_INFO_FILE))?)?;
    let port = info["port"]
        .as_u64()
        .ok_or_else(|| anyhow::anyhow!("no port in service.json"))?;
    let token = dailies_core::config::load_or_create_api_token(config_dir)?;
    let r = reqwest::Client::builder()
        .timeout(Duration::from_secs(24 * 3600))
        .build()?
        .request(method, format!("http://127.0.0.1:{port}{path}"))
        .bearer_auth(token)
        .send()
        .await?;
    let status = r.status();
    let body = r.text().await?;
    anyhow::ensure!(status.is_success(), "service answered {status}: {body}");
    Ok(body)
}

/// Like [`ask_running`], with a JSON body.
async fn ask_running_json(
    config_dir: &Path,
    path: &str,
    body: serde_json::Value,
) -> anyhow::Result<String> {
    let info: serde_json::Value =
        serde_json::from_slice(&std::fs::read(config_dir.join(SERVICE_INFO_FILE))?)?;
    let port = info["port"]
        .as_u64()
        .ok_or_else(|| anyhow::anyhow!("no port in service.json"))?;
    let token = dailies_core::config::load_or_create_api_token(config_dir)?;
    let r = reqwest::Client::builder()
        .timeout(Duration::from_secs(24 * 3600))
        .build()?
        .post(format!("http://127.0.0.1:{port}{path}"))
        .bearer_auth(token)
        .json(&body)
        .send()
        .await?;
    let status = r.status();
    let text = r.text().await?;
    anyhow::ensure!(status.is_success(), "service answered {status}: {text}");
    Ok(text)
}

/// `dailiesd clips list-deleted|delete|restore` (D78). Deleting needs `--yes` (without it
/// the plan is printed and nothing changes); `--purge` also deletes the footage from this
/// computer (never from the backup), and clips whose backup isn't verified right now need
/// `--delete-only-copy` on top.
async fn run_clips(config_dir: &Path, args: &[String]) -> anyhow::Result<()> {
    use dailies_service::trash;
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    let ids = |rest: &[&str]| -> anyhow::Result<Vec<i64>> {
        let v: Vec<i64> = rest
            .iter()
            .filter(|w| !w.starts_with("--"))
            .map(|w| w.parse::<i64>())
            .collect::<Result<_, _>>()
            .map_err(|_| anyhow::anyhow!("clip ids are numbers"))?;
        anyhow::ensure!(!v.is_empty(), "name at least one clip id");
        Ok(v)
    };
    enum Call {
        List,
        Delete {
            clips: Vec<i64>,
            purge: bool,
            yes: bool,
            only_copy: bool,
        },
        Restore(Vec<i64>),
    }
    let call = match words.as_slice() {
        ["list-deleted"] => Call::List,
        ["delete", rest @ ..] => {
            for w in rest.iter().filter(|w| w.starts_with("--")) {
                if !["--purge", "--yes", "--delete-only-copy"].contains(w) {
                    usage();
                }
            }
            Call::Delete {
                clips: ids(rest)?,
                purge: rest.contains(&"--purge"),
                yes: rest.contains(&"--yes"),
                only_copy: rest.contains(&"--delete-only-copy"),
            }
        }
        ["restore", rest @ ..] => Call::Restore(ids(rest)?),
        _ => usage(),
    };
    let mut opts = ServiceOptions::new(config_dir.to_owned());
    opts.http_port = Some(0);
    let svc = match Service::start(opts).await {
        Ok(svc) => Some(svc),
        Err(StartError::AlreadyRunning(_)) => None,
        Err(e) => return Err(e.into()),
    };
    let cx = svc.as_ref().map(trash::TrashCtx::of);
    let r: anyhow::Result<()> = async {
        match call {
            Call::List => {
                let out = match &cx {
                    Some(cx) => serde_json::to_string_pretty(&trash::list_deleted(cx).await?)?,
                    None => ask_running(config_dir, reqwest::Method::GET, "/clips/deleted").await?,
                };
                println!("{out}");
            }
            Call::Restore(clips) => {
                let out = match &cx {
                    Some(cx) => serde_json::to_string_pretty(
                        &trash::restore(cx, &clips, dailies_core::audit::Actor::Ui).await?,
                    )?,
                    None => {
                        ask_running_json(
                            config_dir,
                            "/clips/restore",
                            serde_json::json!({ "clips": clips }),
                        )
                        .await?
                    }
                };
                println!("{out}");
            }
            Call::Delete {
                clips,
                purge,
                yes,
                only_copy,
            } => {
                let plan: serde_json::Value = match &cx {
                    Some(cx) => serde_json::to_value(trash::plan(cx, &clips, purge).await?)?,
                    None => serde_json::from_str(
                        &ask_running_json(
                            config_dir,
                            "/clips/delete-plan",
                            serde_json::json!({ "clips": clips, "purge": purge }),
                        )
                        .await?,
                    )?,
                };
                println!("{}", serde_json::to_string_pretty(&plan)?);
                let unbacked = plan["unbacked"].as_array().map_or(0, Vec::len);
                if !yes {
                    eprintln!(
                        "Nothing deleted. Add --yes to {} {} clip(s){}.",
                        if purge {
                            "delete the footage of"
                        } else {
                            "move to Recently deleted"
                        },
                        clips.len(),
                        if purge && unbacked > 0 {
                            format!(
                                " ({unbacked} of them are NOT verified in the backup: that also needs --delete-only-copy)"
                            )
                        } else {
                            String::new()
                        }
                    );
                    return Ok(());
                }
                if purge && unbacked > 0 && !only_copy {
                    anyhow::bail!(
                        "{unbacked} clip(s) are not verified in the backup: deleting their footage deletes the only copy. Nothing deleted; add --delete-only-copy to do it anyway."
                    );
                }
                let confirm = (purge && only_copy && unbacked > 0)
                    .then(|| plan["confirmPhrase"].as_str().map(str::to_owned))
                    .flatten();
                let out = match &cx {
                    Some(cx) => serde_json::to_string_pretty(
                        &trash::delete(
                            cx,
                            &clips,
                            purge,
                            confirm.as_deref(),
                            dailies_core::audit::Actor::Ui,
                        )
                        .await?,
                    )?,
                    None => {
                        ask_running_json(
                            config_dir,
                            "/clips/delete",
                            serde_json::json!({
                                "clips": clips, "purge": purge, "confirmUnbacked": confirm,
                            }),
                        )
                        .await?
                    }
                };
                println!("{out}");
            }
        }
        Ok(())
    }
    .await;
    if let Some(svc) = svc {
        svc.shutdown().await;
    }
    r
}

/// `dailiesd storage ...` (P9-T4..T6).
async fn run_storage(config_dir: &Path, args: &[String]) -> anyhow::Result<()> {
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    let clips = |rest: &[&str]| -> anyhow::Result<Vec<i64>> {
        let v: Vec<i64> = rest
            .iter()
            .filter(|w| !w.starts_with("--"))
            .map(|w| w.parse::<i64>())
            .collect::<Result<_, _>>()
            .map_err(|_| anyhow::anyhow!("clip ids are numbers"))?;
        anyhow::ensure!(!v.is_empty(), "name at least one clip id");
        Ok(v)
    };
    // (method, path, body) for the running app; the same call in-process otherwise.
    enum Call {
        Status,
        Check,
        Eviction(bool, bool),
        Threshold(f64, u64),
        Download(Vec<i64>),
        Keep(Vec<i64>, bool),
    }
    let call = match words.as_slice() {
        [] | ["status"] => Call::Status,
        ["check"] => Call::Check,
        ["enable", rest @ ..] => Call::Eviction(true, rest.contains(&"--yes")),
        ["disable"] => Call::Eviction(false, false),
        ["threshold", pct, gb] => Call::Threshold(pct.parse()?, (gb.parse::<f64>()? * 1e9) as u64),
        ["download", rest @ ..] => Call::Download(clips(rest)?),
        ["keep", rest @ ..] => Call::Keep(clips(rest)?, !rest.contains(&"--off")),
        _ => usage(),
    };
    let mut opts = ServiceOptions::new(config_dir.to_owned());
    opts.http_port = Some(0);
    let out = match Service::start(opts).await {
        Ok(svc) => {
            let b = svc.backup();
            let r: anyhow::Result<serde_json::Value> = async {
                Ok(match call {
                    Call::Status => {
                        let s = b.status().await?;
                        serde_json::json!({
                            "storage": s.storage, "log": s.storage_log, "alerts": s.alerts,
                        })
                    }
                    Call::Check => serde_json::to_value(b.storage_tick().await?)?,
                    Call::Eviction(on, yes) => {
                        serde_json::to_value(b.set_eviction(on, yes).await?)?
                    }
                    Call::Threshold(p, by) => {
                        serde_json::to_value(b.set_eviction_threshold(p, by).await?)?
                    }
                    Call::Download(c) => serde_json::to_value(b.rehydrate(&c).await?)?,
                    Call::Keep(c, k) => {
                        serde_json::json!({ "changed": b.set_keep_local(&c, k).await? })
                    }
                })
            }
            .await;
            svc.shutdown().await;
            serde_json::to_string_pretty(&r?)?
        }
        Err(StartError::AlreadyRunning(_)) => match call {
            Call::Status => ask_running(config_dir, reqwest::Method::GET, "/storage").await?,
            Call::Check => ask_running(config_dir, reqwest::Method::POST, "/storage").await?,
            Call::Eviction(on, yes) => {
                ask_running_json(
                    config_dir,
                    "/storage/eviction",
                    serde_json::json!({ "enabled": on, "confirm": yes }),
                )
                .await?
            }
            Call::Threshold(p, by) => {
                ask_running_json(
                    config_dir,
                    "/storage/threshold",
                    serde_json::json!({ "minFreePercent": p, "minFreeBytes": by }),
                )
                .await?
            }
            Call::Download(c) => {
                ask_running_json(
                    config_dir,
                    "/storage/rehydrate",
                    serde_json::json!({ "clips": c }),
                )
                .await?
            }
            Call::Keep(c, k) => {
                ask_running_json(
                    config_dir,
                    "/storage/keep",
                    serde_json::json!({ "clips": c, "keep": k }),
                )
                .await?
            }
        },
        Err(e) => return Err(e.into()),
    };
    println!("{out}");
    if matches!(words.as_slice(), ["enable", rest @ ..] if !rest.contains(&"--yes")) {
        eprintln!(
            "Eviction is NOT on yet: the above is what it would remove first. Run `dailiesd storage enable --yes` to switch it on."
        );
    }
    Ok(())
}

async fn run_backup(config_dir: &Path, v: Vec<String>) -> anyhow::Result<()> {
    use dailies_backup::setup::{ConnectDrive, DriveScope, OAuthClient};
    use dailies_core::sidecar::{Sidecar, locate};
    let words: Vec<&str> = v.iter().map(String::as_str).collect();
    match words.as_slice() {
        ["backup", cmd @ ("status" | "now")] => {
            let mut opts = ServiceOptions::new(config_dir.to_owned());
            opts.http_port = Some(0);
            match Service::start(opts).await {
                Ok(svc) => {
                    let out = if *cmd == "now" {
                        let r = svc.backup().run_once(true).await;
                        r.map(|c| serde_json::json!({ "cycle": c }))
                    } else {
                        Ok(serde_json::json!({}))
                    };
                    let status = svc.backup().status().await;
                    svc.shutdown().await;
                    let mut out = out?;
                    out["status"] = serde_json::to_value(status?)?;
                    println!("{}", serde_json::to_string_pretty(&out)?);
                }
                Err(StartError::AlreadyRunning(_)) => {
                    let m = if *cmd == "now" {
                        reqwest::Method::POST
                    } else {
                        reqwest::Method::GET
                    };
                    println!("{}", ask_running(config_dir, m, "/backup").await?);
                }
                Err(e) => return Err(e.into()),
            }
            Ok(())
        }
        ["backup", "connect-folder", path] => {
            let cfg = dailies_core::Config::load_or_init(config_dir)?;
            let exe = locate(Sidecar::Rclone, &cfg)?;
            let b = dailies_backup::setup::connect_folder(
                config_dir,
                exe,
                "dailies-folder",
                Path::new(path),
            )
            .await?;
            println!("backing up to {}", b.rclone_remote);
            Ok(())
        }
        ["backup", "connect-drive", rest @ ..] => {
            let mut client_id = None;
            let mut scope = DriveScope::DriveFile;
            let mut confirm = false;
            let mut browser = true;
            let mut it = rest.iter();
            while let Some(a) = it.next() {
                match *a {
                    "--client-id" => client_id = it.next().map(|s| s.to_string()),
                    "--scope" => {
                        scope = match it.next().copied() {
                            Some("drive.file") => DriveScope::DriveFile,
                            Some("drive") => DriveScope::Drive,
                            _ => usage(),
                        }
                    }
                    "--confirm-client-switch" => confirm = true,
                    "--no-browser" => browser = false,
                    _ => usage(),
                }
            }
            let client = match client_id.as_deref() {
                Some(dailies_backup::setup::RCLONE_SHARED_CLIENT) => OAuthClient::RcloneShared,
                Some(id) => OAuthClient::Own {
                    client_id: id.to_owned(),
                    client_secret: std::env::var("DAILIES_DRIVE_CLIENT_SECRET").map_err(|_| {
                        anyhow::anyhow!(
                            "set DAILIES_DRIVE_CLIENT_SECRET to the OAuth client secret"
                        )
                    })?,
                },
                None => usage(),
            };
            let mut req = ConnectDrive::new(client);
            req.scope = scope;
            req.confirm_client_switch = confirm;
            req.open_browser = browser;
            let cfg = dailies_core::Config::load_or_init(config_dir)?;
            let library = dailies_core::Library::new(&cfg.library_root);
            let db = dailies_core::Db::open(&library).await?;
            let exists = dailies_backup::setup::backup_exists(&db, &cfg.backup).await?;
            db.close().await;
            let exe = locate(Sidecar::Rclone, &cfg)?;
            eprintln!("Opening the Google sign-in page; finish signing in in the browser...");
            let b = dailies_backup::setup::connect_drive(config_dir, exe, &req, exists, &|url| {
                eprintln!("If the browser didn't open, go to: {url}");
            })
            .await?;
            println!(
                "connected: {} (client {}, scope {})",
                b.rclone_remote, b.client_id, b.scope
            );
            Ok(())
        }
        ["restore", rest @ ..] => {
            let mut opts = dailies_backup::restore::RestoreOptions::default();
            let mut it = rest.iter();
            while let Some(a) = it.next() {
                match *a {
                    "--snapshot" => {
                        opts.snapshot = Some(it.next().unwrap_or_else(|| usage()).to_string())
                    }
                    "--no-originals" => opts.download_originals = false,
                    _ => usage(),
                }
            }
            let rep = dailies_service::backup::restore_library(config_dir, &opts).await?;
            println!("{}", serde_json::to_string_pretty(&rep)?);
            Ok(())
        }
        _ => usage(),
    }
}

/// `dailiesd search "<query>"`: through the running app's API, else on the DB directly.
async fn run_search(config_dir: &Path, args: &[String]) -> anyhow::Result<()> {
    use dailies_service::search::{SearchRequest, SearchResponse};
    let mut query = None;
    let mut limit = 20usize;
    let mut json = false;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--limit" => {
                limit = it
                    .next()
                    .and_then(|n| n.parse().ok())
                    .unwrap_or_else(|| usage())
            }
            "--json" => json = true,
            q if query.is_none() => query = Some(q.to_owned()),
            _ => usage(),
        }
    }
    let Some(query) = query else { usage() };
    let mut req = SearchRequest::new(&query);
    req.limit = Some(limit);
    let running = std::fs::metadata(config_dir.join(SERVICE_INFO_FILE)).is_ok();
    let via_app = if running {
        let path = format!("/search?q={}&limit={limit}", percent_encode(&query));
        ask_running(config_dir, reqwest::Method::GET, &path)
            .await
            .ok()
    } else {
        None
    };
    let resp: SearchResponse = match via_app {
        Some(body) => {
            if json {
                println!("{body}");
                return Ok(());
            }
            let v: serde_json::Value = serde_json::from_str(&body)?;
            print_search(&v);
            return Ok(());
        }
        None => {
            let cfg = dailies_core::Config::load_or_init(config_dir)?;
            let library = dailies_core::Library::new(&cfg.library_root);
            anyhow::ensure!(
                library.db_path().exists(),
                "no library at {}",
                library.root().display()
            );
            let db = dailies_core::Db::open(&library).await?;
            let (engine, models) =
                dailies_service::hybrid::offline_engine(&cfg, library.logs_dir());
            let mut r = engine.search(&db, &req).await;
            if r.as_ref().is_ok_and(|r| !r.warming.is_empty()) {
                // A one-off process: wait for the models once instead of skipping them.
                engine.warm();
                tokio::time::sleep(Duration::from_secs(4)).await;
                r = engine.search(&db, &req).await;
            }
            models.stop().await;
            db.close().await;
            r?
        }
    };
    let v = serde_json::to_value(&resp)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&v)?);
    } else {
        print_search(&v);
    }
    Ok(())
}

/// `dailiesd search-eval <file>`: keyword-only vs hybrid on a query set (P7 exit criterion).
async fn run_voices(config_dir: &Path, args: &[String]) -> anyhow::Result<()> {
    use dailies_ai::voices::{Actor, EnrolSource, PersonTarget, Voices};
    anyhow::ensure!(
        std::fs::metadata(config_dir.join(SERVICE_INFO_FILE)).is_err(),
        "Dailies is running; close it first (voices works on the library in-process)"
    );
    let cfg = dailies_core::Config::load_or_init(config_dir)?;
    let library = dailies_core::Library::new(&cfg.library_root);
    anyhow::ensure!(
        library.db_path().exists(),
        "no library at {}",
        library.root().display()
    );
    let db = dailies_core::Db::open(&library).await?;
    let v = Voices::new(&cfg.voices);
    let id = |i: usize| -> i64 {
        args.get(i)
            .and_then(|s| s.parse().ok())
            .unwrap_or_else(|| usage())
    };
    let out = match args.first().map(String::as_str).unwrap_or("list") {
        "list" => serde_json::to_value(v.clusters(&db, 1).await?)?,
        "members" => serde_json::to_value(v.cluster_members(&db, id(1)).await?)?,
        "recluster" => serde_json::to_value(v.recluster(&db).await?)?,
        "operator" => serde_json::to_value(v.suggest_operator(&db).await?)?,
        "name" => {
            let name = args.get(2).cloned().unwrap_or_else(|| usage());
            serde_json::to_value(
                v.name_cluster(&db, id(1), PersonTarget::New { name }, Actor::System)
                    .await?,
            )?
        }
        "enrol-operator" => {
            let name = args.get(2).cloned().unwrap_or_else(|| "Me".into());
            serde_json::to_value(
                v.enrol_operator(
                    &db,
                    EnrolSource::Cluster(id(1)),
                    PersonTarget::New { name },
                    Actor::System,
                )
                .await?,
            )?
        }
        "undo" => serde_json::to_value(v.undo(&db, id(1), Actor::System).await?)?,
        _ => usage(),
    };
    db.close().await;
    println!("{}", serde_json::to_string_pretty(&out)?);
    Ok(())
}

/// `dailiesd people …` (P6): the People API on the library, in-process.
async fn run_people(config_dir: &Path, args: &[String]) -> anyhow::Result<()> {
    use dailies_ai::voices::{Actor, PersonTarget, Voices};
    anyhow::ensure!(
        std::fs::metadata(config_dir.join(SERVICE_INFO_FILE)).is_err(),
        "Dailies is running; close it first (people works on the library in-process)"
    );
    let cfg = dailies_core::Config::load_or_init(config_dir)?;
    let library = dailies_core::Library::new(&cfg.library_root);
    anyhow::ensure!(
        library.db_path().exists(),
        "no library at {}",
        library.root().display()
    );
    let db = dailies_core::Db::open(&library).await?;
    let faces = dailies_ai::Faces::new(&cfg.faces);
    let people = dailies_ai::People::new(faces.clone(), Voices::new(&cfg.voices));
    let id = |i: usize| -> i64 {
        args.get(i)
            .and_then(|s| s.parse().ok())
            .unwrap_or_else(|| usage())
    };
    let out = match args.first().map(String::as_str).unwrap_or("list") {
        "list" => serde_json::to_value(people.overview(&db).await?)?,
        "person" => serde_json::to_value(people.person(&db, id(1)).await?)?,
        "faces" => serde_json::to_value(faces.cluster_members(&db, id(1)).await?)?,
        "recluster" => serde_json::to_value(faces.recluster(&db).await?)?,
        "rematch" => serde_json::to_value(faces.refresh_evidence(&db).await?)?,
        "history" => serde_json::to_value(people.history(&db, 50).await?)?,
        "name-faces" => {
            let name = args.get(2).cloned().unwrap_or_else(|| usage());
            serde_json::to_value(
                people
                    .name_face_cluster(&db, id(1), PersonTarget::New { name }, Actor::System)
                    .await?,
            )?
        }
        "undo" => serde_json::to_value(people.undo(&db, id(1), Actor::System).await?)?,
        _ => usage(),
    };
    db.close().await;
    println!("{}", serde_json::to_string_pretty(&out)?);
    Ok(())
}

/// `dailiesd people-eval <labels.toml>` (P6-T6).
async fn run_people_eval(config_dir: &Path, args: &[String]) -> anyhow::Result<()> {
    use dailies_ai::faces::eval;
    let mut file = None;
    let mut library_root: Option<PathBuf> = None;
    let mut name_once = false;
    let mut json = false;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--library" => library_root = Some(it.next().unwrap_or_else(|| usage()).into()),
            "--name-once" => name_once = true,
            "--json" => json = true,
            f if file.is_none() => file = Some(PathBuf::from(f)),
            _ => usage(),
        }
    }
    let Some(file) = file else { usage() };
    let labels = eval::load(&file)?;
    let mut cfg = dailies_core::Config::load_or_init(config_dir)?;
    if let Some(root) = library_root {
        cfg.library_root = root;
    }
    let library = dailies_core::Library::new(&cfg.library_root);
    anyhow::ensure!(
        library.db_path().exists(),
        "no library at {}",
        library.root().display()
    );
    let db = dailies_core::Db::open(&library).await?;
    let tmp = tempfile::tempdir()?;
    let (db, named) = if name_once {
        // Name on a copy: the library itself is not changed.
        let copy = tmp.path().join("eval.sqlite");
        sqlx::query("VACUUM INTO ?1")
            .bind(copy.to_string_lossy().into_owned())
            .execute(db.pool())
            .await?;
        db.close().await;
        let db = dailies_core::Db::open_paths(&copy, &tmp.path().join("vectors.sqlite")).await?;
        let people = dailies_ai::People::new(
            dailies_ai::Faces::new(&cfg.faces),
            dailies_ai::Voices::new(&cfg.voices),
        );
        let named = eval::name_once(&db, &people, &labels).await?;
        (db, named)
    } else {
        (db, Vec::new())
    };
    let mut report = eval::evaluate(&db, &labels).await?;
    report.named = named;
    db.close().await;
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", eval::markdown(&report));
    }
    Ok(())
}

async fn run_search_eval(config_dir: &Path, args: &[String]) -> anyhow::Result<()> {
    use dailies_service::search::{Engine, eval};
    let mut file = None;
    let mut library_root: Option<PathBuf> = None;
    let mut models: Option<PathBuf> = None;
    let mut k = 5usize;
    let mut json = false;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--library" => library_root = Some(it.next().unwrap_or_else(|| usage()).into()),
            "--models" => models = Some(it.next().unwrap_or_else(|| usage()).into()),
            "--k" => {
                k = it
                    .next()
                    .and_then(|n| n.parse().ok())
                    .unwrap_or_else(|| usage())
            }
            "--json" => json = true,
            f if file.is_none() => file = Some(PathBuf::from(f)),
            _ => usage(),
        }
    }
    let Some(file) = file else { usage() };
    let set = eval::load(&file)?;
    let mut cfg = dailies_core::Config::load_or_init(config_dir)?;
    // Models stay where the config says, even when the library is a copy elsewhere.
    cfg.models.dir = Some(models.unwrap_or_else(|| cfg.models_dir()));
    if let Some(root) = library_root {
        cfg.library_root = root;
    }
    let library = dailies_core::Library::new(&cfg.library_root);
    anyhow::ensure!(
        library.db_path().exists(),
        "no library at {}",
        library.root().display()
    );
    let db = dailies_core::Db::open(&library).await?;
    let (engine, embed) = dailies_service::hybrid::offline_engine(&cfg, library.logs_dir());
    anyhow::ensure!(
        engine.has_vectors(),
        "no vector models found in {}",
        cfg.models_dir().display()
    );
    // Load both query models first so the first query isn't a cold start.
    let _ = engine
        .search(&db, &dailies_service::search::SearchRequest::new("warm up"))
        .await;
    engine.warm();
    tokio::time::sleep(Duration::from_secs(4)).await;
    let keyword = eval::run(&Engine::keyword(), &db, &set, k, true).await?;
    let hybrid = eval::run(&engine, &db, &set, k, false).await?;
    embed.stop().await;
    db.close().await;
    if json {
        println!("{}", serde_json::to_string_pretty(&[&keyword, &hybrid])?);
    } else {
        println!("{}", eval::render(&[keyword, hybrid]));
    }
    Ok(())
}

fn percent_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// One line per moment: clip, date, timecode, sources, snippet with *hits* starred.
fn print_search(v: &serde_json::Value) {
    let chips: Vec<String> = v["query"]["chips"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|c| format!("[{}]", c["label"].as_str().unwrap_or("")))
        .collect();
    println!(
        "{} moment(s), {} ({:.1} ms){}{}",
        v["total"],
        v["mode"].as_str().unwrap_or(""),
        v["tookMs"].as_f64().unwrap_or(0.0),
        if chips.is_empty() { "" } else { "  " },
        chips.join(" ")
    );
    for n in v["query"]["notes"].as_array().into_iter().flatten() {
        println!("note: {}", n.as_str().unwrap_or(""));
    }
    let joined = |parts: &serde_json::Value| -> String {
        parts
            .as_array()
            .into_iter()
            .flatten()
            .map(|p| {
                let t = p["text"].as_str().unwrap_or("");
                if p["hit"].as_bool().unwrap_or(false) {
                    format!("*{t}*")
                } else {
                    t.to_owned()
                }
            })
            .collect()
    };
    for (i, m) in v["moments"].as_array().into_iter().flatten().enumerate() {
        let mut snippet = joined(&m["snippet"]);
        let caption = joined(&m["caption"]);
        if !caption.is_empty() {
            if !snippet.is_empty() {
                snippet.push_str("  | seen: ");
            }
            snippet.push_str(&caption);
        }
        let sources: Vec<&str> = m["signals"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|s| s.as_str())
            .collect();
        println!(
            "{:>3}. {}  {}  @{}  clip {}  [{}]{}  {}",
            i + 1,
            m["clip"]["originalName"].as_str().unwrap_or("?"),
            m["clip"]["localDate"].as_str().unwrap_or("?"),
            m["timecode"].as_str().unwrap_or(""),
            m["clipId"],
            sources.join("+"),
            if m["partial"].as_bool().unwrap_or(false) {
                " partial"
            } else {
                ""
            },
            snippet
        );
    }
}

/// `dailiesd reprocess|integrity|diagnostics` (P10-T3, P10-T5), in-process with processing
/// paused.
async fn run_maintenance(config_dir: &Path, v: &[String]) -> anyhow::Result<()> {
    let mut opts = ServiceOptions::new(config_dir.to_owned());
    opts.http_port = Some(0);
    let svc = match Service::start(opts).await {
        Ok(s) => s,
        Err(StartError::AlreadyRunning(root)) => anyhow::bail!(
            "Dailies is running on {}; close it first (or use Settings in the app)",
            root.display()
        ),
        Err(e) => return Err(e.into()),
    };
    svc.scheduler().pause();
    let out: anyhow::Result<serde_json::Value> = async {
        match (v[0].as_str(), v.get(1).map(String::as_str)) {
            ("reprocess", None | Some("stages")) => Ok(serde_json::to_value(
                dailies_service::reprocess::stages(&svc).await?,
            )?),
            ("reprocess", Some(stage)) => {
                let r = dailies_service::reprocess::reprocess(&svc, stage).await?;
                eprintln!("queued; the jobs run the next time Dailies (or `dailiesd`) runs");
                Ok(serde_json::to_value(r)?)
            }
            ("integrity", flag) => {
                let full = flag == Some("--full");
                let r = dailies_service::integrity::check(
                    svc.db(),
                    svc.library(),
                    dailies_service::integrity::IntegrityOptions { full },
                    &|done, total, _| {
                        if done % 200 == 0 || done == total {
                            eprint!("\rchecked {done}/{total} files");
                        }
                    },
                )
                .await?;
                eprintln!();
                Ok(serde_json::to_value(r)?)
            }
            ("diagnostics", flag) => {
                let out_dir = match (flag, v.get(2)) {
                    (Some("--out"), Some(d)) => PathBuf::from(d),
                    (None, _) => directories::UserDirs::new()
                        .and_then(|u| u.download_dir().map(Path::to_owned))
                        .unwrap_or_else(|| svc.library().logs_dir()),
                    _ => usage(),
                };
                let sidecars: serde_json::Map<String, serde_json::Value> =
                    dailies_core::sidecar::check_all(svc.config())
                        .await
                        .into_iter()
                        .map(|(s, r)| {
                            (
                                s.name().to_owned(),
                                match r {
                                    Ok(i) => serde_json::json!(i.version),
                                    Err(e) => serde_json::json!(format!("unavailable: {e}")),
                                },
                            )
                        })
                        .collect();
                let r = dailies_service::diagnostics::export(
                    &dailies_service::diagnostics::BundleInputs {
                        config_dir,
                        library: svc.library(),
                        db: svc.db(),
                        app_version: env!("CARGO_PKG_VERSION"),
                        extra: serde_json::json!({ "host": "dailiesd", "sidecars": sidecars }),
                    },
                    &out_dir,
                )
                .await?;
                Ok(serde_json::to_value(r)?)
            }
            _ => usage(),
        }
    }
    .await;
    svc.shutdown().await;
    println!("{}", serde_json::to_string_pretty(&out?)?);
    Ok(())
}

/// `dailiesd models` (P10-T1): the catalogue, and downloads from the pinned sources.
async fn run_models(config_dir: &Path, args: &[String]) -> anyhow::Result<()> {
    use dailies_core::models;
    let cfg = dailies_core::Config::load_or_init(config_dir)?;
    let dir = cfg.models_dir();
    match args.first().map(String::as_str).unwrap_or("status") {
        "status" => {
            let st = models::status(&dir);
            for g in models::GROUPS {
                let opt = if g.recommended { "" } else { " [optional]" };
                println!("{} ({}){opt}", g.label, g.id);
                for f in st.iter().filter(|f| f.group == g.id) {
                    let state = if f.present {
                        "present"
                    } else if f.partial_bytes > 0 {
                        "partial"
                    } else {
                        "missing"
                    };
                    println!(
                        "  {:<18} {:>9.1} MB  {state:<8} {}",
                        f.id,
                        f.bytes as f64 / 1e6,
                        f.path
                    );
                }
            }
            println!("models folder: {}", dir.display());
            Ok(())
        }
        "download" | "recommended" | "all" => {
            let ids: Vec<&str> = match args[0].as_str() {
                "download" => args[1..].iter().map(String::as_str).collect(),
                "recommended" => models::FILES
                    .iter()
                    .filter(|f| {
                        models::GROUPS
                            .iter()
                            .any(|g| g.id == f.group && g.recommended)
                    })
                    .map(|f| f.id)
                    .collect(),
                _ => models::FILES.iter().map(|f| f.id).collect(),
            };
            anyhow::ensure!(
                !ids.is_empty(),
                "name the models to download (see `dailiesd models status`)"
            );
            let client = models::client();
            let cancel = std::sync::atomic::AtomicBool::new(false);
            for id in ids {
                let f = models::file(id).ok_or_else(|| anyhow::anyhow!("unknown model {id:?}"))?;
                eprintln!(
                    "{id}: {} ({:.1} MB) from {}",
                    f.path,
                    f.bytes as f64 / 1e6,
                    f.source
                );
                let progress = |p: models::Progress| {
                    if let Some(t) = p.total {
                        eprint!("\r  {:.1} / {:.1} MB", p.done as f64 / 1e6, t as f64 / 1e6);
                    }
                };
                let r = models::download(&client, &dir, f, &progress, &cancel).await;
                eprintln!();
                match r {
                    Ok(o) => eprintln!("  ok: {o:?}"),
                    Err(e) => anyhow::bail!("{id}: {e}"),
                }
            }
            models::clean_archives(&dir);
            Ok(())
        }
        _ => usage(),
    }
}
