//! Date expressions in queries (P7-T1): `2026-11-24`, `2026-11`, `yesterday`, `last weekend`,
//! `in March`, `Nov 24`, `since 2026-11-01`, `from Nov 20 to Nov 22`, `3 days ago`, ...
//!
//! Everything resolves to an inclusive range of **local dates** (`clips.local_date`, the day
//! bucket fixed at ingest, P2-T5) relative to `today`. Ambiguous references pick the most
//! recent past occurrence: "March" in November is this March, in February last March.

use chrono::{Datelike, Duration, NaiveDate, Weekday};
use serde::{Deserialize, Serialize};

/// Inclusive local-date range; `None` = open on that side.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DateRange {
    pub from: Option<NaiveDate>,
    pub to: Option<NaiveDate>,
}

impl DateRange {
    pub fn day(d: NaiveDate) -> Self {
        Self::span(d, d)
    }
    pub fn span(a: NaiveDate, b: NaiveDate) -> Self {
        Self {
            from: Some(a.min(b)),
            to: Some(a.max(b)),
        }
    }
    pub fn is_open(&self) -> bool {
        self.from.is_none() && self.to.is_none()
    }
    /// Both constraints at once (two date expressions in one query).
    pub fn intersect(self, o: DateRange) -> DateRange {
        DateRange {
            from: match (self.from, o.from) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, b) => a.or(b),
            },
            to: match (self.to, o.to) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            },
        }
    }

    /// Short human label for a filter chip: "Nov 24, 2026", "Nov 21–22, 2026", "Nov 2026",
    /// "since Nov 1, 2026".
    pub fn label(&self) -> String {
        match (self.from, self.to) {
            (Some(a), Some(b)) if a == b => fmt_day(a),
            (Some(a), Some(b)) => {
                if a.day() == 1 && a.month() == 1 && b.month() == 12 && b.day() == 31 {
                    if a.year() == b.year() {
                        return a.year().to_string();
                    }
                    return format!("{}–{}", a.year(), b.year());
                }
                if a.day() == 1 && b == last_of_month(b) && a.year() == b.year() {
                    if a.month() == b.month() {
                        return format!("{} {}", MONTH_ABBR[a.month0() as usize], a.year());
                    }
                    return format!(
                        "{}–{} {}",
                        MONTH_ABBR[a.month0() as usize],
                        MONTH_ABBR[b.month0() as usize],
                        a.year()
                    );
                }
                if a.year() == b.year() && a.month() == b.month() {
                    format!(
                        "{} {}–{}, {}",
                        MONTH_ABBR[a.month0() as usize],
                        a.day(),
                        b.day(),
                        a.year()
                    )
                } else if a.year() == b.year() {
                    format!(
                        "{} {} – {} {}, {}",
                        MONTH_ABBR[a.month0() as usize],
                        a.day(),
                        MONTH_ABBR[b.month0() as usize],
                        b.day(),
                        a.year()
                    )
                } else {
                    format!("{} – {}", fmt_day(a), fmt_day(b))
                }
            }
            (Some(a), None) => format!("since {}", fmt_day(a)),
            (None, Some(b)) => format!("until {}", fmt_day(b)),
            (None, None) => "any date".into(),
        }
    }
}

const MONTH_ABBR: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

fn fmt_day(d: NaiveDate) -> String {
    format!(
        "{} {}, {}",
        MONTH_ABBR[d.month0() as usize],
        d.day(),
        d.year()
    )
}

fn last_of_month(d: NaiveDate) -> NaiveDate {
    let (y, m) = if d.month() == 12 {
        (d.year() + 1, 1)
    } else {
        (d.year(), d.month() + 1)
    };
    NaiveDate::from_ymd_opt(y, m, 1).unwrap() - Duration::days(1)
}

fn month_range(y: i32, m: u32) -> Option<DateRange> {
    let a = NaiveDate::from_ymd_opt(y, m, 1)?;
    Some(DateRange::span(a, last_of_month(a)))
}

fn year_range(y: i32) -> Option<DateRange> {
    Some(DateRange::span(
        NaiveDate::from_ymd_opt(y, 1, 1)?,
        NaiveDate::from_ymd_opt(y, 12, 31)?,
    ))
}

fn week_of(d: NaiveDate) -> DateRange {
    let mon = d - Duration::days(d.weekday().num_days_from_monday() as i64);
    DateRange::span(mon, mon + Duration::days(6))
}

