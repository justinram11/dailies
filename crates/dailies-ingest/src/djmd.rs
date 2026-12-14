//! The Pocket 4 Pro's per-frame `djmd` track (`dvtm_osmo_pocket_4.proto`), decoded with our
//! own protobuf walker (D25). Field meanings come from diffing the fixture clips
//! (docs/findings/footage.md); unknown fields are ignored.
//!
//! | Path | Meaning |
//! |---|---|
//! | `1-1-1` | schema name (`dvtm_osmo_pocket_4.proto`) |
//! | `2-2-1-5` | capture frame rate (float; 119.88 / 239.76 for slow motion) |
//! | `2-3-1`, `2-3-2`, `2-3-3` | stream width, height, frame rate |
//! | `3-2-9-1` | ISO (float) |
//! | `3-2-10-1` | shutter as packed varints `[100000, v]`: shutter speed = v / 100000, i.e. exposure time 100000 / v seconds |
//! | `3-2-24-1` | white balance, kelvin |
//! | `3-3-2-3-{1..4}` | gimbal attitude quaternion, repeated many times per sample |

use std::path::Path;

use serde::Serialize;

use crate::mp4;
use crate::protobuf::{self, Message, Value};

pub const SCHEMA_POCKET4: &str = "dvtm_osmo_pocket_4.proto";

/// The fields Dailies uses from one sample.
#[derive(Debug, Clone, PartialEq, Serialize, Default)]
pub struct DjmdSample {
    /// Seconds from the start of the track.
    pub t: f64,
    pub schema: Option<String>,
    pub capture_fps: Option<f64>,
    pub stream_fps: Option<f64>,
    pub width: Option<u64>,
    pub height: Option<u64>,
    pub iso: Option<f64>,
    /// Exposure time in seconds.
    pub exposure_s: Option<f64>,
    pub wb_kelvin: Option<u64>,
    /// First gimbal quaternion of the sample, in field order 1..4.
    pub gimbal_quat: Option<[f32; 4]>,
}

/// Decode packed varints (`[d9 01 e8 07]` → `[217, 1000]`).
pub fn packed_varints(b: &[u8]) -> Option<Vec<u64>> {
    let mut out = Vec::new();
    let mut pos = 0;
    while pos < b.len() {
        let mut v: u64 = 0;
        let mut shift = 0;
        loop {
            let byte = *b.get(pos)?;
            pos += 1;
            v |= ((byte & 0x7f) as u64) << shift;
            if byte & 0x80 == 0 {
                break;
            }
            shift += 7;
            if shift >= 64 {
                return None;
            }
        }
        out.push(v);
    }
    Some(out)
}

fn raw_bytes<'a>(m: &'a Message, path: &str) -> Option<&'a [u8]> {
    match m.get(path)? {
        Value::Bytes(b, _) => Some(b),
        _ => None,
    }
}

/// Round a float32 rate to the NTSC rate it encodes (29.97 → 29.97003).
fn f(v: Option<&Value>) -> Option<f64> {
    v.and_then(|v| v.as_f64()).filter(|x| x.is_finite())
}

pub fn decode_sample(t: f64, buf: &[u8]) -> Result<DjmdSample, protobuf::WireError> {
    let m = protobuf::parse(buf)?;
    let exposure_s = raw_bytes(&m, "3-2-10-1")
        .and_then(packed_varints)
        .and_then(|v| match v.as_slice() {
            [scale, value, ..] if *value > 0 => Some(*scale as f64 / *value as f64),
            _ => None,
        });
    let q: Vec<f32> = (1..=4)
        .filter_map(|i| m.get(&format!("3-3-2-3-{i}")).and_then(|v| v.as_f32()))
        .collect();
    Ok(DjmdSample {
        t,
        schema: m.get("1-1-1").and_then(|v| v.as_str()).map(str::to_owned),
        capture_fps: f(m.get("2-2-1-5")),
        stream_fps: f(m.get("2-3-3")),
        width: m.get("2-3-1").and_then(|v| v.as_u64()),
        height: m.get("2-3-2").and_then(|v| v.as_u64()),
        iso: f(m.get("3-2-9-1")),
        exposure_s,
        wb_kelvin: m.get("3-2-24-1").and_then(|v| v.as_u64()),
        gimbal_quat: (q.len() == 4).then(|| [q[0], q[1], q[2], q[3]]),
    })
}

