//! P3-T1/T2 on the synthetic fake card: proxies and thumbnails through the real scheduler,
//! then a colour override and a look change. Needs ffmpeg/ffprobe/ExifTool (skips without).
//!
//! With `DAILIES_FIXTURES` set, `real_fixture_card_proxies` encodes the whole real card
//! into a temp library and prints per-clip timings and sizes (`--nocapture`).

#![allow(clippy::type_complexity)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use dailies_core::sidecar::{self, Sidecar, exiftool::ExifTool};
use dailies_core::{Config, Db, Library};
use dailies_ingest::copy::Faults;
use dailies_ingest::source::DjiPocket4Pro;
use dailies_ingest::timing::Zone;
use dailies_ingest::{IngestSettings, Ingestor, Tools, VolumeInfo};
use dailies_jobs::{Registry, Scheduler, SchedulerConfig, Stage};
use dailies_media::ffmpeg;
use dailies_media::{ProxyStage, SharedLooks, ThumbsStage};

fn fake_card() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../dailies-ingest/tests/fixtures/fake-card")
}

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

fn tools() -> Option<(Tools, ffmpeg::Tools)> {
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
        ffmpeg::Tools {
            ffmpeg: fm,
            ffprobe: fp,
        },
    ))
}

/// A tiny but valid 2-point identity-ish LUT named like DJI's D-Log V2.0 LUT.
fn write_test_lut(lib: &Library, name: &str, gain: f32) {
    let mut s = String::from("TITLE \"test\"\nLUT_3D_SIZE 2\n");
    for b in 0..2 {
        for g in 0..2 {
            for r in 0..2 {
                let v = |x: i32| (x as f32 * gain).min(1.0);
                s.push_str(&format!("{} {} {}\n", v(r), v(g), v(b)));
            }
        }
    }
    std::fs::write(lib.luts_dir().join(name), s).unwrap();
}

