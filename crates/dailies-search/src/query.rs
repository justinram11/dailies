//! Query understanding (P7-T1), deterministic part: the typed query becomes text terms plus
//! structured filters, each recognised filter becoming a chip the UI can show and remove.
//!
//! Supported (case-insensitive):
//! - text: words (all must match, falling back to any), `"quoted phrases"`, `prefix*`,
//!   `-exclude`, `-"exclude phrase"`;
//! - dates (see [`crate::dates`]): `2026-11-24`, `yesterday`, `last weekend`, `in March`,
//!   `Nov 24`, `since …`, `before …`, `from … to …`, `date:2026-11-01..2026-11-20`;
//! - profile: `dlog`, `d-log2`, `hlg`, `rec709`, `profile:dlog`;
//! - slow motion: `slow-mo`, `slow motion`, `is:slowmo` (`-is:slowmo` = normal speed);
//! - audio: `has:speech`, `no speech`, `is:silent`, `two mics`, `one mic`, `built-in mic`,
//!   `mic:two|one|builtin|none`, `lang:zh`;
//! - duration: `longer than 30s`, `under 2 min`, `>30s`, `dur:<1m`;
//! - people (names from `people`): `Priya`, `with:Priya`, `@Priya`, `what did Priya say about …`;
//! - clip: `file:0017`;
//! - curation (P8-T3): `tag:beach` (all tags given), `rating:4` / `stars:4+` (at least).
//!
//! Question framing ("when did we talk about", "where someone says", "show me clips of") and
//! filler words ("clips", "footage") are dropped. Anything else is text.

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};

use crate::dates::{DateRange, match_date};

/// What the parser needs from the library besides the text.
#[derive(Debug, Clone, Default)]
pub struct ParseContext {
    /// "Today" in the user's local calendar (relative dates resolve against it).
    pub today: NaiveDate,
    /// Named people: `(id, name)`. Empty until Phase 6 names someone.
    pub people: Vec<(i64, String)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TermKind {
    Word,
    Prefix,
    Phrase,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Term {
    pub text: String,
    pub kind: TermKind,
    #[serde(default)]
    pub negated: bool,
    /// A function word ("the", "about"): only required when nothing else is left.
    #[serde(default)]
    pub stop: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersonFilter {
    pub id: i64,
    pub name: String,
}

/// Structured filters. Also accepted directly (MCP `search(query, filters)`), merged with
/// what the parser found in the text.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Filters {
    pub date: DateRange,
    /// `dlog`, `dlog2`, `hlg`, `rec709`, `unknown` (any of).
    pub profiles: Vec<String>,
    /// `true` = slow-motion clips only, `false` = normal speed only.
    pub slowmo: Option<bool>,
    /// `true` = someone speaks; `false` = transcribed and silent.
    pub speech: Option<bool>,
    /// `none`, `builtin`, `one_mic`, `two_mics` (any of).
    pub audio_setups: Vec<String>,
    /// Transcript language (`en`, `zh`, ...): only lines in it match.
    pub lang: Option<String>,
    /// Moments where each of these people is seen or heard (moment level, P7-T2).
    pub people: Vec<PersonFilter>,
    pub min_duration_s: Option<f64>,
    pub max_duration_s: Option<f64>,
    /// Substring of the clip's file name.
    pub file: Option<String>,
    /// User tags the clip must carry (all of them; names match ignoring case, P8-T3).
    pub tags: Vec<String>,
    /// Clips rated at least this many stars (1-5).
    pub min_rating: Option<i64>,
    /// Clips in this collection (`collections.id`).
    pub collection: Option<i64>,
}

impl Filters {
    pub fn is_empty(&self) -> bool {
        self.date.is_open()
            && self.profiles.is_empty()
            && self.slowmo.is_none()
            && self.speech.is_none()
            && self.audio_setups.is_empty()
            && self.lang.is_none()
            && self.people.is_empty()
            && self.min_duration_s.is_none()
            && self.max_duration_s.is_none()
            && self.file.is_none()
            && self.tags.is_empty()
            && self.min_rating.is_none()
            && self.collection.is_none()
    }

    /// Add `o`'s constraints to these (both must hold).
    pub fn merge(&mut self, o: &Filters) {
        self.date = self.date.intersect(o.date);
        push_unique(&mut self.profiles, &o.profiles);
        self.slowmo = o.slowmo.or(self.slowmo);
        self.speech = o.speech.or(self.speech);
        push_unique(&mut self.audio_setups, &o.audio_setups);
        if o.lang.is_some() {
            self.lang.clone_from(&o.lang);
        }
        for p in &o.people {
            if !self.people.iter().any(|x| x.id == p.id) {
                self.people.push(p.clone());
            }
        }
        self.min_duration_s = max_opt(self.min_duration_s, o.min_duration_s);
        self.max_duration_s = min_opt(self.max_duration_s, o.max_duration_s);
        if o.file.is_some() {
            self.file.clone_from(&o.file);
        }
        for t in &o.tags {
            if !self.tags.iter().any(|x| x.eq_ignore_ascii_case(t)) {
                self.tags.push(t.clone());
            }
        }
        self.min_rating = max_opt_i(self.min_rating, o.min_rating);
        if o.collection.is_some() {
            self.collection = o.collection;
        }
    }
}

fn max_opt_i(a: Option<i64>, b: Option<i64>) -> Option<i64> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    }
}

