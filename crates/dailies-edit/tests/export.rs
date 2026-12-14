//! P11-T2/T4 on a temp library: sequences exported as FCPXML, OTIO and EDL (structure,
//! exact frame ranges, timecode, colour tagging, markers, original media referenced and
//! rehydrated first when evicted), and the quick render (crossfades, music, captions, LUT,
//! AMF or libx264).
//!
//! - `fake_card_*`: the synthetic fake card (no camera timecode; 29.97, slow motion, D-Log,
//!   HLG). Needs ffmpeg/ffprobe/ExifTool; skips without.
//! - `real_card_*` (`DAILIES_FIXTURES`): the real card: 23.976 non-drop, 29.97 drop-frame
//!   and slow-motion (59.94 DF timecode) clips, a portrait clip, 4K renders.
//! - When `target/otio-venv` exists (`python -m venv target/otio-venv` + `pip install
//!   opentimelineio otio-fcpx-xml-adapter otio-cmx3600-adapter`), every export is also
//!   loaded with OpenTimelineIO (`tests/otio_check.py`) and compared.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use dailies_core::audit::Actor;
use dailies_core::sequences::{self, NewItem};
use dailies_core::sidecar::{self, Sidecar, exiftool::ExifTool};
use dailies_core::{Config, Db, Library};
use dailies_edit::rate::{Rate, TcFormat};
use dailies_edit::{
    Editor, ExportRequest, Format, Rehydrate, RehydrateSummary, RenderRequest, Source,
    TimelineOptions,
};
use dailies_ingest::copy::Faults;
use dailies_ingest::source::DjiPocket4Pro;
use dailies_ingest::timing::Zone;
use dailies_ingest::{IngestSettings, Ingestor, Tools, VolumeInfo};
use serde_json::Value;

fn fake_card() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../dailies-ingest/tests/fixtures/fake-card")
}

fn tools() -> Option<(Tools, PathBuf, PathBuf)> {
    let cfg = Config::default();
    let et = sidecar::locate(Sidecar::ExifTool, &cfg).ok()?;
    let fp = sidecar::locate(Sidecar::Ffprobe, &cfg).ok()?;
    let fm = sidecar::locate(Sidecar::Ffmpeg, &cfg).ok()?;
    Some((
        Tools {
            exiftool: Arc::new(ExifTool::new(et)),
            ffprobe: fp.clone(),
            ffmpeg: Some(fm.clone()),
        },
        fm,
        fp,
    ))
}

struct Env {
    dir: tempfile::TempDir,
    lib: Library,
    db: Db,
    ed: Editor,
    ffmpeg: PathBuf,
    ffprobe: PathBuf,
}

impl Env {
    fn out(&self) -> PathBuf {
        self.dir.path().join("out")
    }
}

/// A 2-point LUT named like DJI's, so the profile → LUT lookup finds it.
fn write_lut(lib: &Library, name: &str) {
    let mut s = String::from("TITLE \"test\"\nLUT_3D_SIZE 2\n");
    for b in 0..2 {
        for g in 0..2 {
            for r in 0..2 {
                s.push_str(&format!("{r} {g} {b}\n"));
            }
        }
    }
    std::fs::write(lib.luts_dir().join(name), s).unwrap();
}

async fn env(card: &Path, extra_config: &str) -> Option<Env> {
    let (tools, ffmpeg, ffprobe) = tools().or_else(|| {
        eprintln!("exiftool/ffprobe/ffmpeg not found; skipping");
        None
    })?;
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::new(dir.path().join("lib"));
    lib.create_tree().unwrap();
    let cfg_dir = dir.path().join("cfg");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::write(
        cfg_dir.join("config.toml"),
        format!(
            "library_root = {:?}\n{extra_config}",
            lib.root().to_str().unwrap()
        ),
    )
    .unwrap();
    write_lut(&lib, "DJI_D-Log_to_Rec.709_V2.0.cube");
    write_lut(&lib, "DJI_D-Log2_to_Rec.709_V1.0_size65.cube");
    let db = Db::open(&lib).await.unwrap();
    let (tx, _rx) = tokio::sync::broadcast::channel(4096);
    let ing = Ingestor {
        db: db.clone(),
        library: lib.clone(),
        tools,
        settings: IngestSettings {
            zone: Zone::parse("America/Los_Angeles").unwrap(),
            ..Default::default()
        },
        faults: Arc::new(Faults::default()),
        events: tx,
    };
    let v = VolumeInfo {
        root: card.to_owned(),
        label: Some("Pocket4P".into()),
        serial: Some("31E1D9D7".into()),
        filesystem: Some("exFAT".into()),
    };
    let s = ing.ingest(&v, &DjiPocket4Pro, &|_| {}).await.unwrap();
    assert_eq!(s.state, "done");
    let ed = Editor::new(db.clone(), lib.clone(), cfg_dir);
    Some(Env {
        dir,
        lib,
        db,
        ed,
        ffmpeg,
        ffprobe,
    })
}

async fn clip(db: &Db, n: &str) -> i64 {
    sqlx::query_scalar(&format!(
        "SELECT id FROM clips WHERE original_name LIKE '%_{n}_D.MP4'"
    ))
    .fetch_one(db.pool())
    .await
    .unwrap()
}

