//! Retrievers (P7-T2). Each turns the parsed query into a ranked list of [`Hit`]s with the
//! structured filters applied in SQL; [`crate::Engine`] fuses the lists with RRF.
//!
//! The keyword retrievers (FTS5 BM25 over transcript lines and scene captions, a substring
//! path for CJK) and the filter-only listing (M3). The vector kNN retrievers (M4) are in
//! [`crate::vector`]; they get the same [`Plan`] and push the filters into their candidate
//! scan first.

use async_trait::async_trait;
use dailies_core::Db;
use sqlx::{QueryBuilder, Sqlite};

use crate::fuse::{Hit, MERGE_GAP_S, mark_terms, merge_adjacent, parse_highlight};
use crate::query::{Filters, ParsedQuery, Term, TermKind};

/// What every retriever gets.
#[derive(Debug, Clone)]
pub struct Plan {
    pub parsed: ParsedQuery,
    /// Candidates each retriever returns at most (before merging and fusion).
    pub candidates: i64,
    /// Query vectors (M4), when an embedder is configured and answered in time.
    pub vectors: crate::vector::QueryVectors,
}

impl Plan {
    pub fn filters(&self) -> &Filters {
        &self.parsed.filters
    }
    /// Any positive term in a script without spaces between words (FTS5's `unicode61`
    /// can't split those, so they take the substring path).
    pub fn has_cjk(&self) -> bool {
        self.parsed.positive().any(|t| t.text.chars().any(is_cjk))
    }
}

pub fn is_cjk(c: char) -> bool {
    matches!(c as u32,
        0x3040..=0x30FF   // kana
        | 0x3400..=0x4DBF // CJK ext A
        | 0x4E00..=0x9FFF // CJK unified
        | 0xF900..=0xFAFF
        | 0xAC00..=0xD7AF // Hangul (has spaces, but unicode61 keeps syllable runs)
        | 0x20000..=0x2FFFF)
}

#[async_trait]
pub trait Retriever: Send + Sync {
    fn name(&self) -> &'static str;
    /// Whether this retriever has anything to contribute to `plan`.
    fn applies(&self, plan: &Plan) -> bool;
    /// Ranked hits, best first, already merged where neighbouring.
    async fn retrieve(&self, db: &Db, plan: &Plan) -> anyhow::Result<Vec<Hit>>;
    /// This list's weight in the fusion (RRF numerator).
    fn weight(&self) -> f64 {
        1.0
    }
}

// ---------- SQL pieces ----------

/// Clip-level filters on alias `c`, each as `AND ...`.
pub(crate) fn push_clip_filters(qb: &mut QueryBuilder<'_, Sqlite>, f: &Filters) {
    qb.push(" AND c.source_profile != 'demo' AND c.deleted_at IS NULL");
    if let Some(d) = f.date.from {
        qb.push(" AND c.local_date >= ")
            .push_bind(d.format("%Y-%m-%d").to_string());
    }
    if let Some(d) = f.date.to {
        qb.push(" AND c.local_date <= ")
            .push_bind(d.format("%Y-%m-%d").to_string());
    }
    if !f.profiles.is_empty() {
        qb.push(" AND c.color_profile IN (");
        let mut sep = qb.separated(", ");
        for p in &f.profiles {
            sep.push_bind(p.clone());
        }
        qb.push(")");
    }
    match f.slowmo {
        Some(true) => {
            qb.push(" AND coalesce(c.slowmo_factor, 1) > 1");
        }
        Some(false) => {
            qb.push(" AND coalesce(c.slowmo_factor, 1) <= 1");
        }
        None => {}
    }
    match f.speech {
        Some(true) => {
            qb.push(" AND EXISTS (SELECT 1 FROM transcript_lines x WHERE x.clip_id = c.id)");
        }
        Some(false) => {
            qb.push(
                " AND EXISTS (SELECT 1 FROM transcripts x WHERE x.clip_id = c.id)
                  AND NOT EXISTS (SELECT 1 FROM transcript_lines x WHERE x.clip_id = c.id)",
            );
        }
        None => {}
    }
    if !f.audio_setups.is_empty() {
        qb.push(" AND c.audio_setup IN (");
        let mut sep = qb.separated(", ");
        for a in &f.audio_setups {
            sep.push_bind(a.clone());
        }
        qb.push(")");
    }
    if let Some(s) = f.min_duration_s {
        qb.push(" AND c.duration_s >= ").push_bind(s);
    }
    if let Some(s) = f.max_duration_s {
        qb.push(" AND c.duration_s <= ").push_bind(s);
    }
    if let Some(name) = &f.file {
        qb.push(" AND c.original_name LIKE ")
            .push_bind(format!("%{}%", like_escape(name)))
            .push(" ESCAPE '\\'");
    }
    for t in &f.tags {
        qb.push(
            " AND EXISTS (SELECT 1 FROM clip_tags ft JOIN tags tg ON tg.id = ft.tag_id
                 WHERE ft.clip_id = c.id AND tg.name = ",
        )
        .push_bind(t.clone())
        .push(")");
    }
    if let Some(r) = f.min_rating {
        qb.push(" AND c.rating >= ").push_bind(r);
    }
    if let Some(col) = f.collection {
        qb.push(
            " AND EXISTS (SELECT 1 FROM collection_items ci WHERE ci.clip_id = c.id AND ci.collection_id = ",
        )
        .push_bind(col)
        .push(")");
    }
}

