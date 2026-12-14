//! P11-T3: the DaVinci Resolve bridge script against a stand-in `DaVinciResolveScript`
//! module (`tests/fake_resolve/`) that implements the API subset with Resolve's documented
//! semantics and logs every call: new project only (an existing name is refused, the open
//! project is never touched), settings, import, exact source/record frames, LUTs on log
//! clips only, markers, cleanup of the throwaway project; Resolve unreachable → the
//! FCPXML fallback. The real Resolve is never contacted here (`[edit] resolve_python` is
//! the only interpreter tried); a live run needs DaVinci Resolve Studio.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use dailies_core::audit::Actor;
use dailies_core::sequences::{self, NewItem};
use dailies_core::sidecar::{self, Sidecar, exiftool::ExifTool};
use dailies_core::{Config, Db, Library};
use dailies_edit::resolve::{self, ColorMode};
use dailies_edit::{Editor, ResolveRequest, TimelineOptions};
use dailies_ingest::copy::Faults;
use dailies_ingest::source::DjiPocket4Pro;
use dailies_ingest::timing::Zone;
use dailies_ingest::{IngestSettings, Ingestor, Tools, VolumeInfo};
use serde_json::{Value, json};

fn python() -> Option<PathBuf> {
    ["python", "python3"].into_iter().find_map(|p| {
        std::process::Command::new(p)
            .arg("--version")
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|_| PathBuf::from(p))
    })
}

fn mock_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fake_resolve")
}

async fn setup() -> Option<(tempfile::TempDir, Db, Library, i64, PathBuf)> {
    let cfg = Config::default();
    let (Ok(et), Ok(fp)) = (
        sidecar::locate(Sidecar::ExifTool, &cfg),
        sidecar::locate(Sidecar::Ffprobe, &cfg),
    ) else {
        eprintln!("exiftool/ffprobe not found; skipping");
        return None;
    };
    let Some(py) = python() else {
        eprintln!("no python; skipping");
        return None;
    };
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::new(dir.path().join("lib"));
    lib.create_tree().unwrap();
    std::fs::write(
        lib.luts_dir().join("DJI_D-Log_to_Rec.709_V2.0.cube"),
        "LUT_3D_SIZE 2\n0 0 0\n1 0 0\n0 1 0\n1 1 0\n0 0 1\n1 0 1\n0 1 1\n1 1 1\n",
    )
    .unwrap();
    let db = Db::open(&lib).await.unwrap();
    let (tx, _) = tokio::sync::broadcast::channel(1024);
    let ing = Ingestor {
        db: db.clone(),
        library: lib.clone(),
        tools: Tools {
            exiftool: Arc::new(ExifTool::new(et)),
            ffprobe: fp,
            ffmpeg: None,
        },
        settings: IngestSettings {
            zone: Zone::parse("America/Los_Angeles").unwrap(),
            ..Default::default()
        },
        faults: Arc::new(Faults::default()),
        events: tx,
    };
    let card = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../dailies-ingest/tests/fixtures/fake-card");
    ing.ingest(
        &VolumeInfo {
            root: card,
            label: Some("Pocket4P".into()),
            serial: Some("1".into()),
            filesystem: None,
        },
        &DjiPocket4Pro,
        &|_| {},
    )
    .await
    .unwrap();
    let id = |n: &'static str| {
        let db = db.clone();
        async move {
            sqlx::query_scalar::<_, i64>(&format!(
                "SELECT id FROM clips WHERE original_name LIKE '%_{n}_D.MP4'"
            ))
            .fetch_one(db.pool())
            .await
            .unwrap()
        }
    };
    let (dlog, slow, hlg) = (id("0002").await, id("0012").await, id("0003").await);
    sqlx::query(
        "INSERT INTO segments (clip_id, idx, t0, t1, kind, caption, notable, pipeline_version)
         VALUES (?1, 0, 0.0, 1.0, 'shot', 'Boats in the harbour', 1, 'v')",
    )
    .bind(dlog)
    .execute(db.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO transcript_lines (clip_id, t0, t1, text, low_conf, pipeline_version)
         VALUES (?1, 0.0, 0.5, 'There they are', 0, 'v')",
    )
    .bind(dlog)
    .execute(db.pool())
    .await
    .unwrap();
    let (seq, _) = sequences::create_sequence(&db, "Bridge test", None, Actor::Mcp)
        .await
        .unwrap();
    sequences::add_items(
        &db,
        seq,
        &[
            NewItem {
                clip_id: dlog,
                ..Default::default()
            },
            NewItem {
                clip_id: slow,
                t0: Some(1.0),
                t1: Some(2.0),
                note: None,
            },
            NewItem {
                clip_id: hlg,
                ..Default::default()
            },
        ],
        None,
        Actor::Mcp,
    )
    .await
    .unwrap();
    Some((dir, db, lib, seq, py))
}

fn interp(
    py: &std::path::Path,
    log: &std::path::Path,
    mode: &str,
) -> Vec<(PathBuf, Vec<(String, String)>)> {
    vec![(
        py.to_owned(),
        vec![
            (
                "PYTHONPATH".into(),
                mock_dir().to_string_lossy().into_owned(),
            ),
            (
                "FAKE_RESOLVE_LOG".into(),
                log.to_string_lossy().into_owned(),
            ),
            ("FAKE_RESOLVE_MODE".into(), mode.into()),
        ],
    )]
}