/// FCPXML rational time `a/bs` or `as` → (num, den).
fn rat(s: &str) -> (i64, i64) {
    let s = s.trim_end_matches('s');
    match s.split_once('/') {
        Some((a, b)) => (a.parse().unwrap(), b.parse().unwrap()),
        None => (s.parse().unwrap(), 1),
    }
}

fn rat_eq(a: (i64, i64), b: (i64, i64)) -> bool {
    a.0 as i128 * b.1 as i128 == b.0 as i128 * a.1 as i128
}

fn rat_add(a: (i64, i64), b: (i64, i64)) -> (i64, i64) {
    fn gcd(a: i128, b: i128) -> i128 {
        if b == 0 { a.abs() } else { gcd(b, a % b) }
    }
    let (n, d) = (
        a.0 as i128 * b.1 as i128 + b.0 as i128 * a.1 as i128,
        a.1 as i128 * b.1 as i128,
    );
    let g = gcd(n, d).max(1);
    ((n / g) as i64, (d / g) as i64)
}

/// What an FCPXML says per spine clip: (asset src URL, offset, start, duration, format
/// frame duration, keywords, markers).
#[derive(Debug)]
struct FcpClip {
    src: String,
    offset: (i64, i64),
    start: (i64, i64),
    duration: (i64, i64),
    asset_start: (i64, i64),
    frame: (i64, i64),
    keyword: String,
    markers: usize,
    tc_format: String,
}

fn parse_fcpxml(text: &str) -> (Value, Vec<FcpClip>) {
    let doc = roxmltree::Document::parse_with_options(
        text,
        roxmltree::ParsingOptions {
            allow_dtd: true,
            ..Default::default()
        },
    )
    .expect("well-formed FCPXML");
    let root = doc.root_element();
    assert_eq!(root.tag_name().name(), "fcpxml");
    assert_eq!(root.attribute("version"), Some("1.10"));
    let res = root
        .children()
        .find(|n| n.has_tag_name("resources"))
        .unwrap();
    let formats: BTreeMap<&str, roxmltree::Node> = res
        .children()
        .filter(|n| n.has_tag_name("format"))
        .map(|n| (n.attribute("id").unwrap(), n))
        .collect();
    let assets: BTreeMap<&str, roxmltree::Node> = res
        .children()
        .filter(|n| n.has_tag_name("asset"))
        .map(|n| (n.attribute("id").unwrap(), n))
        .collect();
    // Structure the DTD requires: library > event > project > sequence > spine.
    let seq = root
        .descendants()
        .find(|n| n.has_tag_name("sequence"))
        .unwrap();
    assert!(formats.contains_key(seq.attribute("format").unwrap()));
    let spine = seq.children().find(|n| n.has_tag_name("spine")).unwrap();
    let mut out = Vec::new();
    for c in spine.children().filter(|n| n.is_element()) {
        assert_eq!(c.tag_name().name(), "asset-clip");
        let a = assets[c.attribute("ref").unwrap()];
        let f = formats[c.attribute("format").unwrap()];
        assert_eq!(a.attribute("format"), c.attribute("format"));
        let rep = a.children().find(|n| n.has_tag_name("media-rep")).unwrap();
        assert_eq!(rep.attribute("kind"), Some("original-media"));
        // Element order inside asset-clip: note first, then markers/keywords.
        let kids: Vec<&str> = c
            .children()
            .filter(|n| n.is_element())
            .map(|n| n.tag_name().name())
            .collect();
        assert_eq!(kids[0], "note", "{kids:?}");
        out.push(FcpClip {
            src: rep.attribute("src").unwrap().to_owned(),
            offset: rat(c.attribute("offset").unwrap()),
            start: rat(c.attribute("start").unwrap()),
            duration: rat(c.attribute("duration").unwrap()),
            asset_start: rat(a.attribute("start").unwrap()),
            frame: rat(f.attribute("frameDuration").unwrap()),
            keyword: c
                .children()
                .find(|n| n.has_tag_name("keyword"))
                .and_then(|n| n.attribute("value"))
                .unwrap_or_default()
                .to_owned(),
            markers: c
                .children()
                .filter(|n| n.has_tag_name("marker") || n.has_tag_name("chapter-marker"))
                .count(),
            tc_format: c.attribute("tcFormat").unwrap_or_default().to_owned(),
        });
    }
    let info = serde_json::json!({
        "tc_start": seq.attribute("tcStart"),
        "tc_format": seq.attribute("tcFormat"),
        "duration": seq.attribute("duration"),
        "seq_frame": formats[seq.attribute("format").unwrap()].attribute("frameDuration"),
    });
    (info, out)
}

/// A rational is a whole number of frames of `frame` (`frame` = (num, den) seconds).
fn whole_frames(t: (i64, i64), frame: (i64, i64)) -> bool {
    (t.0 as i128 * frame.1 as i128) % (t.1 as i128 * frame.0 as i128) == 0
}

fn otio_python() -> Option<PathBuf> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/otio-venv");
    [root.join("Scripts/python.exe"), root.join("bin/python")]
        .into_iter()
        .find(|p| p.is_file())
}

