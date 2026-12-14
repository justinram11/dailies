//! P1-T6 acceptance: killing the LLM server mid-job leads to an automatic restart and a job
//! retry. Uses a fake llama-server (this test binary re-run in server mode: `/health` and a
//! slow `/v1/slow`), plus an optional real llama-server check when
//! `DAILIES_LLAMA_TEST_MODEL` points at a small GGUF.

mod common;

use std::io::{Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use common::*;
use dailies_core::sidecar::{Supervisor, SupervisorConfig};
use dailies_jobs::{JobCtx, ResourceClass, Stage, priority};

const FAKE_ENV: &str = "DAILIES_FAKE_LLAMA";

/// The child half: a tiny HTTP server on `$DAILIES_SIDECAR_PORT`.
#[test]
#[ignore = "fake llama-server, started by the supervisor tests"]
fn fake_llama_server() {
    if std::env::var_os(FAKE_ENV).is_none() {
        return;
    }
    let port: u16 = std::env::var("DAILIES_SIDECAR_PORT")
        .unwrap()
        .parse()
        .unwrap();
    let l = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
    for s in l.incoming().flatten() {
        std::thread::spawn(move || {
            let mut s = s;
            let mut buf = [0u8; 2048];
            let n = s.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            if req.starts_with("GET /v1/slow") {
                std::thread::sleep(Duration::from_millis(1500));
            }
            let _ =
                s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
        });
    }
}

fn fake_config() -> SupervisorConfig {
    SupervisorConfig {
        name: "fake-llama".into(),
        program: std::env::current_exe().unwrap(),
        args: Arc::new(|_port| {
            [
                "fake_llama_server",
                "--exact",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ]
            .iter()
            .map(Into::into)
            .collect()
        }),
        envs: vec![(FAKE_ENV.into(), "1".into())],
        health_path: "/health".into(),
        startup_timeout: Duration::from_secs(30),
        idle_timeout: None,
        monitor_interval: Duration::from_millis(100),
        log_file: None,
    }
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

#[tokio::test]
async fn lazy_start_health_and_idle_stop() {
    let mut cfg = fake_config();
    cfg.idle_timeout = Some(Duration::from_millis(400));
    let sup = Supervisor::new(cfg);
    assert!(!sup.is_running().await, "nothing starts until first use");
    let base = sup.ensure_running().await.unwrap();
    assert!(base.starts_with("http://127.0.0.1:"));
    assert!(sup.is_running().await);
    // Second call reuses the running server.
    assert_eq!(sup.ensure_running().await.unwrap(), base);
    assert_eq!(sup.starts().await, 1);
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert!(!sup.is_running().await, "stopped after the idle timeout");
    sup.ensure_running().await.unwrap();
    assert_eq!(
        (sup.starts().await, sup.restarts().await),
        (2, 0),
        "idle stop is not a crash"
    );
    sup.stop().await;
}

#[tokio::test]
async fn monitor_restarts_a_crashed_server() {
    let sup = Supervisor::new(fake_config());
    sup.ensure_running().await.unwrap();
    let pid = sup.pid().await.unwrap();
    kill(pid);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while sup.restarts().await == 0 {
        assert!(tokio::time::Instant::now() < deadline, "no restart");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    sup.ensure_running().await.unwrap();
    assert_ne!(sup.pid().await.unwrap(), pid);
    sup.stop().await;
}

/// A "caption" stage that calls the LLM server through the supervisor.
struct LlmStage {
    sup: Arc<Supervisor>,
    in_request: Arc<AtomicBool>,
}

#[async_trait]
impl Stage for LlmStage {
    fn name(&self) -> &'static str {
        "caption"
    }
    fn version(&self) -> String {
        "fake-llm-v1".into()
    }
    fn resource_class(&self) -> ResourceClass {
        ResourceClass::GpuHeavy
    }
    async fn run(&self, _ctx: &JobCtx) -> anyhow::Result<()> {
        let base = self.sup.ensure_running().await?;
        self.in_request.store(true, Ordering::SeqCst);
        let r = reqwest::Client::new()
            .get(format!("{base}/v1/slow"))
            .send()
            .await;
        self.in_request.store(false, Ordering::SeqCst);
        let body = r?.error_for_status()?.text().await?;
        anyhow::ensure!(body == "ok", "unexpected body {body:?}");
        Ok(())
    }
}

#[tokio::test]
async fn killing_llm_server_mid_job_restarts_it_and_retries_the_job() {
    let (_d, lib, db) = temp_library().await;
    let sup = Supervisor::new(fake_config());
    let in_request = Arc::new(AtomicBool::new(false));
    let stage = LlmStage {
        sup: sup.clone(),
        in_request: in_request.clone(),
    };
    let sched = start(&db, &lib, vec![Arc::new(stage)]).await;
    let clip = add_clip(&db, "a.MP4").await;
    sched.reconcile_clip(clip, priority::INGEST).await.unwrap();

    // Wait for the first attempt's request to be in flight, then kill the server.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while !in_request.load(Ordering::SeqCst) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "job never reached the server"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    kill(sup.pid().await.unwrap());

    sched.wait_idle(Duration::from_secs(30)).await.unwrap();
    let (state, attempts, err): (String, i64, Option<String>) =
        sqlx::query_as("SELECT state, attempts, last_error FROM jobs")
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(
        (state.as_str(), attempts),
        ("done", 2),
        "last_error = {err:?}"
    );
    assert!(sup.restarts().await >= 1, "server was restarted");
    sched.shutdown().await;
    sup.stop().await;
}

/// Optional: the real llama-server, if a small model is given.
#[tokio::test]
async fn real_llama_server_restarts_after_kill() {
    let Some(model) = std::env::var_os("DAILIES_LLAMA_TEST_MODEL") else {
        eprintln!("skip: DAILIES_LLAMA_TEST_MODEL not set");
        return;
    };
    let cfg = dailies_core::Config::default();
    let Ok(bin) = dailies_core::sidecar::locate(dailies_core::sidecar::Sidecar::LlamaServer, &cfg)
    else {
        eprintln!("skip: llama-server not found");
        return;
    };
    let mut sc = SupervisorConfig::llama_server(bin, model.into(), vec!["--embedding".into()]);
    sc.startup_timeout = Duration::from_secs(120);
    sc.monitor_interval = Duration::from_millis(200);
    let sup = Supervisor::new(sc);
    let base = sup.ensure_running().await.unwrap();
    let r = reqwest::get(format!("{base}/health")).await.unwrap();
    assert!(r.status().is_success());
    kill(sup.pid().await.unwrap());
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while sup.restarts().await == 0 {
        assert!(tokio::time::Instant::now() < deadline, "no restart");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let base = sup.ensure_running().await.unwrap();
    assert!(
        reqwest::get(format!("{base}/health"))
            .await
            .unwrap()
            .status()
            .is_success()
    );
    sup.stop().await;
}
