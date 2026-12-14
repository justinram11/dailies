//! Hits → moments: merging neighbouring hits and Reciprocal Rank Fusion across retrievers
//! (P7-T2). Retrievers only have to return a ranked list; how their scores compare does not
//! matter, which is what lets the vector kNN lists (M4) join the FTS lists unchanged.
//!
//! Every moment keeps what found it (`matches`: retriever, rank, raw score) and the coarse
//! **signals** the UI and MCP show as "why": `said` (transcript words or meaning), `seen`
//! (the picture, by SigLIP, or the caption's meaning) and `caption` (the caption contains
//! the words).

use serde::Serialize;

/// Hits closer than this in the same clip are one moment.
pub const MERGE_GAP_S: f64 = 1.5;
/// ...unless the moment would get longer than this.
pub const MAX_MOMENT_S: f64 = 30.0;
/// The RRF constant (Cormack et al.; 60 is the usual choice).
pub const RRF_K: f64 = 60.0;
/// An any-word (partial) keyword hit counts this much of a full one in the fusion, so a
/// moment that matches one word of the query doesn't outrank one that matches them all.
pub const PARTIAL_WEIGHT: f64 = 0.5;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SnippetPart {
    pub text: String,
    /// Matched text (shown highlighted).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub hit: bool,
}

/// One result of one retriever, before fusion.
#[derive(Debug, Clone)]
pub struct Hit {
    pub clip_id: i64,
    pub t0: f64,
    pub t1: f64,
    /// Retriever-specific, higher is better. Only the order within one list is used.
    pub score: f64,
    /// `transcript`, `caption`, `clip`, `person`, `transcript_vec`, `caption_vec`,
    /// `image_vec`.
    pub source: &'static str,
    /// What was said (transcript lines), or a clip's first line for filter-only listings.
    pub snippet: Vec<SnippetPart>,
    /// The scene caption, for visual and caption matches (highlighted for keyword hits).
    pub caption: Vec<SnippetPart>,
    /// The snippet is context (a 30 s transcript chunk), not the matched line: any other
    /// list's snippet replaces it.
    pub weak_snippet: bool,
    /// `t0` is where the match is (a transcript line), not the start of a scene or chunk;
    /// the moment seeks there.
    pub precise: bool,
    pub speaker: Option<String>,
    pub low_conf: bool,
    /// Matched only some of the words (the any-word fallback).
    pub partial: bool,
}

/// Merge one list's hits that touch in time; the merged hit keeps the best score.
/// Returns the list ordered by score (best first).
pub fn merge_adjacent(mut hits: Vec<Hit>, gap: f64) -> Vec<Hit> {
    hits.sort_by(|a, b| a.clip_id.cmp(&b.clip_id).then(a.t0.total_cmp(&b.t0)));
    let mut out: Vec<Hit> = Vec::with_capacity(hits.len());
    for h in hits {
        if let Some(cur) = out.last_mut()
            && cur.clip_id == h.clip_id
            && h.t0 <= cur.t1 + gap
            && h.t1.max(cur.t1) - cur.t0 <= MAX_MOMENT_S
        {
            cur.t1 = cur.t1.max(h.t1);
            cur.score = cur.score.max(h.score);
            if !h.snippet.is_empty() && h.snippet != cur.snippet {
                if !cur.snippet.is_empty() {
                    cur.snippet.push(SnippetPart {
                        text: " ".into(),
                        hit: false,
                    });
                }
                cur.snippet.extend(h.snippet);
            }
            if cur.speaker.is_none() {
                cur.speaker = h.speaker;
            }
            if cur.caption.is_empty() {
                cur.caption = h.caption;
            }
            cur.low_conf &= h.low_conf;
            cur.partial &= h.partial;
            continue;
        }
        out.push(h);
    }
    out.sort_by(|a, b| b.score.total_cmp(&a.score));
    out
}

/// One retriever's part in a moment: which list, the rank in it (1 = best) and its raw
/// score (BM25, or cosine similarity for vectors).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Match {
    pub source: &'static str,
    pub rank: usize,
    pub score: f64,
}

/// The coarse "why" of a source: `said`, `seen`, `caption`, or none (filter listings).
pub fn signal(source: &str) -> Option<&'static str> {
    match source {
        "transcript" | "transcript_vec" => Some("said"),
        "image_vec" | "caption_vec" => Some("seen"),
        "caption" => Some("caption"),
        _ => None,
    }
}

/// A moment after fusion.
#[derive(Debug, Clone)]
pub struct Fused {
    pub clip_id: i64,
    pub t0: f64,
    pub t1: f64,
    /// Where the matched words start, when a transcript line matched.
    pub focus: Option<f64>,
    pub score: f64,
    pub sources: Vec<&'static str>,
    pub matches: Vec<Match>,
    pub snippet: Vec<SnippetPart>,
    snippet_weak: bool,
    pub caption: Vec<SnippetPart>,
    pub speakers: Vec<String>,
    pub low_conf: bool,
    pub partial: bool,
}