/// Load an export with OpenTimelineIO (if the venv exists).
fn otio_load(path: &Path, edl_rate: Option<f64>) -> Option<Value> {
    let py = otio_python()?;
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/otio_check.py");
    let mut cmd = std::process::Command::new(py);
    cmd.arg("-I").arg(script).arg(path);
    if let Some(r) = edl_rate {
        cmd.arg(r.to_string());
    }
    let o = cmd.output().unwrap();
    assert!(
        o.status.success(),
        "OTIO could not load {}: {}",
        path.display(),
        String::from_utf8_lossy(&o.stderr)
    );
    Some(serde_json::from_slice(&o.stdout).unwrap())
}

/// Every check that doesn't depend on the card: the three exports of `seq` agree with the
/// timeline, reference existing originals, and load in OpenTimelineIO.
async fn check_exports(e: &Env, seq: i64) -> dailies_edit::Timeline {
    let t =
        e.ed.timeline(seq, &TimelineOptions::with_markers())
            .await
            .unwrap();
    let mut paths = BTreeMap::new();
    for f in [Format::Fcpxml, Format::Otio, Format::Edl] {
        let mut req = ExportRequest::new(seq, f);
        req.out_dir = Some(e.out());
        let o = e.ed.export(&req).await.unwrap();
        assert_eq!(o.state, "done", "{o:?}");
        let p = PathBuf::from(o.path.clone().unwrap());
        assert!(p.starts_with(e.out()) && p.is_file());
        assert_eq!(o.detail["items"], t.items.len());
        paths.insert(f.as_str(), p);
    }
    // FCPXML: contiguous spine on the sequence's frame grid, clip starts at the camera's
    // timecode + source in, the original's URL.
    let (info, clips) = parse_fcpxml(&std::fs::read_to_string(&paths["fcpxml"]).unwrap());
    assert_eq!(clips.len(), t.items.len());
    let seq_frame = rat(info["seq_frame"].as_str().unwrap());
    assert!(rat_eq(seq_frame, (t.rate.den as i64, t.rate.num as i64)));
    assert_eq!(info["tc_format"], if t.drop { "DF" } else { "NDF" });
    let mut at = rat(info["tc_start"].as_str().unwrap());
    assert!(rat_eq(
        at,
        (t.start_frame * t.rate.den as i64, t.rate.num as i64)
    ));
    for (c, it) in clips.iter().zip(&t.items) {
        let ec = t.clip(it);
        assert!(rat_eq(c.offset, at), "{c:?}");
        assert!(whole_frames(c.offset, seq_frame) && whole_frames(c.duration, seq_frame));
        assert!(whole_frames(c.start, c.frame), "{c:?}");
        assert!(rat_eq(
            c.start,
            rat_add(
                c.asset_start,
                (it.src_in * ec.rate.den as i64, ec.rate.num as i64)
            )
        ));
        assert_eq!(c.src, ec.url());
        assert!(ec.path.is_file(), "the original is on disk");
        assert_eq!(c.keyword, ec.profile_label());
        assert_eq!(c.tc_format, if ec.tc_drop { "DF" } else { "NDF" });
        assert_eq!(c.markers, it.markers.len());
        at = rat_add(at, c.duration);
    }
    // OTIO: same ranges, media and colour metadata.
    let otio: Value =
        serde_json::from_str(&std::fs::read_to_string(&paths["otio"]).unwrap()).unwrap();
    assert_eq!(otio["OTIO_SCHEMA"], "Timeline.1");
    let v = &otio["tracks"]["children"][0]["children"];
    for (k, it) in t.items.iter().enumerate() {
        let ec = t.clip(it);
        let sr = &v[k]["source_range"];
        assert_eq!(
            sr["start_time"]["value"],
            (ec.start_frame + it.src_in) as f64
        );
        assert_eq!(sr["duration"]["value"], (it.src_out - it.src_in) as f64);
        assert_eq!(
            v[k]["media_references"]["DEFAULT_MEDIA"]["target_url"],
            ec.url()
        );
        assert_eq!(
            v[k]["metadata"]["dailies"]["color"]["color_profile"],
            ec.profile
        );
    }
    // EDL: one event per item, record timecode contiguous from 01:00:00:00.
    let edl = std::fs::read_to_string(&paths["edl"]).unwrap();
    assert!(edl.contains(if t.drop {
        "FCM: DROP FRAME"
    } else {
        "FCM: NON-DROP FRAME"
    }));
    let fmt = t.tc_format();
    let events: Vec<Vec<&str>> = edl
        .lines()
        .filter(|l| l.len() > 3 && l[..3].chars().all(|c| c.is_ascii_digit()))
        .map(|l| l.split_whitespace().collect())
        .collect();
    assert_eq!(events.len(), t.items.len());
    for (ev, it) in events.iter().zip(&t.items) {
        let ec = t.clip(it);
        if ec.rate == t.rate {
            assert_eq!(
                ev[ev.len() - 4],
                ec.tc_format().format(ec.start_frame + it.src_in)
            );
        } else {
            let a = ec.rate.convert(ec.start_frame + it.src_in, t.rate);
            assert_eq!(ev[ev.len() - 4], fmt.format(a));
            assert_eq!(ev[ev.len() - 3], fmt.format(a + it.rec_out - it.rec_in));
        }
        assert_eq!(ev[ev.len() - 2], fmt.format(t.start_frame + it.rec_in));
        assert_eq!(ev[ev.len() - 1], fmt.format(t.start_frame + it.rec_out));
    }
    // OpenTimelineIO reads all three back to the same clips.
    if let Some(o) = otio_load(&paths["otio"], None) {
        let f = otio_load(&paths["fcpxml"], None).unwrap();
        let d = otio_load(&paths["edl"], Some(t.rate.fps())).unwrap();
        eprintln!("OTIO read: otio {o}\n fcpxml {f}\n edl {d}");
        assert_eq!(f["clips"].as_array().unwrap().len(), t.items.len());
        for (k, it) in t.items.iter().enumerate() {
            let ec = t.clip(it);
            let len_s = ec.rate.secs(it.src_out - it.src_in);
            let c = &o["clips"][k];
            assert!(
                (c["duration_s"].as_f64().unwrap() - len_s).abs() < 0.01,
                "otio {k}: {c}"
            );
            assert_eq!(c["url"], ec.url(), "otio {k}");
            let start_s = c["start"].as_f64().unwrap() / c["rate"].as_f64().unwrap();
            assert!(
                (start_s - ec.rate.secs(ec.start_frame + it.src_in)).abs() < 0.01,
                "otio {k}"
            );
            // OTIO's FCPXML adapter reads FCPXML 1.8-style files: it rounds 29.97 down to an
            // integer rate and doesn't follow 1.9+ `media-rep`, so only the clips, their
            // order and lengths (within that rounding) are compared.
            // (It also regroups clips of different formats, so match by name.)
            let c = f["clips"]
                .as_array()
                .unwrap()
                .iter()
                .find(|c| c["name"] == ec.stem())
                .unwrap_or_else(|| panic!("fcpxml: {} missing", ec.stem()));
            assert!(
                (c["duration_s"].as_f64().unwrap() - len_s).abs() <= len_s * 0.05 + 0.04,
                "fcpxml {k}: {c}"
            );
            // The EDL keeps source timecode (as frames at the EDL rate).
            let c = &d["clips"][k];
            let rec_s = t.rate.secs(it.rec_out - it.rec_in);
            assert!(
                (c["duration_s"].as_f64().unwrap() - rec_s).abs() < 0.05,
                "edl {k}: {c}"
            );
            if ec.rate == t.rate && ec.tc_drop == t.drop {
                assert_eq!(
                    c["start_tc"].as_str().unwrap().replace(';', ":"),
                    ec.tc_format()
                        .format(ec.start_frame + it.src_in)
                        .replace(';', ":"),
                    "edl {k}"
                );
            }
        }
        assert_eq!(
            o["markers"].as_i64().unwrap() as usize,
            t.items.iter().map(|i| i.markers.len()).sum::<usize>()
        );
    } else {
        eprintln!("target/otio-venv not found: OpenTimelineIO load skipped");
    }
    t
}