fn push_unique(v: &mut Vec<String>, o: &[String]) {
    for x in o {
        if !v.contains(x) {
            v.push(x.clone());
        }
    }
}
fn max_opt(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    }
}
fn min_opt(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// A recognised filter as the UI shows it. `source` is the exact text it came from, so
/// removing the chip removes that text from the query.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Chip {
    /// `date`, `profile`, `slowmo`, `speech`, `audio`, `lang`, `person`, `duration`, `file`,
    /// `tag`, `rating`.
    pub kind: String,
    pub label: String,
    pub source: String,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ParsedQuery {
    pub raw: String,
    pub terms: Vec<Term>,
    pub filters: Filters,
    pub chips: Vec<Chip>,
    /// Things the user should know ("No one called Priya yet").
    pub notes: Vec<String>,
}

impl ParsedQuery {
    /// Terms that must or may match (not negated).
    pub fn positive(&self) -> impl Iterator<Item = &Term> {
        self.terms.iter().filter(|t| !t.negated)
    }
    pub fn has_text(&self) -> bool {
        self.positive().next().is_some()
    }
    /// The text part again, for display and for a later LLM rewrite.
    pub fn text(&self) -> String {
        self.terms
            .iter()
            .map(|t| {
                let s = match t.kind {
                    TermKind::Phrase => format!("\"{}\"", t.text),
                    TermKind::Prefix => format!("{}*", t.text),
                    TermKind::Word => t.text.clone(),
                };
                if t.negated { format!("-{s}") } else { s }
            })
            .collect::<Vec<_>>()
            .join(" ")
    }
}

const KEYS: &[&str] = &[
    "date", "after", "before", "since", "on", "profile", "is", "has", "mic", "audio", "lang",
    "with", "person", "file", "name", "dur", "duration", "tag", "tagged", "rating", "rated",
    "stars",
];

const STOP: &[&str] = &[
    "a", "an", "the", "and", "or", "of", "to", "in", "on", "at", "for", "with", "about", "is",
    "are", "was", "were", "be", "it", "its", "that", "this", "we", "i", "you", "he", "she", "they",
    "me", "us", "my", "our", "your", "did", "do", "does", "when", "where", "what", "who", "how",
    "some", "any", "there", "from", "by", "as", "so", "just",
];

/// Dropped anywhere: they describe the result, not its content.
const FILLER: &[&str] = &[
    "clip",
    "clips",
    "video",
    "videos",
    "footage",
    "moment",
    "moments",
    "recording",
    "recordings",
];

#[derive(Debug, Clone)]
struct Tok {
    /// Text as typed (without surrounding quotes or a key).
    raw: String,
    /// Lower-cased, edge punctuation trimmed; empty for quoted tokens and keys, so word
    /// patterns never match them.
    word: String,
    quoted: bool,
    neg: bool,
    key: Option<String>,
    start: usize,
    end: usize,
}

fn tokenize(q: &str) -> Vec<Tok> {
    let b: Vec<(usize, char)> = q.char_indices().collect();
    let len = q.len();
    let pos_of = |i: usize| b.get(i).map(|x| x.0).unwrap_or(len);
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i].1.is_whitespace() {
            i += 1;
            continue;
        }
        let start = i;
        let neg = b[i].1 == '-' && b.get(i + 1).is_some_and(|c| c.1 == '"');
        if b[i].1 == '"' || neg {
            let open = if neg { i + 1 } else { i };
            let mut j = open + 1;
            while j < b.len() && b[j].1 != '"' {
                j += 1;
            }
            let raw = q[pos_of(open + 1)..pos_of(j)].to_owned();
            let end = if j < b.len() { j + 1 } else { j };
            out.push(Tok {
                raw,
                word: String::new(),
                quoted: true,
                neg,
                key: None,
                start: pos_of(start),
                end: pos_of(end),
            });
            i = end;
            continue;
        }
        // A bare token; `key:"quoted value"` keeps its spaces.
        let mut j = i;
        while j < b.len() && !b[j].1.is_whitespace() {
            if b[j].1 == ':' && b.get(j + 1).is_some_and(|c| c.1 == '"') {
                j += 2;
                while j < b.len() && b[j].1 != '"' {
                    j += 1;
                }
            }
            j += 1;
        }
        let j = j.min(b.len());
        let text = &q[pos_of(i)..pos_of(j)];
        let (neg, body) = match text.strip_prefix('-') {
            Some(rest) if !rest.is_empty() && !rest.starts_with(|c: char| c.is_ascii_digit()) => {
                (true, rest)
            }
            _ => (false, text),
        };
        let mut tok = Tok {
            raw: body.to_owned(),
            word: String::new(),
            quoted: false,
            neg,
            key: None,
            start: pos_of(start),
            end: pos_of(j),
        };
        if let Some((k, v)) = body.split_once(':') {
            let k = k.to_ascii_lowercase();
            if KEYS.contains(&k.as_str()) && !v.is_empty() {
                tok.key = Some(k);
                tok.raw = v.trim_matches('"').to_owned();
            }
        }
        if tok.key.is_none() {
            let trimmed = body.trim_matches(|c: char| {
                matches!(
                    c,
                    ',' | '.' | '?' | '!' | ';' | '(' | ')' | '[' | ']' | '\'' | '`'
                )
            });
            // "rec.709" keeps its dot; "slow-mo," loses the comma.
            tok.raw = trimmed.to_owned();
            if !neg {
                tok.word = trimmed.to_lowercase();
            }
        }
        out.push(tok);
        i = j;
    }
    out
}

