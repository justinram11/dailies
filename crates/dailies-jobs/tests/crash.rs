//! P1-T4 acceptance: kill the process mid-job; on restart the job reruns and produces
//! exactly one output.
//!
//! The parent test re-runs this test binary as a child (`crash_child`, ignored unless
//! `DAILIES_CRASH_CHILD` is set), waits until the child's job has started writing, kills it,
//! then starts a scheduler on the same library in-process.

mod common;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use common::*;
use dailies_jobs::{JobCtx, ResourceClass, Stage};

const CHILD_ENV: &str = "DAILIES_CRASH_CHILD";
const ROOT_ENV: &str = "DAILIES_CRASH_ROOT";

/// Writes `<lib>/proxies/<clip>.mp4` via a temp file. In the child it hangs after writing
/// the temp file, so the kill lands mid-job.
struct ProxyStage {
    hang: bool,
}

#[async_trait]
impl Stage for ProxyStage {
    fn name(&self) -> &'static str {
        "proxy"
    }
    fn version(&self) -> String {
        "v1".into()
    }
    fn resource_class(&self) -> ResourceClass {
        ResourceClass::Cpu
    }
    async fn run(&self, ctx: &JobCtx) -> anyhow::Result<()> {
        let tmp = ctx.temp_path("proxy.mp4");
        std::fs::write(&tmp, format!("attempt {}", ctx.attempt))?;
        std::fs::write(
            ctx.library.root().join(format!("started-{}", ctx.attempt)),
            "",
        )?;
        if self.hang {
            tokio::time::sleep(Duration::from_secs(600)).await;
        }
        std::fs::rename(&tmp, ctx.library.proxy_path(ctx.clip_id))?;
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(ctx.library.root().join("completions.log"))?;
        writeln!(f, "clip {} attempt {}", ctx.clip_id, ctx.attempt)?;
        Ok(())
    }
}

#[tokio::test]
#[ignore = "child half of kill_mid_job_reruns_once; run by the parent"]
async fn crash_child() {
    let Some(root) = std::env::var_os(ROOT_ENV) else {
        return;
    };
    if std::env::var_os(CHILD_ENV).is_none() {
        return;
    }
    let lib = dailies_core::Library::new(PathBuf::from(root));
    let db = dailies_core::Db::open(&lib).await.unwrap();
    let _sched = start(&db, &lib, vec![Arc::new(ProxyStage { hang: true })]).await;
    tokio::time::sleep(Duration::from_secs(600)).await;
}

#[tokio::test]
async fn kill_mid_job_reruns_once() {
    let (_dir, lib, db) = temp_library().await;
    let clip = add_clip(&db, "a.MP4").await;
    db.close().await;

    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "crash_child",
            "--exact",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD_ENV, "1")
        .env(ROOT_ENV, lib.root())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn child test process");
    let started = lib.root().join("started-1");
    let deadline = Instant::now() + Duration::from_secs(60);
    while !started.exists() {
        if let Some(status) = child.try_wait().unwrap() {
            panic!("child exited early: {status}");
        }
        assert!(Instant::now() < deadline, "child never started the job");
        std::thread::sleep(Duration::from_millis(20));
    }
    child.kill().unwrap(); // hard kill, like a crash
    child.wait().unwrap();

    let db = dailies_core::Db::open(&lib).await.unwrap();
    let state: String = sqlx::query_scalar("SELECT state FROM jobs")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(state, "running", "the killed job is left running in the DB");
    assert!(
        !lib.proxy_path(clip).exists(),
        "no output from the killed attempt"
    );

    let sched = start(&db, &lib, vec![Arc::new(ProxyStage { hang: false })]).await;
    sched.wait_idle(Duration::from_secs(20)).await.unwrap();
    sched.shutdown().await;

    let (state, attempts): (String, i64) = sqlx::query_as("SELECT state, attempts FROM jobs")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!((state.as_str(), attempts), ("done", 2));
    let jobs: i64 = sqlx::query_scalar("SELECT count(*) FROM jobs")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(jobs, 1);
    let outputs: i64 = sqlx::query_scalar("SELECT count(*) FROM stage_outputs")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(outputs, 1);
    assert_eq!(
        std::fs::read_to_string(lib.proxy_path(clip)).unwrap(),
        "attempt 2"
    );
    let completions = std::fs::read_to_string(lib.root().join("completions.log")).unwrap();
    assert_eq!(completions.lines().count(), 1, "{completions}");
}