/// Rehydrate stand-in: puts files stashed by `evict` back, like the backup would.
struct FakeRehydrate {
    db: Db,
    stash: PathBuf,
    lib: Library,
}

#[async_trait]
impl Rehydrate for FakeRehydrate {
    async fn rehydrate(&self, clips: &[i64]) -> anyhow::Result<RehydrateSummary> {
        let mut s = RehydrateSummary::default();
        for &c in clips {
            let rows: Vec<(i64, String)> = sqlx::query_as(
                "SELECT id, path FROM clip_files WHERE clip_id = ?1 AND local_state = 'evicted'",
            )
            .bind(c)
            .fetch_all(self.db.pool())
            .await?;
            for (id, rel) in rows {
                let dst = self.lib.join_relative(&rel)?;
                let size = std::fs::metadata(self.stash.join(id.to_string()))?.len();
                std::fs::rename(self.stash.join(id.to_string()), &dst)?;
                sqlx::query("UPDATE clip_files SET local_state = 'present' WHERE id = ?1")
                    .bind(id)
                    .execute(self.db.pool())
                    .await?;
                s.files += 1;
                s.bytes += size;
            }
            s.clips.push(c);
        }
        Ok(s)
    }
}

/// Evict a clip's card files by hand (test DB: the guard trigger needs a real backup).
async fn evict(e: &Env, clip: i64, stash: &Path) {
    std::fs::create_dir_all(stash).unwrap();
    sqlx::query("DROP TRIGGER IF EXISTS clip_files_evict_guard")
        .execute(e.db.pool())
        .await
        .unwrap();
    let rows: Vec<(i64, String)> = sqlx::query_as(
        "SELECT id, path FROM clip_files WHERE clip_id = ?1 AND role IN ('original', 'lrf', 'aac')",
    )
    .bind(clip)
    .fetch_all(e.db.pool())
    .await
    .unwrap();
    for (id, rel) in rows {
        std::fs::rename(
            e.lib.join_relative(&rel).unwrap(),
            stash.join(id.to_string()),
        )
        .unwrap();
        sqlx::query("UPDATE clip_files SET local_state = 'evicted' WHERE id = ?1")
            .bind(id)
            .execute(e.db.pool())
            .await
            .unwrap();
    }
}

