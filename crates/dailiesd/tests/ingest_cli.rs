//! `dailiesd ingest <path>`: the command-line stand-in for plugging in a card (P2-T1).

use std::path::{Path, PathBuf};
use std::process::Command;

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap().flatten() {
        let p = e.path();
        let dst = to.join(e.file_name());
        if p.is_dir() {
            copy_tree(&p, &dst);
        } else {
            std::fs::copy(&p, &dst).unwrap();
        }
    }
}

#[test]
fn ingest_command_imports_and_reports() {
    let c = dailies_core::Config::default();
    use dailies_core::sidecar::{Sidecar, locate};
    if locate(Sidecar::ExifTool, &c).is_err() || locate(Sidecar::Ffprobe, &c).is_err() {
        eprintln!("exiftool/ffprobe not found; skipping");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("cfg");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::write(
        cfg.join("config.toml"),
        format!(
            "library_root = {:?}\ntimezone = \"America/Los_Angeles\"\n[ingest]\nauto_detect = false\n",
            dir.path().join("lib").to_str().unwrap()
        ),
    )
    .unwrap();
    let card = dir.path().join("card");
    copy_tree(
        &PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../dailies-ingest/tests/fixtures/fake-card"),
        &card,
    );
    let run = || {
        let out = Command::new(env!("CARGO_BIN_EXE_dailiesd"))
            .args([
                "--config-dir",
                cfg.to_str().unwrap(),
                "ingest",
                card.to_str().unwrap(),
                "--wait",
            ])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()
    };
    let s = run();
    assert_eq!(s["clipsNew"], 5, "{s}");
    assert_eq!(s["state"], "done");
    let s = run();
    assert_eq!(s["clipsNew"], 0);
    assert_eq!(s["filesSkipped"], 12);
}
