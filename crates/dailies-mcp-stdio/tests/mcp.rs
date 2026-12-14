//! Phase 8 (P8-T1/T2) end to end: the MCP server driven as a client would, over both
//! transports, against a temp library ingested from the fake card (plus a few synthetic
//! transcript lines, since the fake card's tones have no speech):
//!
//! - streamable HTTP with raw JSON-RPC: bearer token, `Host` and `Origin` guards, the
//!   legacy `initialize` handshake, every read tool, resources;
//! - stdio through `dailies-mcp-stdio` with rmcp's own client (latest protocol);
//! - the shim starting the service itself when it isn't running (`launch.json` points at
//!   this test binary, whose `serve_helper` "test" hosts the service when asked to).
//!
//! `real_fixture_card_over_mcp` (`DAILIES_FIXTURES`) ingests the real card, lets every
//! stage run (Whisper too when installed) and asks the MCP server about it: the M3 search
//! test harness.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use dailies_core::Config;
use dailies_core::sidecar::{self, Sidecar};
use dailies_service::{Service, ServiceOptions};
use rmcp::ServiceExt;
use rmcp::model::{CallToolRequestParams, ReadResourceRequestParams};
use rmcp::transport::TokioChildProcess;
use serde_json::{Value, json};

const SHIM: &str = env!("CARGO_BIN_EXE_dailies-mcp-stdio");
const SERVE_ENV: &str = "DAILIES_MCP_TEST_SERVE";

fn tools_present() -> bool {
    let c = Config::default();
    sidecar::locate(Sidecar::ExifTool, &c).is_ok()
        && sidecar::locate(Sidecar::Ffprobe, &c).is_ok()
        && sidecar::locate(Sidecar::Ffmpeg, &c).is_ok()
}

fn fake_card() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../dailies-ingest/tests/fixtures/fake-card")
}

fn config_dir(root: &Path) -> PathBuf {
    config_dir_with(root, "")
}

fn config_dir_with(root: &Path, extra: &str) -> PathBuf {
    let cfg = root.join("cfg");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::write(
        cfg.join("config.toml"),
        format!(
            "library_root = {:?}
timezone = \"Asia/Taipei\"
[ingest]
auto_detect = false
{extra}",
            root.join("lib").to_str().unwrap()
        ),
    )
    .unwrap();
    cfg
}

/// The real models folder (read only), if the Phase 4 models are there, so the real card
/// gets transcribed like in the app.
fn real_models_dir() -> Option<PathBuf> {
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))?;
    let d = PathBuf::from(home).join("DailiesLibrary").join("models");
    let a = dailies_core::config::AudioConfig::default();
    [
        &a.whisper_model,
        &a.vad_model,
        &a.segmentation_model,
        &a.embedding_model,
    ]
    .iter()
    .all(|m| d.join(m).is_file())
    .then_some(d)
}

fn options(cfg: &Path) -> ServiceOptions {
    let mut o = ServiceOptions::new(cfg.to_owned());
    o.http_port = Some(0);
    o
}

/// Not a test: hosts the service for the auto-start check when the shim runs this binary
/// (see `launch.json` in `end_to_end`). Stops when `<cfg>/stop-helper` appears.
#[test]
fn serve_helper() {
    let Some(cfg) = std::env::var_os(SERVE_ENV) else {
        return;
    };
    let cfg = PathBuf::from(cfg);
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let svc = Service::start(options(&cfg)).await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(180);
        while !cfg.join("stop-helper").exists() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        svc.shutdown().await;
    });
}

struct Http {
    client: reqwest::Client,
    url: String,
    token: String,
    next_id: std::sync::atomic::AtomicI64,
}

impl Http {
    fn new(svc: &Service) -> Self {
        Self {
            client: reqwest::Client::builder().no_proxy().build().unwrap(),
            url: svc.mcp_url(),
            token: svc.api_token().to_owned(),
            next_id: 1.into(),
        }
    }

    fn post(&self, body: &Value) -> reqwest::RequestBuilder {
        self.client
            .post(&self.url)
            .bearer_auth(&self.token)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .header("MCP-Protocol-Version", "2025-06-18")
            .body(body.to_string())
    }

    async fn rpc(&self, method: &str, params: Value) -> Value {
        let id = self
            .next_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let r = self
            .post(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200, "{method}");
        let v: Value = r.json().await.unwrap();
        assert_eq!(v["id"], id);
        assert!(v.get("error").is_none(), "{method}: {v}");
        v["result"].clone()
    }

    /// `(is_error, first text block parsed as JSON or as a string)`.
    async fn call(&self, tool: &str, args: Value) -> (bool, Value) {
        let r = self
            .rpc("tools/call", json!({"name": tool, "arguments": args}))
            .await;
        let text = r["content"][0]["text"].as_str().unwrap_or_default();
        let v = serde_json::from_str(text).unwrap_or_else(|_| json!(text));
        (r["isError"].as_bool().unwrap_or(false), v)
    }
}

async fn ingest(svc: &Service, card: &Path) -> Vec<i64> {
    let summary = svc.ingest().ingest_path(card, false).await.unwrap();
    assert_eq!(summary.state, "done", "{summary:?}");
    svc.scheduler()
        .wait_idle(Duration::from_secs(1800))
        .await
        .unwrap();
    summary.new_clip_ids.clone()
}

/// Two speaker-attributed lines on one clip, as Phase 4 would store them.
async fn add_speech(svc: &Service, clip: i64) {
    let p = svc.db().pool();
    sqlx::query(
        "INSERT INTO transcripts (clip_id, language, speech_s, lines, words, dropped, model, pipeline_version)
         VALUES (?1, 'en', 4.0, 2, 4, 0, 'test', 'v')",
    )
    .bind(clip)
    .execute(p)
    .await
    .unwrap();
    let track: i64 = sqlx::query_scalar(
        "INSERT INTO speaker_tracks (clip_id, local_label, channel, speech_s, pipeline_version)
         VALUES (?1, 'Speaker 1', 0, 4.0, 'v') RETURNING id",
    )
    .bind(clip)
    .fetch_one(p)
    .await
    .unwrap();
    for (t0, t1, text) in [
        (
            1.25,
            3.0,
            "Alright, we've now got potentially another microphone.",
        ),
        (8.0, 9.25, "And the other microphone."),
    ] {
        sqlx::query(
            "INSERT INTO transcript_lines (clip_id, t0, t1, text, speaker_track_id, channel, low_conf, lang, pipeline_version)
             VALUES (?1, ?2, ?3, ?4, ?5, 0, 0, 'en', 'v')",
        )
        .bind(clip)
        .bind(t0)
        .bind(t1)
        .bind(text)
        .bind(track)
        .execute(p)
        .await
        .unwrap();
    }
    for (t0, w) in [
        (8.0, "And"),
        (8.25, "the"),
        (8.5, "other"),
        (8.75, "microphone."),
    ] {
        sqlx::query(
            "INSERT INTO transcript_words (clip_id, t0, t1, word, speaker_track_id, channel, pipeline_version)
             VALUES (?1, ?2, ?2 + 0.2, ?3, ?4, 0, 'v')",
        )
        .bind(clip)
        .bind(t0)
        .bind(w)
        .bind(track)
        .execute(p)
        .await
        .unwrap();
    }
}