async fn add_text(db: &Db, clip: i64) {
    sqlx::query(
        "INSERT INTO transcript_lines (clip_id, t0, t1, text, low_conf, pipeline_version)
         VALUES (?1, 0.3, 0.8, 'Look at the boats!', 0, 'v')",
    )
    .bind(clip)
    .execute(db.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO segments (clip_id, idx, t0, t1, kind, caption, notable, pipeline_version)
         VALUES (?1, 0, 0.0, 1.0, 'shot', 'A harbour with fishing boats', 1, 'v')",
    )
    .bind(clip)
    .execute(db.pool())
    .await
    .unwrap();
}

#[tokio::test]
async fn fake_card_exports_and_rehydrate() {
    let Some(mut e) = env(&fake_card(), "").await else {
        return;
    };
    let (dlog, slow, hlg) = (
        clip(&e.db, "0002").await,
        clip(&e.db, "0012").await,
        clip(&e.db, "0003").await,
    );
    add_text(&e.db, dlog).await;
    let (seq, _) = sequences::create_sequence(&e.db, "Harbour & boats: \"test\"", None, Actor::Mcp)
        .await
        .unwrap();
    sequences::add_items(
        &e.db,
        seq,
        &[
            NewItem {
                clip_id: dlog,
                t0: Some(0.2),
                t1: Some(0.9),
                note: Some("open <here>".into()),
            },
            NewItem {
                clip_id: slow,
                t0: Some(1.0),
                t1: Some(3.0),
                note: None,
            },
            NewItem {
                clip_id: hlg,
                t0: None,
                t1: None,
                note: None,
            },
        ],
        None,
        Actor::Mcp,
    )
    .await
    .unwrap();
    let t = check_exports(&e, seq).await;
    // The fake card is 29.97 without a timecode track: media starts at 0, NDF.
    assert_eq!(t.rate, Rate::new(30000, 1001));
    assert!(!t.drop);
    assert_eq!(
        t.start_frame,
        TcFormat::for_rate(t.rate, false)
            .parse("01:00:00:00")
            .unwrap()
    );
    assert!(t.clips.iter().all(|c| c.start_frame == 0));
    // 0.2 s → frame 6 at 29.97; 0.9 s → frame 27.
    assert_eq!((t.items[0].src_in, t.items[0].src_out), (6, 27));
    assert_eq!(t.items[0].markers.len(), 2, "caption + transcript line");
    assert!(t.items[0].markers.iter().any(|m| m.notable));
    assert!(
        !t.clip(&t.items[1]).has_audio,
        "slow motion has no audio track"
    );
    assert_eq!(t.clip(&t.items[2]).profile, "hlg");
    // Colour: the D-Log clip names its LUT; HLG is tagged Rec.2020 HLG.
    let x = std::fs::read_to_string(
        e.out()
            .read_dir()
            .unwrap()
            .flatten()
            .find(|f| f.path().extension().is_some_and(|x| x == "fcpxml"))
            .unwrap()
            .path(),
    )
    .unwrap();
    assert!(
        x.contains("apply LUT DJI_D-Log_to_Rec.709_V2.0.cube"),
        "{x}"
    );
    assert!(x.contains("9-18-9 (Rec. 2020 HLG)"));
    assert!(x.contains("slow motion"), "{x}");
    assert!(x.contains("open &lt;here&gt;"));
    // A second export never overwrites the first.
    let mut req = ExportRequest::new(seq, Format::Edl);
    req.out_dir = Some(e.out());
    let o = e.ed.export(&req).await.unwrap();
    assert!(o.path.unwrap().ends_with("(2).edl"));
    // A relative out_dir is refused.
    let mut bad = ExportRequest::new(seq, Format::Edl);
    bad.out_dir = Some("relative/dir".into());
    assert!(
        e.ed.export(&bad)
            .await
            .unwrap()
            .error
            .unwrap()
            .contains("absolute")
    );

    // Evicted original: refused without a backup, rehydrated first with one.
    let stash = e.dir.path().join("remote");
    evict(&e, hlg, &stash).await;
    let mut req = ExportRequest::new(seq, Format::Fcpxml);
    req.out_dir = Some(e.out());
    let o = e.ed.export(&req).await.unwrap();
    assert_eq!(o.state, "failed");
    assert!(o.error.unwrap().contains("only in the backup"));
    e.ed = e.ed.clone().with_rehydrate(Arc::new(FakeRehydrate {
        db: e.db.clone(),
        stash: stash.clone(),
        lib: e.lib.clone(),
    }));
    let o = e.ed.export(&req).await.unwrap();
    assert_eq!(o.state, "done", "{o:?}");
    assert_eq!(o.detail["rehydrated_clips"], serde_json::json!([hlg]));
    let state: String = sqlx::query_scalar(
        "SELECT local_state FROM clip_files WHERE clip_id = ?1 AND role = 'original'",
    )
    .bind(hlg)
    .fetch_one(e.db.pool())
    .await
    .unwrap();
    assert_eq!(state, "present");
    // Outputs are listed newest first with their sequence.
    let outs = e.ed.outputs(Some(seq), 10).await.unwrap();
    assert_eq!(outs[0].state, "done");
    assert_eq!(outs.len(), 7);
}

