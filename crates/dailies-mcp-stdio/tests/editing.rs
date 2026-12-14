//! Phase 11 exit: an agent makes a video over MCP. On a temp library ingested from the fake
//! card (with planted speech, a named person and a "haha"), driven as a client would over
//! streamable HTTP with raw JSON-RPC:
//!
//! search → suggest_cut_points → create_sequence → add_to_sequence → get_sequence →
//! reorder → remove_from_sequence → undo → export_sequence (fcpxml, otio, edl) →
//! render_sequence (draft, captions, crossfade) + get_output → send_to_resolve (against
//! the stand-in Resolve module; skipped without Python, so the real Resolve is never
//! contacted) → get_edit_signals → find_sound_moments ("pull every clip of Nora
//! laughing") → find_near_duplicates → list_changes, and refusals (bad ids, half ranges,
//! relative folders, unknown formats). Clip/file rows are identical before and after: no
//! tool touches media.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use dailies_core::Config;
use dailies_core::sidecar::{self, Sidecar};
use dailies_service::{Service, ServiceOptions};
use serde_json::{Value, json};

fn tools_present() -> bool {
    let c = Config::default();
    sidecar::locate(Sidecar::ExifTool, &c).is_ok()
        && sidecar::locate(Sidecar::Ffprobe, &c).is_ok()
        && sidecar::locate(Sidecar::Ffmpeg, &c).is_ok()
}

fn python_exe() -> Option<String> {
    let o = std::process::Command::new("python")
        .args(["-c", "import sys; print(sys.executable)"])
        .output()
        .ok()?;
    o.status
        .success()
        .then(|| String::from_utf8_lossy(&o.stdout).trim().to_owned())
}

fn fake_card() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../dailies-ingest/tests/fixtures/fake-card")
}

struct Http {
    client: reqwest::Client,
    url: String,
    token: String,
    id: std::sync::atomic::AtomicI64,
}

impl Http {
    async fn call(&self, tool: &str, args: Value) -> (bool, Value) {
        let id = self.id.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let r = self
            .client
            .post(&self.url)
            .bearer_auth(&self.token)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .header("MCP-Protocol-Version", "2025-06-18")
            .body(
                json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
                       "params": {"name": tool, "arguments": args}})
                .to_string(),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200, "{tool}");
        let v: Value = r.json().await.unwrap();
        assert!(v.get("error").is_none(), "{tool}: {v}");
        let res = &v["result"];
        let text = res["content"][0]["text"].as_str().unwrap_or_default();
        let out = serde_json::from_str(text).unwrap_or_else(|_| json!(text));
        (res["isError"].as_bool().unwrap_or(false), out)
    }

    async fn ok(&self, tool: &str, args: Value) -> Value {
        let (err, v) = self.call(tool, args.clone()).await;
        assert!(!err, "{tool}({args}) failed: {v}");
        v
    }

    async fn refused(&self, tool: &str, args: Value, want: &str) {
        let (err, v) = self.call(tool, args.clone()).await;
        assert!(err, "{tool}({args}) should fail: {v}");
        assert!(
            v.as_str().unwrap_or_default().contains(want),
            "{tool}({args}): {v} (want {want:?})"
        );
    }
}

