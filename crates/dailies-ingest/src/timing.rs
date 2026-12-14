//! Clip start time and display zone (P2-T5).
//!
//! Let `delta = filename_time − creation_time` (both read as UTC):
//!
//! | Case | Result |
//! |---|---|
//! | within ±2 s of a non-zero multiple of 15 min, −12 h ≤ delta ≤ +14 h | `start = creation_time`, `synced` |
//! | `|delta| ≤ 2 s` | ambiguous: treat as local time in the import zone, `unsynced_assumed`, "check time" |
//! | anything else | keep `creation_time`, flag `unexpected` |
//!
//! The display zone is the import zone (config `timezone`, default the system zone), or
//! the card's override. The camera's own zone is never used for display.

use std::str::FromStr;

use chrono::{DateTime, FixedOffset, LocalResult, NaiveDate, NaiveDateTime, Offset, TimeZone, Utc};
use serde::Serialize;

pub const TOLERANCE_MS: i64 = 2_000;
const QUARTER_HOUR_MS: i64 = 15 * 60_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TimeSource {
    Synced,
    UnsyncedAssumed,
    User,
}

impl TimeSource {
    pub fn as_str(self) -> &'static str {
        match self {
            TimeSource::Synced => "synced",
            TimeSource::UnsyncedAssumed => "unsynced_assumed",
            TimeSource::User => "user",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TimeFlag {
    /// Ambiguous sync state: show a "check time" badge.
    Check,
    /// The delta fits no rule.
    Unexpected,
}

impl TimeFlag {
    pub fn as_str(self) -> &'static str {
        match self {
            TimeFlag::Check => "check",
            TimeFlag::Unexpected => "unexpected",
        }
    }
}

/// A display / import zone.
#[derive(Debug, Clone, PartialEq)]
pub enum Zone {
    /// The system zone (config `timezone = "auto"`).
    Local,
    Named(chrono_tz::Tz),
    Fixed(FixedOffset),
}

impl Zone {
    /// `"auto"`, an IANA name (`"Asia/Kolkata"`) or a fixed offset (`"+05:30"`, `"UTC"`).
    pub fn parse(s: &str) -> Result<Self, String> {
        let s = s.trim();
        if s.is_empty() || s.eq_ignore_ascii_case("auto") || s.eq_ignore_ascii_case("local") {
            return Ok(Zone::Local);
        }
        if s.eq_ignore_ascii_case("utc") || s == "Z" {
            return Ok(Zone::Fixed(FixedOffset::east_opt(0).expect("0")));
        }
        if s.starts_with('+') || s.starts_with('-') {
            let sign = if s.starts_with('-') { -1 } else { 1 };
            let (h, m) = s[1..].split_once(':').unwrap_or((&s[1..], "0"));
            let (h, m): (i32, i32) = (
                h.parse().map_err(|_| format!("bad offset {s:?}"))?,
                m.parse().map_err(|_| format!("bad offset {s:?}"))?,
            );
            return FixedOffset::east_opt(sign * (h * 3600 + m * 60))
                .map(Zone::Fixed)
                .ok_or_else(|| format!("bad offset {s:?}"));
        }
        chrono_tz::Tz::from_str(s)
            .map(Zone::Named)
            .map_err(|_| format!("unknown time zone {s:?}"))
    }

    /// UTC offset of this zone at `t`, in minutes.
    pub fn offset_min(&self, t: DateTime<Utc>) -> i32 {
        let secs = match self {
            Zone::Local => chrono::Local
                .offset_from_utc_datetime(&t.naive_utc())
                .fix()
                .local_minus_utc(),
            Zone::Named(tz) => tz
                .offset_from_utc_datetime(&t.naive_utc())
                .fix()
                .local_minus_utc(),
            Zone::Fixed(f) => f.local_minus_utc(),
        };
        secs / 60
    }