fn probe(ffprobe: &Path, f: &Path) -> Value {
    let o = std::process::Command::new(ffprobe)
        .args([
            "-v",
            "error",
            "-show_streams",
            "-show_format",
            "-of",
            "json",
        ])
        .arg(f)
        .output()
        .unwrap();
    serde_json::from_slice(&o.stdout).unwrap()
}

#[tokio::test]
async fn fake_card_quick_render() {
    let Some(e) = env(&fake_card(), "").await else {
        return;
    };
    let (dlog, slow, hlg) = (
        clip(&e.db, "0002").await,
        clip(&e.db, "0012").await,
        clip(&e.db, "0003").await,
    );
    add_text(&e.db, dlog).await;
    let (seq, _) = sequences::create_sequence(&e.db, "Render test", None, Actor::Ui)
        .await
        .unwrap();
    sequences::add_items(
        &e.db,
        seq,
        &[
            NewItem {
                clip_id: dlog,
                ..Default::default()
            },
            NewItem {
                clip_id: slow,
                t0: Some(0.5),
                t1: Some(2.5),
                note: None,
            },
            NewItem {
                clip_id: hlg,
                ..Default::default()
            },
        ],
        None,
        Actor::Ui,
    )
    .await
    .unwrap();
    let music = e.dir.path().join("music.m4a");
    let st = std::process::Command::new(&e.ffmpeg)
        .args([
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "sine=f=220:d=2:sample_rate=44100",
            "-c:a",
            "aac",
        ])
        .arg(&music)
        .status()
        .unwrap();
    assert!(st.success());
    let mut req = RenderRequest::new(seq);
    req.out_dir = Some(e.out());
    req.height = 360;
    req.crossfade_s = 0.3;
    req.captions = true;
    req.music = Some(music);
    let o = e.ed.render(&req).await.unwrap();
    assert_eq!(o.state, "done", "{o:?}");
    let path = PathBuf::from(o.path.clone().unwrap());
    let p = probe(&e.ffprobe, &path);
    let v = p["streams"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["codec_type"] == "video")
        .unwrap();
    assert_eq!(v["codec_name"], "h264");
    assert_eq!(
        (v["width"].as_i64(), v["height"].as_i64()),
        (Some(640), Some(360))
    );
    assert_eq!(v["color_primaries"], "bt709");
    assert!(
        p["streams"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["codec_type"] == "audio")
    );
    let dur: f64 = p["format"]["duration"].as_str().unwrap().parse().unwrap();
    let want = o.detail["output_duration_s"].as_f64().unwrap();
    // 1 + 2 + 1 s minus two 0.3 s crossfades = 3.4 s.
    assert!((want - 3.4).abs() < 0.1, "{want}");
    assert!((dur - want).abs() < 0.2, "{dur} vs {want}");
    assert_eq!(o.detail["captions"], 1);
    eprintln!("render: {}", o.detail);
    // Straight cuts with the software encoder.
    std::fs::write(
        e.ed.config_dir.join("config.toml"),
        format!(
            "library_root = {:?}\n[edit]\nrender_encoder = \"software\"\n",
            e.lib.root().to_str().unwrap()
        ),
    )
    .unwrap();
    let mut req = RenderRequest::new(seq);
    req.out_dir = Some(e.out());
    req.height = 360;
    let o = e.ed.render(&req).await.unwrap();
    assert_eq!(o.state, "done", "{o:?}");
    assert_eq!(o.detail["encoder"], "libx264");
    assert!((o.detail["output_duration_s"].as_f64().unwrap() - 4.0).abs() < 0.1);
    assert_ne!(o.path, None);
    // A draft needs proxies: refused clearly when they don't exist yet.
    let mut req = RenderRequest::new(seq);
    req.source = Source::Draft;
    req.out_dir = Some(e.out());
    let o = e.ed.render(&req).await.unwrap();
    assert_eq!(o.state, "failed");
    assert!(o.error.unwrap().contains("no proxy yet"));
}

fn real_card() -> Option<PathBuf> {
    let root = std::env::var_os("DAILIES_FIXTURES")?;
    std::fs::read_dir(&root)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .find(|p| p.join("DCIM").is_dir())
}

