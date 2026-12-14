//! Frame rates as exact rationals and SMPTE timecode (drop and non-drop frame).
//!
//! The Pocket 4 Pro writes 23.976 clips with non-drop timecode (`14:32:04:08`), 29.97 clips
//! with **drop-frame** timecode (`15:12:00;27`), and slow motion (29.97 video) with a 59.94
//! drop-frame timecode track (`15:10:02;48`), all read from the `tmcd` track via ffprobe
//! (docs/findings/editing-signals.md, "Timecode on the card"). Every interchange format
//! needs these as exact frame counts, so nothing here uses floating-point seconds except
//! at the edges.

use std::fmt;

/// A frame rate `num/den` frames per second (`24000/1001` = 23.976).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Rate {
    pub num: u32,
    pub den: u32,
}

impl Rate {
    pub const fn new(num: u32, den: u32) -> Self {
        Self { num, den }
    }

    /// Parse ffprobe's `24000/1001` (or `25`).
    pub fn parse(s: &str) -> Option<Self> {
        let (a, b) = s.trim().split_once('/').unwrap_or((s.trim(), "1"));
        let (num, den): (u32, u32) = (a.trim().parse().ok()?, b.trim().parse().ok()?);
        (num > 0 && den > 0).then(|| Self { num, den }.reduced())
    }

    /// The rational for a float rate, snapping NTSC rates (23.976, 29.97, 59.94, 119.88,
    /// 239.76) to `n*1000/1001` and others to whole numbers when close.
    pub fn from_f64(fps: f64) -> Option<Self> {
        if !(fps.is_finite() && fps > 0.0) {
            return None;
        }
        let ntsc = (fps * 1001.0 / 1000.0).round();
        if ntsc >= 1.0 && (fps - ntsc * 1000.0 / 1001.0).abs() < 0.005 && fps.fract() > 0.5 {
            return Some(Self::new(ntsc as u32 * 1000, 1001));
        }
        if (fps - fps.round()).abs() < 0.005 {
            return Some(Self::new(fps.round() as u32, 1));
        }
        Some(Self::new((fps * 1000.0).round() as u32, 1000).reduced())
    }

    fn reduced(self) -> Self {
        fn gcd(a: u32, b: u32) -> u32 {
            if b == 0 { a } else { gcd(b, a % b) }
        }
        let g = gcd(self.num, self.den).max(1);
        Self::new(self.num / g, self.den / g)
    }

    pub fn fps(self) -> f64 {
        self.num as f64 / self.den as f64
    }

    /// The timecode base: frames counted per "second" of timecode (24 for 23.976, 30 for
    /// 29.97, 60 for 59.94).
    pub fn nominal(self) -> u32 {
        (self.fps()).round().max(1.0) as u32
    }

    /// An NTSC-family rate (`n*1000/1001`).
    pub fn is_ntsc(self) -> bool {
        self.den == 1001
    }

    /// Whether drop-frame timecode exists at this rate (29.97 and 59.94).
    pub fn drop_frame_capable(self) -> bool {
        self.is_ntsc() && self.nominal().is_multiple_of(30)
    }

    /// One frame as FCPXML rational seconds: `1001/24000s`.
    pub fn frame_duration_fcp(self) -> String {
        format!("{}/{}s", self.den, self.num)
    }

    /// `n` frames at this rate as FCPXML rational seconds (`n*den/num s`, reduced).
    pub fn frames_to_fcp(self, n: i64) -> String {
        fcp_time(n * self.den as i64, self.num as i64)
    }

    /// Seconds → nearest frame.
    pub fn frames_at(self, secs: f64) -> i64 {
        (secs * self.num as f64 / self.den as f64).round() as i64
    }

    pub fn secs(self, frames: i64) -> f64 {
        frames as f64 * self.den as f64 / self.num as f64
    }

    /// Frames at `self` → frames at `other`, rounded (same instant).
    pub fn convert(self, frames: i64, other: Rate) -> i64 {
        let num = frames as i128 * self.den as i128 * other.num as i128;
        let den = self.num as i128 * other.den as i128;
        ((num * 2 + den) / (den * 2)) as i64 // round half up (frames >= 0)
    }

    /// A short label: `23.976`, `29.97`, `25`.
    pub fn label(self) -> String {
        if self.den == 1 {
            return self.num.to_string();
        }
        let s = format!("{:.3}", self.fps());
        let s = s.trim_end_matches('0').trim_end_matches('.');
        s.to_owned()
    }
}

impl serde::Serialize for Rate {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_string())
    }
}

impl fmt::Display for Rate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.num, self.den)
    }
}

/// `num/den` seconds as FCPXML time (`0s`, `5s`, `1001/24000s`), reduced.
pub fn fcp_time(num: i64, den: i64) -> String {
    fn gcd(a: i64, b: i64) -> i64 {
        if b == 0 { a.abs() } else { gcd(b, a % b) }
    }
    if num == 0 {
        return "0s".into();
    }
    let g = gcd(num, den).max(1);
    let (n, d) = (num / g, den / g);
    if d == 1 {
        format!("{n}s")
    } else {
        format!("{n}/{d}s")
    }
}

/// SMPTE timecode at a nominal rate (`fps` = 24, 25, 30, 60…), drop-frame or not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TcFormat {
    pub nominal: u32,
    pub drop: bool,
}

impl TcFormat {
    pub fn for_rate(rate: Rate, drop: bool) -> Self {
        Self {
            nominal: rate.nominal(),
            drop: drop && rate.drop_frame_capable(),
        }
    }

