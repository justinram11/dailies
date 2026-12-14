//! Small formatting helpers shared by the tools and resources.

use chrono::{DateTime, FixedOffset, NaiveDate, Utc};

pub use dailies_search::timecode;

/// Wall-clock time `ms` (unix ms) in the clip's zone (`tz_offset_min` east of UTC) as ISO
/// 8601 with offset, to the second: `2026-11-24T15:30:12+08:00`.
pub fn local_iso(ms: Option<i64>, tz_offset_min: Option<i64>) -> Option<String> {
    let t = local(ms, tz_offset_min)?;
    Some(t.format("%Y-%m-%dT%H:%M:%S%:z").to_string())
}

/// Local `HH:MM:SS` of `ms` in the clip's zone.
pub fn local_hms(ms: Option<i64>, tz_offset_min: Option<i64>) -> Option<String> {
    Some(local(ms, tz_offset_min)?.format("%H:%M:%S").to_string())
}

fn local(ms: Option<i64>, tz_offset_min: Option<i64>) -> Option<DateTime<FixedOffset>> {
    let utc = DateTime::<Utc>::from_timestamp_millis(ms?)?;
    let off = FixedOffset::east_opt((tz_offset_min.unwrap_or(0) * 60) as i32)?;
    Some(utc.with_timezone(&off))
}

/// Parse `YYYY-MM-DD`.
pub fn date(s: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d").ok()
}

/// Seconds rounded to milliseconds, so JSON stays short (`12.3` not `12.299999999`).
pub fn secs(s: f64) -> f64 {
    (s * 1000.0).round() / 1000.0
}

/// Seconds rounded to tenths (durations).
pub fn secs1(s: f64) -> f64 {
    (s * 10.0).round() / 10.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_times() {
        // 2026-11-24 07:30:12 UTC at UTC+8.
        let ms = 1_795_505_412_000;
        assert_eq!(
            local_iso(Some(ms), Some(480)).as_deref(),
            Some("2026-11-24T15:30:12+08:00")
        );
        assert_eq!(local_hms(Some(ms), Some(-300)).as_deref(), Some("02:30:12"));
        assert_eq!(local_iso(None, Some(0)), None);
        assert_eq!(secs(12.299_999_9), 12.3);
        assert_eq!(date("2026-11-24"), NaiveDate::from_ymd_opt(2026, 11, 24));
        assert_eq!(date("24/11/2026"), None);
    }
}