#[tokio::test]
async fn real_card_exports_and_render() {
    let Some(card) = real_card() else {
        eprintln!("DAILIES_FIXTURES not set; skipping");
        return;
    };
    let Some(e) = env(&card, "").await else {
        return;
    };
    let ids: BTreeMap<&str, i64> = {
        let mut m = BTreeMap::new();
        for n in ["0002", "0006", "0011", "0012", "0014", "0015", "0017"] {
            m.insert(n, clip(&e.db, n).await);
        }
        m
    };
    let (seq, _) = sequences::create_sequence(&e.db, "Real card", None, Actor::Mcp)
        .await
        .unwrap();
    sequences::add_items(
        &e.db,
        seq,
        &[
            NewItem {
                clip_id: ids["0002"],
                t0: Some(1.0),
                t1: Some(4.0),
                note: None,
            },
            NewItem {
                clip_id: ids["0006"],
                t0: Some(0.0),
                t1: Some(2.5),
                note: None,
            },
            NewItem {
                clip_id: ids["0011"],
                t0: Some(10.0),
                t1: Some(14.0),
                note: None,
            },
            NewItem {
                clip_id: ids["0012"],
                t0: Some(2.0),
                t1: Some(5.0),
                note: None,
            },
            NewItem {
                clip_id: ids["0014"],
                t0: Some(0.5),
                t1: Some(3.5),
                note: None,
            },
            NewItem {
                clip_id: ids["0015"],
                t0: Some(0.0),
                t1: Some(2.0),
                note: None,
            },
            NewItem {
                clip_id: ids["0017"],
                t0: Some(1.0),
                t1: Some(4.0),
                note: None,
            },
        ],
        None,
        Actor::Mcp,
    )
    .await
    .unwrap();
    let t = check_exports(&e, seq).await;
    for it in &t.items {
        let c = t.clip(it);
        eprintln!(
            "{}: {} fps, tc {:?} (rate {}, {}), start frame {}, src {}..{}, rec {}..{}, {}",
            c.name,
            c.rate.label(),
            c.timecode,
            c.tc_rate.label(),
            if c.tc_drop { "DF" } else { "NDF" },
            c.start_frame,
            it.src_in,
            it.src_out,
            it.rec_in,
            it.rec_out,
            c.profile
        );
    }
    let by = |n: &str| t.clips.iter().find(|c| c.clip_id == ids[n]).unwrap();
    // The camera's timecode, as ffprobe reads it (docs/findings/footage.md).
    assert_eq!(by("0002").rate, Rate::new(24000, 1001));
    assert!(!by("0002").tc_drop);
    assert_eq!(
        by("0002").tc_format().format(by("0002").start_frame),
        "14:32:04:08"
    );
    assert_eq!(by("0014").rate, Rate::new(30000, 1001));
    assert!(by("0014").tc_drop);
    assert_eq!(
        by("0014").tc_format().format(by("0014").start_frame),
        "15:12:00;27"
    );
    // Slow motion: a 29.97 file whose timecode track runs at 59.94 DF.
    let s = by("0011");
    assert_eq!(
        (s.rate, s.tc_rate),
        (Rate::new(30000, 1001), Rate::new(60000, 1001))
    );
    assert_eq!(s.tc_format().format(s.start_frame), "15:10:02;24");
    assert_eq!(s.slowmo_factor, Some(8.0));
    // Mixed 23.976 and 29.97: the sequence takes the rate covering most of the time
    // (29.97, 15 s of 20.5), drop frame like the camera's 29.97 timecode.
    assert_eq!(t.rate, Rate::new(30000, 1001));
    assert!(t.drop);
    assert_eq!(t.tc_format().format(t.start_frame), "01:00:00;00");
    // Profiles from the card: 0002 D-Log, 0006 D-Log2, the rest Rec.709.
    assert_eq!(by("0002").profile, "dlog");
    assert_eq!(by("0006").profile, "dlog2");

    // Forced 23.976 NDF also works.
    let mut req = ExportRequest::new(seq, Format::Fcpxml);
    req.out_dir = Some(e.out());
    req.options.rate = Some(Rate::new(24000, 1001));
    let o = e.ed.export(&req).await.unwrap();
    assert_eq!(
        (o.detail["fps"].as_str(), o.detail["drop_frame"].as_bool()),
        (Some("23.976"), Some(false))
    );
    let (_, clips) = parse_fcpxml(&std::fs::read_to_string(o.path.unwrap()).unwrap());
    assert!(
        clips
            .iter()
            .all(|c| whole_frames(c.duration, (1001, 24000)))
    );

    // 4K originals → 1080p MP4 with the DJI LUTs and AMF when available.
    let mut req = RenderRequest::new(seq);
    req.out_dir = Some(e.out());
    req.crossfade_s = 0.5;
    let t0 = std::time::Instant::now();
    let o = e.ed.render(&req).await.unwrap();
    assert_eq!(o.state, "done", "{o:?}");
    eprintln!("real render in {:?}: {}", t0.elapsed(), o.detail);
    let p = probe(&e.ffprobe, Path::new(o.path.as_deref().unwrap()));
    let v = p["streams"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["codec_type"] == "video")
        .unwrap();
    assert_eq!(
        (v["width"].as_i64(), v["height"].as_i64()),
        (Some(1920), Some(1080))
    );
    assert_eq!(v["r_frame_rate"], "30000/1001");
}

/// A 2-point LUT that inverts every channel, named as DJI's vivid D-Log LUT.
fn write_inverting_lut(lib: &Library, name: &str) {
    let mut s = String::from("TITLE \"invert\"\nLUT_3D_SIZE 2\n");
    for b in 0..2 {
        for g in 0..2 {
            for r in 0..2 {
                s.push_str(&format!("{} {} {}\n", 1 - r, 1 - g, 1 - b));
            }
        }
    }
    std::fs::write(lib.luts_dir().join(name), s).unwrap();
}