/// The first `djmd` sample of a file, or `None` if the file has no `djmd` track.
pub fn first_sample(path: &Path) -> anyhow::Result<Option<DjmdSample>> {
    let Some(track) = mp4::find_track(path, b"djmd")? else {
        return Ok(None);
    };
    let Some(s) = track.samples.first() else {
        return Ok(None);
    };
    let mut f = std::fs::File::open(path)?;
    let buf = mp4::read_sample(&mut f, s)?;
    Ok(Some(decode_sample(s.t, &buf)?))
}

/// Decode the track, keeping about one sample every `every_s` seconds (the first sample at
/// or after each step). Per-frame data never leaves this function.
pub fn decode_downsampled(path: &Path, every_s: f64) -> anyhow::Result<Vec<DjmdSample>> {
    let Some(track) = mp4::find_track(path, b"djmd")? else {
        return Ok(Vec::new());
    };
    let mut f = std::fs::File::open(path)?;
    let mut out = Vec::new();
    let mut next_t = 0.0;
    for s in &track.samples {
        if s.t + 1e-9 < next_t {
            continue;
        }
        let buf = mp4::read_sample(&mut f, s)?;
        match decode_sample(s.t, &buf) {
            Ok(d) => out.push(d),
            Err(e) => tracing::debug!(t = s.t, error = %e, "undecodable djmd sample"),
        }
        next_t = s.t + every_s;
    }
    Ok(out)
}

/// Standard shutter-speed denominators; a decoded value within 2% snaps to one of these.
const STANDARD_SHUTTERS: &[f64] = &[
    8000.0, 6400.0, 5000.0, 4000.0, 3200.0, 2500.0, 2000.0, 1600.0, 1250.0, 1000.0, 800.0, 640.0,
    500.0, 480.0, 400.0, 320.0, 250.0, 240.0, 200.0, 160.0, 125.0, 120.0, 100.0, 80.0, 60.0, 50.0,
    48.0, 40.0, 30.0, 25.0, 24.0, 15.0, 8.0, 4.0, 2.0,
];

/// Shutter as a camera would show it: `1/100` (snapped to a standard speed within 2%),
/// `1/267` otherwise, or `0.5s` for long exposures.
pub fn shutter_display(exposure_s: f64) -> String {
    if exposure_s <= 0.0 || !exposure_s.is_finite() {
        return String::new();
    }
    if exposure_s >= 0.3 {
        let s = (exposure_s * 10.0).round() / 10.0;
        return format!("{s}s");
    }
    let d = 1.0 / exposure_s;
    let snapped = STANDARD_SHUTTERS
        .iter()
        .copied()
        .find(|s| ((d - s) / s).abs() <= 0.02)
        .unwrap_or(d);
    format!("1/{}", snapped.round() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed_rationals() {
        assert_eq!(
            packed_varints(&[0xd9, 0x01, 0xe8, 0x07]),
            Some(vec![217, 1000])
        );
        assert_eq!(
            packed_varints(&[0xa0, 0x8d, 0x06, 0xd0, 0xd7, 0xe5, 0x04]),
            Some(vec![100000, 10054608])
        );
        assert_eq!(packed_varints(&[0x80]), None);
    }

    #[test]
    fn shutter_strings() {
        assert_eq!(shutter_display(100000.0 / 10054608.0), "1/100");
        assert_eq!(shutter_display(100000.0 / 26656870.0), "1/267");
        assert_eq!(shutter_display(1.0 / 50.0), "1/50");
        assert_eq!(shutter_display(0.5), "0.5s");
    }
}
