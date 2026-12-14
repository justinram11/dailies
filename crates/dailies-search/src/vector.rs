//! Vector kNN retrievers (P7-T2, M4) over the Phase 5 tables in `vectors.sqlite`:
//!
//! | retriever | table | query vector | unit |
//! |---|---|---|---|
//! | `caption_vec` | `vec.segment_text_vec__<text model>` | text model (Qwen3-Embedding + instruction) | scene |
//! | `transcript_vec` | `vec.transcript_chunk_vec__<text model>` | text model | ≤ 30 s transcript chunk |
//! | `image_vec` | `vec.segment_image_vec__<image model>` | SigLIP 2 text tower | scene |
//!
//! sqlite-vec is a brute-force scan, so the structured filters are pushed into the scan as
//! `rowid IN (SELECT id FROM segments|transcript_chunks JOIN clips … WHERE filters)` when
//! there are any (D52), and applied again on the join. kNN always returns `k` rows, so each
//! list keeps only rows above a similarity floor ([`VectorSettings`]): without it every
//! query would "find" the whole library.
//!
//! The query vectors come from a [`QueryEmbedder`] (the service wraps
//! `dailies_ai::EmbedModels`); the engine embeds once per search, both models at the same
//! time, within [`crate::EMBED_BUDGET`].

use std::sync::Arc;

use async_trait::async_trait;
use dailies_core::Db;
use dailies_core::db::f32_blob;
use serde::{Deserialize, Serialize};
use sqlx::{QueryBuilder, Sqlite};

use crate::fuse::{Hit, SnippetPart, merge_adjacent};
use crate::query::ParsedQuery;
use crate::retrieve::{Plan, Retriever, push_clip_filters, push_people_overlap};

/// The query embedded by both models (either may be missing: not installed, or it did not
/// answer within the budget).
#[derive(Debug, Clone, Default)]
pub struct QueryVectors {
    /// Text model (caption and transcript-chunk tables).
    pub text: Option<Arc<Vec<f32>>>,
    /// SigLIP text tower (image table).
    pub image: Option<Arc<Vec<f32>>>,
}

/// The vector tables this install searches (names without the `vec.` schema).
#[derive(Debug, Clone, Default)]
pub struct VecTables {
    pub caption: Option<String>,
    pub chunk: Option<String>,
    pub image: Option<String>,
}

/// Embeds search queries (P7). Implementations keep their models loaded; the engine calls
/// both methods concurrently and gives up on either after [`crate::EMBED_BUDGET`] (the call
/// keeps running in the background, so a cold model is warm for the next query).
#[async_trait]
pub trait QueryEmbedder: Send + Sync {
    fn tables(&self) -> VecTables;
    /// Query vector for the caption and transcript-chunk tables.
    async fn text(&self, q: &str) -> anyhow::Result<Vec<f32>>;
    /// Query vector for the image table.
    async fn image(&self, q: &str) -> anyhow::Result<Vec<f32>>;
    /// Load the models now (the search bar got focus, the app started).
    async fn warm(&self) {}
}

/// Similarity floors and fusion weights of the vector lists (D52). Cosine similarities
/// on the fixture card (P5-T4 and the P7 eval): Qwen3-Embedding caption hits 0.42–0.76,
/// unrelated captions 0.3–0.45; transcript chunks 0.63–0.77 for what was said but a short
/// unrelated line still reaches 0.5–0.6 (hence a narrow window); SigLIP
/// image↔text 0.07–0.17 for true hits but ~0.10 for *every* room scene when the query isn't
/// visual ("the other microphone"), ≤ 0.04 for absent concepts. So each list keeps rows
/// above a floor **and** within a window of its best row, and the image list weighs less
/// (an image-only match ranks after anything a second list agrees on).
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct VectorSettings {
    pub min_caption: f64,
    pub min_chunk: f64,
    pub min_image: f64,
    /// Also drop rows more than this below the list's best similarity.
    pub caption_window: f64,
    pub chunk_window: f64,
    pub image_window: f64,
    pub caption_weight: f64,
    pub chunk_weight: f64,
    pub image_weight: f64,
}

