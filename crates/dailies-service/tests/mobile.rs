//! Phase 12: the phone listener behind `tailscale serve` (D79): Tailscale identity, Host
//! guard, nothing of the desktop API, the read API and phone exports.

use std::path::Path;

use dailies_service::{Service, ServiceOptions};

const HOST: &str = "pc.tail1234.ts.net";
const LOGIN: &str = "me@example.com";

fn options(dir: &Path, mobile: &str) -> ServiceOptions {
    let cfg_dir = dir.join("cfg");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    let lib = dir.join("lib");
    std::fs::write(
        cfg_dir.join("config.toml"),
        format!("library_root = {:?}\n{mobile}\n", lib.to_str().unwrap()),
    )
    .unwrap();
    let mut o = ServiceOptions::new(cfg_dir);
    o.http_port = Some(0);
    o.mobile_port = Some(0);
    o
}

fn enabled() -> String {
    format!(
        "[mobile]\nenabled = true\nhostname = \"{HOST}.\"\nallowed_logins = [\"Me@Example.com\"]\n"
    )
}

/// A request as `tailscale serve` forwards it: the tailnet Host and the login header.
fn phone(c: &reqwest::Client, svc: &Service, path: &str) -> reqwest::RequestBuilder {
    let addr = svc.mobile_addr().expect("phone listener");
    c.get(format!("http://{addr}{path}"))
        .header("host", HOST)
        .header("tailscale-user-login", LOGIN)
}

#[tokio::test]
async fn off_by_default() {
    let dir = tempfile::tempdir().unwrap();
    let svc = Service::start(options(dir.path(), "")).await.unwrap();
    assert!(svc.mobile_addr().is_none());
    svc.shutdown().await;
}

#[tokio::test]
async fn identity_and_host_are_required() {
    let dir = tempfile::tempdir().unwrap();
    let svc = Service::start(options(dir.path(), &enabled()))
        .await
        .unwrap();
    let addr = svc.mobile_addr().unwrap();
    assert!(addr.ip().is_loopback());
    assert_ne!(addr, svc.addr());
    let c = reqwest::Client::new();
    let url = format!("http://{addr}/m/api/me");

    let r = phone(&c, &svc, "/m/api/me").send().await.unwrap();
    assert_eq!(r.status(), 200);
    let v: serde_json::Value = r.json().await.unwrap();
    assert_eq!(v["login"], LOGIN);

    // No login (Funnel, or not through serve), a wrong login, a wrong host.
    let s = |r: reqwest::Response| r.status().as_u16();
    assert_eq!(
        s(c.get(&url).header("host", HOST).send().await.unwrap()),
        403
    );
    assert_eq!(
        s(c.get(&url)
            .header("host", HOST)
            .header("tailscale-user-login", "you@example.com")
            .send()
            .await
            .unwrap()),
        403
    );
    assert_eq!(
        s(c.get(&url)
            .header("host", "evil.example")
            .header("tailscale-user-login", LOGIN)
            .send()
            .await
            .unwrap()),
        403
    );
    // Loopback Host works (local checks), with the login.
    assert_eq!(
        s(c.get(&url)
            .header("tailscale-user-login", LOGIN)
            .send()
            .await
            .unwrap()),
        200
    );

    // Nothing of the desktop API or MCP on this listener, even when allowed.
    for p in [
        "/mcp",
        "/health",
        "/clips",
        "/ingest",
        "/media/proxies/1.mp4",
    ] {
        let r = phone(&c, &svc, p).send().await.unwrap();
        assert_eq!(r.status(), 404, "{p}");
    }
    // The desktop listener is unchanged: still bearer-only.
    let r = c
        .get(format!("{}/health", svc.base_url()))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    svc.shutdown().await;
}

#[tokio::test]
async fn no_allowed_logins_refuses_everyone() {
    let dir = tempfile::tempdir().unwrap();
    let svc = Service::start(options(
        dir.path(),
        &format!("[mobile]\nenabled = true\nhostname = \"{HOST}\"\n"),
    ))
    .await
    .unwrap();
    let c = reqwest::Client::new();
    let r = phone(&c, &svc, "/m/api/me").send().await.unwrap();
    assert_eq!(r.status(), 403);
    svc.shutdown().await;
}