fn profile_of(w: &str) -> Option<&'static str> {
    Some(match w {
        "dlog" | "d-log" => "dlog",
        "dlog2" | "d-log2" | "dlogm" | "d-logm" => "dlog2",
        "hlg" => "hlg",
        "rec709" | "rec.709" | "rec-709" | "709" => "rec709",
        "unknown" => "unknown",
        _ => return None,
    })
}

const PROFILE_LABEL: [(&str, &str); 5] = [
    ("dlog", "D-Log"),
    ("dlog2", "D-Log2"),
    ("hlg", "HLG"),
    ("rec709", "Rec.709"),
    ("unknown", "Unknown profile"),
];

fn profile_label(p: &str) -> &'static str {
    PROFILE_LABEL
        .iter()
        .find(|(k, _)| *k == p)
        .map(|x| x.1)
        .unwrap_or("Profile")
}

fn audio_of(w: &str) -> Option<&'static str> {
    Some(match w {
        "two" | "2" | "two_mics" | "dual" => "two_mics",
        "one" | "1" | "one_mic" | "single" => "one_mic",
        "builtin" | "built-in" | "camera" | "internal" => "builtin",
        "none" => "none",
        _ => return None,
    })
}

fn audio_label(a: &str) -> &'static str {
    match a {
        "two_mics" => "Two DJI Mics",
        "one_mic" => "One DJI Mic",
        "builtin" => "Built-in mic",
        _ => "No audio",
    }
}

/// "30s", "30", "2m", "1.5min", "90sec" → seconds; or a number followed by a unit word.
fn duration_at(w: &[&str], i: usize) -> Option<(usize, f64)> {
    let a = w.get(i)?;
    let split = a
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(a.len());
    let (num, unit) = a.split_at(split);
    let n: f64 = num.parse().ok()?;
    let scale = |u: &str| -> Option<f64> {
        Some(match u {
            "s" | "sec" | "secs" | "second" | "seconds" => 1.0,
            "m" | "min" | "mins" | "minute" | "minutes" => 60.0,
            "h" | "hr" | "hour" | "hours" => 3600.0,
            _ => return None,
        })
    };
    if !unit.is_empty() {
        return Some((1, n * scale(unit)?));
    }
    if let Some(s) = w.get(i + 1).and_then(|u| scale(u)) {
        return Some((2, n * s));
    }
    None
}

/// `>30s`, `<2m`, `>=1min` in one token.
fn duration_cmp(v: &str) -> Option<(bool, f64)> {
    let (gt, rest) = if let Some(r) = v.strip_prefix(">=").or_else(|| v.strip_prefix('>')) {
        (true, r)
    } else {
        (false, v.strip_prefix("<=").or_else(|| v.strip_prefix('<'))?)
    };
    let rest = rest.to_ascii_lowercase();
    let (_, secs) =
        duration_at(&[rest.as_str()], 0).or_else(|| rest.parse::<f64>().ok().map(|n| (1, n)))?;
    Some((gt, secs))
}