impl Default for VectorSettings {
    fn default() -> Self {
        Self {
            min_caption: 0.4,
            min_chunk: 0.5,
            min_image: 0.06,
            caption_window: 0.12,
            chunk_window: 0.08,
            image_window: 0.03,
            caption_weight: 1.0,
            chunk_weight: 1.0,
            image_weight: 0.7,
        }
    }
}

/// What a vector list searches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VecList {
    Caption,
    Chunk,
    Image,
}

impl VecList {
    fn source(self) -> &'static str {
        match self {
            VecList::Caption => "caption_vec",
            VecList::Chunk => "transcript_vec",
            VecList::Image => "image_vec",
        }
    }
}

/// The text to embed: the query's words in order (phrases unquoted, exclusions and filter
/// words left out). `None` when only function words are left ("the", "a an").
pub fn embed_text(parsed: &ParsedQuery) -> Option<String> {
    if !parsed.positive().any(|t| !t.stop) {
        return None;
    }
    let s: Vec<&str> = parsed.positive().map(|t| t.text.as_str()).collect();
    Some(s.join(" "))
}

/// One vector kNN list.
pub struct VectorKnn {
    pub list: VecList,
    pub table: String,
    pub min_score: f64,
    pub window: f64,
    pub weight: f64,
}

impl VectorKnn {
    pub fn new(list: VecList, table: String, s: &VectorSettings) -> Self {
        let (min_score, window, weight) = match list {
            VecList::Caption => (s.min_caption, s.caption_window, s.caption_weight),
            VecList::Chunk => (s.min_chunk, s.chunk_window, s.chunk_weight),
            VecList::Image => (s.min_image, s.image_window, s.image_weight),
        };
        Self {
            list,
            table,
            min_score,
            window,
            weight,
        }
    }
}

#[derive(sqlx::FromRow)]
struct VecRow {
    clip_id: i64,
    t0: f64,
    t1: f64,
    sim: f64,
    text: Option<String>,
    /// Tags, for exclusions (`-car` drops a scene tagged "car").
    extra: Option<String>,
}

/// Longest transcript-chunk snippet (a chunk is up to 30 s of speech).
const CHUNK_SNIPPET_CHARS: usize = 220;

fn condense(text: &str, max: usize) -> String {
    let one_line = text
        .split('\n')
        .map(str::trim)
        .collect::<Vec<_>>()
        .join(" ");
    if one_line.chars().count() <= max {
        return one_line;
    }
    let mut s: String = one_line.chars().take(max).collect();
    if let Some(cut) = s.rfind(' ') {
        s.truncate(cut);
    }
    s.push('…');
    s
}

/// A row mentions an excluded word (`-car`): drop it, as FTS would.
fn excluded(text: &str, parsed: &ParsedQuery) -> bool {
    let lower = text.to_lowercase();
    parsed.terms.iter().filter(|t| t.negated).any(|t| {
        let n = t.text.to_lowercase();
        lower.match_indices(&n).any(|(i, _)| {
            let before = lower[..i].chars().next_back();
            let after = lower[i + n.len()..].chars().next();
            !before.is_some_and(char::is_alphanumeric) && !after.is_some_and(char::is_alphanumeric)
        })
    })
}