const TOOLS: [&str; 40] = [
    "list_sequences",
    "get_sequence",
    "create_sequence",
    "add_to_sequence",
    "reorder",
    "remove_from_sequence",
    "set_sequence_item",
    "export_sequence",
    "render_sequence",
    "get_output",
    "send_to_resolve",
    "get_edit_signals",
    "suggest_cut_points",
    "find_sound_moments",
    "find_near_duplicates",
    "list_tags",
    "list_collections",
    "get_collection",
    "list_changes",
    "tag_clip",
    "untag_clip",
    "set_rating",
    "create_collection",
    "add_to_collection",
    "remove_from_collection",
    "set_person_name",
    "merge_people",
    "set_color_profile",
    "undo",
    "search",
    "list_days",
    "get_day",
    "get_event",
    "list_clips",
    "get_clip",
    "get_transcript",
    "list_people",
    "get_person",
    "get_frames",
    "library_stats",
];

#[tokio::test]
async fn end_to_end() {
    if !tools_present() {
        eprintln!("exiftool/ffprobe/ffmpeg not found; skipping");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let cfg = config_dir(dir.path());
    let svc = Service::start(options(&cfg)).await.unwrap();
    let clips = ingest(&svc, &fake_card()).await;
    assert!(!clips.is_empty());
    let speaking: i64 =
        sqlx::query_scalar("SELECT id FROM clips WHERE original_name LIKE '%_0002_D.MP4'")
            .fetch_one(svc.db().pool())
            .await
            .unwrap();
    add_speech(&svc, speaking).await;

    http_checks(&svc, speaking, clips.len()).await;
    // M6 exit criterion over HTTP, then over stdio; then the write tools (which re-match
    // people, so they come last).
    let sat = plant_saturday(&svc, speaking).await;
    saturday_flow(&Client::Http(&Http::new(&svc)), &sat).await;
    stdio_checks(&cfg, speaking, &sat).await;
    write_checks(&svc, &sat).await;

    // ---- auto-start: no service running; the shim starts it from launch.json ----
    svc.shutdown().await;
    assert!(!cfg.join(dailies_service::SERVICE_INFO_FILE).exists());
    let me = std::env::current_exe().unwrap();
    std::fs::write(
        cfg.join(dailies_service::LAUNCH_INFO_FILE),
        json!({"exe": me, "args": ["serve_helper", "--exact", "--nocapture", "--test-threads=1"]})
            .to_string(),
    )
    .unwrap();
    let mut cmd = tokio::process::Command::new(SHIM);
    // No --config-dir: the shim finds it like the app does ($DAILIES_CONFIG_DIR).
    cmd.env("DAILIES_CONFIG_DIR", &cfg).env(SERVE_ENV, &cfg);
    let t0 = Instant::now();
    let client = ().serve(TokioChildProcess::new(cmd).unwrap()).await.unwrap();
    let r = client
        .call_tool(CallToolRequestParams::new("library_stats"))
        .await
        .unwrap();
    let stats: Value = serde_json::from_str(&r.content[0].as_text().unwrap().text).unwrap();
    assert_eq!(stats["clips"], json!(clips.len()));
    eprintln!(
        "auto-start: service up and answering after {:?}",
        t0.elapsed()
    );
    client.cancel().await.unwrap();
    // The service outlives the shim, like the tray app would.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(cfg.join(dailies_service::SERVICE_INFO_FILE).exists());
    std::fs::write(cfg.join("stop-helper"), b"").unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while cfg.join(dailies_service::SERVICE_INFO_FILE).exists() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert!(
        !cfg.join(dailies_service::SERVICE_INFO_FILE).exists(),
        "helper service did not stop"
    );

    // ---- --no-start with nothing running: a clear error for each request ----
    let out = tokio::process::Command::new(SHIM)
        .args(["--no-start", "--config-dir"])
        .arg(&cfg)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let out = {
        let mut child = out;
        use tokio::io::AsyncWriteExt;
        let mut stdin = child.stdin.take().unwrap();
        stdin
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"tools/list\"}\n")
            .await
            .unwrap();
        drop(stdin);
        child.wait_with_output().await.unwrap()
    };
    let line: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(line["id"], 7);
    assert!(
        line["error"]["message"]
            .as_str()
            .unwrap()
            .contains("not running"),
        "{line}"
    );
}