impl Fused {
    /// `said` / `seen` / `caption`, in that order, for the sources that found it.
    pub fn signals(&self) -> Vec<&'static str> {
        ["said", "seen", "caption"]
            .into_iter()
            .filter(|s| self.sources.iter().any(|x| signal(x) == Some(*s)))
            .collect()
    }
}

fn has_hit(p: &[SnippetPart]) -> bool {
    p.iter().any(|x| x.hit)
}

/// Weighted Reciprocal Rank Fusion: each list adds `weight / (k + rank)` to a moment;
/// moments from different lists that overlap in the same clip are one moment (scores add
/// up), as long as it stays within [`MAX_MOMENT_S`].
pub fn rrf(lists: Vec<(f64, Vec<Hit>)>, k: f64) -> Vec<Fused> {
    let mut all: Vec<Fused> = Vec::new();
    for (weight, list) in lists {
        for (rank, h) in list.into_iter().enumerate() {
            all.push(Fused {
                clip_id: h.clip_id,
                t0: h.t0,
                t1: h.t1,
                focus: h.precise.then_some(h.t0),
                score: weight * if h.partial { PARTIAL_WEIGHT } else { 1.0 }
                    / (k + rank as f64 + 1.0),
                sources: vec![h.source],
                matches: vec![Match {
                    source: h.source,
                    rank: rank + 1,
                    score: h.score,
                }],
                snippet: h.snippet,
                snippet_weak: h.weak_snippet,
                caption: h.caption,
                speakers: h.speaker.into_iter().collect(),
                low_conf: h.low_conf,
                partial: h.partial,
            });
        }
    }
    all.sort_by(|a, b| a.clip_id.cmp(&b.clip_id).then(a.t0.total_cmp(&b.t0)));
    let mut out: Vec<Fused> = Vec::with_capacity(all.len());
    for f in all {
        if let Some(cur) = out.last_mut()
            && cur.clip_id == f.clip_id
            && f.t0 < cur.t1
            && f.t1.max(cur.t1) - cur.t0 <= MAX_MOMENT_S
        {
            cur.t1 = cur.t1.max(f.t1);
            cur.score += f.score;
            cur.focus = match (cur.focus, f.focus) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
            for s in f.sources {
                if !cur.sources.contains(&s) {
                    cur.sources.push(s);
                }
            }
            for m in f.matches {
                // One list can hit a merged moment twice (two scenes); keep its best rank.
                if !cur.matches.iter().any(|x| x.source == m.source) {
                    cur.matches.push(m);
                }
            }
            if !f.snippet.is_empty() {
                if cur.snippet.is_empty() || (cur.snippet_weak && !f.snippet_weak) {
                    cur.snippet = f.snippet;
                    cur.snippet_weak = f.snippet_weak;
                } else if !f.snippet_weak && f.snippet != cur.snippet {
                    cur.snippet.push(SnippetPart {
                        text: " · ".into(),
                        hit: false,
                    });
                    cur.snippet.extend(f.snippet);
                }
            }
            if !f.caption.is_empty()
                && (cur.caption.is_empty() || (has_hit(&f.caption) && !has_hit(&cur.caption)))
            {
                cur.caption = f.caption;
            }
            for s in f.speakers {
                if !cur.speakers.contains(&s) {
                    cur.speakers.push(s);
                }
            }
            cur.low_conf &= f.low_conf;
            cur.partial &= f.partial;
            continue;
        }
        out.push(f);
    }
    out.sort_by(|a, b| b.score.total_cmp(&a.score));
    out
}

