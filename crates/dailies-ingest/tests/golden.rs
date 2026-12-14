//! P2-T3/T4/T5 golden tests: every P0 fixture clip maps to the expected column values.
//! Runs on the metadata dumps checked in under `crates/dailies-ingest/tests/fixtures/pocket4p/`, so it
//! needs neither the 2.2 GB card copy nor ExifTool. With `DAILIES_FIXTURES` set, the slow
//! motion clips are also checked against their real `djmd` capture rate.

use std::path::PathBuf;

use dailies_ingest::color::{self, Profile};
use dailies_ingest::meta;
use dailies_ingest::source::parse_dji_name;
use dailies_ingest::timing::{self, TimeFlag, TimeSource, Zone};
use serde_json::Value;

fn dumps() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pocket4p")
}

fn load(kind: &str, name: &str) -> Option<Value> {
    let p = dumps().join(kind).join(format!("{name}.json"));
    let text = std::fs::read_to_string(p).ok()?;
    let v: Value = serde_json::from_str(&text).unwrap();
    Some(match v {
        Value::Array(mut a) => a.remove(0),
        v => v,
    })
}

struct Want {
    n: &'static str,
    stem: &'static str,
    profile: Profile,
    w: i64,
    h: i64,
    fps: f64,
    slowmo: Option<f64>,
    source: TimeSource,
}

const fn w(
    n: &'static str,
    stem: &'static str,
    profile: Profile,
    w: i64,
    h: i64,
    fps: f64,
    slowmo: Option<f64>,
    source: TimeSource,
) -> Want {
    Want {
        n,
        stem,
        profile,
        w,
        h,
        fps,
        slowmo,
        source,
    }
}

use Profile::*;
use TimeSource::*;

/// From docs/findings/footage.md ("Modes observed" and the colour table).
const WANT: &[Want] = &[
    w(
        "0001",
        "DJI_20261124154044_0001_D",
        Rec709,
        3840,
        2160,
        29.97,
        None,
        UnsyncedAssumed,
    ),
    w(
        "0002",
        "DJI_20261125075231_0002_D",
        Dlog,
        3840,
        2160,
        23.976,
        None,
        Synced,
    ),
    w(
        "0003",
        "DJI_20261125075253_0003_D",
        Dlog,
        3840,
        2160,
        23.976,
        None,
        Synced,
    ),
    w(
        "0004",
        "DJI_20261125075339_0004_D",
        Dlog2,
        3840,
        2160,
        23.976,
        None,
        Synced,
    ),
    w(
        "0005",
        "DJI_20261125075401_0005_D",
        Dlog2,
        3840,
        2160,
        23.976,
        None,
        Synced,
    ),
    w(
        "0006",
        "DJI_20261125082741_0006_D",
        Dlog2,
        3840,
        2160,
        23.976,
        None,
        Synced,
    ),
    w(
        "0007",
        "DJI_20261125082810_0007_D",
        Dlog,
        3840,
        2160,
        23.976,
        None,
        Synced,
    ),
    w(
        "0008",
        "DJI_20261125082833_0008_D",
        Hlg,
        3840,
        2160,
        23.976,
        None,
        Synced,
    ),
    w(
        "0009",
        "DJI_20261125082908_0009_D",
        Rec709,
        3840,
        2160,
        23.976,
        None,
        Synced,
    ),
    w(
        "0010",
        "DJI_20261125082946_0010_D",
        Dlog2,
        3840,
        2160,
        59.94,
        None,
        Synced,
    ),
    w(
        "0011",
        "DJI_20261125083040_0011_D",
        Rec709,
        3840,
        2160,
        29.97,
        Some(8.0),
        Synced,
    ),
    w(
        "0012",
        "DJI_20261125083101_0012_D",
        Rec709,
        3840,
        2160,
        29.97,
        Some(4.0),
        Synced,
    ),
    w(
        "0013",
        "DJI_20261125083120_0013_D",
        Rec709,
        1920,
        1080,
        29.97,
        Some(8.0),
        Synced,
    ),
    w(
        "0014",
        "DJI_20261125083238_0014_D",
        Rec709,
        3840,
        2160,
        29.97,
        None,
        Synced,
    ),
    w(
        "0015",
        "DJI_20261125083302_0015_D",
        Rec709,
        1728,
        3072,
        29.97,
        None,
        Synced,
    ),
    w(
        "0016",
        "DJI_20261125084239_0016_D",
        Rec709,
        3840,
        2160,
        29.97,
        None,
        Synced,
    ),
    w(
        "0017",
        "DJI_20261125084401_0017_D",
        Rec709,
        3840,
        2160,
        29.97,
        None,
        Synced,
    ),
    w(
        "0018",
        "DJI_20261125084516_0018_D",
        Rec709,
        3840,
        2160,
        29.97,
        None,
        Synced,
    ),
];