#[async_trait]
impl Retriever for VectorKnn {
    fn name(&self) -> &'static str {
        self.list.source()
    }
    fn applies(&self, plan: &Plan) -> bool {
        let v = match self.list {
            VecList::Caption | VecList::Chunk => plan.vectors.text.is_some(),
            VecList::Image => plan.vectors.image.is_some(),
        };
        // Scenes and chunks have no language; a `lang:` filter is about the lines.
        v && plan.parsed.has_text() && plan.filters().lang.is_none()
    }
    fn weight(&self) -> f64 {
        self.weight
    }
    async fn retrieve(&self, db: &Db, plan: &Plan) -> anyhow::Result<Vec<Hit>> {
        let v = match self.list {
            VecList::Caption | VecList::Chunk => plan.vectors.text.clone(),
            VecList::Image => plan.vectors.image.clone(),
        };
        let Some(v) = v else {
            return Ok(Vec::new());
        };
        let exists: Option<i64> =
            sqlx::query_scalar("SELECT 1 FROM vec.vec_tables WHERE name = ?1")
                .bind(&self.table)
                .fetch_optional(db.pool())
                .await?;
        if exists.is_none() {
            return Ok(Vec::new());
        }
        let f = plan.filters();
        let (src, alias, text_col, extra_col) = match self.list {
            VecList::Chunk => ("transcript_chunks", "x", "x.text", "NULL"),
            _ => ("segments", "g", "g.caption", "g.tags_json"),
        };
        let prefilter = !f.is_empty();
        // `self.table` comes from vec_table_name ([a-z0-9_] only).
        let mut qb = QueryBuilder::<Sqlite>::new(format!(
            "SELECT {alias}.clip_id, {alias}.t0, {alias}.t1, 1.0 - v.distance AS sim,
                    {text_col} AS text, {extra_col} AS extra
             FROM (SELECT rowid, distance FROM vec.{} WHERE embedding MATCH ",
            self.table
        ));
        qb.push_bind(f32_blob(&v))
            .push(" AND k = ")
            .push_bind(plan.candidates);
        if prefilter {
            qb.push(format!(
                " AND rowid IN (SELECT {alias}.id FROM {src} {alias} JOIN clips c ON c.id = {alias}.clip_id WHERE 1"
            ));
            push_clip_filters(&mut qb, f);
            push_people_overlap(
                &mut qb,
                f,
                &format!("{alias}.clip_id"),
                &format!("{alias}.t0"),
                &format!("{alias}.t1"),
            );
            qb.push(")");
        }
        qb.push(format!(
            ") v JOIN {src} {alias} ON {alias}.id = v.rowid JOIN clips c ON c.id = {alias}.clip_id WHERE 1"
        ));
        push_clip_filters(&mut qb, f);
        push_people_overlap(
            &mut qb,
            f,
            &format!("{alias}.clip_id"),
            &format!("{alias}.t0"),
            &format!("{alias}.t1"),
        );
        qb.push(" ORDER BY v.distance");
        let rows = qb.build_query_as::<VecRow>().fetch_all(db.pool()).await?;
        let best = rows.first().map(|r| r.sim).unwrap_or(0.0);
        let floor = self.min_score.max(best - self.window);
        let source = self.list.source();
        let hits: Vec<Hit> = rows
            .into_iter()
            .filter(|r| r.sim >= floor)
            .filter(|r| {
                ![&r.text, &r.extra]
                    .iter()
                    .any(|t| t.as_deref().is_some_and(|t| excluded(t, &plan.parsed)))
            })
            .map(|r| {
                let text = r.text.unwrap_or_default();
                let (snippet, caption) = match self.list {
                    VecList::Chunk => (
                        vec![SnippetPart {
                            text: condense(&text, CHUNK_SNIPPET_CHARS),
                            hit: false,
                        }],
                        Vec::new(),
                    ),
                    _ if text.is_empty() => (Vec::new(), Vec::new()),
                    _ => (Vec::new(), vec![SnippetPart { text, hit: false }]),
                };
                Hit {
                    clip_id: r.clip_id,
                    t0: r.t0,
                    t1: r.t1,
                    score: r.sim,
                    source,
                    snippet,
                    caption,
                    weak_snippet: self.list == VecList::Chunk,
                    precise: false,
                    speaker: None,
                    low_conf: false,
                    partial: false,
                }
            })
            .collect();
        Ok(merge_adjacent(hits, 0.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::{ParseContext, parse};

    #[test]
    fn text_to_embed_and_exclusions() {
        let ctx = ParseContext::default();
        let p = parse("kids on a bench -car last weekend", &ctx);
        assert_eq!(embed_text(&p).as_deref(), Some("kids on a bench"));
        assert!(excluded("A white car drives away.", &p));
        assert!(!excluded("A scarf on the bench.", &p));
        assert_eq!(embed_text(&parse("the", &ctx)), None);
        assert_eq!(
            embed_text(&parse("\"the other microphone\"", &ctx)).as_deref(),
            Some("the other microphone")
        );
        assert_eq!(condense("A: one\nB: two", 50), "A: one B: two");
        assert_eq!(condense("alpha beta gamma", 12), "alpha beta…");
    }
}