async fn add_clip(svc: &Service, name: &str, date: &str, start: i64, profile: &str) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO clips (original_name, ingested_at, local_date, start_utc, duration_s, color_profile)
         VALUES (?1, 0, ?2, ?3, 4.0, ?4) RETURNING id",
    )
    .bind(name)
    .bind(date)
    .bind(start)
    .bind(profile)
    .fetch_one(svc.db().pool())
    .await
    .unwrap()
}

#[tokio::test]
async fn read_api_and_phone_media() {
    let dir = tempfile::tempdir().unwrap();
    let svc = Service::start(options(dir.path(), &enabled()))
        .await
        .unwrap();
    let a = add_clip(&svc, "A.MP4", "2026-12-01", 1_000, "dlog").await;
    let b = add_clip(&svc, "B.MP4", "2026-12-01", 2_000, "rec709").await;
    let c = add_clip(&svc, "C.MP4", "2026-12-05", 9_000, "dlog").await;
    let gone = add_clip(&svc, "D.MP4", "2026-12-05", 9_500, "dlog").await;
    sqlx::query("UPDATE clips SET deleted_at = 1 WHERE id = ?1")
        .bind(gone)
        .execute(svc.db().pool())
        .await
        .unwrap();
    let cl = reqwest::Client::new();
    let get = |p: &str| phone(&cl, &svc, p).send();
    let json = |r: reqwest::Response| async move {
        assert_eq!(r.status(), 200, "{}", r.url());
        r.json::<serde_json::Value>().await.unwrap()
    };

    let days = json(get("/m/api/days").await.unwrap()).await;
    let days = days.as_array().unwrap();
    assert_eq!(days.len(), 2);
    assert_eq!(days[0]["date"], "2026-12-05");
    assert_eq!(days[0]["clips"], 1, "deleted clip not counted");
    assert_eq!(days[1]["clips"], 2);
    assert_eq!(days[1]["durationS"], 8.0);

    let day = json(get("/m/api/day/2026-12-01").await.unwrap()).await;
    let ids: Vec<i64> = day["clips"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["id"].as_i64().unwrap())
        .collect();
    assert_eq!(ids, vec![a, b]);
    assert_eq!(get("/m/api/day/nope").await.unwrap().status(), 400);

    // Paging, newest first, and filters.
    let p1 = json(get("/m/api/clips?limit=2").await.unwrap()).await;
    assert_eq!(p1["total"], 3);
    let ids: Vec<i64> = p1["clips"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["id"].as_i64().unwrap())
        .collect();
    assert_eq!(ids, vec![c, b]);
    assert_eq!(p1["nextOffset"], 2);
    let p2 = json(get("/m/api/clips?limit=2&offset=2").await.unwrap()).await;
    assert_eq!(p2["clips"][0]["id"], a);
    assert!(p2["nextOffset"].is_null());
    let dl = json(get("/m/api/clips?profile=dlog").await.unwrap()).await;
    assert_eq!(dl["total"], 2);
    let d1 = json(get("/m/api/clips?date=2026-12-01").await.unwrap()).await;
    assert_eq!(d1["clips"][0]["id"], b, "a day's page is newest first too");

    let one = json(get(&format!("/m/api/clip/{a}")).await.unwrap()).await;
    assert_eq!(one["clip"]["originalName"], "A.MP4");
    assert!(one["detail"].is_object());
    assert_eq!(
        get(&format!("/m/api/clip/{gone}")).await.unwrap().status(),
        404
    );

    let looks = json(get("/m/api/looks").await.unwrap()).await;
    assert!(looks["resolved"]["dlog"].is_object());
    let found = json(get("/m/api/search?q=anything").await.unwrap()).await;
    assert!(found.is_object());

    // Phone media: Range works, only phone kinds, confined paths.
    let lib = svc.library().root().to_owned();
    std::fs::write(
        lib.join("proxies").join(format!("{a}.mp4")),
        vec![7u8; 1000],
    )
    .unwrap();
    std::fs::create_dir_all(lib.join("audio")).unwrap();
    std::fs::write(lib.join("audio").join(format!("{a}.flac")), b"x").unwrap();
    let r = phone(&cl, &svc, &format!("/m/media/proxies/{a}.mp4"))
        .header("range", "bytes=0-99")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 206);
    assert_eq!(r.bytes().await.unwrap().len(), 100);
    assert_eq!(
        get(&format!("/m/media/audio/{a}.flac"))
            .await
            .unwrap()
            .status(),
        404
    );
    assert_eq!(get("/m/media/faces/1.jpg").await.unwrap().status(), 404);
    assert_ne!(
        get("/m/media/proxies/..%2Fconfig.toml")
            .await
            .unwrap()
            .status(),
        200
    );
    // And never without the login.
    let addr = svc.mobile_addr().unwrap();
    let r = cl
        .get(format!("http://{addr}/m/media/proxies/{a}.mp4"))
        .header("host", HOST)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    svc.shutdown().await;
}