async fn http_checks(svc: &Service, speaking: i64, n_clips: usize) {
    let h = Http::new(svc);
    let init = json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
        "protocolVersion": "2025-06-18", "capabilities": {},
        "clientInfo": {"name": "test", "version": "1"}}});

    // Auth and DNS-rebinding guards (P8-T1).
    let r = h
        .client
        .post(&h.url)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .body(init.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401, "no token");
    let r = h
        .client
        .post(&h.url)
        .bearer_auth("wrong-token-wrong-token-wrong-token")
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .body(init.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401, "bad token");
    let r = h
        .post(&init)
        .header("Host", "evil.example:80")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403, "foreign Host");
    let r = h
        .post(&init)
        .header("Origin", "https://evil.example")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403, "foreign Origin");
    // Even the app's own webview origin may not use MCP: browsers have no business there.
    let r = h
        .post(&init)
        .header("Origin", "http://tauri.localhost")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403, "webview Origin on /mcp");

    // Handshake.
    let r = h.post(&init).send().await.unwrap();
    assert_eq!(r.status(), 200);
    assert!(
        r.headers()["content-type"]
            .to_str()
            .unwrap()
            .starts_with("application/json")
    );
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["result"]["serverInfo"]["name"], "dailies");
    assert!(v["result"]["capabilities"]["tools"].is_object());
    assert!(v["result"]["capabilities"]["resources"].is_object());
    assert!(
        v["result"]["instructions"]
            .as_str()
            .unwrap()
            .contains("search")
    );
    let r = h
        .post(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 202);

    // Tools: all there; read tools read-only (write tools: `write_checks`).
    let tools = h.rpc("tools/list", json!({})).await;
    let tools = tools["tools"].as_array().unwrap();
    let mut names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    names.sort_unstable();
    let mut want = TOOLS.to_vec();
    want.sort_unstable();
    assert_eq!(names, want);
    for t in tools {
        let name = t["name"].as_str().unwrap();
        let read_only = !WRITE_TOOLS.contains(&name) && name != "undo";
        assert_eq!(t["annotations"]["readOnlyHint"], read_only, "{name}");
        assert!(t["description"].as_str().unwrap().len() > 40);
    }

    // search: spoken words → the moment, with timecode, speaker and highlight.
    let (err, r) = h
        .call("search", json!({"query": "the other microphone"}))
        .await;
    assert!(!err, "{r}");
    eprintln!("search response: {r}");
    let m = &r["moments"][0];
    assert_eq!(m["clip_id"], speaking);
    assert_eq!(m["t0"], 8.0);
    assert_eq!(m["timecode"], "00:00:08.000");
    assert_eq!(m["speakers"], json!(["Speaker 1"]));
    assert!(m["text"].as_str().unwrap().contains("**microphone**"));
    let at = m["at"].as_str().unwrap();
    assert!(
        at.len() == 25 && at.as_bytes()[10] == b'T',
        "local ISO time with offset: {at}"
    );
    assert_eq!(r["read_as"]["mode"], "text");
    // Paging.
    let (_, r) = h
        .call("search", json!({"query": "microphone", "limit": 1}))
        .await;
    assert_eq!(r["total"], 2);
    assert_eq!(r["next_offset"], 1);
    let (_, r2) = h
        .call(
            "search",
            json!({"query": "microphone", "limit": 1, "offset": 1}),
        )
        .await;
    assert_eq!(r2["next_offset"], Value::Null);
    assert_ne!(r["moments"][0]["t0"], r2["moments"][0]["t0"]);
    // Filters (structured) and filter-only listing.
    let (_, r) = h
        .call("search", json!({"query": "", "filters": {"speech": true}}))
        .await;
    assert_eq!(r["read_as"]["mode"], "filters");
    assert_eq!(r["total"], 1);
    let (_, r) = h
        .call(
            "search",
            json!({"query": "microphone", "filters": {"date_to": "2000-01-01"}}),
        )
        .await;
    assert_eq!(r["total"], 0);
    let (err, r) = h
        .call(
            "search",
            json!({"query": "x", "filters": {"date_from": "soon"}}),
        )
        .await;
    assert!(err, "bad date is a tool error: {r}");
    let (err, _) = h
        .call("search", json!({"query": "x", "sort": "random"}))
        .await;
    assert!(err);

    // Days and clips.
    let (_, days) = h.call("list_days", json!({})).await;
    eprintln!("list_days response: {days}");
    let total_clips: i64 = days["days"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["clips"].as_i64().unwrap())
        .sum();
    assert_eq!(total_clips as usize, n_clips);
    let speaking_day = days["days"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["lines"] == 2)
        .expect("the day with speech")["date"]
        .as_str()
        .unwrap()
        .to_owned();
    let (err, day) = h.call("get_day", json!({"date": speaking_day})).await;
    assert!(!err);
    let c = day["clips"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["clip_id"] == speaking)
        .unwrap();
    assert_eq!(c["speech"], true);
    assert_eq!(
        c["first_line"],
        "Alright, we've now got potentially another microphone."
    );
    // No vision model in this library: no summary yet, and the note says why.
    assert!(day["note"].as_str().unwrap().contains("vision model"));
    assert_eq!(day["highlights"], json!([]));
    let (err, r) = h.call("get_day", json!({"date": "1999-01-01"})).await;
    assert!(err && r.as_str().unwrap().contains("no clips"), "{r}");
    let (_, list) = h.call("list_clips", json!({"limit": 2})).await;
    assert_eq!(list["total"], json!(n_clips));
    assert_eq!(list["clips"].as_array().unwrap().len(), 2.min(n_clips));

    // One clip: metadata, transcript summary, speakers, storage, absolute paths.
    let (err, clip) = h.call("get_clip", json!({"clip_id": speaking})).await;
    assert!(!err, "{clip}");
    eprintln!("get_clip response: {clip}");
    assert_eq!(clip["transcript"]["lines"], 2);
    assert_eq!(clip["speakers"][0]["speaker"], "Speaker 1");
    assert_eq!(clip["storage"]["original"], "present");
    assert_eq!(clip["storage"]["backup"], "off");
    let original = clip["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["role"] == "original")
        .unwrap();
    assert!(Path::new(original["path"].as_str().unwrap()).is_file());
    assert!(
        clip["processing"]["done"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s == "proxy")
    );
    let (err, r) = h.call("get_clip", json!({"clip_id": 987654})).await;
    assert!(err && r.as_str().unwrap().contains("no clip"));

    // Transcript with a time window and word times.
    let (_, tr) = h
        .call(
            "get_transcript",
            json!({"clip_id": speaking, "t0": 3.2, "words": true}),
        )
        .await;
    assert_eq!(tr["total"], 1);
    assert_eq!(tr["lines"][0]["text"], "And the other microphone.");
    assert_eq!(tr["lines"][0]["speaker"], "Speaker 1");
    assert_eq!(tr["words"].as_array().unwrap().len(), 4);
    let other = *clip_ids_without(svc, speaking).await.first().unwrap();
    let (_, tr) = h.call("get_transcript", json!({"clip_id": other})).await;
    assert!(
        tr["note"].as_str().unwrap().contains("not transcribed"),
        "{tr}"
    );

    // Nobody named yet (and no events): people and events say so instead of failing
    // obscurely.
    let (err, p) = h.call("list_people", json!({})).await;
    assert!(!err);
    assert_eq!(p["people"], json!([]));
    assert!(p["note"].as_str().unwrap().contains("People page"));
    let (err, r) = h.call("get_person", json!({"id": 1})).await;
    assert!(err && r.as_str().unwrap().starts_with("not available yet"));
    let (err, r) = h.call("get_event", json!({"id": 1})).await;
    assert!(err && r.as_str().unwrap().starts_with("not available yet"));

    // Library stats.
    let (_, s) = h.call("library_stats", json!({})).await;
    eprintln!("library_stats response: {s}");
    assert_eq!(s["clips"], json!(n_clips));
    assert_eq!(s["transcript_lines"], 2);
    assert!(s["storage"]["original"]["bytes"].as_i64().unwrap() > 0);

    // Frames: JPEG image content from the proxy.
    let r = h
        .rpc(
            "tools/call",
            json!({"name": "get_frames", "arguments": {"clip_id": speaking, "times": [0.5, 99.0], "width": 320}}),
        )
        .await;
    assert_ne!(r["isError"], true, "{r}");
    let content = r["content"].as_array().unwrap();
    assert_eq!(content.len(), 3, "a caption and two images");
    for img in &content[1..] {
        assert_eq!(img["type"], "image");
        assert_eq!(img["mimeType"], "image/jpeg");
        use base64::Engine;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(img["data"].as_str().unwrap())
            .unwrap();
        assert_eq!(&bytes[..2], &[0xFF, 0xD8], "JPEG magic");
    }

    // Resources.
    let t = h.rpc("resources/templates/list", json!({})).await;
    assert_eq!(t["resourceTemplates"].as_array().unwrap().len(), 2);
    let l = h.rpc("resources/list", json!({})).await;
    assert!(!l["resources"].as_array().unwrap().is_empty());
    let r = h
        .rpc(
            "resources/read",
            json!({"uri": format!("dailies://day/{speaking_day}")}),
        )
        .await;
    let md = r["contents"][0]["text"].as_str().unwrap();
    assert!(md.contains("another microphone"), "{md}");
    let r = h
        .rpc(
            "resources/read",
            json!({"uri": format!("dailies://clip/{speaking}")}),
        )
        .await;
    let md = r["contents"][0]["text"].as_str().unwrap();
    assert!(
        md.contains("`00:00:08.000` **Speaker 1:** And the other microphone."),
        "{md}"
    );
}