fn fmt_secs(s: f64) -> String {
    if s >= 60.0 && (s % 60.0).abs() < 1e-9 {
        format!("{} min", s / 60.0)
    } else if s >= 60.0 {
        format!("{:.1} min", s / 60.0)
    } else {
        format!("{s} s")
    }
}

struct Parser<'a> {
    q: &'a str,
    toks: Vec<Tok>,
    ctx: &'a ParseContext,
    out: ParsedQuery,
    /// People names as lower-case word lists.
    names: Vec<(i64, String, Vec<String>)>,
}

impl<'a> Parser<'a> {
    fn source(&self, i: usize, n: usize) -> String {
        let a = self.toks[i].start;
        let b = self.toks[i + n - 1].end;
        self.q[a..b].to_owned()
    }

    fn chip(&mut self, kind: &str, label: impl Into<String>, i: usize, n: usize) {
        let source = self.source(i, n);
        self.out.chips.push(Chip {
            kind: kind.into(),
            label: label.into(),
            source,
        });
    }

    fn add_date(&mut self, r: DateRange, i: usize, n: usize) {
        self.out.filters.date = self.out.filters.date.intersect(r);
        self.chip("date", r.label(), i, n);
    }

    fn add_profile(&mut self, p: &str, i: usize, n: usize) {
        push_unique(&mut self.out.filters.profiles, &[p.to_owned()]);
        self.chip("profile", profile_label(p), i, n);
    }

    fn add_audio(&mut self, a: &str, i: usize, n: usize) {
        push_unique(&mut self.out.filters.audio_setups, &[a.to_owned()]);
        self.chip("audio", audio_label(a), i, n);
    }

    fn add_speech(&mut self, v: bool, i: usize, n: usize) {
        self.out.filters.speech = Some(v);
        self.chip("speech", if v { "Speech" } else { "No speech" }, i, n);
    }

    fn add_slowmo(&mut self, v: bool, i: usize, n: usize) {
        self.out.filters.slowmo = Some(v);
        self.chip(
            "slowmo",
            if v { "Slow motion" } else { "Normal speed" },
            i,
            n,
        );
    }

    fn add_duration(&mut self, longer: bool, secs: f64, i: usize, n: usize) {
        if longer {
            self.out.filters.min_duration_s = max_opt(self.out.filters.min_duration_s, Some(secs));
            self.chip("duration", format!("≥ {}", fmt_secs(secs)), i, n);
        } else {
            self.out.filters.max_duration_s = min_opt(self.out.filters.max_duration_s, Some(secs));
            self.chip("duration", format!("≤ {}", fmt_secs(secs)), i, n);
        }
    }

    /// A known person's name at `w[i]` (full name, or a first name that only one person has).
    fn person_at(&self, w: &[&str], i: usize) -> Option<(usize, i64, String)> {
        let word = |k: usize| -> String {
            let s = w.get(i + k).copied().unwrap_or("");
            s.strip_suffix("'s").unwrap_or(s).to_owned()
        };
        let mut best: Option<(usize, i64, String)> = None;
        for (id, name, parts) in &self.names {
            if parts.is_empty() {
                continue;
            }
            if (0..parts.len()).all(|k| word(k) == parts[k])
                && best.as_ref().is_none_or(|b| b.0 < parts.len())
            {
                best = Some((parts.len(), *id, name.clone()));
            }
        }
        if best.is_some() {
            return best;
        }
        let first = word(0);
        if first.len() < 2 {
            return None;
        }
        let hits: Vec<_> = self
            .names
            .iter()
            .filter(|(_, _, p)| p.first() == Some(&first))
            .collect();
        (hits.len() == 1).then(|| (1, hits[0].0, hits[0].1.clone()))
    }

    fn add_person(&mut self, id: i64, name: &str, i: usize, n: usize) {
        if !self.out.filters.people.iter().any(|p| p.id == id) {
            self.out.filters.people.push(PersonFilter {
                id,
                name: name.to_owned(),
            });
        }
        self.chip("person", name, i, n);
    }

    /// A name typed with `with:`/`@` that matches nobody: say so, don't filter.
    fn unknown_person(&mut self, name: &str) {
        self.out.notes.push(format!(
            "No one called \u{201c}{name}\u{201d} yet: people are named in the People view (face and voice recognition, M5). Showing everyone."
        ));
    }