async fn plant(svc: &Service, clip: i64, other: i64) -> i64 {
    let p = svc.db().pool();
    sqlx::query(
        "INSERT INTO transcripts (clip_id, language, speech_s, lines, words, dropped, model, pipeline_version)
         VALUES (?1, 'en', 0.8, 1, 4, 0, 'test', 'v')",
    )
    .bind(clip)
    .execute(p)
    .await
    .unwrap();
    let nora: i64 =
        sqlx::query_scalar("INSERT INTO people (name, created_at) VALUES ('Nora', 0) RETURNING id")
            .fetch_one(p)
            .await
            .unwrap();
    let track: i64 = sqlx::query_scalar(
        "INSERT INTO speaker_tracks (clip_id, local_label, channel, speech_s, person_id, pipeline_version)
         VALUES (?1, 'Speaker 1', 0, 0.8, ?2, 'v') RETURNING id",
    )
    .bind(clip)
    .bind(nora)
    .fetch_one(p)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO transcript_lines (clip_id, t0, t1, text, speaker_track_id, channel, low_conf, lang, pipeline_version)
         VALUES (?1, 0.1, 0.9, 'Look at the boats, haha!', ?2, 0, 0, 'en', 'v')",
    )
    .bind(clip)
    .bind(track)
    .execute(p)
    .await
    .unwrap();
    for (t0, t1, w) in [
        (0.1, 0.25, "Look"),
        (0.27, 0.35, "at"),
        (0.37, 0.45, "the"),
        (0.47, 0.62, "boats,"),
        (0.66, 0.88, "haha!"),
    ] {
        sqlx::query(
            "INSERT INTO transcript_words (clip_id, t0, t1, word, speaker_track_id, channel, pipeline_version)
             VALUES (?1, ?2, ?3, ?4, ?5, 0, 'v')",
        )
        .bind(clip)
        .bind(t0)
        .bind(t1)
        .bind(w)
        .bind(track)
        .execute(p)
        .await
        .unwrap();
    }
    sqlx::query("INSERT INTO speaker_turns (clip_id, speaker_track_id, t0, t1, conf) VALUES (?1, ?2, 0.1, 0.9, 0.9)")
        .bind(clip)
        .bind(track)
        .execute(p)
        .await
        .unwrap();
    // Nora is also seen in the other clip (not laughing there).
    sqlx::query(
        "INSERT INTO face_tracks (clip_id, t0, t1, detections, embedded, max_w, quality, person_id,
            person_conf, person_source, pipeline_version)
         VALUES (?1, 0.0, 1.0, 4, 4, 120, 0.8, ?2, 0.9, 'face', 'planted')",
    )
    .bind(other)
    .bind(nora)
    .execute(p)
    .await
    .unwrap();
    // The search index for the planted line (transcript_fts follows transcript_lines).
    nora
}