/// Moment-level person filter: the range `[t0, t1]` of clip `clip` must overlap one of the
/// person's speaker turns or face tracks (P7-T2), for every person asked for.
pub(crate) fn push_people_overlap(
    qb: &mut QueryBuilder<'_, Sqlite>,
    f: &Filters,
    clip: &str,
    t0: &str,
    t1: &str,
) {
    for p in &f.people {
        qb.push(format!(
            " AND (EXISTS (SELECT 1 FROM speaker_turns pt JOIN speaker_tracks ps ON ps.id = pt.speaker_track_id
                     WHERE ps.clip_id = {clip} AND pt.t0 < {t1} AND pt.t1 > {t0} AND ps.person_id = "
        ))
        .push_bind(p.id)
        .push(format!(
            ") OR EXISTS (SELECT 1 FROM face_tracks pf WHERE pf.clip_id = {clip}
                     AND pf.t0 < {t1} AND pf.t1 > {t0} AND pf.person_id = "
        ))
        .push_bind(p.id)
        .push("))");
    }
}

fn like_escape(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

fn fts_quote(t: &Term) -> String {
    let q = format!("\"{}\"", t.text.replace('"', "\"\""));
    if t.kind == TermKind::Prefix {
        format!("{q}*")
    } else {
        q
    }
}

/// The FTS5 expressions for `parsed`: (all words, any word). The second is `None` when it
/// would be the same as the first. Function words are only required when nothing else is
/// left; phrases are always required.
pub fn fts_exprs(parsed: &ParsedQuery) -> Option<(String, Option<String>)> {
    let pos: Vec<&Term> = parsed.positive().collect();
    if pos.is_empty() {
        return None;
    }
    let content: Vec<&Term> = pos.iter().copied().filter(|t| !t.stop).collect();
    let req = if content.is_empty() { pos } else { content };
    let neg: String = parsed
        .terms
        .iter()
        .filter(|t| t.negated)
        .map(|t| format!(" NOT {}", fts_quote(t)))
        .collect();
    let strict = format!(
        "({}){neg}",
        req.iter()
            .map(|t| fts_quote(t))
            .collect::<Vec<_>>()
            .join(" AND ")
    );
    let phrases: Vec<String> = req
        .iter()
        .filter(|t| t.kind == TermKind::Phrase)
        .map(|t| fts_quote(t))
        .collect();
    let words: Vec<String> = req
        .iter()
        .filter(|t| t.kind != TermKind::Phrase)
        .map(|t| fts_quote(t))
        .collect();
    let loose = (words.len() >= 2).then(|| {
        let mut parts = phrases.clone();
        parts.push(format!("({})", words.join(" OR ")));
        format!("({}){neg}", parts.join(" AND "))
    });
    Some((strict, loose))
}

#[derive(sqlx::FromRow)]
struct LineHit {
    clip_id: i64,
    t0: f64,
    t1: f64,
    low_conf: bool,
    rank: f64,
    hl: String,
    speaker: Option<String>,
}

/// A low-confidence line scores this much of its BM25 (ranked lower, never hidden).
const LOW_CONF_FACTOR: f64 = 0.6;
/// The any-word fallback runs when the all-words query found fewer moments than this.
const LOOSE_BELOW: usize = 5;

// ---------- transcripts ----------

/// FTS5 BM25 over `transcript_lines` (`transcript_fts`).
pub struct TranscriptFts;

impl TranscriptFts {
    async fn run(&self, db: &Db, plan: &Plan, expr: &str) -> anyhow::Result<Vec<LineHit>> {
        let f = plan.filters();
        let mut qb = QueryBuilder::<Sqlite>::new(
            "SELECT l.clip_id, l.t0, l.t1, l.low_conf, bm25(transcript_fts) AS rank,
                    highlight(transcript_fts, 0, char(1), char(2)) AS hl,
                    coalesce(p.name, s.local_label) AS speaker
             FROM transcript_fts
             JOIN transcript_lines l ON l.id = transcript_fts.rowid
             JOIN clips c ON c.id = l.clip_id
             LEFT JOIN speaker_tracks s ON s.id = l.speaker_track_id
             LEFT JOIN people p ON p.id = s.person_id
             WHERE transcript_fts MATCH ",
        );
        qb.push_bind(expr.to_owned());
        push_clip_filters(&mut qb, f);
        if let Some(lang) = &f.lang {
            qb.push(" AND l.lang = ").push_bind(lang.clone());
        }
        push_people_overlap(&mut qb, f, "l.clip_id", "l.t0", "l.t1");
        qb.push(" ORDER BY rank LIMIT ").push_bind(plan.candidates);
        Ok(qb.build_query_as::<LineHit>().fetch_all(db.pool()).await?)
    }
}

fn line_hits(rows: Vec<LineHit>, source: &'static str, partial: bool) -> Vec<Hit> {
    rows.into_iter()
        .map(|r| Hit {
            clip_id: r.clip_id,
            t0: r.t0,
            t1: r.t1,
            // bm25() is negative, more negative = better.
            score: -r.rank * if r.low_conf { LOW_CONF_FACTOR } else { 1.0 },
            source,
            snippet: parse_highlight(&r.hl),
            caption: Vec::new(),
            weak_snippet: false,
            precise: true,
            speaker: r.speaker,
            low_conf: r.low_conf,
            partial,
        })
        .collect()
}

#[async_trait]
impl Retriever for TranscriptFts {
    fn name(&self) -> &'static str {
        "transcript"
    }
    fn applies(&self, plan: &Plan) -> bool {
        plan.parsed.has_text() && !plan.has_cjk()
    }
    async fn retrieve(&self, db: &Db, plan: &Plan) -> anyhow::Result<Vec<Hit>> {
        let Some((strict, loose)) = fts_exprs(&plan.parsed) else {
            return Ok(Vec::new());
        };
        let mut hits = merge_adjacent(
            line_hits(self.run(db, plan, &strict).await?, "transcript", false),
            MERGE_GAP_S,
        );
        if hits.len() < LOOSE_BELOW
            && let Some(loose) = loose
        {
            // Partial matches rank after every full match.
            let more = merge_adjacent(
                line_hits(self.run(db, plan, &loose).await?, "transcript", true),
                MERGE_GAP_S,
            );
            for h in more {
                let dup = hits
                    .iter()
                    .any(|x| x.clip_id == h.clip_id && h.t0 < x.t1 && h.t1 > x.t0);
                if !dup {
                    hits.push(h);
                }
            }
        }
        Ok(hits)
    }
}