    fn key(&mut self, i: usize) {
        let t = self.toks[i].clone();
        let k = t.key.as_deref().unwrap_or("");
        let v = t.raw.trim();
        let lv = v.to_lowercase();
        let today = self.ctx.today;
        match k {
            "date" | "on" | "after" | "before" | "since" => {
                let words: Vec<&str> = lv.split_whitespace().collect();
                let r = if k == "date" || k == "on" {
                    match_date(&words, 0, today)
                        .filter(|(n, _)| *n == words.len())
                        .map(|x| x.1)
                } else {
                    let mut w2 = vec![k];
                    w2.extend(words.iter().copied());
                    match_date(&w2, 0, today)
                        .filter(|(n, _)| *n == w2.len())
                        .map(|x| x.1)
                };
                match r {
                    Some(r) => self.add_date(r, i, 1),
                    None => self
                        .out
                        .notes
                        .push(format!("Didn't understand the date \u{201c}{v}\u{201d}.")),
                }
            }
            "profile" => match profile_of(&lv) {
                Some(p) => self.add_profile(p, i, 1),
                None => self
                    .out
                    .notes
                    .push(format!("Unknown profile \u{201c}{v}\u{201d}.")),
            },
            "is" => match lv.as_str() {
                "slowmo" | "slow-mo" | "slow" => self.add_slowmo(!t.neg, i, 1),
                "silent" | "quiet" => self.add_speech(t.neg, i, 1),
                _ => self.out.notes.push(format!("Unknown filter is:{v}.")),
            },
            "has" => match lv.as_str() {
                "speech" | "talking" | "transcript" => self.add_speech(!t.neg, i, 1),
                _ => self.out.notes.push(format!("Unknown filter has:{v}.")),
            },
            "mic" | "audio" => match audio_of(&lv) {
                Some(a) => self.add_audio(a, i, 1),
                None => self
                    .out
                    .notes
                    .push(format!("Unknown mic setup \u{201c}{v}\u{201d}.")),
            },
            "lang" => {
                self.out.filters.lang = Some(lv.clone());
                self.chip("lang", format!("Language: {lv}"), i, 1);
            }
            "with" | "person" => {
                let words: Vec<&str> = lv.split_whitespace().collect();
                match self.person_at(&words, 0) {
                    Some((_, id, name)) => self.add_person(id, &name, i, 1),
                    None => self.unknown_person(v),
                }
            }
            "file" | "name" => {
                self.out.filters.file = Some(v.to_owned());
                self.chip("file", format!("File: {v}"), i, 1);
            }
            "tag" | "tagged" => {
                if !v.is_empty() {
                    if !self
                        .out
                        .filters
                        .tags
                        .iter()
                        .any(|x| x.eq_ignore_ascii_case(v))
                    {
                        self.out.filters.tags.push(v.to_owned());
                    }
                    self.chip("tag", format!("Tag: {v}"), i, 1);
                }
            }
            "rating" | "rated" | "stars" => {
                let n = lv.trim_start_matches(">=").trim_start_matches('>');
                let n = n
                    .trim_end_matches('+')
                    .trim_end_matches("stars")
                    .trim_end_matches("star");
                match n.trim().parse::<i64>() {
                    Ok(n) if (1..=5).contains(&n) => {
                        self.out.filters.min_rating =
                            max_opt_i(self.out.filters.min_rating, Some(n));
                        self.chip("rating", format!("Rated {n}+ stars"), i, 1);
                    }
                    _ => self.out.notes.push(format!(
                        "Write ratings like rating:4 (4 stars or more), got {v}."
                    )),
                }
            }
            "dur" | "duration" => match duration_cmp(v) {
                Some((gt, s)) => self.add_duration(gt, s, i, 1),
                None => self.out.notes.push(format!(
                    "Write durations like dur:>30s or dur:<2m (got {v})."
                )),
            },
            _ => {}
        }
    }