fn month_name(w: &str) -> Option<(u32, bool)> {
    // (month, unambiguous). "may" and "march" are also ordinary words, and the short forms
    // are too, so those need a day, a year or a preposition next to them.
    const FULL: [&str; 12] = [
        "january",
        "february",
        "march",
        "april",
        "may",
        "june",
        "july",
        "august",
        "september",
        "october",
        "november",
        "december",
    ];
    if let Some(i) = FULL.iter().position(|m| *m == w) {
        return Some((i as u32 + 1, !matches!(w, "may" | "march")));
    }
    let abbr = [
        ("jan", 1),
        ("feb", 2),
        ("mar", 3),
        ("apr", 4),
        ("jun", 6),
        ("jul", 7),
        ("aug", 8),
        ("sep", 9),
        ("sept", 9),
        ("oct", 10),
        ("nov", 11),
        ("dec", 12),
    ];
    abbr.iter()
        .find(|(a, _)| *a == w || format!("{a}.") == w)
        .map(|(_, m)| (*m, false))
}

fn weekday(w: &str) -> Option<Weekday> {
    Some(match w {
        "monday" | "mondays" => Weekday::Mon,
        "tuesday" | "tuesdays" => Weekday::Tue,
        "wednesday" | "wednesdays" => Weekday::Wed,
        "thursday" | "thursdays" => Weekday::Thu,
        "friday" | "fridays" => Weekday::Fri,
        "saturday" | "saturdays" => Weekday::Sat,
        "sunday" | "sundays" => Weekday::Sun,
        _ => return None,
    })
}

/// "24", "24th", "1st", "2nd,", "3rd" → day of month.
fn day_num(w: &str) -> Option<u32> {
    let w = w.trim_end_matches(',');
    let digits = w
        .strip_suffix("st")
        .or_else(|| w.strip_suffix("nd"))
        .or_else(|| w.strip_suffix("rd"))
        .or_else(|| w.strip_suffix("th"))
        .unwrap_or(w);
    if digits.is_empty() || digits.len() > 2 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let d: u32 = digits.parse().ok()?;
    (1..=31).contains(&d).then_some(d)
}

fn year_num(w: &str) -> Option<i32> {
    let w = w.trim_end_matches(',');
    if w.len() != 4 || !w.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let y: i32 = w.parse().ok()?;
    (1990..=2100).contains(&y).then_some(y)
}

fn small_num(w: &str) -> Option<i64> {
    let n = match w {
        "a" | "an" | "one" => 1,
        "two" => 2,
        "three" => 3,
        "four" => 4,
        "five" => 5,
        "six" => 6,
        "seven" => 7,
        "ten" => 10,
        _ => {
            if w.is_empty() || w.len() > 3 || !w.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            w.parse().ok()?
        }
    };
    (1..=400).contains(&n).then_some(n)
}

/// ISO forms in one token: `2026-11-24`, `2026/11/24`, `2026-11`, `2026`, `A..B`.
fn iso(w: &str) -> Option<DateRange> {
    if let Some((a, b)) = w.split_once("..") {
        let (a, b) = (iso(a)?, iso(b)?);
        return Some(DateRange {
            from: a.from,
            to: b.to,
        });
    }
    let parts: Vec<&str> = w.split(['-', '/']).collect();
    let num = |s: &str, len: usize| -> Option<u32> {
        (s.len() == len || (len == 2 && s.len() == 1))
            .then(|| s.parse().ok())
            .flatten()
    };
    match parts.as_slice() {
        [y] => year_range(year_num(y)?),
        [y, m] if y.len() == 4 => month_range(year_num(y)?, num(m, 2)?),
        [y, m, d] if y.len() == 4 => Some(DateRange::day(NaiveDate::from_ymd_opt(
            year_num(y)?,
            num(m, 2)?,
            num(d, 2)?,
        )?)),
        _ => None,
    }
}

/// Most recent `month`/`day` not after `today` (or in `year` when given).
fn month_day(today: NaiveDate, m: u32, d: u32, year: Option<i32>) -> Option<DateRange> {
    if let Some(y) = year {
        return NaiveDate::from_ymd_opt(y, m, d).map(DateRange::day);
    }
    let this = NaiveDate::from_ymd_opt(today.year(), m, d);
    match this {
        Some(x) if x <= today => Some(DateRange::day(x)),
        _ => NaiveDate::from_ymd_opt(today.year() - 1, m, d).map(DateRange::day),
    }
}

fn recent_month(today: NaiveDate, m: u32, year: Option<i32>) -> Option<DateRange> {
    let y = year.unwrap_or(if m <= today.month() {
        today.year()
    } else {
        today.year() - 1
    });
    month_range(y, m)
}