#[test]
fn every_fixture_clip_maps_to_expected_columns() {
    let zone = Zone::parse("America/Los_Angeles").unwrap();
    let mut starts = Vec::new();
    for want in WANT {
        let mp4 = format!("{}.MP4", want.stem);
        let exif = load("exiftool", &mp4).expect("exiftool dump");
        let ff = load("ffprobe", &mp4).expect("ffprobe dump");
        let aac = load("ffprobe", &format!("{}.AAC", want.stem));
        let mut m = meta::map(&exif, &ff);
        // Dumps carry no djmd payload: this exercises the duration-ratio fallback.
        meta::apply_capture(&mut m, None, aac.as_ref().and_then(meta::audio_duration));

        let id = want.n;
        assert_eq!(m.camera_make.as_deref(), Some("DJI"), "{id}");
        assert_eq!(m.camera_model.as_deref(), Some("PP-041"), "{id}");
        assert_eq!(m.encoder.as_deref(), Some("DJI OsmoPocket4P"), "{id}");
        assert_eq!(m.serial.as_deref(), Some("FAKESERIAL0000"), "{id}");
        assert_eq!(m.lens.as_deref(), Some("20mm F2"), "{id}");
        assert_eq!(m.codec.as_deref(), Some("hevc"), "{id}");
        assert_eq!(m.bit_depth, Some(10), "{id}");
        assert_eq!((m.width, m.height), (Some(want.w), Some(want.h)), "{id}");
        assert!(
            (m.fps.unwrap() - want.fps).abs() < 0.01,
            "{id} fps {:?}",
            m.fps
        );
        assert!(m.wb_kelvin.unwrap() > 2000, "{id} wb");
        assert!(m.duration_s.unwrap() > 1.0, "{id} duration");
        assert!(m.has_djmd, "{id} has a djmd track");

        // Colour (P2-T4): 100% from the tag, never from the stream's bt709.
        let c = color::from_metadata(m.color_gamma.as_deref(), m.color_transfer.as_deref())
            .expect("tag present");
        assert_eq!(c.profile, want.profile, "{id} colour");
        assert_eq!(c.source, color::Source::Metadata, "{id}");
        assert!(!c.is_flagged(), "{id}");

        // Slow motion (P2-T3): no audio track + AAC sibling.
        match want.slowmo {
            Some(k) => {
                assert!(!m.has_audio, "{id} slow-mo has no audio track");
                assert_eq!(m.slowmo_factor, Some(k), "{id} factor");
                let cap = m.capture_fps.unwrap();
                assert!((cap - k * want.fps).abs() < 0.1, "{id} capture fps {cap}");
            }
            None => {
                assert!(m.has_audio, "{id}");
                assert_eq!(m.slowmo_factor, Some(1.0), "{id}");
            }
        }

        // Time (P2-T5).
        let ftime = parse_dji_name(&mp4).and_then(|d| timing::parse_filename_time(&d.timestamp));
        let t = timing::resolve(ftime, m.creation_time, &zone).unwrap();
        assert_eq!(t.source, want.source, "{id} time source");
        let flag = (want.source == UnsyncedAssumed).then_some(TimeFlag::Check);
        assert_eq!(t.flag, flag, "{id} flag");
        assert_eq!(t.local_date.to_string(), "2026-11-24", "{id} day");
        assert_eq!(t.tz_offset_min, -480, "{id}");
        starts.push((t.start_utc, id));
    }
    // Shot 15:40–16:46 PST in counter order; mixed sync states still sort correctly.
    let mut sorted = starts.clone();
    sorted.sort();
    assert_eq!(sorted, starts, "clips sort by true time in counter order");
    let first = starts[0].0.with_timezone(&chrono_tz::America::Los_Angeles);
    assert_eq!(first.format("%H:%M:%S").to_string(), "15:40:44");
}

#[test]
fn slowmo_capture_rate_from_real_djmd() {
    let Some(root) = std::env::var_os("DAILIES_FIXTURES") else {
        eprintln!("DAILIES_FIXTURES not set; skipping");
        return;
    };
    let dir = PathBuf::from(root).join("pocket4p-2026-11-24/DCIM/DJI_001");
    for (stem, cap, k) in [
        ("DJI_20261125083040_0011_D", 239.76, 8.0),
        ("DJI_20261125083101_0012_D", 119.88, 4.0),
        ("DJI_20261125083120_0013_D", 239.76, 8.0),
        ("DJI_20261125084239_0016_D", 29.97, 1.0),
    ] {
        let s = dailies_ingest::djmd::first_sample(&dir.join(format!("{stem}.MP4")))
            .unwrap()
            .expect("djmd sample");
        assert_eq!(
            s.schema.as_deref(),
            Some(dailies_ingest::djmd::SCHEMA_POCKET4)
        );
        assert!((s.capture_fps.unwrap() - cap).abs() < 0.01, "{stem} {s:?}");
        let mp4 = format!("{stem}.MP4");
        let mut m = meta::map(
            &load("exiftool", &mp4).unwrap(),
            &load("ffprobe", &mp4).unwrap(),
        );
        let aac = load("ffprobe", &format!("{stem}.AAC"));
        meta::apply_capture(
            &mut m,
            Some(&s),
            aac.as_ref().and_then(meta::audio_duration),
        );
        assert_eq!(m.slowmo_factor, Some(k), "{stem}");
        if k > 1.0 {
            assert!((m.capture_fps.unwrap() - cap).abs() < 0.01, "{stem}");
        }
        assert!(m.iso.is_some() && m.shutter.is_some(), "{stem} {m:?}");
    }
}
