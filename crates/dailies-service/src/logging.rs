//! Tracing to daily-rolling files in `<library>/logs` (and stderr), crash reports, and
//! log size limits (P10-T5).
//!
//! - `dailies.<date>.log`: daily files, the newest 14 kept (tracing-appender).
//! - `crash-<UTC>.log`: one file per panic (message, location, thread, backtrace, version),
//!   written by the panic hook [`install_panic_hook`] before the default hook runs; the
//!   newest [`MAX_CRASH_REPORTS`] are kept.
//! - Sidecar logs (`llama-server-*.log`, `whisper-server.log`) are appended to by the
//!   sidecars; [`trim_sidecar_logs`] rotates any over [`MAX_SIDECAR_LOG`] to `<name>.old`
//!   at start-up.

use std::path::Path;

use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

/// Install the global subscriber. Keep the returned guard alive for the process lifetime
/// so buffered lines are flushed. `RUST_LOG` overrides the default filter.
pub fn init(logs_dir: &Path, also_stderr: bool) -> anyhow::Result<WorkerGuard> {
    std::fs::create_dir_all(logs_dir)?;
    install_panic_hook(logs_dir);
    trim_sidecar_logs(logs_dir, MAX_SIDECAR_LOG);
    let appender = tracing_appender::rolling::Builder::new()
        .rotation(tracing_appender::rolling::Rotation::DAILY)
        .filename_prefix("dailies")
        .filename_suffix("log")
        .max_log_files(14)
        .build(logs_dir)?;
    let (file_writer, guard) = tracing_appender::non_blocking(appender);
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        EnvFilter::new("info,dailies=debug,dailies_service=debug,dailies_jobs=debug")
    });
    let file_layer = tracing_subscriber::fmt::layer()
        .with_ansi(false)
        .with_writer(file_writer);
    let stderr_layer =
        also_stderr.then(|| tracing_subscriber::fmt::layer().with_writer(std::io::stderr));
    tracing_subscriber::registry()
        .with(filter)
        .with(file_layer)
        .with(stderr_layer)
        .try_init()?;
    Ok(guard)
}

pub const MAX_CRASH_REPORTS: usize = 20;
pub const MAX_SIDECAR_LOG: u64 = 20 * 1024 * 1024;

/// Write a crash report for every panic (any thread) into `logs_dir`, then run the
/// previous hook (which prints to stderr). Panics inside jobs are also caught by the
/// scheduler and become job failures; this keeps the full report either way.
pub fn install_panic_hook(logs_dir: &Path) {
    let dir = logs_dir.to_owned();
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let msg = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| (*s).to_owned())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "(non-string panic payload)".into());
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_default();
        let thread = std::thread::current()
            .name()
            .unwrap_or("<unnamed>")
            .to_owned();
        let bt = std::backtrace::Backtrace::force_capture();
        let path = write_crash_report(&dir, &msg, &location, &thread, &bt.to_string());
        tracing::error!(target: "dailies::crash", %msg, %location, %thread, report = ?path, "panic");
        prev(info);
    }));
}

/// Write one crash report and prune old ones. Returns its path.
pub fn write_crash_report(
    dir: &Path,
    msg: &str,
    location: &str,
    thread: &str,
    backtrace: &str,
) -> Option<std::path::PathBuf> {
    let now = chrono::Utc::now();
    let path = dir.join(format!(
        "crash-{}-{}.log",
        now.format("%Y%m%dT%H%M%S%.3fZ"),
        std::process::id()
    ));
    let text = format!(
        "Dailies {} crashed
at: {}
os: {} {}
thread: {thread}
location: {location}
message: {msg}

backtrace:
{backtrace}
",
        env!("CARGO_PKG_VERSION"),
        now.to_rfc3339(),
        std::env::consts::OS,
        std::env::consts::ARCH,
    );
    std::fs::create_dir_all(dir).ok()?;
    std::fs::write(&path, text).ok()?;
    prune_crash_reports(dir, MAX_CRASH_REPORTS);
    Some(path)
}

fn prune_crash_reports(dir: &Path, keep: usize) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut v: Vec<_> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("crash-") && n.ends_with(".log"))
        })
        .collect();
    v.sort(); // the UTC timestamp in the name sorts by time
    let n = v.len().saturating_sub(keep);
    for p in &v[..n] {
        let _ = std::fs::remove_file(p);
    }
}

/// Rotate sidecar logs over `max` bytes to `<name>.old` (replacing an older `.old`).
pub fn trim_sidecar_logs(dir: &Path, max: u64) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let p = e.path();
        let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.starts_with("dailies") || name.starts_with("crash-") || !name.ends_with(".log") {
            continue;
        }
        if e.metadata().is_ok_and(|m| m.len() > max) {
            let old = p.with_extension("log.old");
            let _ = std::fs::remove_file(&old);
            let _ = std::fs::rename(&p, &old);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crash_reports_are_written_and_pruned() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..(MAX_CRASH_REPORTS + 3) {
            std::fs::write(
                dir.path()
                    .join(format!("crash-2026010{i:02}T000000.000Z-1.log")),
                "x",
            )
            .unwrap();
        }
        let p = write_crash_report(dir.path(), "boom", "src/x.rs:1:2", "main", "bt").unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.contains("message: boom") && text.contains("location: src/x.rs:1:2"));
        let n = std::fs::read_dir(dir.path()).unwrap().count();
        assert_eq!(n, MAX_CRASH_REPORTS);
        assert!(p.exists(), "the newest report is kept");
    }

    #[test]
    fn panic_hook_writes_a_report() {
        let dir = tempfile::tempdir().unwrap();
        install_panic_hook(dir.path());
        let r = std::thread::Builder::new()
            .name("crasher".into())
            .spawn(|| panic!("simulated crash for the hook test"))
            .unwrap()
            .join();
        assert!(r.is_err());
        let _ = std::panic::take_hook();
        let reports: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|e| std::fs::read_to_string(e.path()).unwrap())
            .collect();
        assert_eq!(reports.len(), 1);
        assert!(reports[0].contains("simulated crash for the hook test"));
        assert!(reports[0].contains("thread: crasher"));
        assert!(reports[0].contains("backtrace:"));
    }

    #[test]
    fn big_sidecar_logs_rotate() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("whisper-server.log"), vec![b'x'; 200]).unwrap();
        std::fs::write(dir.path().join("dailies.2026-11-25.log"), vec![b'x'; 200]).unwrap();
        trim_sidecar_logs(dir.path(), 100);
        assert!(dir.path().join("whisper-server.log.old").exists());
        assert!(!dir.path().join("whisper-server.log").exists());
        assert!(dir.path().join("dailies.2026-11-25.log").exists());
    }
}