/// The most recent `wd` on or before `today` (`strict`: before).
fn recent_weekday(today: NaiveDate, wd: Weekday, strict: bool) -> NaiveDate {
    let mut back =
        (7 + today.weekday().num_days_from_monday() as i64 - wd.num_days_from_monday() as i64) % 7;
    if strict && back == 0 {
        back = 7;
    }
    today - Duration::days(back)
}

/// The weekend (Sat–Sun) we are in, else the one just before `today`.
fn recent_weekend(today: NaiveDate, strict: bool) -> DateRange {
    let sat = match today.weekday() {
        Weekday::Sat if !strict => today,
        Weekday::Sun if !strict => today - Duration::days(1),
        _ => recent_weekday(today, Weekday::Sat, true),
    };
    let sat = if strict && matches!(today.weekday(), Weekday::Sun) {
        today - Duration::days(8)
    } else {
        sat
    };
    DateRange::span(sat, sat + Duration::days(1))
}

/// A single date or period starting at `w[i]`. `prefixed` = a preposition ("in", "on",
/// "since"...) came before it, which makes ambiguous month names count.
fn point(w: &[&str], i: usize, today: NaiveDate, prefixed: bool) -> Option<(usize, DateRange)> {
    let at = |k: usize| w.get(i + k).copied().unwrap_or("");
    let a = at(0);
    match a {
        "today" | "tonight" => return Some((1, DateRange::day(today))),
        "yesterday" => return Some((1, DateRange::day(today - Duration::days(1)))),
        "weekend" => return Some((1, recent_weekend(today, false))),
        _ => {}
    }
    if a == "the" && at(1) == "weekend" {
        return Some((2, recent_weekend(today, false)));
    }
    if a == "the" && at(1) == "day" && at(2) == "before" && at(3) == "yesterday" {
        return Some((4, DateRange::day(today - Duration::days(2))));
    }
    if let Some(r) = iso(a) {
        // A bare 4-digit number is only a year next to a preposition ("in 2025").
        if a.len() != 4 || prefixed {
            return Some((1, r));
        }
    }
    // last / this / past / previous + unit
    if matches!(a, "last" | "this" | "past" | "previous") {
        let b = at(1);
        let last = a != "this";
        match b {
            "weekend" => return Some((2, recent_weekend(today, a != "this"))),
            "week" => {
                return Some((
                    2,
                    match a {
                        "this" => DateRange::span(week_of(today).from.unwrap(), today),
                        "past" => DateRange::span(today - Duration::days(6), today),
                        _ => week_of(today - Duration::days(7)),
                    },
                ));
            }
            "month" => {
                let first = today.with_day(1).unwrap();
                return Some((
                    2,
                    match a {
                        "this" => DateRange::span(first, today),
                        "past" => DateRange::span(today - Duration::days(30), today),
                        _ => {
                            let prev = first - Duration::days(1);
                            month_range(prev.year(), prev.month())?
                        }
                    },
                ));
            }
            "year" => {
                return Some((
                    2,
                    match a {
                        "this" => {
                            DateRange::span(NaiveDate::from_ymd_opt(today.year(), 1, 1)?, today)
                        }
                        "past" => DateRange::span(today - Duration::days(365), today),
                        _ => year_range(today.year() - 1)?,
                    },
                ));
            }
            "night" if a == "last" => {
                return Some((2, DateRange::day(today - Duration::days(1))));
            }
            _ => {}
        }
        if let Some(wd) = weekday(b) {
            let d = if a == "this" {
                week_of(today).from.unwrap() + Duration::days(wd.num_days_from_monday() as i64)
            } else {
                recent_weekday(today, wd, true)
            };
            return Some((2, DateRange::day(d)));
        }
        if let Some((m, _)) = month_name(b).filter(|_| last) {
            // "last March": the most recent March that is over.
            let y = if m < today.month() {
                today.year()
            } else {
                today.year() - 1
            };
            return Some((2, month_range(y, m)?));
        }
        // last|past N days/weeks/months
        if let Some(n) = small_num(b).filter(|_| last) {
            let span = match at(2) {
                "days" | "day" => Some(n - 1),
                "weeks" | "week" => Some(n * 7 - 1),
                "months" | "month" => Some(n * 30 - 1),
                _ => None,
            };
            if let Some(s) = span {
                return Some((3, DateRange::span(today - Duration::days(s), today)));
            }
        }
    }
    // N days/weeks/months ago
    if let Some(n) = small_num(a)
        && at(2) == "ago"
    {
        let r = match at(1) {
            "day" | "days" => Some(DateRange::day(today - Duration::days(n))),
            "week" | "weeks" => Some(week_of(today - Duration::days(7 * n))),
            "month" | "months" => {
                let mut y = today.year();
                let mut m = today.month() as i64 - n;
                while m < 1 {
                    m += 12;
                    y -= 1;
                }
                month_range(y, m as u32)
            }
            "year" | "years" => year_range(today.year() - n as i32),
            _ => None,
        };
        if let Some(r) = r {
            return Some((3, r));
        }
    }
    if let Some(wd) = weekday(a) {
        return Some((1, DateRange::day(recent_weekday(today, wd, false))));
    }
    // Month forms: "Nov 24", "Nov 24, 2026", "November 2026", "November".
    if let Some((m, clear)) = month_name(a) {
        if let Some(d) = day_num(at(1)) {
            if let Some(y) = year_num(at(2)) {
                return Some((3, month_day(today, m, d, Some(y))?));
            }
            return Some((2, month_day(today, m, d, None)?));
        }
        if let Some(y) = year_num(at(1)) {
            return Some((2, recent_month(today, m, Some(y))?));
        }
        if clear || prefixed {
            return Some((1, recent_month(today, m, None)?));
        }
        return None;
    }
    // "24 Nov", "24th of November 2026"
    if let Some(d) = day_num(a) {
        let (k, mw) = if at(1) == "of" {
            (2, at(2))
        } else {
            (1, at(1))
        };
        if let Some((m, _)) = month_name(mw) {
            if let Some(y) = year_num(at(k + 1)) {
                return Some((k + 2, month_day(today, m, d, Some(y))?));
            }
            return Some((k + 1, month_day(today, m, d, None)?));
        }
    }
    None
}