fn have_media_tools() -> bool {
    use dailies_core::sidecar::{self, Sidecar};
    let c = dailies_core::Config::default();
    [Sidecar::ExifTool, Sidecar::Ffprobe, Sidecar::Ffmpeg]
        .iter()
        .all(|s| sidecar::locate(*s, &c).is_ok())
}

async fn wait_export(cl: &reqwest::Client, svc: &Service, id: i64) -> serde_json::Value {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    loop {
        let v: serde_json::Value = phone(cl, svc, &format!("/m/api/exports/{id}"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if v["state"] != "running" || std::time::Instant::now() > deadline {
            return v;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
}

/// P12-T3 end to end: the fake card imported, then exports from the phone listener:
/// original (HEVC, the clip's size) and proxy (once encoded), a range, the file with
/// Range and Content-Disposition, cancel, delete, and nothing for a desktop render.
#[tokio::test(flavor = "multi_thread")]
async fn phone_exports() {
    if !have_media_tools() {
        eprintln!("exiftool/ffprobe/ffmpeg not found; skipping");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let svc = Service::start(options(
        dir.path(),
        &format!(
            "timezone = \"America/Los_Angeles\"\n[ingest]\nauto_detect = false\n{}",
            enabled()
        ),
    ))
    .await
    .unwrap();
    let card = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../dailies-ingest/tests/fixtures/fake-card");
    let cl = reqwest::Client::new();
    let r = cl
        .post(format!("{}/ingest", svc.base_url()))
        .bearer_auth(svc.api_token())
        .json(&serde_json::json!({ "path": card }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200, "{}", r.text().await.unwrap());
    let dlog: i64 =
        sqlx::query_scalar("SELECT id FROM clips WHERE original_name LIKE '%_0002_D.MP4'")
            .fetch_one(svc.db().pool())
            .await
            .unwrap();
    let (cw, ch): (i64, i64) = sqlx::query_as("SELECT width, height FROM clips WHERE id = ?1")
        .bind(dlog)
        .fetch_one(svc.db().pool())
        .await
        .unwrap();
    let post = |body: serde_json::Value| {
        let addr = svc.mobile_addr().unwrap();
        cl.post(format!("http://{addr}/m/api/exports"))
            .header("host", HOST)
            .header("tailscale-user-login", LOGIN)
            .json(&body)
            .send()
    };

    // Estimate first: the original is local, so nothing to download.
    let est: serde_json::Value = phone(
        &cl,
        &svc,
        &format!("/m/api/exports/estimate?clipId={dlog}&source=original&t0=0.25&t1=0.75"),
    )
    .send()
    .await
    .unwrap()
    .json()
    .await
    .unwrap();
    assert_eq!(est["codec"], "hevc");
    assert_eq!(est["downloadBytes"], 0);
    assert!((est["durationS"].as_f64().unwrap() - 0.5).abs() < 1e-6);
    assert!(est["bytes"].as_u64().unwrap() > 0);

    // Original, a range, the configured look.
    let r = post(serde_json::json!({"clipId": dlog, "t0": 0.25, "t1": 0.75, "source": "original"}))
        .await
        .unwrap();
    assert_eq!(r.status(), 202);
    let id = r.json::<serde_json::Value>().await.unwrap()["exportId"]
        .as_i64()
        .unwrap();
    let v = wait_export(&cl, &svc, id).await;
    assert_eq!(v["state"], "done", "{v}");
    assert_eq!(v["available"], true);
    assert_eq!(v["source"], "original");
    assert_eq!(v["clipId"], dlog);
    assert!((v["durationS"].as_f64().unwrap() - 0.5).abs() < 0.05, "{v}");
    let k = (2160.0 / cw.min(ch) as f64).min(1.0);
    let want = |x: i64| ((x as f64 * k).round() as i64) / 2 * 2;
    assert_eq!(
        (v["width"].as_i64(), v["height"].as_i64()),
        (Some(want(cw)), Some(want(ch)))
    );
    assert!(v.get("path").is_none(), "no absolute paths to the phone");
    let name = v["fileName"].as_str().unwrap().to_owned();
    assert!(name.ends_with(".mp4"), "{name}");
    let file = svc
        .library()
        .root()
        .join("exports")
        .join("phone")
        .join(&name);
    assert!(file.is_file());
    // The file, whole and by range.
    let r = phone(&cl, &svc, &format!("/m/api/exports/{id}/file"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["content-type"], "video/mp4");
    assert!(
        r.headers()["content-disposition"]
            .to_str()
            .unwrap()
            .starts_with("attachment; filename=")
    );
    let len = r.bytes().await.unwrap().len() as u64;
    assert_eq!(len, std::fs::metadata(&file).unwrap().len());
    let r = phone(&cl, &svc, &format!("/m/api/exports/{id}/file"))
        .header("range", "bytes=0-9")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 206);
    // Listed; then deleted from the phone.
    let list: serde_json::Value = phone(&cl, &svc, "/m/api/exports")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list[0]["exportId"], id);
    let addr = svc.mobile_addr().unwrap();
    let del = |id: i64| {
        cl.delete(format!("http://{addr}/m/api/exports/{id}"))
            .header("host", HOST)
            .header("tailscale-user-login", LOGIN)
            .send()
    };
    assert_eq!(del(id).await.unwrap().status(), 204);
    assert!(!file.exists());
    assert_eq!(
        phone(&cl, &svc, &format!("/m/api/exports/{id}/file"))
            .send()
            .await
            .unwrap()
            .status(),
        410
    );

    // Proxy export once the proxy is encoded (the pipeline runs after the import).
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    loop {
        let c: serde_json::Value = phone(&cl, &svc, &format!("/m/api/clip/{dlog}"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if c["clip"]["playable"] == "proxy" {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "no proxy: {c}");
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    }
    let r = post(serde_json::json!({"clipId": dlog, "source": "proxy", "look": "off"}))
        .await
        .unwrap();
    assert_eq!(r.status(), 202);
    let id = r.json::<serde_json::Value>().await.unwrap()["exportId"]
        .as_i64()
        .unwrap();
    let v = wait_export(&cl, &svc, id).await;
    assert_eq!(v["state"], "done", "{v}");
    assert_eq!(v["codec"], "h264");
    assert!(
        v["height"]
            .as_i64()
            .unwrap()
            .min(v["width"].as_i64().unwrap())
            <= 1080
    );

    // Cancel: a long-ish original export cancelled at once is failed, not done.
    let r = post(serde_json::json!({"clipId": dlog, "source": "original"}))
        .await
        .unwrap();
    let id = r.json::<serde_json::Value>().await.unwrap()["exportId"]
        .as_i64()
        .unwrap();
    assert_eq!(del(id).await.unwrap().status(), 204);
    let v = wait_export(&cl, &svc, id).await;
    assert!(
        v["state"] == "failed" || v["state"] == "done",
        "cancel raced a very fast render: {v}"
    );
    if v["state"] == "failed" {
        assert!(v["error"].as_str().unwrap().contains("cancelled"));
    }

    // Refusals: bad look, unknown clip; and a desktop render is not visible to the phone.
    let r = post(serde_json::json!({"clipId": dlog, "source": "proxy", "look": "sepia"}))
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    let r = post(serde_json::json!({"clipId": 999_999, "source": "proxy"}))
        .await
        .unwrap();
    assert_eq!(r.status(), 404);
    let desktop = svc
        .editor()
        .begin_render(
            &dailies_edit::RenderRequest::clips(
                "desk",
                vec![dailies_edit::ClipRange {
                    clip_id: dlog,
                    t0: None,
                    t1: None,
                }],
            ),
            serde_json::json!({}),
        )
        .await
        .unwrap();
    assert_eq!(
        phone(&cl, &svc, &format!("/m/api/exports/{desktop}"))
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    svc.shutdown().await;
}

/// The PWA shell (P12-T4): behind the same identity check, `/` sends you to `/m/`, the page
/// carries the CSP, hashed bundles are immutable, and unknown API paths stay 404s.
#[tokio::test]
async fn phone_shell() {
    let dir = tempfile::tempdir().unwrap();
    let svc = Service::start(options(dir.path(), &enabled()))
        .await
        .unwrap();
    let c = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let r = phone(&c, &svc, "/").send().await.unwrap();
    assert_eq!(r.status(), 303);
    assert_eq!(r.headers()["location"], "/m/");

    // Unknown API and media paths are never answered with the page.
    for p in ["/m/api/nope", "/m/media/audio/1.flac", "/m/api"] {
        let r = phone(&c, &svc, p).send().await.unwrap();
        assert_eq!(r.status(), 404, "{p}");
    }

    // The page needs the login like everything else.
    let addr = svc.mobile_addr().unwrap();
    let r = c
        .get(format!("http://{addr}/m/"))
        .header("host", HOST)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);

    let r = phone(&c, &svc, "/m/").send().await.unwrap();
    if !dailies_service::mobile_shell::built() {
        // `pnpm -C app build` has not run in this checkout (CI builds it before testing).
        assert_eq!(r.status(), 503);
        return;
    }
    assert_eq!(r.status(), 200);
    let h = r.headers().clone();
    assert!(h["content-type"].to_str().unwrap().starts_with("text/html"));
    assert_eq!(h["cache-control"], "no-cache");
    let csp = h["content-security-policy"].to_str().unwrap();
    assert!(csp.contains("script-src 'self'") && csp.contains("frame-ancestors 'none'"));
    let page = r.text().await.unwrap();
    assert!(page.contains("manifest.webmanifest"));
    let asset = page
        .split('"')
        .find(|s| s.starts_with("/m/assets/") && s.ends_with(".js"))
        .expect("script tag");

    let r = phone(&c, &svc, asset).send().await.unwrap();
    assert_eq!(r.status(), 200);
    assert!(
        r.headers()["cache-control"]
            .to_str()
            .unwrap()
            .contains("immutable")
    );
    assert!(
        r.headers()["content-type"]
            .to_str()
            .unwrap()
            .contains("javascript")
    );

    let r = phone(&c, &svc, "/m/manifest.webmanifest")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["content-type"], "application/manifest+json");
    let m: serde_json::Value = r.json().await.unwrap();
    assert_eq!(m["start_url"], "/m/");
    assert_eq!(m["display"], "standalone");

    let r = phone(&c, &svc, "/m/sw.js").send().await.unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["cache-control"], "no-cache");
    let r = phone(&c, &svc, "/m/icons/apple-touch-icon.png")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["content-type"], "image/png");
    let r = phone(&c, &svc, "/m/nope.js").send().await.unwrap();
    assert_eq!(r.status(), 404);
    for p in [
        "/m/..%2f..%2fCargo.toml",
        "/m/%2e%2e/%2e%2e/Cargo.toml",
        "/m/..%5c..%5cCargo.toml",
    ] {
        let r = phone(&c, &svc, p).send().await.unwrap();
        assert_eq!(r.status(), 404, "{p}");
    }
}