async fn ingest(lib: &Library, db: &Db, card: &Path, tools: &Tools) {
    let (tx, _rx) = tokio::sync::broadcast::channel(4096);
    let ing = Ingestor {
        db: db.clone(),
        library: lib.clone(),
        tools: tools.clone(),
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
    assert_eq!(s.state, "done", "{s:?}");
}

fn stages(cfg: &Config, looks: &SharedLooks) -> Vec<Arc<dyn Stage>> {
    vec![
        Arc::new(ProxyStage::new(cfg)),
        Arc::new(ThumbsStage::new(cfg, looks.clone())),
    ]
}

async fn run(db: &Db, lib: &Library, cfg: &Config, looks: &SharedLooks) {
    let sched = Scheduler::start(
        db.clone(),
        lib.clone(),
        Registry::new(stages(cfg, looks)).unwrap(),
        SchedulerConfig {
            poll: Duration::from_millis(200),
            ..Default::default()
        },
        dailies_jobs::power::system(),
    )
    .await
    .unwrap();
    sched.wait_idle(Duration::from_secs(1800)).await.unwrap();
    sched.shutdown().await;
}

async fn scalar(db: &Db, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(db.pool()).await.unwrap()
}

/// Keyframe timestamps of a video.
async fn keyframes(t: &ffmpeg::Tools, p: &Path) -> Vec<f64> {
    let out = tokio::process::Command::new(&t.ffprobe)
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-skip_frame",
            "nokey",
            "-show_entries",
            "frame=pts_time",
            "-of",
            "csv=p=0",
        ])
        .arg(p)
        .output()
        .await
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.trim().trim_end_matches(',').parse().ok())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn proxies_and_thumbnails_on_the_fake_card() {
    let Some((tools, ft)) = tools() else {
        eprintln!("ffmpeg/ffprobe/exiftool not found; skipping");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let card = dir.path().join("card");
    copy_tree(&fake_card(), &card);
    let lib = Library::new(dir.path().join("lib"));
    lib.create_tree().unwrap();
    let db = Db::open(&lib).await.unwrap();
    write_test_lut(
        &lib,
        "DJI OSMO Pocket 4P D-Log to Rec.709 V2.0 size2.cube",
        1.0,
    );
    write_test_lut(
        &lib,
        "DJI OSMO Pocket 4P D-Log to Rec.709 vivid V2.0 size2.cube",
        0.5,
    );
    ingest(&lib, &db, &card, &tools).await;
    let cfg = Config::default();
    let looks: SharedLooks = Arc::new(RwLock::new(cfg.looks.clone()));
    run(&db, &lib, &cfg, &looks).await;

    let clips = scalar(&db, "SELECT count(*) FROM clips").await;
    let failed: Vec<(i64, String, Option<String>)> =
        sqlx::query_as("SELECT clip_id, kind, last_error FROM jobs WHERE state != 'done'")
            .fetch_all(db.pool())
            .await
            .unwrap();
    assert!(failed.is_empty(), "{failed:#?}");
    assert_eq!(scalar(&db, "SELECT count(*) FROM proxies").await, clips);
    assert_eq!(scalar(&db, "SELECT count(*) FROM thumbs").await, clips);
    assert_eq!(
        scalar(&db, "SELECT count(*) FROM clip_files WHERE role = 'proxy' AND md5 IS NOT NULL AND xxh3 IS NOT NULL").await,
        clips
    );
    let rows: Vec<(i64, String, i64, i64, f64, i64, i64, String)> = sqlx::query_as(
        "SELECT p.clip_id, c.original_name, p.width, p.height, p.fps, p.has_audio, p.tonemapped, c.color_profile
         FROM proxies p JOIN clips c ON c.id = p.clip_id",
    )
    .fetch_all(db.pool())
    .await
    .unwrap();
    for (id, name, w, h, fps, audio, tm, profile) in rows {
        let p = lib.proxy_path(id);
        let info = ffmpeg::probe(&ft, &p).await.unwrap();
        assert_eq!((info.width as i64, info.height as i64), (w, h), "{name}");
        assert_eq!((w, h), (64, 36), "never upscaled");
        assert!((fps - 29.97).abs() < 0.01, "{name}: {fps}");
        assert_eq!(info.color_transfer.as_deref(), Some("bt709"), "{name}");
        // Slow motion (0012) has no audio; the others keep theirs.
        assert_eq!(audio == 1, !name.contains("_0012_"), "{name}");
        assert_eq!(tm == 1, profile == "hlg", "{name}");
        // Keyframe every second (30 frames at 29.97 fps).
        let k = keyframes(&ft, &p).await;
        assert!(!k.is_empty() && k[0] == 0.0, "{name}: {k:?}");
        for w in k.windows(2) {
            assert!(w[1] - w[0] <= 1.05, "{name}: keyframes {k:?}");
        }
        assert!(lib.thumb_path(id).is_file(), "{name}");
    }
    // Look recorded: the D-Log clip got the standard LUT, the HLG clip none.
    let (look, hash): (String, Option<String>) = sqlx::query_as(
        "SELECT t.look, t.lut_hash FROM thumbs t JOIN clips c ON c.id = t.clip_id WHERE c.color_profile = 'dlog'",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(look, "standard");
    let std_hash = dailies_media::lut::scan(&lib.luts_dir())
        .into_iter()
        .find(|l| !l.name.contains("vivid"))
        .unwrap()
        .hash;
    assert_eq!(hash.as_deref(), Some(std_hash.as_str()));
    let hlg: (String, Option<String>) = sqlx::query_as(
        "SELECT t.look, t.lut_hash FROM thumbs t JOIN clips c ON c.id = t.clip_id WHERE c.color_profile = 'hlg'",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(hlg, ("none".into(), None));

    // Nothing stale now.
    let looks_now = looks.read().unwrap().clone();
    assert!(
        dailies_media::thumbs::invalidate_stale(&db, &lib, &looks_now)
            .await
            .unwrap()
            .is_empty()
    );

    // Switching D-Log to the vivid look re-renders exactly the D-Log clip's sprite.
    let dlog_id = scalar(&db, "SELECT id FROM clips WHERE color_profile = 'dlog'").await;
    let before = std::fs::read(lib.thumb_path(dlog_id)).unwrap();
    looks.write().unwrap().dlog = "vivid".into();
    let looks_now = looks.read().unwrap().clone();
    let stale = dailies_media::thumbs::invalidate_stale(&db, &lib, &looks_now)
        .await
        .unwrap();
    assert_eq!(stale, vec![dlog_id]);
    run(&db, &lib, &cfg, &looks).await;
    let after = std::fs::read(lib.thumb_path(dlog_id)).unwrap();
    assert_ne!(before, after, "vivid look (half gain) renders differently");
    let look: String = sqlx::query_scalar("SELECT look FROM thumbs WHERE clip_id = ?1")
        .bind(dlog_id)
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(look, "vivid");

    // A deleted sprite (a restored library) is regenerated.
    std::fs::remove_file(lib.thumb_path(dlog_id)).unwrap();
    let stale = dailies_media::thumbs::invalidate_stale(&db, &lib, &looks_now)
        .await
        .unwrap();
    assert_eq!(stale, vec![dlog_id]);
    run(&db, &lib, &cfg, &looks).await;
    assert!(lib.thumb_path(dlog_id).is_file());

    // Colour override D-Log -> HLG: the proxy is re-encoded with the tone-map, thumbs follow.
    dailies_ingest::ingest::set_color_profile(&db, &[dlog_id], dailies_ingest::color::Profile::Hlg)
        .await
        .unwrap();
    run(&db, &lib, &cfg, &looks).await;
    let (tm, look): (i64, String) = sqlx::query_as(
        "SELECT p.tonemapped, t.look FROM proxies p JOIN thumbs t ON t.clip_id = p.clip_id WHERE p.clip_id = ?1",
    )
    .bind(dlog_id)
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!((tm, look.as_str()), (1, "none"));
}

/// The whole real card (read-only) into a temp library: proxies + thumbnails, with timings.
#[tokio::test(flavor = "multi_thread")]
async fn real_fixture_card_proxies() {
    let Some(root) = std::env::var_os("DAILIES_FIXTURES") else {
        eprintln!("DAILIES_FIXTURES not set; skipping");
        return;
    };
    let Some((tools, _ft)) = tools() else {
        return;
    };
    let card = PathBuf::from(root).join("pocket4p-2026-11-24");
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::new(dir.path().join("lib"));
    lib.create_tree().unwrap();
    // The user's DJI LUTs are read (never written) from the real library, if present.
    let real_luts = dailies_core::config::default_library_root().join("luts");
    for e in std::fs::read_dir(&real_luts)
        .into_iter()
        .flatten()
        .flatten()
    {
        std::fs::copy(e.path(), lib.luts_dir().join(e.file_name())).unwrap();
    }
    let db = Db::open(&lib).await.unwrap();
    let t = Instant::now();
    ingest(&lib, &db, &card, &tools).await;
    eprintln!("ingest {:.1}s", t.elapsed().as_secs_f64());
    let cfg = Config::default();
    let looks: SharedLooks = Arc::new(RwLock::new(cfg.looks.clone()));
    let t = Instant::now();
    run(&db, &lib, &cfg, &looks).await;
    let wall = t.elapsed().as_secs_f64();
    let failed: Vec<(i64, String, Option<String>)> =
        sqlx::query_as("SELECT clip_id, kind, last_error FROM jobs WHERE state != 'done'")
            .fetch_all(db.pool())
            .await
            .unwrap();
    assert!(failed.is_empty(), "{failed:?}");
    let rows: Vec<(String, String, i64, i64, i64, i64, f64, f64, String, f64, i64, i64, Option<String>)> = sqlx::query_as(
        "SELECT c.original_name, c.color_profile, c.width, c.height, p.width, p.height, c.duration_s, p.fps,
                p.encoder, p.encode_s, p.has_audio, p.tonemapped, t.look
         FROM proxies p JOIN clips c ON c.id = p.clip_id LEFT JOIN thumbs t ON t.clip_id = p.clip_id
         ORDER BY c.original_name",
    )
    .fetch_all(db.pool())
    .await
    .unwrap();
    let (mut tot_dur, mut tot_enc, mut tot_bytes, mut tot_thumb) = (0.0, 0.0, 0u64, 0u64);
    eprintln!(
        "\nclip | profile | source | proxy | dur s | fps | encoder | encode s | x realtime | MB | audio | tonemap | thumb look | thumb KB"
    );
    for (name, prof, sw, sh, pw, ph, dur, fps, enc, es, audio, tm, look) in rows {
        let id: i64 = sqlx::query_scalar("SELECT id FROM clips WHERE original_name = ?1")
            .bind(&name)
            .fetch_one(db.pool())
            .await
            .unwrap();
        let size = std::fs::metadata(lib.proxy_path(id)).unwrap().len();
        let tsize = std::fs::metadata(lib.thumb_path(id))
            .map(|m| m.len())
            .unwrap_or(0);
        tot_dur += dur;
        tot_enc += es;
        tot_bytes += size;
        tot_thumb += tsize;
        eprintln!(
            "{} | {prof} | {sw}x{sh} | {pw}x{ph} | {dur:.1} | {fps:.2} | {enc} | {es:.1} | {:.1} | {:.1} | {audio} | {tm} | {} | {:.0}",
            &name[name.len() - 11..name.len() - 4],
            dur / es.max(0.01),
            size as f64 / 1e6,
            look.unwrap_or_default(),
            tsize as f64 / 1e3
        );
    }
    eprintln!(
        "TOTAL: {tot_dur:.1}s of video, encode {tot_enc:.1}s ({:.1}x real time), proxies {:.1} MB, thumbs {:.0} KB, wall (proxies+thumbs) {wall:.1}s",
        tot_dur / tot_enc.max(0.01),
        tot_bytes as f64 / 1e6,
        tot_thumb as f64 / 1e3
    );
    if let Ok(keep) = std::env::var("DAILIES_KEEP_PROXY_LIB") {
        // Copy the derived library somewhere for manual inspection (never the real library).
        let dst = PathBuf::from(keep);
        assert!(!dst.starts_with(dailies_core::config::default_library_root()));
        copy_tree(lib.root(), &dst);
        eprintln!("kept a copy at {}", dst.display());
    }
}

/// Mean absolute difference (0-255 levels) between two RGB24 frames decoded by ffmpeg, each
/// read with its own range (`in_range`), plus the output's min/max.
async fn frame_rgb(t: &ffmpeg::Tools, p: &Path, in_range: &str) -> Vec<u8> {
    let out = tokio::process::Command::new(&t.ffmpeg)
        .args(["-v", "error", "-i"])
        .arg(p)
        .args([
            "-frames:v",
            "1",
            "-vf",
            &format!("scale=320:180:in_range={in_range}:out_range=pc:flags=area,format=rgb24"),
            "-f",
            "rawvideo",
            "-",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

/// D96 (P13-T0): a full-range source (Canon, iPhone: `yuvj420p`, `color_range=pc`) is
/// converted to a limited-range proxy, not relabelled. The old recipe stretched 36-228 to
/// 20-250; now the proxy decodes to the source's levels within a couple of steps, on every
/// plan this machine has (AMF hybrid when present: the all-GPU plan is skipped).
#[tokio::test]
async fn full_range_source_is_converted_not_relabelled() {
    let Some((_, t)) = tools() else {
        eprintln!("ffmpeg/ffprobe not found; skipping");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("canon_like.mp4");
    // A grey ramp + colour bars with full-range levels, like a flat Canon clip.
    let st = tokio::process::Command::new(&t.ffmpeg)
        .args([
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "smptehdbars=s=1920x1080:d=1:r=30000/1001",
        ])
        .args([
            "-vf",
            "format=yuvj420p",
            "-color_range",
            "pc",
            "-colorspace",
            "bt709",
        ])
        .args([
            "-color_primaries",
            "bt709",
            "-color_trc",
            "bt709",
            "-c:v",
            "libx264",
            "-crf",
            "12",
        ])
        .arg(&src)
        .status()
        .await
        .unwrap();
    assert!(st.success());
    let info = ffmpeg::probe(&t, &src).await.unwrap();
    assert!(info.full_range(), "{info:?}");
    let caps = ffmpeg::capabilities(&t).await.unwrap();
    let want = frame_rgb(&t, &src, "pc").await;
    for software_only in [true, false] {
        let out = dir.path().join(format!("proxy_{software_only}.mp4"));
        let enc = dailies_media::proxy::encode(
            &t,
            &caps,
            dailies_media::proxy::Codec::Hevc10,
            software_only,
            &src,
            &info,
            false,
            &out,
            &|_| {},
        )
        .await
        .unwrap();
        assert_ne!(enc.plan, dailies_media::proxy::Plan::AmfGpu);
        assert_eq!(enc.info.color_range.as_deref(), Some("tv"));
        let got = frame_rgb(&t, &out, "tv").await;
        let mad = got
            .iter()
            .zip(&want)
            .map(|(a, b)| (*a as i32 - *b as i32).abs() as f64)
            .sum::<f64>()
            / got.len() as f64;
        eprintln!("{}: mean abs diff {mad:.2} levels", enc.plan.as_str());
        assert!(
            mad < 2.5,
            "{}: proxy levels off by {mad:.2}",
            enc.plan.as_str()
        );
    }
}