/// A date expression at `w[i]`, with its preposition: returns the tokens consumed and the
/// range. `w` are lower-cased words; tokens that must not take part (quoted phrases,
/// `key:value`) should be passed as an empty string.
pub fn match_date(w: &[&str], i: usize, today: NaiveDate) -> Option<(usize, DateRange)> {
    let a = w.get(i).copied().unwrap_or("");
    match a {
        "since" | "after" | "before" | "until" | "till" => {
            let (k, r) = point(w, i + 1, today, true)?;
            let r = match a {
                "since" => DateRange {
                    from: r.from,
                    to: None,
                },
                "after" => DateRange {
                    from: r.to.map(|d| d + Duration::days(1)),
                    to: None,
                },
                "before" => DateRange {
                    from: None,
                    to: r.from.map(|d| d - Duration::days(1)),
                },
                _ => DateRange {
                    from: None,
                    to: r.to,
                },
            };
            Some((k + 1, r))
        }
        "from" | "between" => {
            let (k, r1) = point(w, i + 1, today, true)?;
            let sep = w.get(i + 1 + k).copied().unwrap_or("");
            let joins = if a == "from" {
                matches!(sep, "to" | "until" | "till" | "-" | "through")
            } else {
                sep == "and"
            };
            if joins && let Some((k2, r2)) = point(w, i + 2 + k, today, true) {
                return Some((
                    k + k2 + 2,
                    DateRange {
                        from: r1.from,
                        to: r2.to,
                    },
                ));
            }
            (a == "from").then_some((k + 1, r1))
        }
        "on" | "in" | "during" | "around" => {
            let (k, r) = point(w, i + 1, today, true)?;
            Some((k + 1, r))
        }
        _ => point(w, i, today, false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(s: &str) -> NaiveDate {
        NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
    }
    /// 2026-11-24 is a Tuesday.
    fn m(q: &str) -> Option<(usize, String, String)> {
        let words: Vec<&str> = q.split(' ').collect();
        match_date(&words, 0, d("2026-11-24")).map(|(k, r)| {
            (
                k,
                r.from.map(|x| x.to_string()).unwrap_or_default(),
                r.to.map(|x| x.to_string()).unwrap_or_default(),
            )
        })
    }
    fn r(k: usize, a: &str, b: &str) -> Option<(usize, String, String)> {
        Some((k, a.into(), b.into()))
    }

    #[test]
    fn relative_days_and_weeks() {
        assert_eq!(m("today"), r(1, "2026-11-24", "2026-11-24"));
        assert_eq!(m("yesterday"), r(1, "2026-11-23", "2026-11-23"));
        assert_eq!(m("last weekend"), r(2, "2026-11-21", "2026-11-22"));
        assert_eq!(m("the weekend"), r(2, "2026-11-21", "2026-11-22"));
        assert_eq!(m("last week"), r(2, "2026-11-16", "2026-11-22"));
        assert_eq!(m("this week"), r(2, "2026-11-23", "2026-11-24"));
        assert_eq!(m("last month"), r(2, "2026-10-01", "2026-10-31"));
        assert_eq!(m("last saturday"), r(2, "2026-11-21", "2026-11-21"));
        assert_eq!(m("on saturday"), r(2, "2026-11-21", "2026-11-21"));
        assert_eq!(m("tuesday"), r(1, "2026-11-24", "2026-11-24"));
        assert_eq!(m("last tuesday"), r(2, "2026-11-17", "2026-11-17"));
        assert_eq!(m("3 days ago"), r(3, "2026-11-21", "2026-11-21"));
        assert_eq!(m("past 7 days"), r(3, "2026-11-18", "2026-11-24"));
        assert_eq!(m("last year"), r(2, "2025-01-01", "2025-12-31"));
    }

    #[test]
    fn weekend_seen_from_a_weekend() {
        let sun = d("2026-11-22");
        let w = |q: &str| {
            let v: Vec<&str> = q.split(' ').collect();
            match_date(&v, 0, sun).unwrap().1
        };
        assert_eq!(w("weekend"), DateRange::span(d("2026-11-21"), sun));
        assert_eq!(
            w("last weekend"),
            DateRange::span(d("2026-11-14"), d("2026-11-15"))
        );
    }

    #[test]
    fn calendar_forms() {
        assert_eq!(m("2026-11-24"), r(1, "2026-11-24", "2026-11-24"));
        assert_eq!(m("2026/11/2"), r(1, "2026-11-02", "2026-11-02"));
        assert_eq!(m("2026-11"), r(1, "2026-11-01", "2026-11-30"));
        assert_eq!(m("in 2025"), r(2, "2025-01-01", "2025-12-31"));
        assert_eq!(m("2025"), None, "a bare number is not a year");
        assert_eq!(m("in march"), r(2, "2026-03-01", "2026-03-31"));
        assert_eq!(m("march"), None, "ambiguous word without a preposition");
        assert_eq!(m("december"), r(1, "2025-12-01", "2025-12-31"));
        assert_eq!(m("nov 24"), r(2, "2026-11-24", "2026-11-24"));
        assert_eq!(m("nov 25"), r(2, "2025-11-25", "2025-11-25"));
        assert_eq!(m("24th november 2026"), r(3, "2026-11-24", "2026-11-24"));
        assert_eq!(m("november 24, 2026"), r(3, "2026-11-24", "2026-11-24"));
        assert_eq!(m("feb 2026"), r(2, "2026-02-01", "2026-02-28"));
        assert_eq!(
            m("2026-11-01..2026-11-20"),
            r(1, "2026-11-01", "2026-11-20")
        );
        assert_eq!(m("may"), None);
        assert_eq!(m("in may"), r(2, "2026-05-01", "2026-05-31"));
    }

    #[test]
    fn open_and_bounded_ranges() {
        assert_eq!(m("since 2026-11-01"), r(2, "2026-11-01", ""));
        assert_eq!(m("after nov 20"), r(3, "2026-11-21", ""));
        assert_eq!(m("before nov 20"), r(3, "", "2026-11-19"));
        assert_eq!(m("from nov 20 to nov 22"), r(6, "2026-11-20", "2026-11-22"));
        assert_eq!(
            m("between 2026-11-01 and yesterday"),
            r(4, "2026-11-01", "2026-11-23")
        );
        assert_eq!(m("from yesterday"), r(2, "2026-11-23", "2026-11-23"));
        assert_eq!(m("from the move"), None);
        assert_eq!(m("in the kitchen"), None);
    }

    #[test]
    fn labels() {
        assert_eq!(DateRange::day(d("2026-11-24")).label(), "Nov 24, 2026");
        assert_eq!(
            DateRange::span(d("2026-11-21"), d("2026-11-22")).label(),
            "Nov 21–22, 2026"
        );
        assert_eq!(
            DateRange::span(d("2026-11-01"), d("2026-11-30")).label(),
            "Nov 2026"
        );
        assert_eq!(
            DateRange::span(d("2025-01-01"), d("2025-12-31")).label(),
            "2025"
        );
        assert_eq!(
            DateRange {
                from: Some(d("2026-11-01")),
                to: None
            }
            .label(),
            "since Nov 1, 2026"
        );
    }
}