    /// Leading question framing; returns where the content starts.
    fn framing(&mut self) -> usize {
        let owned: Vec<String> = self.toks.iter().map(|t| t.word.clone()).collect();
        let w: Vec<&str> = owned.iter().map(String::as_str).collect();
        let at = |k: usize| w.get(k).copied().unwrap_or("");
        let mut i = 0;
        // "show me", "find", "search for", "look for"
        match (at(0), at(1)) {
            ("show", "me") | ("search", "for") | ("look", "for") | ("looking", "for") => i = 2,
            ("show" | "find" | "search", _) => i = 1,
            _ => {}
        }
        // "clips where", "moments of", "videos with" (the filler word itself is dropped later)
        if FILLER.contains(&at(i)) && matches!(at(i + 1), "where" | "of" | "when" | "about") {
            i += 2;
        }
        const SUBJ: &[&str] = &[
            "we", "i", "you", "someone", "somebody", "anyone", "anybody", "he", "she", "they",
            "people", "everyone",
        ];
        const VERB: &[&str] = &[
            "talk",
            "talked",
            "talks",
            "talking",
            "speak",
            "spoke",
            "speaks",
            "chat",
            "chatted",
            "discuss",
            "discussed",
            "discusses",
            "mention",
            "mentioned",
            "mentions",
            "say",
            "said",
            "says",
            "saying",
        ];
        // "what did Priya say (about)", "what did we say about"
        if at(i) == "what" && matches!(at(i + 1), "did" | "does" | "has") {
            let mut j = i + 2;
            let name_start = j;
            while j < w.len() && j < name_start + 4 && !VERB.contains(&at(j)) {
                j += 1;
            }
            if VERB.contains(&at(j)) && j > name_start {
                let who: Vec<&str> = w[name_start..j].to_vec();
                if !(who.len() == 1 && SUBJ.contains(&who[0])) {
                    match self.person_at(&who, 0) {
                        Some((n, id, name)) if n == who.len() => {
                            self.add_person(id, &name, name_start, n)
                        }
                        _ => {
                            let typed = self.source(name_start, j - name_start);
                            self.unknown_person(&typed);
                        }
                    }
                }
                j += 1;
                if at(j) == "about" {
                    j += 1;
                }
                return j;
            }
        }
        // "when did we talk about", "where did someone say", "where someone says"
        if matches!(at(i), "when" | "where") {
            let mut j = i + 1;
            if matches!(
                at(j),
                "did" | "do" | "does" | "was" | "were" | "have" | "had"
            ) {
                j += 1;
            }
            if SUBJ.contains(&at(j)) {
                j += 1;
                if VERB.contains(&at(j)) {
                    j += 1;
                    if at(j) == "about" || at(j) == "of" {
                        j += 1;
                    }
                    return j;
                }
            }
        }
        // "someone saying", "anyone says"
        if SUBJ.contains(&at(i)) && VERB.contains(&at(i + 1)) {
            i += 2;
            if at(i) == "about" {
                i += 1;
            }
        }
        i
    }

    fn run(mut self) -> ParsedQuery {
        let start = self.framing();
        let words: Vec<String> = self.toks.iter().map(|t| t.word.clone()).collect();
        let w: Vec<&str> = words.iter().map(String::as_str).collect();
        let at = |k: usize| w.get(k).copied().unwrap_or("");
        let today = self.ctx.today;
        let mut i = start;
        while i < self.toks.len() {
            let t = self.toks[i].clone();
            if t.key.is_some() {
                self.key(i);
                i += 1;
                continue;
            }
            if t.quoted {
                let text = t.raw.trim().to_owned();
                if text.chars().any(char::is_alphanumeric) {
                    self.out.terms.push(Term {
                        kind: if text.contains(char::is_whitespace) {
                            TermKind::Phrase
                        } else {
                            TermKind::Word
                        },
                        text,
                        negated: t.neg,
                        stop: false,
                    });
                }
                i += 1;
                continue;
            }
            if t.neg {
                let text = t.raw.trim_end_matches('*').to_lowercase();
                if text.chars().any(char::is_alphanumeric) {
                    self.out.terms.push(Term {
                        kind: TermKind::Word,
                        text,
                        negated: true,
                        stop: false,
                    });
                }
                i += 1;
                continue;
            }
            if let Some((n, r)) = match_date(&w, i, today) {
                self.add_date(r, i, n);
                i += n;
                continue;
            }
            // Slow motion
            let slow = match (at(i), at(i + 1)) {
                ("slow-mo" | "slowmo" | "slow-motion" | "slowmotion", _) => 1,
                ("slow", "mo" | "motion") => 2,
                _ => 0,
            };
            if slow > 0 {
                self.add_slowmo(true, i, slow);
                i += slow;
                continue;
            }
            // Profile ("unknown" and "709" only next to "profile")
            if let Some(p) = profile_of(at(i)).filter(|p| *p != "unknown" && at(i) != "709") {
                let n = if matches!(at(i + 1), "profile" | "footage" | "clips") {
                    2
                } else {
                    1
                };
                self.add_profile(p, i, n);
                i += n;
                continue;
            }
            if at(i) == "rec" && at(i + 1) == "709" {
                self.add_profile("rec709", i, 2);
                i += 2;
                continue;
            }
            // Mics: "two mics", "2 mics", "one mic", "built-in mic", "no mic"
            if matches!(at(i + 1), "mic" | "mics" | "microphone" | "microphones")
                && let Some(a) = audio_of(at(i)).or((at(i) == "no").then_some("none"))
            {
                self.add_audio(a, i, 2);
                i += 2;
                continue;
            }
            if at(i) == "built" && at(i + 1) == "in" && matches!(at(i + 2), "mic" | "microphone") {
                self.add_audio("builtin", i, 3);
                i += 3;
                continue;
            }
            // Speech
            let speech = match (at(i), at(i + 1)) {
                ("no" | "without", "speech" | "talking" | "dialogue" | "dialog") => Some(false),
                ("with", "speech" | "dialogue" | "dialog") => Some(true),
                _ => None,
            };
            if let Some(v) = speech {
                self.add_speech(v, i, 2);
                i += 2;
                continue;
            }
            // Duration: "longer than 30s", "under 2 min", "at least 1 minute"
            let cmp = match (at(i), at(i + 1)) {
                ("longer" | "more", "than") => Some((true, 2)),
                ("shorter" | "less", "than") => Some((false, 2)),
                ("at", "least") => Some((true, 2)),
                ("at", "most") => Some((false, 2)),
                ("over", _) => Some((true, 1)),
                ("under", _) => Some((false, 1)),
                _ => None,
            };
            if let Some((gt, k)) = cmp
                && let Some((n, secs)) = duration_at(&w, i + k)
            {
                // "longer than 30s long" → swallow a trailing "long"
                let extra = usize::from(at(i + k + n) == "long");
                self.add_duration(gt, secs, i, k + n + extra);
                i += k + n + extra;
                continue;
            }
            if let Some((gt, secs)) = duration_cmp(&t.raw) {
                self.add_duration(gt, secs, i, 1);
                i += 1;
                continue;
            }
            // People, by name ("@Priya" too)
            if let Some(name) = t.raw.strip_prefix('@') {
                let lw = name.to_lowercase();
                match self.person_at(&[lw.as_str()], 0) {
                    Some((_, id, n)) => self.add_person(id, &n, i, 1),
                    None => self.unknown_person(name),
                }
                i += 1;
                continue;
            }
            if let Some((n, id, name)) = self.person_at(&w, i) {
                self.add_person(id, &name, i, n);
                i += n;
                continue;
            }
            if FILLER.contains(&at(i)) {
                i += 1;
                continue;
            }
            let word = at(i).to_owned();
            if word.chars().any(char::is_alphanumeric) {
                let (kind, text) = match word.strip_suffix('*') {
                    Some(p) if !p.is_empty() => (TermKind::Prefix, p.to_owned()),
                    _ => (TermKind::Word, word.clone()),
                };
                self.out.terms.push(Term {
                    stop: STOP.contains(&text.as_str()),
                    text,
                    kind,
                    negated: false,
                });
            }
            i += 1;
        }
        // Function words only matter when nothing else is left to search for.
        let content = self.out.terms.iter().any(|t| !t.negated && !t.stop);
        if !content && !self.out.filters.is_empty() {
            self.out.terms.retain(|t| !t.stop);
        }
        self.out
    }
}

