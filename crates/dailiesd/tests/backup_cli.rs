//! `dailiesd backup …` / `dailiesd restore` end to end (P9): connect a folder backup,
//! ingest the fake card, back up through the service, restore into a second library.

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

fn site(dir: &Path, name: &str) -> PathBuf {
    let cfg = dir.join(name).join("cfg");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::write(
        cfg.join("config.toml"),
        format!(
            "library_root = {:?}\ntimezone = \"America/Los_Angeles\"\n[ingest]\nauto_detect = false\n",
            dir.join(name).join("lib").to_str().unwrap()
        ),
    )
    .unwrap();
    cfg
}

fn run(cfg: &Path, args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_dailiesd"))
        .arg("--config-dir")
        .arg(cfg)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn backup_then_restore_from_the_command_line() {
    let c = dailies_core::Config::default();
    use dailies_core::sidecar::{Sidecar, locate};
    if [Sidecar::ExifTool, Sidecar::Ffprobe, Sidecar::Rclone]
        .iter()
        .any(|s| locate(*s, &c).is_err())
    {
        eprintln!("exiftool/ffprobe/rclone not found; skipping");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("store");
    let a = site(dir.path(), "a");
    let card = dir.path().join("card");
    copy_tree(
        &PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../dailies-ingest/tests/fixtures/fake-card"),
        &card,
    );
    run(&a, &["backup", "connect-folder", store.to_str().unwrap()]);
    run(&a, &["ingest", card.to_str().unwrap(), "--wait"]);
    let out: serde_json::Value = serde_json::from_str(&run(&a, &["backup", "now"])).unwrap();
    let st = &out["status"];
    assert_eq!(st["configured"], true, "{out}");
    assert_eq!(st["counts"]["filesPending"], 0, "{out}");
    assert_eq!(st["counts"]["clipsBackedUp"], 5, "{out}");
    assert!(
        st["lastSnapshot"]
            .as_str()
            .unwrap()
            .starts_with("library/db/library-")
    );
    assert!(store.join("Dailies/library/manifest.json").is_file());

    // A second machine: connect the same backup, restore.
    let b = site(dir.path(), "b");
    run(&b, &["backup", "connect-folder", store.to_str().unwrap()]);
    let rep: serde_json::Value = serde_json::from_str(&run(&b, &["restore"])).unwrap();
    assert_eq!(rep["clips"], 5, "{rep}");
    assert_eq!(rep["notInDrive"].as_array().unwrap().len(), 0, "{rep}");
    assert_eq!(rep["originalsDownloaded"], rep["filesKnown"], "{rep}");
    // Restoring again refuses: the library is no longer empty.
    let out = Command::new(env!("CARGO_BIN_EXE_dailiesd"))
        .arg("--config-dir")
        .arg(&b)
        .arg("restore")
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("already has clips"));
}