/// Parse FTS5 `highlight()` output that used `\u{1}`/`\u{2}` as open/close markers.
pub fn parse_highlight(s: &str) -> Vec<SnippetPart> {
    let mut out = Vec::new();
    let mut hit = false;
    let mut cur = String::new();
    for ch in s.chars() {
        match ch {
            '\u{1}' | '\u{2}' => {
                if !cur.is_empty() {
                    out.push(SnippetPart {
                        text: std::mem::take(&mut cur),
                        hit,
                    });
                }
                hit = ch == '\u{1}';
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(SnippetPart { text: cur, hit });
    }
    out
}

/// Highlight literal occurrences of `needles` (case-insensitive) in `text`: the snippet for
/// matches FTS5 can't highlight (the CJK substring path).
pub fn mark_terms(text: &str, needles: &[String]) -> Vec<SnippetPart> {
    let lower = text.to_lowercase();
    // Lower-casing can change byte lengths outside ASCII; fall back to no highlight then.
    if lower.len() != text.len() {
        return vec![SnippetPart {
            text: text.to_owned(),
            hit: false,
        }];
    }
    let mut marks = vec![false; text.len()];
    for n in needles {
        let n = n.to_lowercase();
        if n.is_empty() {
            continue;
        }
        let mut from = 0;
        while let Some(p) = lower[from..].find(&n) {
            let s = from + p;
            for m in &mut marks[s..s + n.len()] {
                *m = true;
            }
            from = s + n.len();
        }
    }
    let mut out: Vec<SnippetPart> = Vec::new();
    for (i, ch) in text.char_indices() {
        let hit = marks[i];
        match out.last_mut() {
            Some(last) if last.hit == hit => last.text.push(ch),
            _ => out.push(SnippetPart {
                text: ch.to_string(),
                hit,
            }),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(clip: i64, t0: f64, t1: f64, score: f64, source: &'static str, text: &str) -> Hit {
        Hit {
            clip_id: clip,
            t0,
            t1,
            score,
            source,
            snippet: vec![SnippetPart {
                text: text.into(),
                hit: false,
            }],
            caption: Vec::new(),
            weak_snippet: false,
            precise: source == "transcript",
            speaker: None,
            low_conf: false,
            partial: false,
        }
    }

    #[test]
    fn adjacent_lines_merge_into_one_moment() {
        let m = merge_adjacent(
            vec![
                hit(1, 10.0, 12.0, 1.0, "transcript", "b"),
                hit(1, 0.0, 2.0, 3.0, "transcript", "a1"),
                hit(1, 2.5, 4.0, 2.0, "transcript", "a2"),
                hit(2, 0.0, 1.0, 0.5, "transcript", "c"),
            ],
            MERGE_GAP_S,
        );
        let v: Vec<(i64, f64, f64, f64)> =
            m.iter().map(|h| (h.clip_id, h.t0, h.t1, h.score)).collect();
        assert_eq!(
            v,
            [(1, 0.0, 4.0, 3.0), (1, 10.0, 12.0, 1.0), (2, 0.0, 1.0, 0.5)]
        );
        let texts: Vec<&str> = m[0].snippet.iter().map(|p| p.text.as_str()).collect();
        assert_eq!(texts, ["a1", " ", "a2"]);
    }

    #[test]
    fn rrf_adds_overlapping_moments_from_two_lists() {
        let a = vec![
            hit(1, 0.0, 4.0, 9.0, "transcript", "x"),
            hit(2, 0.0, 4.0, 8.0, "transcript", "y"),
        ];
        let b = vec![hit(2, 3.0, 9.0, 1.0, "caption", "z")];
        let f = rrf(vec![(1.0, a), (1.0, b)], RRF_K);
        assert_eq!(f.len(), 2);
        assert_eq!(f[0].clip_id, 2, "found by both lists");
        assert_eq!((f[0].t0, f[0].t1), (0.0, 9.0));
        assert_eq!(f[0].sources, ["transcript", "caption"]);
        assert_eq!(f[0].signals(), ["said", "caption"]);
        assert_eq!(f[0].focus, Some(0.0));
        assert!((f[0].score - (1.0 / 62.0 + 1.0 / 61.0)).abs() < 1e-12);
    }

    #[test]
    fn rrf_weights_caps_and_snippet_priority() {
        // A 30 s chunk (weak snippet) and a precise line inside it: one moment, the line's
        // snippet wins, the moment seeks to the line.
        let mut chunk = hit(1, 0.0, 29.0, 0.7, "transcript_vec", "chunk text");
        chunk.weak_snippet = true;
        let line = hit(1, 20.0, 22.0, 5.0, "transcript", "the line");
        let mut scene = hit(1, 25.0, 45.0, 0.1, "image_vec", "");
        scene.snippet.clear();
        scene.caption = vec![SnippetPart {
            text: "a kitchen".into(),
            hit: false,
        }];
        let f = rrf(
            vec![(1.0, vec![chunk]), (1.0, vec![line]), (0.5, vec![scene])],
            RRF_K,
        );
        // The scene would make the moment 45 s long: it stays its own moment.
        assert_eq!(f.len(), 2, "{f:?}");
        assert_eq!(f[0].focus, Some(20.0));
        assert_eq!(f[0].snippet[0].text, "the line");
        assert_eq!(f[0].signals(), ["said"]);
        assert_eq!(f[0].matches.len(), 2);
        assert_eq!(f[1].signals(), ["seen"]);
        assert!((f[1].score - 0.5 / 61.0).abs() < 1e-12);
        assert_eq!(f[1].caption[0].text, "a kitchen");
    }

    #[test]
    fn highlight_markers() {
        let p = parse_highlight("And the other \u{1}microphone\u{2}.");
        assert_eq!(p.len(), 3);
        assert!(p[1].hit && p[1].text == "microphone");
        let m = mark_terms("我们明天搬家 ok", &["搬家".into()]);
        let hits: Vec<&str> = m
            .iter()
            .filter(|p| p.hit)
            .map(|p| p.text.as_str())
            .collect();
        assert_eq!(hits, ["搬家"]);
        let m = mark_terms("Hello World hello", &["hello".into()]);
        let hits: Vec<&str> = m
            .iter()
            .filter(|p| p.hit)
            .map(|p| p.text.as_str())
            .collect();
        assert_eq!(hits, ["Hello", "hello"]);
    }
}