async fn clip_ids_without(svc: &Service, id: i64) -> Vec<i64> {
    sqlx::query_scalar("SELECT id FROM clips WHERE id != ?1 ORDER BY id")
        .bind(id)
        .fetch_all(svc.db().pool())
        .await
        .unwrap()
}

/// rmcp's own client over stdio through the shim, with the service already running.
async fn stdio_checks(cfg: &Path, speaking: i64, sat: &Saturday) {
    let mut cmd = tokio::process::Command::new(SHIM);
    cmd.arg("--config-dir").arg(cfg).arg("--no-start");
    let client = ().serve(TokioChildProcess::new(cmd).unwrap()).await.unwrap();
    let info = client.peer_info().unwrap();
    assert_eq!(info.server_info.as_ref().unwrap().name, "dailies");
    let tools = client.list_all_tools().await.unwrap();
    assert_eq!(tools.len(), TOOLS.len());
    // Concurrent calls come back to the right callers.
    let calls: Vec<_> =
        (0..4)
            .map(|_| {
                let peer = client.peer().clone();
                tokio::spawn(async move {
                    peer.call_tool(CallToolRequestParams::new("search").with_arguments(
                        json!({"query": "microphone"}).as_object().unwrap().clone(),
                    ))
                    .await
                })
            })
            .collect();
    for c in calls {
        let r = c.await.unwrap().unwrap();
        let v: Value = serde_json::from_str(&r.content[0].as_text().unwrap().text).unwrap();
        assert_eq!(v["moments"][0]["clip_id"], speaking);
    }
    let r = client
        .call_tool(
            CallToolRequestParams::new("get_clip")
                .with_arguments(json!({"clip_id": 424242}).as_object().unwrap().clone()),
        )
        .await
        .unwrap();
    assert_eq!(r.is_error, Some(true));
    let r = client
        .read_resource(ReadResourceRequestParams::new(format!(
            "dailies://clip/{speaking}"
        )))
        .await
        .unwrap();
    let text = serde_json::to_value(&r.contents[0]).unwrap();
    assert!(
        text["text"]
            .as_str()
            .unwrap()
            .contains("another microphone")
    );
    saturday_flow(&Client::Stdio(&client), sat).await;
    client.cancel().await.unwrap();
}

// ---- M6: "what did I do last Saturday and who was there?" (P8 exit criterion) ----

/// What `plant_saturday` put in the library.
struct Saturday {
    date: String,
    speaking: i64,
    other: i64,
    nora: i64,
    priya: i64,
    event: i64,
}

/// "Last Saturday" as the search parser (and `get_day`) reads it, on this machine's date.
fn last_saturday() -> chrono::NaiveDate {
    let today = chrono::Local::now().date_naive();
    let r = dailies_search::dates::match_date(&["last", "saturday"], 0, today)
        .unwrap()
        .1;
    assert_eq!(r.from, r.to, "last saturday is one day");
    r.from.unwrap()
}

/// Two clips moved to last Saturday morning, one event and a day summary over them (as the
/// `day` stage would write), and two named people: Nora seen in both clips (face tracks) and
/// Priya heard in the speaking clip (its speaker turns), as the people stage would leave them.
async fn plant_saturday(svc: &Service, speaking: i64) -> Saturday {
    let p = svc.db().pool();
    let sat = last_saturday();
    let other = *clip_ids_without(svc, speaking).await.first().unwrap();
    // 10:00 and 10:05 local at UTC+8.
    let at = |m: u32| {
        sat.and_hms_opt(10, m, 0)
            .unwrap()
            .and_utc()
            .timestamp_millis()
            - 8 * 3_600_000
    };
    for (clip, start) in [(speaking, at(0)), (other, at(5))] {
        sqlx::query(
            "UPDATE clips SET local_date = ?1, start_utc = ?2, tz_offset_min = 480 WHERE id = ?3",
        )
        .bind(sat.to_string())
        .bind(start)
        .bind(clip)
        .execute(p)
        .await
        .unwrap();
    }
    let person = |name: &'static str| {
        sqlx::query_scalar::<_, i64>(
            "INSERT INTO people (name, created_at) VALUES (?1, 0) RETURNING id",
        )
        .bind(name)
    };
    let nora = person("Nora").fetch_one(p).await.unwrap();
    let priya = person("Priya").fetch_one(p).await.unwrap();
    for (clip, t0, t1) in [(speaking, 0.5, 6.0), (other, 1.0, 4.0)] {
        sqlx::query(
            "INSERT INTO face_tracks (clip_id, t0, t1, detections, embedded, max_w, quality, person_id,
                person_conf, person_source, pipeline_version)
             VALUES (?1, ?2, ?3, 4, 4, 120, 0.8, ?4, 0.9, 'face', 'planted')",
        )
        .bind(clip)
        .bind(t0)
        .bind(t1)
        .bind(nora)
        .execute(p)
        .await
        .unwrap();
    }
    let track: i64 = sqlx::query_scalar("SELECT id FROM speaker_tracks WHERE clip_id = ?1")
        .bind(speaking)
        .fetch_one(p)
        .await
        .unwrap();
    sqlx::query("UPDATE speaker_tracks SET person_id = ?1 WHERE id = ?2")
        .bind(priya)
        .bind(track)
        .execute(p)
        .await
        .unwrap();
    for (t0, t1) in [(1.25, 3.0), (8.0, 9.25)] {
        sqlx::query(
            "INSERT INTO speaker_turns (clip_id, speaker_track_id, t0, t1, conf) VALUES (?1, ?2, ?3, ?4, 0.9)",
        )
        .bind(speaking)
        .bind(track)
        .bind(t0)
        .bind(t1)
        .execute(p)
        .await
        .unwrap();
    }
    let event: i64 = sqlx::query_scalar(
        "INSERT INTO events (title, summary, t_start_utc, t_end_utc, local_date, pipeline_version)
         VALUES ('Morning at the beach', 'Nora plays in the sand while Priya tests a second microphone.',
                 ?1, ?2, ?3, 'planted') RETURNING id",
    )
    .bind(at(0))
    .bind(at(6))
    .bind(sat.to_string())
    .fetch_one(p)
    .await
    .unwrap();
    for clip in [speaking, other] {
        sqlx::query("INSERT INTO event_clips (event_id, clip_id) VALUES (?1, ?2)")
            .bind(event)
            .bind(clip)
            .execute(p)
            .await
            .unwrap();
    }
    sqlx::query(
        "INSERT OR REPLACE INTO days (date, summary, highlights_json, pipeline_version)
         VALUES (?1, 'A morning at the beach with Nora and Priya.', ?2, 'planted')",
    )
    .bind(sat.to_string())
    .bind(
        json!([{"clip_id": speaking, "t0": 8.0, "t1": 9.25, "caption": "Priya holds up a microphone"}])
            .to_string(),
    )
    .execute(p)
    .await
    .unwrap();
    Saturday {
        date: sat.to_string(),
        speaking,
        other,
        nora,
        priya,
        event,
    }
}