/// Substring match over transcript lines for CJK queries (no word boundaries for FTS5's
/// `unicode61` there). Ranked by date, newest first; a library-wide scan, fine for
/// thousands of lines. A trigram FTS table replaces it if Mandarin search gets heavy.
pub struct TranscriptSubstring;

#[async_trait]
impl Retriever for TranscriptSubstring {
    fn name(&self) -> &'static str {
        "transcript"
    }
    fn applies(&self, plan: &Plan) -> bool {
        plan.parsed.has_text() && plan.has_cjk()
    }
    async fn retrieve(&self, db: &Db, plan: &Plan) -> anyhow::Result<Vec<Hit>> {
        let f = plan.filters();
        let mut qb = QueryBuilder::<Sqlite>::new(
            "SELECT l.clip_id, l.t0, l.t1, l.low_conf, 0.0 AS rank, l.text AS hl,
                    coalesce(p.name, s.local_label) AS speaker
             FROM transcript_lines l
             JOIN clips c ON c.id = l.clip_id
             LEFT JOIN speaker_tracks s ON s.id = l.speaker_track_id
             LEFT JOIN people p ON p.id = s.person_id
             WHERE 1",
        );
        let needles: Vec<String> = plan.parsed.positive().map(|t| t.text.clone()).collect();
        for t in &plan.parsed.terms {
            qb.push(if t.negated {
                " AND l.text NOT LIKE "
            } else {
                " AND l.text LIKE "
            })
            .push_bind(format!("%{}%", like_escape(&t.text)))
            .push(" ESCAPE '\\'");
        }
        push_clip_filters(&mut qb, f);
        if let Some(lang) = &f.lang {
            qb.push(" AND l.lang = ").push_bind(lang.clone());
        }
        push_people_overlap(&mut qb, f, "l.clip_id", "l.t0", "l.t1");
        qb.push(" ORDER BY c.start_utc DESC, l.clip_id, l.t0 LIMIT ")
            .push_bind(plan.candidates);
        let rows = qb.build_query_as::<LineHit>().fetch_all(db.pool()).await?;
        let n = rows.len();
        let hits = rows
            .into_iter()
            .enumerate()
            .map(|(i, r)| Hit {
                clip_id: r.clip_id,
                t0: r.t0,
                t1: r.t1,
                score: (n - i) as f64 * if r.low_conf { LOW_CONF_FACTOR } else { 1.0 },
                source: "transcript",
                snippet: mark_terms(&r.hl, &needles),
                caption: Vec::new(),
                weak_snippet: false,
                precise: true,
                speaker: r.speaker,
                low_conf: r.low_conf,
                partial: false,
            })
            .collect();
        Ok(merge_adjacent(hits, MERGE_GAP_S))
    }
}

