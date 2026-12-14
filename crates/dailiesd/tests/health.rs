//! `dailiesd` exposes `/health` (Phase 1 exit criterion).

use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};

#[tokio::test]
async fn dailiesd_serves_health() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("cfg");
    std::fs::create_dir_all(&cfg).unwrap();
    let lib = dir.path().join("lib");
    std::fs::write(
        cfg.join("config.toml"),
        format!("library_root = {:?}\n", lib.to_str().unwrap()),
    )
    .unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_dailiesd"))
        .args(["--config-dir", cfg.to_str().unwrap(), "--port", "0"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let base = line
        .trim()
        .strip_prefix("listening on ")
        .expect(&line)
        .to_owned();
    assert!(base.starts_with("http://127.0.0.1:"), "{base}");

    let token = std::fs::read_to_string(cfg.join("api-token")).unwrap();
    let r = reqwest::Client::new()
        .get(format!("{base}/health"))
        .bearer_auth(token.trim())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let body: serde_json::Value = r.json().await.unwrap();
    assert_eq!(body["status"], "ok");
    let info: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(cfg.join("service.json")).unwrap()).unwrap();
    assert_eq!(format!("http://127.0.0.1:{}", info["port"]), base);
    child.kill().unwrap();
    child.wait().unwrap();
}