/// One MCP client, over either transport.
enum Client<'a> {
    Http(&'a Http),
    Stdio(&'a rmcp::service::RunningService<rmcp::RoleClient, ()>),
}

impl Client<'_> {
    async fn call(&self, tool: &str, args: Value) -> (bool, Value) {
        match self {
            Client::Http(h) => h.call(tool, args).await,
            Client::Stdio(c) => {
                let r = c
                    .call_tool(
                        CallToolRequestParams::new(tool.to_owned())
                            .with_arguments(args.as_object().unwrap().clone()),
                    )
                    .await
                    .unwrap();
                let text = r.content[0].as_text().unwrap().text.clone();
                let v = serde_json::from_str(&text).unwrap_or_else(|_| json!(text));
                (r.is_error.unwrap_or(false), v)
            }
        }
    }
}

/// The exit-criterion conversation, as an agent would have it: which day is "last
/// Saturday", what happened, who was there, and exactly where (clip + seconds + timecode +
/// wall-clock time).
async fn saturday_flow(c: &Client<'_>, s: &Saturday) {
    // 1. Which day: list_days carries today, and weekdays.
    let (err, days) = c.call("list_days", json!({})).await;
    assert!(!err, "{days}");
    assert!(days["today"]["date"].is_string() && days["today"]["weekday"].is_string());
    let d = days["days"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["date"] == s.date.as_str())
        .expect("last saturday is listed");
    assert_eq!(d["weekday"], "Saturday");
    assert_eq!(d["clips"], 2);
    assert_eq!(d["has_summary"], true);

    // 2. What happened and who was there: get_day understands "last saturday".
    let (err, day) = c.call("get_day", json!({"date": "last saturday"})).await;
    assert!(!err, "{day}");
    eprintln!("get_day(last saturday): {day}");
    assert_eq!(day["date"], s.date.as_str());
    assert_eq!(day["weekday"], "Saturday");
    assert!(day["summary"].as_str().unwrap().contains("beach"));
    assert!(
        day.get("note").is_none(),
        "no stale 'not available' note: {day}"
    );
    let ev = &day["events"][0];
    assert_eq!(ev["event_id"], s.event);
    assert_eq!(ev["title"], "Morning at the beach");
    assert!(
        ev["start"]
            .as_str()
            .unwrap()
            .starts_with(&format!("{}T10:00:00+08:00", s.date))
    );
    assert_eq!(day["highlights"][0]["clip_id"], s.speaking);
    assert_eq!(day["highlights"][0]["timecode"], "00:00:08.000");
    let people = day["people"].as_array().unwrap();
    let who = |id: i64| {
        people
            .iter()
            .find(|p| p["person_id"] == id)
            .unwrap_or_else(|| panic!("person {id} in {day}"))
    };
    let nora = who(s.nora);
    assert_eq!(nora["name"], "Nora");
    assert_eq!(nora["source"], "seen");
    assert_eq!(nora["seen_clips"], 2);
    let mia_clip = nora["clips"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["clip_id"] == s.other)
        .unwrap();
    assert_eq!(mia_clip["ranges"][0]["t0"], 1.0);
    assert_eq!(mia_clip["ranges"][0]["t1"], 4.0);
    assert_eq!(mia_clip["ranges"][0]["timecode"], "00:00:01.000");
    assert_eq!(
        mia_clip["ranges"][0]["at"],
        format!("{}T10:05:01+08:00", s.date)
    );
    let priya = who(s.priya);
    assert_eq!(priya["name"], "Priya");
    assert_eq!(priya["source"], "heard");
    let sr = &priya["clips"][0];
    assert_eq!(sr["clip_id"], s.speaking);
    let ranges: Vec<(f64, String)> = sr["ranges"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["t0"].as_f64().unwrap(),
                r["timecode"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert_eq!(
        ranges,
        [
            (1.25, "00:00:01.250".to_owned()),
            (8.0, "00:00:08.000".to_owned())
        ]
    );
    let steps = day["next_steps"].as_array().unwrap();
    assert!(
        steps.iter().any(|x| x
            .as_str()
            .unwrap()
            .contains(&format!("get_event({{\"id\": {}}})", s.event))),
        "{steps:?}"
    );
    let clip_ids: Vec<i64> = day["clips"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["clip_id"].as_i64().unwrap())
        .collect();
    assert_eq!(clip_ids, [s.speaking, s.other], "in time order");

    // 3. The event, with who was in it.
    let (err, e) = c.call("get_event", json!({"id": s.event})).await;
    assert!(!err, "{e}");
    assert_eq!(e["clips"].as_array().unwrap().len(), 2);
    let names: Vec<&str> = e["people"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["Nora", "Priya"], "most clips first");

    // 4. Precise moments: search by person and day, and by words + "last saturday".
    let (err, r) = c
        .call(
            "search",
            json!({"query": "", "filters": {"people": [s.priya], "date_from": s.date, "date_to": s.date}}),
        )
        .await;
    assert!(!err, "{r}");
    assert!(r["total"].as_i64().unwrap() >= 1, "{r}");
    assert_eq!(r["moments"][0]["clip_id"], s.speaking);
    let (_, r) = c
        .call("search", json!({"query": "microphone last saturday"}))
        .await;
    assert_eq!(r["total"], 2, "{r}");
    let m = &r["moments"][0];
    assert_eq!(m["clip_id"], s.speaking);
    assert!(m["timecode"].as_str().unwrap().starts_with("00:00:0"));
    assert!(
        m["at"]
            .as_str()
            .unwrap()
            .starts_with(&format!("{}T10:00:0", s.date))
    );
    assert!(r["next_steps"][0].as_str().unwrap().contains("get_frames"));

    // 5. People tools are live (no stale "not available yet").
    let (err, lp) = c.call("list_people", json!({})).await;
    assert!(!err && lp.get("note").is_none(), "{lp}");
    let (err, gp) = c.call("get_person", json!({"id": s.nora})).await;
    assert!(!err, "{gp}");
    assert_eq!(gp["days"][0]["date"], s.date.as_str());
    assert_eq!(gp["appears_with"][0]["name"], "Priya");
}

const WRITE_TOOLS: [&str; 17] = [
    "create_sequence",
    "add_to_sequence",
    "reorder",
    "remove_from_sequence",
    "set_sequence_item",
    "export_sequence",
    "render_sequence",
    "send_to_resolve",
    "tag_clip",
    "untag_clip",
    "set_rating",
    "create_collection",
    "add_to_collection",
    "remove_from_collection",
    "set_person_name",
    "merge_people",
    "set_color_profile",
];
/// Write tools that change identities or trigger re-processing: clients should prompt.
const DESTRUCTIVE: [&str; 4] = [
    "set_person_name",
    "merge_people",
    "set_color_profile",
    "undo",
];

async fn audit_actor(svc: &Service, id: &Value) -> (String, String) {
    sqlx::query_as("SELECT actor, action FROM audit_log WHERE id = ?1")
        .bind(id.as_i64().unwrap())
        .fetch_one(svc.db().pool())
        .await
        .unwrap()
}

async fn media_fingerprint(svc: &Service) -> (i64, Vec<(String, bool)>) {
    let files: Vec<String> = sqlx::query_scalar("SELECT path FROM clip_files ORDER BY path")
        .fetch_all(svc.db().pool())
        .await
        .unwrap();
    let clips: i64 = sqlx::query_scalar("SELECT count(*) FROM clips")
        .fetch_one(svc.db().pool())
        .await
        .unwrap();
    (
        clips,
        files
            .into_iter()
            .map(|f| {
                let present = svc.library().join_relative(&f).unwrap().is_file();
                (f, present)
            })
            .collect(),
    )
}

/// P8-T3: every write tool writes, is audited as `mcp`, is undoable, refuses bad input,
/// and none of them can remove media.
async fn write_checks(svc: &Service, s: &Saturday) {
    let h = Http::new(svc);
    let media_before = media_fingerprint(svc).await;
    let tools = h.rpc("tools/list", json!({})).await;
    for t in tools["tools"].as_array().unwrap() {
        let name = t["name"].as_str().unwrap();
        let ann = &t["annotations"];
        assert!(
            !["delete", "forget", "purge", "evict"]
                .iter()
                .any(|w| name.contains(w)),
            "{name}: no tool deletes media or forgets people"
        );
        if WRITE_TOOLS.contains(&name) || name == "undo" {
            assert_eq!(ann["readOnlyHint"], false, "{name}");
            assert_eq!(
                ann["destructiveHint"],
                DESTRUCTIVE.contains(&name),
                "{name}: destructiveHint"
            );
        } else {
            assert_eq!(ann["readOnlyHint"], true, "{name}");
        }
        let d = t["description"].as_str().unwrap();
        assert!(
            d.contains("Example") || d.contains("No arguments"),
            "{name}: {d}"
        );
    }
    // There is no forget tool: calling one is an error, and the person is still there.
    let v: Value = h
        .post(&json!({"jsonrpc": "2.0", "id": 99, "method": "tools/call",
            "params": {"name": "forget_person", "arguments": {"id": s.nora}}}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        v.get("error").is_some() || v["result"]["isError"] == true,
        "{v}"
    );
    let still: i64 = sqlx::query_scalar("SELECT count(*) FROM people WHERE id = ?1")
        .bind(s.nora)
        .fetch_one(svc.db().pool())
        .await
        .unwrap();
    assert_eq!(still, 1);

    // tag_clip / untag_clip
    let (err, r) = h
        .call(
            "tag_clip",
            json!({"clip_ids": [s.speaking, s.other], "tags": ["beach", "Kids"]}),
        )
        .await;
    assert!(!err, "{r}");
    assert_eq!(r["added"], 4);
    assert_eq!(
        audit_actor(svc, &r["audit_id"]).await,
        ("mcp".into(), "tag.add".into())
    );
    assert!(
        r["next_steps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|x| x.as_str().unwrap().starts_with("undo("))
    );
    let src: Vec<String> = sqlx::query_scalar("SELECT DISTINCT source FROM clip_tags")
        .fetch_all(svc.db().pool())
        .await
        .unwrap();
    assert_eq!(src, ["agent"]);
    let (_, again) = h
        .call(
            "tag_clip",
            json!({"clip_ids": [s.speaking], "tags": ["BEACH"]}),
        )
        .await;
    assert_eq!(again["added"], 0, "idempotent, case-insensitive");
    let (_, clip) = h.call("get_clip", json!({"clip_id": s.speaking})).await;
    assert_eq!(clip["tags"], json!(["beach", "Kids"]));
    let (_, r) = h
        .call(
            "search",
            json!({"query": "", "filters": {"tags": ["BEACH"]}}),
        )
        .await;
    assert_eq!(r["total"], 2, "{r}");
    let (_, r) = h
        .call("search", json!({"query": "microphone tag:kids"}))
        .await;
    assert_eq!(r["total"], 2, "{r}");
    let (_, tags) = h.call("list_tags", json!({})).await;
    assert_eq!(tags["tags"][0]["clips"], 2);
    let (err, un) = h
        .call(
            "untag_clip",
            json!({"clip_ids": [s.other], "tags": ["beach"]}),
        )
        .await;
    assert!(!err && un["removed"] == 1, "{un}");
    let (_, r) = h
        .call(
            "search",
            json!({"query": "", "filters": {"tags": ["beach"]}}),
        )
        .await;
    assert_eq!(r["total"], 1);
    let (err, u) = h.call("undo", json!({"audit_id": un["audit_id"]})).await;
    assert!(!err, "{u}");
    let (_, r) = h
        .call(
            "search",
            json!({"query": "", "filters": {"tags": ["beach"]}}),
        )
        .await;
    assert_eq!(r["total"], 2, "untag undone");
    let (err, r) = h.call("undo", json!({"audit_id": un["audit_id"]})).await;
    assert!(err && r.as_str().unwrap().contains("already undone"), "{r}");
    let (err, r) = h
        .call("undo", json!({"audit_id": u["undo_audit_id"]}))
        .await;
    assert!(err && r.as_str().unwrap().contains("is an undo"), "{r}");

    // set_rating
    let (err, r) = h
        .call("set_rating", json!({"clip_ids": [s.speaking], "rating": 5}))
        .await;
    assert!(!err, "{r}");
    let rated = r["audit_id"].clone();
    let (_, clip) = h.call("get_clip", json!({"clip_id": s.speaking})).await;
    assert_eq!(clip["rating"], 5);
    let (_, r) = h.call("search", json!({"query": "rating:4"})).await;
    assert_eq!(r["total"], 1, "{r}");
    let (err, r) = h
        .call("set_rating", json!({"clip_ids": [s.speaking], "rating": 7}))
        .await;
    assert!(err && r.as_str().unwrap().contains("0 to 5"), "{r}");
    h.call("undo", json!({"audit_id": rated})).await;
    let (_, clip) = h.call("get_clip", json!({"clip_id": s.speaking})).await;
    assert!(clip.get("rating").is_none(), "rating undone: {clip}");

    // Collections
    let (err, c) = h
        .call("create_collection", json!({"name": "  Beach   selects "}))
        .await;
    assert!(!err, "{c}");
    assert_eq!(c["name"], "Beach selects");
    let cid = c["collection_id"].as_i64().unwrap();
    let (err, r) = h
        .call(
            "add_to_collection",
            json!({"collection_id": cid, "items": [
                {"clip_id": s.speaking, "t0": 8.0, "t1": 9.25}, {"clip_id": s.other}]}),
        )
        .await;
    assert!(!err && r["added"] == 2, "{r}");
    let (_, g) = h
        .call("get_collection", json!({"collection_id": cid}))
        .await;
    assert_eq!(g["items"][0]["clip_id"], s.speaking);
    assert_eq!(g["items"][0]["timecode"], "00:00:08.000");
    assert_eq!(g["items"][0]["at"], format!("{}T10:00:08+08:00", s.date));
    assert_eq!(g["items"][1]["clip_id"], s.other);
    let (_, r) = h
        .call(
            "add_to_collection",
            json!({"collection_id": cid, "items": [{"clip_id": s.other}]}),
        )
        .await;
    assert_eq!(r["added"], 0, "no duplicate item");
    let (_, r) = h
        .call(
            "search",
            json!({"query": "", "filters": {"collection_id": cid}}),
        )
        .await;
    assert_eq!(r["total"], 2);
    let (err, rm) = h
        .call(
            "remove_from_collection",
            json!({"collection_id": cid, "clip_ids": [s.other]}),
        )
        .await;
    assert!(!err && rm["removed"] == 1, "{rm}");
    h.call("undo", json!({"audit_id": rm["audit_id"]})).await;
    let (_, l) = h.call("list_collections", json!({})).await;
    assert_eq!(l["collections"][0]["items"], 2, "removal undone");
    let (err, r) = h.call("undo", json!({"audit_id": c["audit_id"]})).await;
    assert!(
        err && r.as_str().unwrap().contains("item(s)"),
        "a full collection stays: {r}"
    );
    let (err, r) = h
        .call(
            "add_to_collection",
            json!({"collection_id": 9999, "items": [{"clip_id": s.other}]}),
        )
        .await;
    assert!(err && r.as_str().unwrap().contains("no collection"), "{r}");
    let (err, r) = h
        .call(
            "add_to_collection",
            json!({"collection_id": cid, "items": [{"clip_id": s.other, "t0": 3.0}]}),
        )
        .await;
    assert!(err && r.as_str().unwrap().contains("both"), "{r}");

    // set_person_name
    let (err, r) = h
        .call(
            "set_person_name",
            json!({"person_id": s.nora, "name": "Nora R"}),
        )
        .await;
    assert!(!err, "{r}");
    assert_eq!(
        (&r["old_name"], &r["name"]),
        (&json!("Nora"), &json!("Nora R"))
    );
    assert_eq!(
        audit_actor(svc, &r["audit_id"]).await,
        ("mcp".into(), "person.rename".into())
    );
    h.call("undo", json!({"audit_id": r["audit_id"]})).await;
    let (_, p) = h.call("get_person", json!({"id": s.nora})).await;
    assert_eq!(p["name"], "Nora");
    let (err, r) = h
        .call("set_person_name", json!({"person_id": 987654, "name": "X"}))
        .await;
    assert!(err && r.as_str().unwrap().contains("no person"), "{r}");
    let (err, r) = h
        .call(
            "set_person_name",
            json!({"person_id": s.nora, "name": "   "}),
        )
        .await;
    assert!(err, "{r}");

    // merge_people (two people with nothing attached, so re-matching leaves the rest be)
    let dup = |n: &'static str| {
        sqlx::query_scalar::<_, i64>(
            "INSERT INTO people (name, created_at) VALUES (?1, 1) RETURNING id",
        )
        .bind(n)
    };
    let a = dup("Dup A").fetch_one(svc.db().pool()).await.unwrap();
    let b = dup("Dup B").fetch_one(svc.db().pool()).await.unwrap();
    let (err, r) = h
        .call(
            "merge_people",
            json!({"keep_person_id": a, "merge_person_id": a}),
        )
        .await;
    assert!(err, "{r}");
    let (err, r) = h
        .call(
            "merge_people",
            json!({"keep_person_id": a, "merge_person_id": b}),
        )
        .await;
    assert!(!err, "{r}");
    let (err, _) = h.call("get_person", json!({"id": b})).await;
    assert!(err, "merged away");
    let (err, u) = h.call("undo", json!({"audit_id": r["audit_id"]})).await;
    assert!(!err, "{u}");
    let (err, p) = h.call("get_person", json!({"id": b})).await;
    assert!(!err && p["name"] == "Dup B", "merge undone: {p}");

    // Changes made in the app can't be undone over MCP.
    let ui = dailies_core::curation::tag_clips(
        svc.db(),
        &[s.other],
        &["from the app".into()],
        dailies_core::audit::Actor::Ui,
    )
    .await
    .unwrap();
    let (err, r) = h.call("undo", json!({"audit_id": ui.audit_id})).await;
    assert!(err && r.as_str().unwrap().contains("in the app"), "{r}");
    let (err, r) = h.call("undo", json!({"audit_id": 987654})).await;
    assert!(err && r.as_str().unwrap().contains("no change"), "{r}");
    // Unknown ids everywhere are clean tool errors.
    let (err, r) = h
        .call("tag_clip", json!({"clip_ids": [987654], "tags": ["x"]}))
        .await;
    assert!(err && r.as_str().unwrap().contains("no clip 987654"), "{r}");
    let (err, r) = h
        .call("tag_clip", json!({"clip_ids": [], "tags": ["x"]}))
        .await;
    assert!(err, "{r}");

    // set_color_profile: audited, the colour-dependent stages re-queued, undo restores.
    let (before, before_src): (String, String) =
        sqlx::query_as("SELECT color_profile, color_profile_source FROM clips WHERE id = ?1")
            .bind(s.other)
            .fetch_one(svc.db().pool())
            .await
            .unwrap();
    // Nothing running (a running job is left alone by the invalidation), so the re-queue
    // is visible as new jobs.
    svc.scheduler()
        .wait_idle(Duration::from_secs(600))
        .await
        .unwrap();
    let last_job: i64 = sqlx::query_scalar("SELECT coalesce(max(id), 0) FROM jobs")
        .fetch_one(svc.db().pool())
        .await
        .unwrap();
    let (err, r) = h
        .call(
            "set_color_profile",
            json!({"clip_ids": [s.other], "profile": "sepia"}),
        )
        .await;
    assert!(
        err && r.as_str().unwrap().contains("unknown profile"),
        "{r}"
    );
    let (err, r) = h
        .call(
            "set_color_profile",
            json!({"clip_ids": [s.other], "profile": "dlog2"}),
        )
        .await;
    assert!(!err, "{r}");
    assert!(
        r["reprocessing"]
            .as_array()
            .unwrap()
            .contains(&json!("faces"))
    );
    assert_eq!(
        audit_actor(svc, &r["audit_id"]).await,
        ("mcp".into(), "color.set_profile".into())
    );
    let now: (String, String) =
        sqlx::query_as("SELECT color_profile, color_profile_source FROM clips WHERE id = ?1")
            .bind(s.other)
            .fetch_one(svc.db().pool())
            .await
            .unwrap();
    assert_eq!(now, ("dlog2".into(), "user".into()));
    let requeued: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT kind FROM jobs WHERE clip_id = ?1 AND id > ?2 ORDER BY kind",
    )
    .bind(s.other)
    .bind(last_job)
    .fetch_all(svc.db().pool())
    .await
    .unwrap();
    // The first colour-dependent stages are queued at once (thumbnails follow the proxy),
    // and every colour-dependent output is stale.
    assert!(
        requeued.contains(&"proxy".to_string()),
        "colour-dependent stages re-queued: {requeued:?}"
    );
    let stale: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM stage_outputs WHERE clip_id = ?1 AND stage IN ('thumbs', 'faces', 'people')",
    )
    .bind(s.other)
    .fetch_one(svc.db().pool())
    .await
    .unwrap();
    assert_eq!(stale, 0, "thumbs/faces/people outputs invalidated");
    let (err, u) = h.call("undo", json!({"audit_id": r["audit_id"]})).await;
    assert!(!err, "{u}");
    let now: (String, String) =
        sqlx::query_as("SELECT color_profile, color_profile_source FROM clips WHERE id = ?1")
            .bind(s.other)
            .fetch_one(svc.db().pool())
            .await
            .unwrap();
    assert_eq!(now, (before, before_src));
    svc.scheduler()
        .wait_idle(Duration::from_secs(600))
        .await
        .unwrap();

    // list_changes: only the agent's own by default, newest first, with summaries.
    let (err, ch) = h.call("list_changes", json!({"limit": 50})).await;
    assert!(!err, "{ch}");
    eprintln!("list_changes: {ch}");
    let rows = ch["changes"].as_array().unwrap();
    assert!(rows.iter().all(|r| r["actor"] == "mcp"));
    assert_eq!(rows[0]["action"], "color.set_profile");
    assert_eq!(rows[0]["undone"], true);
    assert!(rows.iter().any(|r| {
        r["summary"]
            .as_str()
            .unwrap()
            .starts_with("Tagged 2 clip(s) beach, Kids")
    }));
    let (_, all) = h.call("list_changes", json!({"actor": "all"})).await;
    assert!(all["total"].as_i64().unwrap() > ch["total"].as_i64().unwrap());
    let (_, paged) = h.call("list_changes", json!({"limit": 2})).await;
    assert_eq!(paged["next_offset"], 2);

    // Nothing above touched a clip or a file.
    assert_eq!(media_fingerprint(svc).await, media_before);
}

/// The real card (`DAILIES_FIXTURES`): ingest, process (Whisper when installed), then ask
/// the MCP server what was said. Prints the answers (`--nocapture`).
#[tokio::test]
async fn real_fixture_card_over_mcp() {
    let Some(root) = std::env::var_os("DAILIES_FIXTURES") else {
        eprintln!("DAILIES_FIXTURES not set; skipping");
        return;
    };
    if !tools_present() {
        eprintln!("exiftool/ffprobe/ffmpeg not found; skipping");
        return;
    }
    let card = std::fs::read_dir(&root)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.join("DCIM").is_dir())
        .unwrap_or_else(|| PathBuf::from(&root));
    let dir = tempfile::tempdir().unwrap();
    let models = real_models_dir()
        .map(|d| {
            format!(
                "[models]
dir = {:?}
[vision]
# The 20 GB VLM is not what this test is about (it has its own, opt-in test).
enabled = false
",
                d.to_str().unwrap()
            )
        })
        .unwrap_or_default();
    let cfg = config_dir_with(dir.path(), &models);
    let svc = Service::start(options(&cfg)).await.unwrap();
    let t0 = Instant::now();
    let clips = ingest(&svc, &card).await;
    eprintln!(
        "real card: {} clips ingested and processed in {:?}",
        clips.len(),
        t0.elapsed()
    );
    let h = Http::new(&svc);
    let (_, s) = h.call("library_stats", json!({})).await;
    eprintln!("library_stats: {s}");
    assert_eq!(s["clips"], json!(clips.len()));
    let (_, days) = h.call("list_days", json!({})).await;
    eprintln!("list_days: {days}");
    assert!(days["total"].as_i64().unwrap() >= 1);
    if s["transcript_lines"].as_i64().unwrap_or(0) > 0 {
        let (_, r) = h.call("search", json!({"query": "microphone"})).await;
        eprintln!("search microphone: {r}");
        assert!(
            r["moments"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["clip"].as_str().unwrap().contains("_0017_")),
            "0017 says 'microphone': {r}"
        );
        let (_, r) = h.call("search", json!({"query": "two mics"})).await;
        eprintln!("search two mics: {r}");
        assert!(r["moments"][0]["clip"].as_str().unwrap().contains("_0017_"));
    } else {
        eprintln!("no transcripts (Whisper or its models not installed): search checks skipped");
    }
    let first = clips[0];
    let r = h
        .rpc(
            "tools/call",
            json!({"name": "get_frames", "arguments": {"clip_id": first, "times": [1.0]}}),
        )
        .await;
    assert_ne!(r["isError"], true, "{r}");
    svc.shutdown().await;
}
