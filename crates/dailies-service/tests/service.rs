//! P1-T5: service start, single owner, loopback-only listener, API auth, media serving
//! (Range, exact-origin CORS, query token, path confinement, DNS-rebinding guard), and the
//! demo job end to end with a retry.

use std::sync::Arc;
use std::time::Duration;

use dailies_service::demo::{DemoStage, add_demo_clip};
use dailies_service::{Service, ServiceOptions, StartError};

const ORIGIN: &str = "http://tauri.localhost";

fn options(dir: &std::path::Path) -> ServiceOptions {
    let cfg_dir = dir.join("cfg");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    let lib = dir.join("lib");
    std::fs::write(
        cfg_dir.join("config.toml"),
        format!("library_root = {:?}\n", lib.to_str().unwrap()),
    )
    .unwrap();
    let mut o = ServiceOptions::new(cfg_dir);
    o.http_port = Some(0);
    o.allowed_origins = vec![ORIGIN.into()];
    o
}

#[tokio::test]
async fn listener_is_loopback_only() {
    let dir = tempfile::tempdir().unwrap();
    let svc = Service::start(options(dir.path())).await.unwrap();
    assert!(svc.addr().ip().is_loopback(), "bound to {}", svc.addr());
    assert_eq!(svc.addr().ip().to_string(), "127.0.0.1");
    // And the helper itself never binds anything else.
    let l = dailies_service::http::bind_loopback(0).await.unwrap();
    assert!(l.local_addr().unwrap().ip().is_loopback());
    svc.shutdown().await;
}

#[tokio::test]
async fn second_instance_refuses_to_start() {
    let dir = tempfile::tempdir().unwrap();
    let first = Service::start(options(dir.path())).await.unwrap();
    match Service::start(options(dir.path())).await {
        Err(StartError::AlreadyRunning(_)) => {}
        Err(e) => panic!("wrong error: {e}"),
        Ok(_) => panic!("second instance started"),
    }
    first.shutdown().await;
    drop(first);
    // Lock released on shutdown/drop: a new instance can start.
    let again = Service::start(options(dir.path())).await.unwrap();
    again.shutdown().await;
}

