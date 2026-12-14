//! Color profile detection (P2-T4, D15/D19).
//!
//! 1. The DJI tag `com.dji.camera.ColorGammaSxS` (`Keys:DjiCameraColorGammaSxS`):
//!    `D-Log` → `dlog`, `D-Log2` → `dlog2`, `Rec.2100 HLG` → `hlg`, `Rec.709` → `rec709`.
//!    Unknown values are stored raw and flagged (`unknown` + `color_profile_raw`).
//! 2. No tag: the stream transfer, but only for HLG/PQ (the stream says `bt709` even for
//!    log, so `bt709` proves nothing).
//! 3. Still nothing: a luma/saturation heuristic on a few frames, recorded with
//!    `color_profile_source = 'heuristic'`, which the UI shows as unconfirmed.
//! 4. The user can override (`'user'`), per clip or in batch per card/day.

use std::path::Path;

use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Profile {
    Dlog,
    Dlog2,
    Hlg,
    Rec709,
    Unknown,
}

impl Profile {
    pub fn as_str(self) -> &'static str {
        match self {
            Profile::Dlog => "dlog",
            Profile::Dlog2 => "dlog2",
            Profile::Hlg => "hlg",
            Profile::Rec709 => "rec709",
            Profile::Unknown => "unknown",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "dlog" => Profile::Dlog,
            "dlog2" => Profile::Dlog2,
            "hlg" => Profile::Hlg,
            "rec709" => Profile::Rec709,
            "unknown" => Profile::Unknown,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Metadata,
    Heuristic,
    User,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Source::Metadata => "metadata",
            Source::Heuristic => "heuristic",
            Source::User => "user",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ColorDecision {
    pub profile: Profile,
    pub source: Source,
    /// The camera's tag value, verbatim.
    pub raw: Option<String>,
}

impl ColorDecision {
    /// A tag value we don't know: stored raw, profile `unknown`.
    pub fn is_flagged(&self) -> bool {
        self.profile == Profile::Unknown && self.raw.is_some()
    }
}

/// Map the DJI tag value (D19 names).
pub fn from_gamma_tag(v: &str) -> Profile {
    match v.trim() {
        "D-Log" => Profile::Dlog,
        "D-Log2" => Profile::Dlog2,
        "Rec.2100 HLG" => Profile::Hlg,
        "Rec.709" => Profile::Rec709,
        _ => Profile::Unknown,
    }
}

/// Steps 1 and 2. `None` means "no metadata says": run the heuristic.
pub fn from_metadata(gamma_tag: Option<&str>, transfer: Option<&str>) -> Option<ColorDecision> {
    if let Some(tag) = gamma_tag.filter(|t| !t.trim().is_empty()) {
        return Some(ColorDecision {
            profile: from_gamma_tag(tag),
            source: Source::Metadata,
            raw: Some(tag.trim().to_owned()),
        });
    }
    match transfer {
        // HLG stays `hlg`; PQ has no profile of its own yet and is flagged for review.
        Some("arib-std-b67") => Some(ColorDecision {
            profile: Profile::Hlg,
            source: Source::Metadata,
            raw: None,
        }),
        Some("smpte2084") => Some(ColorDecision {
            profile: Profile::Unknown,
            source: Source::Metadata,
            raw: Some("transfer=smpte2084".into()),
        }),
        _ => None,
    }
}

/// Frame statistics from ffmpeg `signalstats`, normalised to 0..1.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct FrameStats {
    /// 10th / 90th luma percentiles.
    pub y_low: f64,
    pub y_high: f64,
    pub sat_avg: f64,
}

/// Step 3. Log footage has a compressed luma range and low saturation. Calibrated on the
/// P0 fixtures (10-bit, scaled to 480 px): log clips have a luma spread (`YHIGH − YLOW`)
/// of 0.19–0.42 with saturation ≤ 0.025, Rec.709/HLG clips ≥ 0.46. It can't tell D-Log
/// from D-Log2, so it answers `dlog`; either way the result is marked unconfirmed.
pub fn heuristic(stats: &[FrameStats]) -> Profile {
    if stats.is_empty() {
        return Profile::Unknown;
    }
    let med = |f: fn(&FrameStats) -> f64| {
        let mut v: Vec<f64> = stats.iter().map(f).collect();
        v.sort_by(f64::total_cmp);
        v[v.len() / 2]
    };
    let spread = med(|s| s.y_high - s.y_low);
    let sat = med(|s| s.sat_avg);
    if spread < 0.30 || (spread < 0.45 && sat < 0.02) {
        Profile::Dlog
    } else {
        Profile::Rec709
    }
}

/// Measure [`FrameStats`] at 25/50/75% of the clip with ffmpeg.
pub async fn measure(
    ffmpeg: &Path,
    file: &Path,
    duration_s: f64,
    bit_depth: i64,
) -> anyhow::Result<Vec<FrameStats>> {
    let max = ((1u64 << bit_depth.clamp(8, 16)) - 1) as f64;
    let mut out = Vec::new();
    for frac in [0.25, 0.5, 0.75] {
        let t = format!("{:.3}", (duration_s * frac).max(0.0));
        let mut cmd = tokio::process::Command::new(ffmpeg);
        cmd.args(["-v", "error", "-ss", &t, "-i"])
            .arg(file)
            .args([
                "-frames:v",
                "1",
                "-vf",
                "scale=480:-2,signalstats,metadata=print:file=-",
                "-f",
                "null",
                "-",
            ])
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true);
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000);
        let o = tokio::time::timeout(std::time::Duration::from_secs(60), cmd.output()).await??;
        let text = String::from_utf8_lossy(&o.stdout);
        let get = |k: &str| {
            text.lines()
                .find_map(|l| l.strip_prefix(&format!("lavfi.signalstats.{k}=")))
                .and_then(|v| v.trim().parse::<f64>().ok())
        };
        if let (Some(lo), Some(hi), Some(sat)) = (get("YLOW"), get("YHIGH"), get("SATAVG")) {
            out.push(FrameStats {
                y_low: lo / max,
                y_high: hi / max,
                sat_avg: sat / max,
            });
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tag_mapping() {
        assert_eq!(from_gamma_tag("D-Log"), Profile::Dlog);
        assert_eq!(from_gamma_tag("D-Log2"), Profile::Dlog2);
        assert_eq!(from_gamma_tag("Rec.2100 HLG"), Profile::Hlg);
        assert_eq!(from_gamma_tag("Rec.709"), Profile::Rec709);
        let d = from_metadata(Some("D-Log3"), Some("bt709")).unwrap();
        assert_eq!(d.profile, Profile::Unknown);
        assert!(d.is_flagged());
        assert_eq!(d.raw.as_deref(), Some("D-Log3"));
        // No tag: bt709 says nothing, HLG transfer does.
        assert_eq!(from_metadata(None, Some("bt709")), None);
        assert_eq!(
            from_metadata(None, Some("arib-std-b67")).unwrap().profile,
            Profile::Hlg
        );
    }

    #[test]
    fn heuristic_on_fixture_numbers() {
        // (YLOW, YHIGH, SATAVG) in 10-bit units from the P0 fixtures at 2 s.
        let fx = |lo: f64, hi: f64, sat: f64| {
            vec![FrameStats {
                y_low: lo / 1023.0,
                y_high: hi / 1023.0,
                sat_avg: sat / 1023.0,
            }]
        };
        for (name, s) in [
            ("0002 D-Log", fx(253.0, 509.0, 25.0)),
            ("0003 D-Log", fx(233.0, 667.0, 9.6)),
            ("0004 D-Log2", fx(173.0, 385.0, 4.1)),
            ("0010 D-Log2", fx(139.0, 339.0, 5.9)),
        ] {
            assert_eq!(heuristic(&s), Profile::Dlog, "{name}");
        }
        for (name, s) in [
            ("0008 HLG", fx(165.0, 700.0, 19.0)),
            ("0009 709", fx(149.0, 690.0, 20.9)),
            ("0015 709", fx(196.0, 671.0, 21.7)),
            ("0017 709", fx(164.0, 684.0, 16.3)),
        ] {
            assert_eq!(heuristic(&s), Profile::Rec709, "{name}");
        }
    }
}