    /// Frames dropped per minute (2 at 29.97, 4 at 59.94).
    fn dropped(self) -> i64 {
        if self.drop {
            (self.nominal as i64 / 30) * 2
        } else {
            0
        }
    }

    /// `HH:MM:SS:FF` (or `;FF` for drop frame) → frame count since 00:00:00:00.
    pub fn parse(self, tc: &str) -> Option<i64> {
        let tc = tc.trim();
        let parts: Vec<&str> = tc.split([':', ';', '.', ',']).collect();
        if parts.len() != 4 {
            return None;
        }
        let v: Vec<i64> = parts
            .iter()
            .map(|p| p.parse::<i64>().ok())
            .collect::<Option<_>>()?;
        let (h, m, s, f) = (v[0], v[1], v[2], v[3]);
        let fps = self.nominal as i64;
        if m >= 60 || s >= 60 || f >= fps || h < 0 || m < 0 || s < 0 || f < 0 {
            return None;
        }
        let total_min = h * 60 + m;
        let d = self.dropped();
        Some((h * 3600 + m * 60 + s) * fps + f - d * (total_min - total_min / 10))
    }

    /// Frame count since 00:00:00:00 → `HH:MM:SS:FF` / `HH:MM:SS;FF`.
    pub fn format(self, frames: i64) -> String {
        let fps = self.nominal as i64;
        let mut n = frames.max(0);
        let d = self.dropped();
        if d > 0 {
            let per_10min = fps * 600 - d * 9;
            let per_min = fps * 60 - d;
            let tens = n / per_10min;
            let rem = n % per_10min;
            n += d * 9 * tens;
            if rem > d {
                n += d * ((rem - d) / per_min);
            }
        }
        let f = n % fps;
        let s = (n / fps) % 60;
        let m = (n / (fps * 60)) % 60;
        let h = (n / (fps * 3600)) % 24;
        let sep = if self.drop { ';' } else { ':' };
        format!("{h:02}:{m:02}:{s:02}{sep}{f:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rates() {
        assert_eq!(Rate::parse("24000/1001"), Some(Rate::new(24000, 1001)));
        assert_eq!(Rate::parse("50/2"), Some(Rate::new(25, 1)));
        assert_eq!(Rate::parse("0/0"), None);
        assert_eq!(Rate::from_f64(23.976), Some(Rate::new(24000, 1001)));
        assert_eq!(Rate::from_f64(29.97002997), Some(Rate::new(30000, 1001)));
        assert_eq!(Rate::from_f64(59.94), Some(Rate::new(60000, 1001)));
        assert_eq!(Rate::from_f64(239.76), Some(Rate::new(240000, 1001)));
        assert_eq!(Rate::from_f64(25.0), Some(Rate::new(25, 1)));
        assert_eq!(Rate::from_f64(30.0), Some(Rate::new(30, 1)));
        let r = Rate::new(24000, 1001);
        assert_eq!(r.nominal(), 24);
        assert!(!r.drop_frame_capable());
        assert!(Rate::new(30000, 1001).drop_frame_capable());
        assert_eq!(r.frame_duration_fcp(), "1001/24000s");
        assert_eq!(r.frames_to_fcp(24), "1001/1000s");
        assert_eq!(Rate::new(25, 1).frames_to_fcp(50), "2s");
        assert_eq!(r.label(), "23.976");
        assert_eq!(Rate::new(30000, 1001).label(), "29.97");
        // 59.94 frame 48 = 29.97 frame 24.
        assert_eq!(
            Rate::new(60000, 1001).convert(48, Rate::new(30000, 1001)),
            24
        );
        assert_eq!(r.frames_at(1.0), 24);
    }

    #[test]
    fn non_drop_timecode() {
        let f = TcFormat::for_rate(Rate::new(24000, 1001), false);
        let n = f.parse("14:32:04:08").unwrap();
        assert_eq!(n, (14 * 3600 + 32 * 60 + 4) * 24 + 8);
        assert_eq!(f.format(n), "14:32:04:08");
        assert_eq!(f.parse("01:00:00:00"), Some(86400));
        assert_eq!(f.parse("00:00:00:24"), None);
    }

    #[test]
    fn drop_frame_timecode() {
        let f = TcFormat::for_rate(Rate::new(30000, 1001), true);
        assert!(f.drop);
        // The classic checkpoints.
        assert_eq!(f.parse("00:01:00;02"), Some(1800));
        assert_eq!(f.format(1800), "00:01:00;02");
        assert_eq!(f.format(1799), "00:00:59;29");
        assert_eq!(f.parse("00:10:00;00"), Some(17982));
        assert_eq!(f.parse("01:00:00;00"), Some(107892));
        assert_eq!(f.format(107892), "01:00:00;00");
        // Round trip over a day, every 997th frame.
        for n in (0..(24 * 107892)).step_by(997) {
            assert_eq!(f.parse(&f.format(n)), Some(n), "{n}");
        }
        // 59.94 drops 4 per minute.
        let g = TcFormat::for_rate(Rate::new(60000, 1001), true);
        assert_eq!(g.parse("00:01:00;04"), Some(3600));
        assert_eq!(g.format(3600), "00:01:00;04");
        let n = g.parse("15:10:02;48").unwrap();
        assert_eq!(g.format(n), "15:10:02;48");
        // Drop frame is ignored where it doesn't exist.
        assert!(!TcFormat::for_rate(Rate::new(25, 1), true).drop);
    }
}