// ---------- captions ----------

#[derive(sqlx::FromRow)]
struct SegHit {
    clip_id: i64,
    t0: f64,
    t1: f64,
    rank: f64,
    hl: String,
}

/// FTS5 BM25 over scene captions and tags (`segment_fts`). Empty until Phase 5 writes
/// captions; costs one indexed lookup until then.
pub struct CaptionFts;

#[async_trait]
impl Retriever for CaptionFts {
    fn name(&self) -> &'static str {
        "caption"
    }
    fn applies(&self, plan: &Plan) -> bool {
        // Captions have no language or speaker; a `lang:` filter is about speech.
        plan.parsed.has_text() && !plan.has_cjk() && plan.filters().lang.is_none()
    }
    async fn retrieve(&self, db: &Db, plan: &Plan) -> anyhow::Result<Vec<Hit>> {
        let Some((strict, _)) = fts_exprs(&plan.parsed) else {
            return Ok(Vec::new());
        };
        let f = plan.filters();
        let mut qb = QueryBuilder::<Sqlite>::new(
            "SELECT g.clip_id, g.t0, g.t1, bm25(segment_fts) AS rank,
                    highlight(segment_fts, 0, char(1), char(2)) AS hl
             FROM segment_fts
             JOIN segments g ON g.id = segment_fts.rowid
             JOIN clips c ON c.id = g.clip_id
             WHERE segment_fts MATCH ",
        );
        qb.push_bind(strict);
        push_clip_filters(&mut qb, f);
        push_people_overlap(&mut qb, f, "g.clip_id", "g.t0", "g.t1");
        qb.push(" ORDER BY rank LIMIT ").push_bind(plan.candidates);
        let rows = qb.build_query_as::<SegHit>().fetch_all(db.pool()).await?;
        Ok(merge_adjacent(
            rows.into_iter()
                .map(|r| Hit {
                    clip_id: r.clip_id,
                    t0: r.t0,
                    t1: r.t1,
                    score: -r.rank,
                    source: "caption",
                    snippet: Vec::new(),
                    caption: parse_highlight(&r.hl),
                    weak_snippet: false,
                    precise: false,
                    speaker: None,
                    low_conf: false,
                    partial: false,
                })
                .collect(),
            0.0,
        ))
    }
}

// ---------- filters only ----------

#[derive(sqlx::FromRow)]
struct ClipHit {
    clip_id: i64,
    t0: f64,
    t1: f64,
    first_line: Option<String>,
}

/// A query that is only filters ("slow-mo last weekend", "with:Priya"): matching clips,
/// newest first, as whole-clip moments; with a person filter, the person's own time ranges.
pub struct FilterOnly;