#[tokio::test]
async fn bridge_builds_a_new_project() {
    let Some((dir, db, lib, seq, py)) = setup().await else {
        return;
    };
    let ed = Editor::new(db.clone(), lib.clone(), dir.path().join("cfg"));
    let t = ed
        .timeline(seq, &TimelineOptions::with_markers())
        .await
        .unwrap();
    let luts = ed.luts();
    assert!(luts.contains_key("dlog"));
    let plan = resolve::plan(&t, &luts, "Dailies bridge test", ColorMode::Lut, None, true);
    assert_eq!(plan["fps"], "29.97");
    assert_eq!(plan["start_timecode"], "01:00:00:00");
    assert_eq!(plan["markers"].as_array().unwrap().len(), 2);
    let log = dir.path().join("resolve-log.json");
    let r = resolve::run_script(
        &interp(&py, &log, ""),
        &dir.path().join("work"),
        &plan,
        Duration::from_secs(60),
    )
    .await
    .unwrap();
    eprintln!("bridge: {r}");
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(r["previous_project"], "Pocket 4P Grade Test");
    assert_eq!(
        (r["imported"].as_i64(), r["placed"].as_i64()),
        (Some(3), Some(3))
    );
    assert_eq!(r["luts"], 1, "only the D-Log clip gets a LUT");
    assert_eq!(r["markers"], 2);
    assert_eq!(r["timeline_items"], 3);
    assert_eq!(r["saved"], true);
    assert_eq!(r["cleanup"], json!({"closed": true, "deleted": true}));
    // Exact frames: the items sit back to back from 01:00:00:00 (frame 108000 at 29.97
    // NDF), each source range as the timeline computed it.
    let items = r["items"].as_array().unwrap();
    for (k, it) in t.items.iter().enumerate() {
        assert_eq!(items[k]["start"], t.start_frame + it.rec_in, "{k}");
        assert_eq!(items[k]["left_offset"], it.src_in);
        assert_eq!(items[k]["duration"], it.src_out - it.src_in);
    }
    let calls: Value = serde_json::from_str(&std::fs::read_to_string(&log).unwrap()).unwrap();
    let calls: Vec<String> = calls["calls"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            c.as_array()
                .unwrap()
                .iter()
                .map(|x| x.as_str().unwrap())
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect();
    eprintln!("{calls:#?}");
    assert!(calls.contains(&"SetSetting timelineFrameRate 29.97".to_owned()));
    assert!(calls.contains(&"SetSetting timelineDropFrameTimecode 0".to_owned()));
    assert!(
        calls
            .iter()
            .any(|c| c.starts_with("SetLUT DJI_20261125075231_0002_D.MP4 1 DJI_D-Log"))
    );
    // The slow-motion clip has no audio track: video only.
    assert!(
        calls
            .iter()
            .any(|c| c.starts_with("Append DJI_20261125083101_0012_D.MP4") && c.ends_with(" 1"))
    );
    // Only the new project was created, saved, closed and deleted; nothing else.
    for c in &calls {
        if let Some(p) = c
            .strip_prefix("CreateProject ")
            .or_else(|| c.strip_prefix("DeleteProject "))
            .or_else(|| c.strip_prefix("SaveProject "))
            .or_else(|| c.strip_prefix("CloseProject "))
        {
            assert_eq!(p, "Dailies bridge test", "{c}");
        }
    }

    // A name that already exists is refused, before anything is created.
    std::fs::write(log.with_extension("json.name"), "Dailies bridge test").unwrap();
    let r = resolve::run_script(
        &interp(&py, &log, "existing"),
        &dir.path().join("work2"),
        &plan,
        Duration::from_secs(60),
    )
    .await
    .unwrap();
    assert_eq!(r["error"], "project_exists", "{r}");
}

#[tokio::test]
async fn unreachable_resolve_falls_back_to_fcpxml() {
    let Some((dir, db, lib, seq, py)) = setup().await else {
        return;
    };
    // The configured interpreter is the only one tried, so the real Resolve is never asked.
    let cfg = dir.path().join("cfg");
    std::fs::create_dir_all(&cfg).unwrap();
    // `python` from PATH as an absolute path.
    let which = std::process::Command::new(&py)
        .args(["-c", "import sys; print(sys.executable)"])
        .output()
        .unwrap();
    let exe = String::from_utf8_lossy(&which.stdout).trim().to_owned();
    std::fs::write(
        cfg.join("config.toml"),
        format!(
            "library_root = {:?}\n[edit]\nresolve_python = {:?}\nresolve_modules = {:?}\nexport_dir = {:?}\n",
            lib.root().to_str().unwrap(),
            exe,
            mock_dir().to_str().unwrap(),
            dir.path().join("exports").to_str().unwrap(),
        ),
    )
    .unwrap();
    // SAFETY: set before any thread of this test reads the environment for it.
    unsafe { std::env::set_var("FAKE_RESOLVE_MODE", "down") };
    let ed = Editor::new(db.clone(), lib.clone(), cfg);
    let o = ed
        .send_to_resolve(&ResolveRequest {
            sequence_id: seq,
            project_name: Some("Dailies bridge test".into()),
            color: ColorMode::Lut,
            cleanup: true,
        })
        .await
        .unwrap();
    assert_eq!(o.state, "done", "{o:?}");
    assert_eq!(o.detail["fallback"], "fcpxml");
    assert_eq!(o.detail["resolve"]["error"], "not_reachable");
    let p = PathBuf::from(o.path.unwrap());
    assert!(p.is_file() && p.extension().unwrap() == "fcpxml");
    assert!(p.starts_with(dir.path().join("exports")));
}