/// Parse a typed query. Pure: no database access (people come in through `ctx`).
pub fn parse(q: &str, ctx: &ParseContext) -> ParsedQuery {
    let names = ctx
        .people
        .iter()
        .map(|(id, n)| {
            (
                *id,
                n.clone(),
                n.to_lowercase()
                    .split_whitespace()
                    .map(str::to_owned)
                    .collect(),
            )
        })
        .collect();
    let p = Parser {
        q,
        toks: tokenize(q),
        ctx,
        out: ParsedQuery {
            raw: q.to_owned(),
            ..Default::default()
        },
        names,
    };
    p.run()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx() -> ParseContext {
        ParseContext {
            today: NaiveDate::from_ymd_opt(2026, 11, 24).unwrap(),
            people: vec![(7, "Priya Lee".into()), (8, "Tom".into())],
        }
    }
    fn words(p: &ParsedQuery) -> Vec<String> {
        p.terms
            .iter()
            .map(|t| {
                let s = match t.kind {
                    TermKind::Phrase => format!("\"{}\"", t.text),
                    TermKind::Prefix => format!("{}*", t.text),
                    TermKind::Word => t.text.clone(),
                };
                if t.negated { format!("-{s}") } else { s }
            })
            .collect()
    }
    fn chips(p: &ParsedQuery) -> Vec<(String, String, String)> {
        p.chips
            .iter()
            .map(|c| (c.kind.clone(), c.label.clone(), c.source.clone()))
            .collect()
    }
    fn c(k: &str, l: &str, s: &str) -> (String, String, String) {
        (k.into(), l.into(), s.into())
    }

    #[test]
    fn plain_words_phrases_and_exclusions() {
        let p = parse("microphone \"the other\" -test mic*", &ctx());
        assert_eq!(words(&p), ["microphone", "\"the other\"", "-test", "mic*"]);
        assert!(p.filters.is_empty());
        assert!(p.chips.is_empty());
    }

    #[test]
    fn filters_become_chips_with_their_source_text() {
        let p = parse("slow-mo clips from last weekend in D-Log", &ctx());
        assert!(words(&p).is_empty(), "{:?}", words(&p));
        assert_eq!(
            chips(&p),
            [
                c("slowmo", "Slow motion", "slow-mo"),
                c("date", "Nov 21–22, 2026", "from last weekend"),
                c("profile", "D-Log", "D-Log"),
            ]
        );
        // "in" stayed a stop word and was dropped since only filters remain.
        assert_eq!(p.filters.slowmo, Some(true));
        assert_eq!(p.filters.profiles, ["dlog"]);
    }

    #[test]
    fn question_framing_is_dropped() {
        let p = parse("when did we talk about the move?", &ctx());
        assert_eq!(words(&p), ["the", "move"]);
        assert!(p.terms[0].stop && !p.terms[1].stop);
        let p = parse("where someone says microphone", &ctx());
        assert_eq!(words(&p), ["microphone"]);
        let p = parse("show me clips of the beach yesterday", &ctx());
        assert_eq!(words(&p), ["the", "beach"]);
        assert_eq!(p.filters.date.label(), "Nov 23, 2026");
    }

    #[test]
    fn people_by_name_and_question() {
        let p = parse("what did Priya say about dinner", &ctx());
        assert_eq!(words(&p), ["dinner"]);
        assert_eq!(p.filters.people.len(), 1);
        assert_eq!(p.filters.people[0].id, 7);
        let p = parse("tom laughing with:\"priya lee\"", &ctx());
        assert_eq!(words(&p), ["laughing"]);
        let ids: Vec<i64> = p.filters.people.iter().map(|x| x.id).collect();
        assert_eq!(ids, [8, 7]);
        let p = parse("what did Grandma say about the cake", &ctx());
        assert_eq!(words(&p), ["the", "cake"]);
        assert!(p.filters.people.is_empty());
        assert_eq!(p.notes.len(), 1, "unknown person is reported");
    }

    #[test]
    fn keys_and_audio() {
        let p = parse(
            "has:speech mic:two lang:zh file:0017 dur:>30s profile:hlg -is:slowmo date:2026-11",
            &ctx(),
        );
        let f = &p.filters;
        assert_eq!(f.speech, Some(true));
        assert_eq!(f.audio_setups, ["two_mics"]);
        assert_eq!(f.lang.as_deref(), Some("zh"));
        assert_eq!(f.file.as_deref(), Some("0017"));
        assert_eq!(f.min_duration_s, Some(30.0));
        assert_eq!(f.profiles, ["hlg"]);
        assert_eq!(f.slowmo, Some(false));
        assert_eq!(f.date.label(), "Nov 2026");
        assert_eq!(p.chips.len(), 8);
        let p = parse("two mics no speech longer than 1 min", &ctx());
        assert_eq!(p.filters.audio_setups, ["two_mics"]);
        assert_eq!(p.filters.speech, Some(false));
        assert_eq!(p.filters.min_duration_s, Some(60.0));
        assert!(p.terms.is_empty());
    }

    #[test]
    fn tags_and_ratings() {
        let p = parse("sandcastle tag:beach tag:kids rating:4", &ctx());
        assert_eq!(words(&p), ["sandcastle"]);
        assert_eq!(p.filters.tags, ["beach", "kids"]);
        assert_eq!(p.filters.min_rating, Some(4));
        assert_eq!(
            chips(&p),
            [
                c("tag", "Tag: beach", "tag:beach"),
                c("tag", "Tag: kids", "tag:kids"),
                c("rating", "Rated 4+ stars", "rating:4"),
            ]
        );
        assert_eq!(parse("stars:5+", &ctx()).filters.min_rating, Some(5));
        let bad = parse("rating:9", &ctx());
        assert_eq!(bad.filters.min_rating, None);
        assert_eq!(bad.notes.len(), 1);
        let mut f = Filters {
            tags: vec!["Beach".into()],
            min_rating: Some(3),
            ..Default::default()
        };
        f.merge(&p.filters);
        assert_eq!(f.tags, ["Beach", "kids"]);
        assert_eq!(f.min_rating, Some(4));
    }

    #[test]
    fn ordinary_words_stay_text() {
        // "march", "may", "over", "rec" without a number are words.
        let p = parse("we may march over the bridge", &ctx());
        assert_eq!(words(&p), ["we", "may", "march", "over", "the", "bridge"]);
        assert!(p.filters.is_empty());
    }

    #[test]
    fn unicode_and_cjk_pass_through() {
        let p = parse("我们 搬家 \"café crème\"", &ctx());
        assert_eq!(words(&p), ["我们", "搬家", "\"café crème\""]);
    }
}