#[async_trait]
impl Retriever for FilterOnly {
    fn name(&self) -> &'static str {
        "clip"
    }
    fn applies(&self, plan: &Plan) -> bool {
        !plan.parsed.has_text() && !plan.filters().is_empty()
    }
    async fn retrieve(&self, db: &Db, plan: &Plan) -> anyhow::Result<Vec<Hit>> {
        let f = plan.filters();
        let (rows, source) = if let Some(first) = f.people.first() {
            let mut qb = QueryBuilder::<Sqlite>::new(
                "SELECT x.clip_id, x.t0, x.t1, NULL AS first_line FROM (
                     SELECT s.clip_id, t.t0, t.t1 FROM speaker_turns t
                     JOIN speaker_tracks s ON s.id = t.speaker_track_id WHERE s.person_id = ",
            );
            qb.push_bind(first.id)
                .push(" UNION ALL SELECT clip_id, t0, t1 FROM face_tracks WHERE person_id = ")
                .push_bind(first.id)
                .push(") x JOIN clips c ON c.id = x.clip_id WHERE 1");
            push_clip_filters(&mut qb, f);
            if let Some(lang) = &f.lang {
                qb.push(
                    " AND EXISTS (SELECT 1 FROM transcript_lines y WHERE y.clip_id = c.id AND y.lang = ",
                )
                .push_bind(lang.clone())
                .push(")");
            }
            push_people_overlap(&mut qb, f, "x.clip_id", "x.t0", "x.t1");
            qb.push(" ORDER BY c.start_utc DESC, c.id DESC, x.t0 LIMIT ")
                .push_bind(plan.candidates * 4);
            (
                qb.build_query_as::<ClipHit>().fetch_all(db.pool()).await?,
                "person",
            )
        } else {
            let mut qb = QueryBuilder::<Sqlite>::new(
                "SELECT c.id AS clip_id, 0.0 AS t0, coalesce(c.duration_s, 0.0) AS t1,
                        (SELECT y.text FROM transcript_lines y WHERE y.clip_id = c.id ORDER BY y.t0 LIMIT 1)
                            AS first_line
                 FROM clips c WHERE 1",
            );
            push_clip_filters(&mut qb, f);
            if let Some(lang) = &f.lang {
                qb.push(
                    " AND EXISTS (SELECT 1 FROM transcript_lines y WHERE y.clip_id = c.id AND y.lang = ",
                )
                .push_bind(lang.clone())
                .push(")");
            }
            qb.push(" ORDER BY c.start_utc DESC, c.id DESC LIMIT ")
                .push_bind(plan.candidates);
            (
                qb.build_query_as::<ClipHit>().fetch_all(db.pool()).await?,
                "clip",
            )
        };
        let n = rows.len();
        let hits: Vec<Hit> = rows
            .into_iter()
            .enumerate()
            .map(|(i, r)| Hit {
                clip_id: r.clip_id,
                t0: r.t0,
                t1: r.t1,
                score: (n - i) as f64,
                source,
                snippet: r
                    .first_line
                    .map(|t| {
                        vec![crate::fuse::SnippetPart {
                            text: t,
                            hit: false,
                        }]
                    })
                    .unwrap_or_default(),
                caption: Vec::new(),
                weak_snippet: false,
                precise: false,
                speaker: None,
                low_conf: false,
                partial: false,
            })
            .collect();
        Ok(if source == "person" {
            merge_adjacent(hits, 3.0)
        } else {
            hits
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::{ParseContext, parse};

    #[test]
    fn fts_expressions() {
        let ctx = ParseContext::default();
        let e = |q: &str| fts_exprs(&parse(q, &ctx));
        assert_eq!(
            e("the other microphone"),
            Some((
                "(\"other\" AND \"microphone\")".into(),
                Some("((\"other\" OR \"microphone\"))".into())
            ))
        );
        assert_eq!(
            e("\"the other\" mic* -test"),
            Some(("(\"the other\" AND \"mic\"*) NOT \"test\"".into(), None))
        );
        assert_eq!(e("the"), Some(("(\"the\")".into(), None)));
        assert_eq!(e("ab\"c"), Some(("(\"ab\"\"c\")".into(), None)));
        assert_eq!(e("-only"), None);
    }
}
