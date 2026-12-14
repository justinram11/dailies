//! P1-T6: locating and version-checking the real tools, and ExifTool `-stay_open`.
//! Tests skip (pass with a note) when a tool isn't installed, so CI without them is green.

use dailies_core::Config;
use dailies_core::sidecar::exiftool::ExifTool;
use dailies_core::sidecar::{Sidecar, locate, probe_version};

#[tokio::test]
async fn locate_and_version_check_installed_tools() {
    let cfg = Config::default();
    for s in Sidecar::ALL {
        match locate(s, &cfg) {
            Ok(path) => {
                let info = probe_version(s, &path)
                    .await
                    .unwrap_or_else(|e| panic!("{e}"));
                eprintln!(
                    "{:<13} {:<10} {}",
                    info.name,
                    info.version,
                    info.path.display()
                );
            }
            Err(e) => eprintln!("skip: {e}"),
        }
    }
}

fn exiftool() -> Option<ExifTool> {
    match locate(Sidecar::ExifTool, &Config::default()) {
        Ok(p) => Some(ExifTool::new(p)),
        Err(_) => {
            eprintln!("skip: exiftool not installed");
            None
        }
    }
}

#[tokio::test]
async fn exiftool_stays_open_and_respawns() {
    let Some(et) = exiftool() else { return };
    let v1 = et.execute(&["-ver"]).await.unwrap();
    let v2 = et.execute(&["-ver"]).await.unwrap();
    assert_eq!(v1.trim(), v2.trim());
    assert!(
        v1.trim().starts_with(|c: char| c.is_ascii_digit()),
        "{v1:?}"
    );
    assert_eq!(et.spawn_count(), 1, "one process for many calls");

    // Kill it behind its back: the next call respawns and succeeds.
    let pid = et.pid().await.unwrap();
    kill(pid);
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let v3 = et.execute(&["-ver"]).await.unwrap();
    assert_eq!(v3.trim(), v1.trim());
    assert_eq!(et.spawn_count(), 2);
    et.close().await;
}

#[tokio::test]
async fn exiftool_reads_a_fixture_clip() {
    let Some(root) = std::env::var_os("DAILIES_FIXTURES") else {
        eprintln!("skip: DAILIES_FIXTURES not set");
        return;
    };
    let Some(et) = exiftool() else { return };
    let clip =
        walk_find(std::path::Path::new(&root), "MP4").expect("an MP4 under DAILIES_FIXTURES");
    let out = et
        .execute(&["-j", "-FileType", clip.to_str().unwrap()])
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v[0]["FileType"], "MP4");
    eprintln!("{} -> {}", clip.display(), v[0]);
    et.close().await;
}

fn walk_find(dir: &std::path::Path, ext: &str) -> Option<std::path::PathBuf> {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .collect();
    entries.sort();
    for p in &entries {
        if p.is_file() && p.extension().is_some_and(|e| e.eq_ignore_ascii_case(ext)) {
            return Some(p.clone());
        }
    }
    entries
        .iter()
        .filter(|p| p.is_dir())
        .find_map(|d| walk_find(d, ext))
}

fn kill(pid: u32) {
    #[cfg(windows)]
    let _ = std::process::Command::new("taskkill")
        .args(["/F", "/PID", &pid.to_string()])
        .output();
    #[cfg(not(windows))]
    let _ = std::process::Command::new("kill")
        .args(["-9", &pid.to_string()])
        .output();
}