    /// Interpret a wall-clock time in this zone. In a DST gap the time is shifted forward
    /// by the gap; in an overlap the earlier instant is used.
    pub fn to_utc(&self, local: NaiveDateTime) -> DateTime<Utc> {
        fn pick<T: TimeZone>(
            r: LocalResult<DateTime<T>>,
            z: &T,
            local: NaiveDateTime,
        ) -> DateTime<Utc> {
            match r {
                LocalResult::Single(d) | LocalResult::Ambiguous(d, _) => d.with_timezone(&Utc),
                LocalResult::None => {
                    let later = local + chrono::Duration::hours(1);
                    z.from_local_datetime(&later)
                        .earliest()
                        .map(|d| d.with_timezone(&Utc) - chrono::Duration::hours(1))
                        .unwrap_or_else(|| local.and_utc())
                }
            }
        }
        match self {
            Zone::Local => pick(
                chrono::Local.from_local_datetime(&local),
                &chrono::Local,
                local,
            ),
            Zone::Named(tz) => pick(tz.from_local_datetime(&local), tz, local),
            Zone::Fixed(f) => pick(f.from_local_datetime(&local), f, local),
        }
    }

    /// The local calendar date of `t` in this zone.
    pub fn local_date(&self, t: DateTime<Utc>) -> NaiveDate {
        let off = FixedOffset::east_opt(self.offset_min(t) * 60).expect("valid offset");
        t.with_timezone(&off).date_naive()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ClipTime {
    pub start_utc: DateTime<Utc>,
    pub source: TimeSource,
    pub flag: Option<TimeFlag>,
    /// Display zone offset at `start_utc`, minutes.
    pub tz_offset_min: i32,
    /// Day bucket: local date in the display zone. Fixes the `originals/` folder.
    pub local_date: NaiveDate,
    /// `filename − creation`, ms (diagnostics).
    pub delta_ms: Option<i64>,
}

/// `YYYYMMDDhhmmss` → naive time.
pub fn parse_filename_time(ts: &str) -> Option<NaiveDateTime> {
    NaiveDateTime::parse_from_str(ts, "%Y%m%d%H%M%S").ok()
}

/// Apply the P2-T5 rule. `filename_time` is the naive camera-zone time from the file name,
/// `creation_time` the container time read as UTC. Either may be missing (non-DJI files):
/// with only a creation time it is trusted as UTC; with only a filename time it's treated
/// as local in the import zone and flagged.
pub fn resolve(
    filename_time: Option<NaiveDateTime>,
    creation_time: Option<DateTime<Utc>>,
    zone: &Zone,
) -> Option<ClipTime> {
    let finish = |start: DateTime<Utc>, source, flag, delta_ms| ClipTime {
        start_utc: start,
        source,
        flag,
        tz_offset_min: zone.offset_min(start),
        local_date: zone.local_date(start),
        delta_ms,
    };
    match (filename_time, creation_time) {
        (Some(f), Some(c)) => {
            let delta = (f.and_utc() - c).num_milliseconds();
            let nearest = (delta as f64 / QUARTER_HOUR_MS as f64).round() as i64 * QUARTER_HOUR_MS;
            let off_grid = (delta - nearest).abs();
            if delta.abs() <= TOLERANCE_MS {
                // Clock never synced (local time labelled UTC), or synced at UTC+0.
                let start = zone.to_utc(c.naive_utc());
                Some(finish(
                    start,
                    TimeSource::UnsyncedAssumed,
                    Some(TimeFlag::Check),
                    Some(delta),
                ))
            } else if nearest != 0
                && off_grid <= TOLERANCE_MS
                && (-12 * 3_600_000..=14 * 3_600_000).contains(&nearest)
            {
                Some(finish(c, TimeSource::Synced, None, Some(delta)))
            } else {
                Some(finish(
                    c,
                    TimeSource::Synced,
                    Some(TimeFlag::Unexpected),
                    Some(delta),
                ))
            }
        }
        (None, Some(c)) => Some(finish(c, TimeSource::Synced, None, None)),
        (Some(f), None) => Some(finish(
            zone.to_utc(f),
            TimeSource::UnsyncedAssumed,
            Some(TimeFlag::Check),
            None,
        )),
        (None, None) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn la() -> Zone {
        Zone::parse("America/Los_Angeles").unwrap()
    }
    fn fname(s: &str) -> Option<NaiveDateTime> {
        parse_filename_time(s)
    }
    fn utc(s: &str) -> Option<DateTime<Utc>> {
        Some(DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc))
    }

    #[test]
    fn clip_0001_unsynced_local_labelled_utc() {
        let t = resolve(fname("20261124154044"), utc("2026-11-24T15:40:44Z"), &la()).unwrap();
        assert_eq!(t.source, TimeSource::UnsyncedAssumed);
        assert_eq!(t.flag, Some(TimeFlag::Check));
        // 15:40:44 PST = 23:40:44Z
        assert_eq!(t.start_utc, utc("2026-11-24T23:40:44Z").unwrap());
        assert_eq!(t.tz_offset_min, -480);
        assert_eq!(t.local_date.to_string(), "2026-11-24");
    }

    #[test]
    fn clip_0002_synced_filename_in_utc8() {
        let t = resolve(fname("20261125075231"), utc("2026-11-24T23:52:31Z"), &la()).unwrap();
        assert_eq!(t.source, TimeSource::Synced);
        assert_eq!(t.flag, None);
        assert_eq!(t.start_utc, utc("2026-11-24T23:52:31Z").unwrap());
        // Display zone is the import zone, not the camera's UTC+8.
        assert_eq!(t.local_date.to_string(), "2026-11-24");
        assert_eq!(t.delta_ms, Some(8 * 3_600_000));
    }

    #[test]
    fn clip_0016_one_second_skew() {
        let t = resolve(fname("20261125084239"), utc("2026-11-25T00:42:40Z"), &la()).unwrap();
        assert_eq!(t.source, TimeSource::Synced);
        assert_eq!(t.flag, None);
        assert_eq!(t.start_utc, utc("2026-11-25T00:42:40Z").unwrap());
        assert_eq!(
            t.local_date.to_string(),
            "2026-11-24",
            "16:42 PST is still the 24th"
        );
    }

    #[test]
    fn india_plus_0530_and_nepal_plus_0545() {
        let t = resolve(fname("20261125052231"), utc("2026-11-24T23:52:31Z"), &la()).unwrap();
        assert_eq!(t.source, TimeSource::Synced);
        assert_eq!(t.flag, None);
        let t = resolve(fname("20261125053731"), utc("2026-11-24T23:52:31Z"), &la()).unwrap();
        assert_eq!(t.flag, None, "+5:45");
    }

    #[test]
    fn utc_zero_camera_is_ambiguous() {
        // Camera synced and set to UTC+0: filename == creation_time. Indistinguishable from
        // "never synced"; with an import zone of UTC it still lands on the right instant.
        let utc0 = Zone::parse("UTC").unwrap();
        let t = resolve(fname("20261124235231"), utc("2026-11-24T23:52:31Z"), &utc0).unwrap();
        assert_eq!(t.source, TimeSource::UnsyncedAssumed);
        assert_eq!(t.flag, Some(TimeFlag::Check));
        assert_eq!(t.start_utc, utc("2026-11-24T23:52:31Z").unwrap());
    }

    #[test]
    fn odd_delta_is_flagged_and_keeps_creation_time() {
        let t = resolve(fname("20261125080000"), utc("2026-11-24T23:52:31Z"), &la()).unwrap();
        assert_eq!(t.flag, Some(TimeFlag::Unexpected));
        assert_eq!(t.start_utc, utc("2026-11-24T23:52:31Z").unwrap());
        // Beyond +14 h.
        let t = resolve(fname("20261125160000"), utc("2026-11-24T00:00:00Z"), &la()).unwrap();
        assert_eq!(t.flag, Some(TimeFlag::Unexpected));
    }

    #[test]
    fn mixed_card_sorts_by_true_time() {
        let z = la();
        let c1 = resolve(fname("20261124154044"), utc("2026-11-24T15:40:44Z"), &z).unwrap();
        let c2 = resolve(fname("20261125075231"), utc("2026-11-24T23:52:31Z"), &z).unwrap();
        let c16 = resolve(fname("20261125084239"), utc("2026-11-25T00:42:40Z"), &z).unwrap();
        let mut v = [&c16, &c2, &c1];
        v.sort_by_key(|c| c.start_utc);
        assert_eq!(v, [&c1, &c2, &c16]);
    }

    #[test]
    fn zones_parse() {
        assert!(matches!(Zone::parse("auto"), Ok(Zone::Local)));
        assert_eq!(Zone::parse("+05:30").unwrap().offset_min(Utc::now()), 330);
        assert_eq!(Zone::parse("-03:00").unwrap().offset_min(Utc::now()), -180);
        assert!(Zone::parse("Mars/Olympus").is_err());
        let kolkata = Zone::parse("Asia/Kolkata").unwrap();
        assert_eq!(kolkata.offset_min(Utc::now()), 330);
    }
}