#[tokio::test]
async fn api_requires_bearer_token() {
    let dir = tempfile::tempdir().unwrap();
    let svc = Service::start(options(dir.path())).await.unwrap();
    let c = reqwest::Client::new();
    let url = format!("{}/health", svc.base_url());
    assert_eq!(c.get(&url).send().await.unwrap().status(), 401);
    assert_eq!(
        c.get(&url)
            .bearer_auth("nope")
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    let r = c
        .get(&url)
        .bearer_auth(svc.api_token())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let body: serde_json::Value = r.json().await.unwrap();
    assert_eq!(body["status"], "ok");
    let r = c
        .get(format!("{}/jobs", svc.base_url()))
        .bearer_auth(svc.api_token())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    // The token persists per install.
    let token = svc.api_token().to_owned();
    svc.shutdown().await;
    drop(svc);
    let svc = Service::start(options(dir.path())).await.unwrap();
    assert_eq!(svc.api_token(), token);
    svc.shutdown().await;
}

#[tokio::test]
async fn media_serving_rules() {
    let dir = tempfile::tempdir().unwrap();
    let svc = Service::start(options(dir.path())).await.unwrap();
    let data: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(svc.library().proxy_path(7), &data).unwrap();
    std::fs::write(svc.library().db_path().with_extension("secret"), b"x").unwrap();
    let c = reqwest::Client::new();
    let base = svc.base_url();
    let tok = svc.media_token();

    // Range + exact-origin CORS.
    let r = c
        .get(format!("{base}/media/proxies/7.mp4?token={tok}"))
        .header("Origin", ORIGIN)
        .header("Range", "bytes=100-199")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 206);
    assert_eq!(r.headers()["access-control-allow-origin"], ORIGIN);
    assert_eq!(r.headers()["vary"], "Origin");
    assert_eq!(r.headers()["content-range"], "bytes 100-199/10000");
    assert_eq!(r.bytes().await.unwrap().as_ref(), &data[100..200]);

    // Full GET without Origin (e.g. a test client) also works, no ACAO.
    let r = c
        .get(format!("{base}/media/proxies/7.mp4?token={tok}"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert!(r.headers().get("access-control-allow-origin").is_none());

    // Token required.
    let r = c
        .get(format!("{base}/media/proxies/7.mp4"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    let r = c
        .get(format!("{base}/media/proxies/7.mp4?token=wrong"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    // The API token is not a media token, and vice versa.
    let r = c
        .get(format!(
            "{base}/media/proxies/7.mp4?token={}",
            svc.api_token()
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    let r = c
        .get(format!("{base}/health"))
        .bearer_auth(tok)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);

    // Foreign origin refused.
    let r = c
        .get(format!("{base}/media/proxies/7.mp4?token={tok}"))
        .header("Origin", "http://evil.example")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);

    // DNS rebinding: a Host that isn't the loopback listener is refused.
    let r = c
        .get(format!("{base}/media/proxies/7.mp4?token={tok}"))
        .header("Host", format!("evil.example:{}", svc.addr().port()))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);

    // Only media kinds, only plain file names.
    for path in [
        "/media/originals/x.MP4",
        "/media/proxies/..%2Flibrary.sqlite",
        "/media/proxies/%2E%2E",
        "/media/..%2F../library.sqlite",
    ] {
        let r = c
            .get(format!("{base}{path}?token={tok}"))
            .send()
            .await
            .unwrap();
        assert!(
            matches!(r.status().as_u16(), 400 | 404),
            "{path} -> {}",
            r.status()
        );
    }
    let r = c
        .get(format!("{base}/media/proxies/missing.mp4?token={tok}"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);
    svc.shutdown().await;
}

#[tokio::test]
async fn demo_job_runs_end_to_end_with_retry() {
    let dir = tempfile::tempdir().unwrap();
    let mut o = options(dir.path());
    o.extra_stages = vec![Arc::new(DemoStage {
        duration: Duration::from_millis(200),
        fail_first_attempt: true,
    })];
    o.scheduler = Some(dailies_jobs::SchedulerConfig {
        backoff: dailies_jobs::queue::Backoff {
            base_ms: 20,
            max_ms: 100,
        },
        poll: Duration::from_millis(50),
        ..Default::default()
    });
    let svc = Service::start(o).await.unwrap();
    let mut ev = svc.subscribe();
    let clip = add_demo_clip(svc.scheduler()).await.unwrap();
    svc.scheduler()
        .wait_idle(Duration::from_secs(20))
        .await
        .unwrap();
    let (state, attempts): (String, i64) =
        sqlx::query_as("SELECT state, attempts FROM jobs WHERE clip_id = ?1 AND kind = 'demo'")
            .bind(clip)
            .fetch_one(svc.db().pool())
            .await
            .unwrap();
    assert_eq!((state.as_str(), attempts), ("done", 2));
    let mut seen = vec![];
    while let Ok(e) = ev.try_recv() {
        seen.push(e.state);
    }
    assert!(seen.iter().any(|s| s == "progress"), "{seen:?}");
    assert!(seen.iter().any(|s| s == "queued"), "retry event: {seen:?}");
    assert_eq!(seen.last().map(String::as_str), Some("done"));
    svc.shutdown().await;
}

/// P7-T2: the local API answers searches (what `dailiesd search` and the MCP tools use while
/// the app owns the library), behind the bearer token.
#[tokio::test]
async fn search_over_the_local_api() {
    let dir = tempfile::tempdir().unwrap();
    let svc = Service::start(options(dir.path())).await.unwrap();
    let p = svc.db().pool();
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO clips (original_name, local_date, start_utc, duration_s, ingested_at)
         VALUES ('DJI_0017.MP4', '2026-11-24', 0, 13, 0) RETURNING id",
    )
    .fetch_one(p)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO transcript_lines (clip_id, t0, t1, text, pipeline_version)
         VALUES (?1, 8.9, 10.1, 'And the other microphone.', 'v')",
    )
    .bind(id)
    .execute(p)
    .await
    .unwrap();
    let c = reqwest::Client::new();
    let url = format!("{}/search", svc.base_url());
    assert_eq!(
        c.get(&url)
            .query(&[("q", "microphone")])
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    let r: serde_json::Value = c
        .get(&url)
        .query(&[("q", "other microphone"), ("limit", "5")])
        .bearer_auth(svc.api_token())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(r["mode"], "text");
    assert_eq!(r["moments"][0]["clipId"], id);
    assert_eq!(r["moments"][0]["timecode"], "00:00:08.900");
    let r: serde_json::Value = c
        .post(&url)
        .bearer_auth(svc.api_token())
        .json(&serde_json::json!({ "query": "microphone", "filters": { "slowmo": true } }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(r["total"], 0);
    svc.shutdown().await;
}