async fn media_fingerprint(svc: &Service) -> Vec<(String, String, i64)> {
    sqlx::query_as("SELECT path, local_state, size FROM clip_files ORDER BY path")
        .fetch_all(svc.db().pool())
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn agent_makes_a_video() {
    if !tools_present() {
        eprintln!("exiftool/ffprobe/ffmpeg not found; skipping");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("cfg");
    std::fs::create_dir_all(&cfg).unwrap();
    let resolve = match python_exe() {
        Some(py) => format!(
            "resolve_python = {:?}\nresolve_modules = {:?}\n",
            py,
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../dailies-edit/tests/fake_resolve")
                .to_str()
                .unwrap()
        ),
        None => String::new(),
    };
    std::fs::write(
        cfg.join("config.toml"),
        format!(
            "library_root = {:?}\ntimezone = \"Asia/Taipei\"\n[ingest]\nauto_detect = false\n[edit]\n{resolve}",
            dir.path().join("lib").to_str().unwrap()
        ),
    )
    .unwrap();
    let mut o = ServiceOptions::new(&cfg);
    o.http_port = Some(0);
    let svc = Service::start(o).await.unwrap();
    let s = svc.ingest().ingest_path(&fake_card(), false).await.unwrap();
    assert_eq!(s.state, "done");
    svc.scheduler()
        .wait_idle(Duration::from_secs(900))
        .await
        .unwrap();
    let id = |n: &'static str| {
        let db = svc.db().clone();
        async move {
            sqlx::query_scalar::<_, i64>(&format!(
                "SELECT id FROM clips WHERE original_name LIKE '%_{n}_D.MP4'"
            ))
            .fetch_one(db.pool())
            .await
            .unwrap()
        }
    };
    let (boats, slow, hlg) = (id("0002").await, id("0012").await, id("0003").await);
    let nora = plant(&svc, boats, hlg).await;
    let before = media_fingerprint(&svc).await;
    let h = Http {
        client: reqwest::Client::builder().no_proxy().build().unwrap(),
        url: svc.mcp_url(),
        token: svc.api_token().to_owned(),
        id: 1.into(),
    };
    let out = dir.path().join("exports");

    // 1. Find the moment.
    let r = h.ok("search", json!({"query": "boats"})).await;
    let m = &r["moments"][0];
    assert_eq!(m["clip_id"], boats, "{r}");
    // 2. Clean the range: a wish that starts mid-word is snapped to a pause.
    let r = h
        .ok(
            "suggest_cut_points",
            json!({"items": [{"clip_id": boats, "t0": 0.3, "t1": 0.95}]}),
        )
        .await;
    let cut = &r["cuts"][0];
    eprintln!("cut: {cut}");
    let (c0, c1) = (cut["t0"].as_f64().unwrap(), cut["t1"].as_f64().unwrap());
    assert!(c0 <= 0.27 || (0.35..=0.37).contains(&c0), "{cut}");
    assert!((0.88..=1.0).contains(&c1), "{cut}");
    assert_eq!(
        cut["quality_measured"], true,
        "proxy exists, quality measured: {cut}"
    );
    // 3. Build the sequence.
    let r = h
        .ok("create_sequence", json!({"title": "Saturday recap"}))
        .await;
    let seq = r["sequence_id"].as_i64().unwrap();
    let create_audit = r["audit_id"].as_i64().unwrap();
    let r = h
        .ok(
            "add_to_sequence",
            json!({"sequence_id": seq, "items": [
                {"clip_id": boats, "t0": c0, "t1": c1, "note": "boats"},
                {"clip_id": slow, "t0": 0.5, "t1": 3.0},
                {"clip_id": hlg},
            ]}),
        )
        .await;
    let items: Vec<i64> = r["item_ids"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_i64().unwrap())
        .collect();
    assert_eq!(items.len(), 3);
    h.ok(
        "reorder",
        json!({"sequence_id": seq, "item_ids": [items[1], items[0], items[2]]}),
    )
    .await;
    let r = h
        .ok(
            "remove_from_sequence",
            json!({"sequence_id": seq, "item_ids": [items[2]]}),
        )
        .await;
    h.ok("undo", json!({"audit_id": r["audit_id"]})).await;
    let r = h.ok("get_sequence", json!({"sequence_id": seq})).await;
    let got: Vec<i64> = r["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["clip_id"].as_i64().unwrap())
        .collect();
    assert_eq!(got, vec![slow, boats, hlg], "{r}");
    assert_eq!(r["items"][1]["note"], "boats");
    let r = h.ok("list_sequences", json!({})).await;
    assert_eq!(r["sequences"][0]["items"], 3);

    // Refusals.
    h.refused(
        "add_to_sequence",
        json!({"sequence_id": seq, "items": [{"clip_id": 9999}]}),
        "no clip 9999",
    )
    .await;
    h.refused(
        "add_to_sequence",
        json!({"sequence_id": 9999, "items": [{"clip_id": boats}]}),
        "no sequence 9999",
    )
    .await;
    h.refused(
        "add_to_sequence",
        json!({"sequence_id": seq, "items": [{"clip_id": boats, "t0": 0.5, "t1": 0.2}]}),
        "0 <= t0 < t1",
    )
    .await;
    h.refused(
        "reorder",
        json!({"sequence_id": seq, "item_ids": [items[0]]}),
        "list every item",
    )
    .await;
    h.refused(
        "export_sequence",
        json!({"sequence_id": seq, "format": "aaf"}),
        "unknown format",
    )
    .await;
    h.refused(
        "export_sequence",
        json!({"sequence_id": seq, "format": "edl", "out_dir": "relative"}),
        "absolute",
    )
    .await;
    h.refused(
        "render_sequence",
        json!({"sequence_id": seq, "source": "8k"}),
        "originals or draft",
    )
    .await;
    h.refused("undo", json!({"audit_id": create_audit}), "has 3 item(s)")
        .await;

    // 4. Export for an editor: written outside the library, referencing the originals.
    for f in ["fcpxml", "otio", "edl"] {
        let r = h
            .ok(
                "export_sequence",
                json!({"sequence_id": seq, "format": f, "out_dir": out.to_str().unwrap()}),
            )
            .await;
        assert_eq!(r["state"], "done", "{r}");
        let p = PathBuf::from(r["path"].as_str().unwrap());
        assert!(p.is_file() && p.starts_with(&out), "{r}");
        assert_eq!(r["fps"], "29.97");
        assert_eq!(r["start_timecode"], "01:00:00:00");
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.contains("DJI_20261125075231_0002_D.MP4"), "{f}");
        eprintln!("{f}: {}", p.display());
    }
    // 5. A draft render with captions and a crossfade, followed with get_output.
    let r = h
        .ok(
            "render_sequence",
            json!({"sequence_id": seq, "source": "draft", "captions": true, "crossfade_s": 0.25,
                   "height": 360, "out_dir": out.to_str().unwrap()}),
        )
        .await;
    let oid = r["output_id"].as_i64().unwrap();
    let deadline = Instant::now() + Duration::from_secs(120);
    let done = loop {
        let r = h.ok("get_output", json!({"output_id": oid})).await;
        if r["state"] != "running" || Instant::now() > deadline {
            break r;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    };
    assert_eq!(done["state"], "done", "{done}");
    assert!(Path::new(done["path"].as_str().unwrap()).is_file());
    eprintln!("render: {done}");
    // 6. Resolve hand-off, against the stand-in module only: without a Python to run it,
    // the step is skipped so the real DaVinci Resolve is never contacted by a test.
    if python_exe().is_some() {
        let r = h.ok("send_to_resolve", json!({"sequence_id": seq})).await;
        eprintln!("resolve: {r}");
        assert_eq!(r["state"], "done", "{r}");
        assert_eq!(r["resolve"]["ok"], true, "{r}");
        assert_eq!(r["resolve"]["placed"], 3);
    } else {
        eprintln!("no python: send_to_resolve skipped");
    }

    // 7. Signals.
    let r = h.ok("get_edit_signals", json!({"clip_id": boats})).await;
    eprintln!("signals: {r}");
    assert!(r["quality"]["mean_score"].is_number(), "{r}");
    assert_eq!(r["speech"]["words"], 5);
    assert!(
        r["sound_events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["kind"] == "laughter" && e["source"] == "transcript"),
        "{r}"
    );
    // "Pull every clip of Nora laughing".
    let r = h
        .ok(
            "find_sound_moments",
            json!({"kind": "laughter", "people": [nora]}),
        )
        .await;
    eprintln!("laughter: {r}");
    assert_eq!(r["total_clips"], 2, "Nora is in two clips: {r}");
    let ms = r["moments"].as_array().unwrap();
    assert!(
        ms.iter().any(|m| m["clip_id"] == boats
            && m["people_at_moment"]
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p["person_id"] == nora)),
        "{r}"
    );
    h.refused(
        "find_sound_moments",
        json!({"kind": "music"}),
        "laughter or applause",
    )
    .await;
    let r = h.ok("find_near_duplicates", json!({})).await;
    assert!(r["groups"].is_array(), "{r}");
    // The agent's changes are listed with readable summaries.
    let r = h.ok("list_changes", json!({})).await;
    let sums: Vec<&str> = r["changes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["summary"].as_str().unwrap())
        .collect();
    assert!(
        sums.contains(&"Created sequence \u{201c}Saturday recap\u{201d}"),
        "{sums:?}"
    );
    assert!(
        sums.iter().any(|s| s.starts_with("Reordered sequence")),
        "{sums:?}"
    );
    // No tool touched media.
    assert_eq!(media_fingerprint(&svc).await, before);
    svc.shutdown().await;
}