/// Mean luma (0–255) of the frame at `t` seconds.
fn mean_luma(ffmpeg: &Path, f: &Path, t: f64) -> f64 {
    let o = std::process::Command::new(ffmpeg)
        .args(["-v", "error", "-ss", &format!("{t}"), "-i"])
        .arg(f)
        .args([
            "-frames:v",
            "1",
            "-vf",
            "scale=64:36,format=gray",
            "-f",
            "rawvideo",
            "-",
        ])
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(!o.stdout.is_empty());
    o.stdout.iter().map(|&b| b as f64).sum::<f64>() / o.stdout.len() as f64
}

/// P12-T3 (the D-Log clip is 1 s long): one clip range, no sequence, the clip's own size, HEVC, a chosen look.
#[tokio::test]
async fn fake_card_clip_export() {
    let Some(e) = env(&fake_card(), "").await else {
        return;
    };
    write_inverting_lut(&e.lib, "DJI_D-Log_to_Rec.709_vivid_V1.0.cube");
    let dlog = clip(&e.db, "0002").await;
    let (cw, ch): (i64, i64) = sqlx::query_as("SELECT width, height FROM clips WHERE id = ?1")
        .bind(dlog)
        .fetch_one(e.db.pool())
        .await
        .unwrap();
    let render = |look: &str, t0: f64, t1: Option<f64>| {
        let mut req = RenderRequest::clips(
            "Phone export",
            vec![dailies_edit::ClipRange {
                clip_id: dlog,
                t0: Some(t0),
                t1,
            }],
        );
        req.out_dir = Some(e.out());
        req.native_size = true;
        req.height = 2160;
        req.codec = dailies_edit::VideoCodec::Hevc;
        req.look = Some(look.to_owned());
        req
    };
    let o = e.ed.render(&render("off", 0.25, Some(0.75))).await.unwrap();
    assert_eq!(o.state, "done", "{o:?}");
    assert_eq!(o.sequence_id, None);
    assert_eq!(o.detail["ranges"][0]["clip_id"], dlog);
    let off = PathBuf::from(o.path.clone().unwrap());
    let p = probe(&e.ffprobe, &off);
    let v = p["streams"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["codec_type"] == "video")
        .unwrap()
        .clone();
    // The clip's own size (short side ≤ 2160, never upscaled), Rec.709 tags.
    let k = (2160.0 / cw.min(ch) as f64).min(1.0);
    let want = |x: i64| ((x as f64 * k).round() as i64) / 2 * 2;
    assert_eq!(
        (v["width"].as_i64(), v["height"].as_i64()),
        (Some(want(cw)), Some(want(ch)))
    );
    assert_eq!(v["color_primaries"], "bt709");
    if o.detail["codec"] == "hevc" {
        assert_eq!(v["codec_name"], "hevc");
        assert_eq!(v["codec_tag_string"], "hvc1");
    } else {
        assert_eq!(v["codec_name"], "h264");
        eprintln!("no HEVC encoder here: {}", o.detail["warnings"]);
    }
    let dur: f64 = p["format"]["duration"].as_str().unwrap().parse().unwrap();
    assert!((dur - 0.5).abs() < 0.1, "range length {dur}");
    assert!((o.detail["output_duration_s"].as_f64().unwrap() - 0.5).abs() < 0.05);

    // The vivid look here inverts: the same frame comes out as its negative.
    let o =
        e.ed.render(&render("vivid", 0.25, Some(0.75)))
            .await
            .unwrap();
    assert_eq!(o.state, "done", "{o:?}");
    let vivid = PathBuf::from(o.path.clone().unwrap());
    assert_ne!(vivid, off, "never overwrites");
    let (a, b) = (
        mean_luma(&e.ffmpeg, &off, 0.2),
        mean_luma(&e.ffmpeg, &vivid, 0.2),
    );
    assert!((a + b - 255.0).abs() < 25.0, "off {a} vs inverted {b}");
    assert!((a - b).abs() > 10.0, "the frame must not be mid-grey: {a}");

    // Open end: to the end of the clip.
    let o = e.ed.render(&render("standard", 0.5, None)).await.unwrap();
    assert_eq!(o.state, "done", "{o:?}");
    let full: f64 = sqlx::query_scalar("SELECT duration_s FROM clips WHERE id = ?1")
        .bind(dlog)
        .fetch_one(e.db.pool())
        .await
        .unwrap();
    let got = o.detail["output_duration_s"].as_f64().unwrap();
    assert!((got - (full - 0.5)).abs() < 0.1, "{got} vs {full}");

    // Refusals: bad look, empty range, deleted clip.
    let mut bad = render("sepia", 0.0, None);
    bad.look = Some("sepia".into());
    assert!(
        e.ed.begin_render(&bad, serde_json::json!({}))
            .await
            .is_err()
    );
    let o = e.ed.render(&render("off", 0.75, Some(0.25))).await.unwrap();
    assert_eq!(o.state, "failed");
    sqlx::query("UPDATE clips SET deleted_at = 1 WHERE id = ?1")
        .bind(dlog)
        .execute(e.db.pool())
        .await
        .unwrap();
    let o = e.ed.render(&render("off", 0.0, None)).await.unwrap();
    assert_eq!(o.state, "failed");
    assert!(o.error.unwrap().contains("no clip"));
}
