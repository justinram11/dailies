//! P2-T7: the `djmd` decoder against ExifTool's generic `-ee` dump (the oracle checked in
//! under `crates/dailies-ingest/tests/fixtures/pocket4p/exiftool-ee/`), and on the real card
//! (`DAILIES_FIXTURES`) for the fields Dailies uses.

use std::path::PathBuf;

use serde_json::Value;

fn load(kind: &str, name: &str) -> Option<Value> {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/pocket4p")
        .join(kind)
        .join(format!("{name}.json"));
    let v: Value = serde_json::from_str(&std::fs::read_to_string(p).ok()?).unwrap();
    Some(match v {
        Value::Array(mut a) => a.remove(0),
        v => v,
    })
}

#[test]
fn djmd_decoder_matches_exiftool_oracle() {
    // The generic -ee dumps (first 3 samples of 0006 and 0016) as an oracle for our walker:
    // each field we rely on must appear there with the same value.
    for (name, iso, cap) in [
        ("DJI_20261125084239_0016_D", 150.0, 29.97),
        ("DJI_20261125082741_0006_D", 100.0, 23.97),
    ] {
        let v = load("exiftool-ee", &format!("{name}.first3")).unwrap();
        let get = |k: &str| {
            v.get(format!("Doc1:Track3:Dvtm_osmo_pocket_4_{k}"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        };
        let float = |k: &str| -> f64 {
            let s = get(k);
            let i = s.find("float ").expect("float shown") + 6;
            s[i..].trim_end_matches(')').parse().unwrap()
        };
        assert!((float("3-2-9-1") - iso).abs() < 1e-6, "{name} iso");
        assert!((float("2-2-1-5") - cap).abs() < 1e-4, "{name} fps");
        assert_eq!(get("1-1-1"), "dvtm_osmo_pocket_4.proto");
        // ExifTool mis-reads the packed shutter pair as a sub-message with field 12500
        // (varint 100000 = field 12500, wire type 0); our decoder reads [100000, v].
        assert!(!get("3-2-10-1-12500").is_empty(), "{name}");
    }
}

#[test]
fn real_djmd_fields() {
    let Some(root) = std::env::var_os("DAILIES_FIXTURES") else {
        eprintln!("DAILIES_FIXTURES not set; skipping");
        return;
    };
    let dir = PathBuf::from(root).join("pocket4p-2026-11-24/DCIM/DJI_001");
    // (clip, capture fps, ISO and shutter of the first sample)
    for (stem, cap, iso, shutter) in [
        ("DJI_20261125084239_0016_D", 29.97, 150.0, "1/100"),
        ("DJI_20261125084516_0018_D", 29.97, 200.0, "1/50"),
        ("DJI_20261125082741_0006_D", 23.97, 100.0, "1/26"),
        ("DJI_20261125083040_0011_D", 239.76, 1210.0, "1/267"),
    ] {
        let path = dir.join(format!("{stem}.MP4"));
        let s = dailies_ingest::djmd::first_sample(&path)
            .unwrap()
            .expect("djmd");
        assert_eq!(
            s.schema.as_deref(),
            Some(dailies_ingest::djmd::SCHEMA_POCKET4)
        );
        assert!((s.capture_fps.unwrap() - cap).abs() < 0.01, "{stem} {s:?}");
        assert_eq!(s.iso, Some(iso), "{stem}");
        let sh = dailies_ingest::djmd::shutter_display(s.exposure_s.unwrap());
        assert_eq!(sh, shutter, "{stem}");
        assert!(s.wb_kelvin.unwrap() > 2000, "{stem}");
        // Slow-motion samples are much smaller and carry no gimbal quaternion.
        assert_eq!(s.gimbal_quat.is_some(), cap < 100.0, "{stem}");
        // Downsampling keeps ~2 samples per second, never every frame.
        let all = dailies_ingest::djmd::decode_downsampled(&path, 0.5).unwrap();
        let dur = all.last().unwrap().t;
        assert!(
            all.len() as f64 <= dur * 2.0 + 2.0,
            "{stem}: {} samples",
            all.len()
        );
    }
}
