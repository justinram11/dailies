//! P10-T4: ingest → ready on the real fixture card through the whole service, with the
//! installed models (read only from `~/DailiesLibrary/models`), timed per stage and scaled
//! to one hour of footage; peak memory of the service and its sidecars; the wake lock while
//! jobs run; and the library grid query's latency *while* processing (the UI must never
//! block on it).
//!
//! Opt-in: `DAILIES_PERF=1 DAILIES_FIXTURES=<parent of pocket4p-2026-11-24>`. The 20 GB VLM
//! (captions, events, day summaries) only runs with `DAILIES_VLM_TEST=1`; without it those
//! stages are switched off (their model path points nowhere) and the extrapolation uses the
//! P5 caption numbers. Run with `--release -- --nocapture`. The card is only read.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use dailies_service::{Service, ServiceOptions};

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    if let Ok(rd) = std::fs::read_dir(from) {
        for e in rd.flatten() {
            if e.path().is_file() {
                std::fs::copy(e.path(), to.join(e.file_name())).unwrap();
            }
        }
    }
}

/// Peak working set (bytes) per image name, sampled with `tasklist` (Windows).
fn sample_memory(peaks: &Mutex<BTreeMap<String, u64>>) {
    let Ok(out) = std::process::Command::new("tasklist")
        .args(["/FO", "CSV", "/NH"])
        .output()
    else {
        return;
    };
    let me = std::process::id().to_string();
    let mut now: BTreeMap<String, u64> = BTreeMap::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let cols: Vec<String> = line
            .split("\",\"")
            .map(|c| c.trim_matches('"').to_owned())
            .collect();
        if cols.len() < 5 {
            continue;
        }
        let name = cols[0].to_ascii_lowercase();
        let watched = cols[1] == me
            || [
                "llama-server.exe",
                "whisper-server.exe",
                "ffmpeg.exe",
                "ffprobe.exe",
                "perl.exe",
                "exiftool.exe",
            ]
            .contains(&name.as_str());
        if !watched {
            continue;
        }
        let kb: u64 = cols[4]
            .chars()
            .filter(|c| c.is_ascii_digit())
            .collect::<String>()
            .parse()
            .unwrap_or(0);
        let key = if cols[1] == me {
            "service (test process)".to_owned()
        } else {
            name
        };
        *now.entry(key).or_default() += kb * 1024;
    }
    let total: u64 = now.values().sum();
    let mut p = peaks.lock().unwrap();
    for (k, v) in now {
        let e = p.entry(k).or_default();
        *e = (*e).max(v);
    }
    let t = p.entry("total (same instant)".into()).or_default();
    *t = (*t).max(total);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn fixture_card_ingest_to_ready() {
    if std::env::var_os("DAILIES_PERF").is_none() {
        eprintln!("set DAILIES_PERF=1 (and DAILIES_FIXTURES) to run the pipeline benchmark");
        return;
    }
    let Some(fx) = std::env::var_os("DAILIES_FIXTURES") else {
        eprintln!("DAILIES_FIXTURES not set; skipping");
        return;
    };
    let card = PathBuf::from(fx).join("pocket4p-2026-11-24");
    assert!(card.is_dir(), "{} missing", card.display());
    let vlm = std::env::var_os("DAILIES_VLM_TEST").is_some();
    let home = directories::UserDirs::new().unwrap().home_dir().to_owned();
    let models = home.join("DailiesLibrary").join("models");
    let dir = tempfile::tempdir().unwrap();
    let cfg_dir = dir.path().join("cfg");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    let lib = dir.path().join("lib");
    let mut toml = format!(
        "library_root = {:?}\ntimezone = \"America/Los_Angeles\"\n[ingest]\nauto_detect = false\n[models]\ndir = {:?}\n",
        lib.to_str().unwrap(),
        models.to_str().unwrap()
    );
    if !vlm {
        toml.push_str("[vision]\nvlm_model = \"none/not-installed.gguf\"\n");
    }
    std::fs::write(cfg_dir.join("config.toml"), toml).unwrap();
    copy_dir(&home.join("DailiesLibrary").join("luts"), &lib.join("luts"));

    let mut o = ServiceOptions::new(&cfg_dir);
    o.http_port = Some(0);
    let svc = Arc::new(Service::start(o).await.unwrap());
    let peaks = Arc::new(Mutex::new(BTreeMap::new()));
    let done = Arc::new(AtomicBool::new(false));
    let wake_seen = Arc::new(AtomicBool::new(false));
    let wake_missing = Arc::new(Mutex::new(0u32));
    let grid_ms = Arc::new(Mutex::new(Vec::<f64>::new()));
    // Samplers: memory, wake lock while jobs run, grid query latency during processing.
    let sampler = {
        let (svc, peaks, done, wake_seen, wake_missing, grid_ms) = (
            svc.clone(),
            peaks.clone(),
            done.clone(),
            wake_seen.clone(),
            wake_missing.clone(),
            grid_ms.clone(),
        );
        tokio::spawn(async move {
            while !done.load(Ordering::SeqCst) {
                let p = peaks.clone();
                let _ = tokio::task::spawn_blocking(move || sample_memory(&p)).await;
                if svc.scheduler().running_jobs() > 0 {
                    if svc.scheduler().holds_wake_lock() {
                        wake_seen.store(true, Ordering::SeqCst);
                    } else {
                        *wake_missing.lock().unwrap() += 1;
                    }
                    let t = Instant::now();
                    let _ = dailies_service::views::library(svc.db(), "").await;
                    grid_ms
                        .lock()
                        .unwrap()
                        .push(t.elapsed().as_secs_f64() * 1000.0);
                }
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        })
    };

    let t0 = Instant::now();
    let summary = svc.ingest().ingest_path(&card, false).await.unwrap();
    let ingest_s = t0.elapsed().as_secs_f64();
    svc.scheduler()
        .wait_idle(Duration::from_secs(4 * 3600))
        .await
        .unwrap();
    let ready_s = t0.elapsed().as_secs_f64();
    done.store(true, Ordering::SeqCst);
    let _ = sampler.await;

    let footage_s: f64 = sqlx::query_scalar("SELECT coalesce(sum(duration_s), 0) FROM clips")
        .fetch_one(svc.db().pool())
        .await
        .unwrap();
    let stages: Vec<(String, i64, f64, i64, i64)> = sqlx::query_as(
        "SELECT kind, count(*), sum(finished_at - started_at) / 1000.0, min(started_at), max(finished_at)
         FROM jobs WHERE state = 'done' GROUP BY kind ORDER BY min(started_at)",
    )
    .fetch_all(svc.db().pool())
    .await
    .unwrap();
    let failed: Vec<(String, Option<String>)> =
        sqlx::query_as("SELECT kind, last_error FROM jobs WHERE state = 'failed'")
            .fetch_all(svc.db().pool())
            .await
            .unwrap();
    let start_ms: i64 = stages.iter().map(|s| s.3).min().unwrap_or(0);
    let scale = 3600.0 / footage_s.max(1.0);

    eprintln!(
        "\nfixture card: {} clips, {:.1} min of footage, {} files copied; VLM {}",
        summary.clips_new,
        footage_s / 60.0,
        summary.files_copied,
        if vlm { "on" } else { "off" }
    );
    eprintln!("ingest (copy + verify + metadata): {ingest_s:.1} s; ingest → ready: {ready_s:.1} s");
    eprintln!(
        "\n| stage | jobs | job time s | wall span s | job time per hour of footage (min) |\n|---|---|---|---|---|"
    );
    for (kind, n, job_s, first, last) in &stages {
        eprintln!(
            "| {kind} | {n} | {job_s:.1} | {:.1}–{:.1} | {:.1} |",
            (first - start_ms) as f64 / 1000.0,
            (last - start_ms) as f64 / 1000.0,
            job_s * scale / 60.0
        );
    }
    eprintln!(
        "\nwall time scaled to 1 h of footage: {:.1} min (ready {:.1} s for {:.1} min of footage)",
        ready_s * scale / 60.0,
        ready_s,
        footage_s / 60.0
    );
    eprintln!("\n| process | peak working set |\n|---|---|");
    for (k, v) in peaks.lock().unwrap().iter() {
        eprintln!("| {k} | {:.2} GB |", *v as f64 / 1e9);
    }
    let g = grid_ms.lock().unwrap().clone();
    if !g.is_empty() {
        let mut s = g.clone();
        s.sort_by(|a, b| a.partial_cmp(b).unwrap());
        eprintln!(
            "\nlibrary grid query while processing: {} samples, median {:.1} ms, max {:.1} ms",
            s.len(),
            s[s.len() / 2],
            s[s.len() - 1]
        );
    }
    eprintln!(
        "wake lock held while jobs ran: {} ({} samples without it)",
        wake_seen.load(Ordering::SeqCst),
        wake_missing.lock().unwrap()
    );
    if !failed.is_empty() {
        eprintln!("failed jobs: {failed:?}");
    }
    assert!(
        wake_seen.load(Ordering::SeqCst),
        "the wake lock was never held"
    );
    assert_eq!(
        *wake_missing.lock().unwrap(),
        0,
        "jobs ran without the wake lock"
    );
    assert!(failed.is_empty(), "{failed:?}");
    svc.shutdown().await;
}
