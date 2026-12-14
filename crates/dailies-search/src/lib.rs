//! Search (Phase 7): the query planner shared by the search bar, `dailiesd search` and the
//! MCP `search` tool.
//!
//! ```text
//! typed query ──parse──► terms + filters + chips          (query.rs, dates.rs; P7-T1)
//!     │                    (optional LLM rewrite, QueryRewriter, opt-in, ≤ 1.5 s)
//!     ▼
//! query text ──embed (text model ∥ SigLIP, ≤ EMBED_BUDGET)──► QueryVectors   (vector.rs)
//!     ▼
//! Plan ──► Retriever × N ──► ranked hit lists              (retrieve.rs, vector.rs; P7-T2)
//!            FTS transcripts, FTS captions, CJK substring, filter-only listing,
//!            kNN over caption / transcript-chunk / image vectors (filters pushed in)
//!     ▼
//! weighted RRF fusion + merging of overlapping hits ──► moments with signals (fuse.rs)
//!     ▼
//! sort, page, decorate with clip info ──► SearchResponse
//! ```
//!
//! The result unit is a **moment** `(clip_id, t0, t1)` on the video timeline (D38); `seek`
//! is where the viewer should start playing (the matched line when words matched, else
//! the start of the scene). [`Engine::keyword`] is M3's keyword-only engine;
//! [`Engine::hybrid`] adds the vector lists (the service builds it with the installed
//! models, `dailies_service::hybrid`).

#[doc(hidden)]
pub mod bench;
pub mod dates;
pub mod eval;
pub mod fuse;
pub mod query;
pub mod retrieve;
pub mod vector;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::NaiveDate;
use dailies_core::Db;
use serde::{Deserialize, Serialize};
use sqlx::{QueryBuilder, Sqlite};

pub use dates::DateRange;
pub use fuse::{Match, SnippetPart};
pub use query::{Chip, Filters, ParseContext, ParsedQuery, PersonFilter, parse};
pub use retrieve::{Plan, Retriever};
pub use vector::{QueryEmbedder, QueryVectors, VecTables, VectorSettings};

/// Results per page unless asked otherwise, and the hard cap.
pub const DEFAULT_LIMIT: usize = 50;
pub const MAX_LIMIT: usize = 500;
/// Candidates each retriever returns before fusion.
pub const CANDIDATES: i64 = 300;
/// Seek this much before a hit so the first syllable isn't cut (word times are ±0.3 s).
pub const SEEK_LEAD_S: f64 = 0.25;
/// Budget for an LLM rewrite; search returns without it when it runs over.
pub const REWRITE_BUDGET: Duration = Duration::from_millis(1500);
/// The keyword lists of a rewrite's words weigh this much (the typed words weigh 1).
pub const REWRITE_WEIGHT: f64 = 0.7;
/// Budget for embedding the query (both models at once; ~20 ms each when loaded, p95 ~50 ms
/// on the fixture-card bench). A cold
/// model (the embedding server starts in ~2 s) keeps loading in the background and the
/// search goes ahead without its lists, saying so in `warming`.
pub const EMBED_BUDGET: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Sort {
    /// Best match first (filter-only queries: newest first).
    #[default]
    Relevance,
    Newest,
    Oldest,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SearchRequest {
    pub query: String,
    /// Extra structured filters (MCP), combined with the ones parsed from `query`.
    pub filters: Option<Filters>,
    pub limit: Option<usize>,
    pub offset: Option<usize>,
    pub sort: Sort,
    /// Resolve relative dates against this day instead of the local calendar (tests, evals).
    pub today: Option<NaiveDate>,
    /// Ask the engine's [`QueryRewriter`], if it has one (M4), within [`REWRITE_BUDGET`].
    pub rewrite: bool,
    /// Skip the vector lists (keyword-only, as in M3; evals compare the two).
    pub keyword_only: bool,
}

impl SearchRequest {
    pub fn new(query: impl Into<String>) -> Self {
        Self {
            query: query.into(),
            ..Default::default()
        }
    }
}

/// The clip a moment belongs to: enough to show a result card without another lookup.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct MomentClip {
    pub original_name: String,
    pub local_date: Option<String>,
    pub start_utc: Option<i64>,
    pub tz_offset_min: Option<i64>,
    pub duration_s: Option<f64>,
    pub color_profile: String,
    pub slowmo_factor: Option<f64>,
    pub width: Option<i64>,
    pub height: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Moment {
    pub clip_id: i64,
    /// Video seconds from clip start (slow motion already on the video timeline, D38).
    pub t0: f64,
    pub t1: f64,
    /// Where the viewer should start: `t0` minus a short lead.
    pub seek: f64,
    /// `t0` as `HH:MM:SS.mmm`.
    pub timecode: String,
    /// Wall-clock time of `t0` (unix ms), when the clip's start time is known.
    pub at_utc: Option<i64>,
    pub score: f64,
    /// Which retrievers found it: `transcript`, `caption`, `transcript_vec`, `caption_vec`,
    /// `image_vec`, `clip`, `person`.
    pub sources: Vec<String>,
    /// Why it matched, coarse: `said` (transcript words or meaning), `seen` (the picture or
    /// the caption's meaning), `caption` (the caption has the words). Empty for filter-only
    /// listings.
    pub signals: Vec<String>,
    /// Each list's part: source, rank in that list, raw score (BM25 or cosine).
    pub matches: Vec<Match>,
    /// Only some of the words matched (any-word fallback).
    pub partial: bool,
    /// Every matched line was low-confidence speech.
    pub low_conf: bool,
    /// What was said: the matched transcript lines (highlighted), or the surrounding
    /// transcript chunk for a meaning-only match; a clip's first line for filter listings.
    pub snippet: Vec<SnippetPart>,
    /// The scene caption, for `seen` / `caption` matches (highlighted for keyword hits).
    pub caption: Vec<SnippetPart>,
    /// Speaker labels or names of the matched lines.
    pub speakers: Vec<String>,
    /// Named people in the clip (Phase 6; empty until then).
    pub people: Vec<String>,
    pub clip: MomentClip,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchResponse {
    pub query: ParsedQuery,
    pub moments: Vec<Moment>,
    /// Moments found before paging.
    pub total: usize,
    pub offset: usize,
    /// `text` (words searched), `filters` (only filters: matching clips) or `empty`.
    pub mode: String,
    /// Retrievers that ran.
    pub retrievers: Vec<String>,
    /// Whether an LLM rewrite was applied.
    pub rewritten: bool,
    /// The rewrite's text and visual description, when applied.
    pub rewrite: Option<Rewrite>,
    /// Query vectors used: `text`, `image`.
    pub vectors: Vec<String>,
    /// Models still loading: their lists were skipped this time (search again shortly).
    pub warming: Vec<String>,
    pub timings: Timings,
    pub took_ms: f64,
}

/// Where the time went (ms).
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Timings {
    pub rewrite_ms: f64,
    pub embed_text_ms: Option<f64>,
    pub embed_image_ms: Option<f64>,
    pub retrieve_ms: f64,
}

/// What an LLM makes of a fuzzy query ("that time we got lost hiking"): text to search
/// (parsed again, so date words in it become filters) and filters, plus a visual
/// description for SigLIP (M4).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Rewrite {
    pub text: String,
    pub visual: Option<String>,
    pub filters: Filters,
}

/// Optional LLM query rewriting (P7-T1). Implementations must answer only when the model
/// is already loaded and idle (never start llama-server for a search) and return `None`
/// at once otherwise; the engine gives them [`REWRITE_BUDGET`] and goes on without them.
/// The service's is `dailies_service::hybrid::LlmRewriter`.
#[async_trait]
pub trait QueryRewriter: Send + Sync {
    async fn rewrite(&self, parsed: &ParsedQuery) -> Option<Rewrite>;
}

/// The search engine: retrievers plus an optional query embedder and rewriter.
#[derive(Clone)]
pub struct Engine {
    retrievers: Vec<Arc<dyn Retriever>>,
    embedder: Option<Arc<dyn QueryEmbedder>>,
    rewriter: Option<Arc<dyn QueryRewriter>>,
}

impl Default for Engine {
    fn default() -> Self {
        Self::keyword()
    }
}

/// Run `f` on its own task and wait at most `budget`: a timeout leaves it running (a cold
/// model keeps loading for the next query). `Err(true)` = timed out, `Err(false)` = failed.
async fn within<T: Send + 'static>(
    budget: Duration,
    f: impl std::future::Future<Output = anyhow::Result<T>> + Send + 'static,
) -> Result<(T, f64), bool> {
    let t = Instant::now();
    let task = tokio::spawn(f);
    match tokio::time::timeout(budget, task).await {
        Ok(Ok(Ok(v))) => Ok((v, t.elapsed().as_secs_f64() * 1000.0)),
        Ok(Ok(Err(e))) => {
            tracing::debug!(error = %e, "query embedding failed");
            Err(false)
        }
        Ok(Err(_)) => Err(false),
        Err(_) => Err(true),
    }
}

impl Engine {
    /// M3: keyword search (transcripts, captions, CJK substring) and filter-only listing.
    pub fn keyword() -> Self {
        Self {
            retrievers: vec![
                Arc::new(retrieve::TranscriptFts),
                Arc::new(retrieve::TranscriptSubstring),
                Arc::new(retrieve::CaptionFts),
                Arc::new(retrieve::FilterOnly),
            ],
            embedder: None,
            rewriter: None,
        }
    }
    /// M4: keyword search plus kNN over the vector tables `embedder` has models for.
    pub fn hybrid(embedder: Arc<dyn QueryEmbedder>, settings: VectorSettings) -> Self {
        let mut e = Self::keyword();
        let t = embedder.tables();
        for (list, table) in [
            (vector::VecList::Caption, t.caption),
            (vector::VecList::Chunk, t.chunk),
            (vector::VecList::Image, t.image),
        ] {
            if let Some(table) = table {
                e.retrievers
                    .push(Arc::new(vector::VectorKnn::new(list, table, &settings)));
            }
        }
        e.embedder = Some(embedder);
        e
    }
    /// Add a retriever. Its list is fused with the others by RRF.
    pub fn with_retriever(mut self, r: Arc<dyn Retriever>) -> Self {
        self.retrievers.push(r);
        self
    }
    pub fn with_rewriter(mut self, r: Arc<dyn QueryRewriter>) -> Self {
        self.rewriter = Some(r);
        self
    }
    pub fn has_rewriter(&self) -> bool {
        self.rewriter.is_some()
    }
    pub fn has_vectors(&self) -> bool {
        self.embedder.is_some()
    }

    /// Load the query models in the background (the search bar got focus).
    pub fn warm(&self) {
        if let Some(e) = self.embedder.clone() {
            tokio::spawn(async move { e.warm().await });
        }
    }

    /// Embed the query with both models at once, each within [`EMBED_BUDGET`].
    async fn embed(
        &self,
        text: &str,
        visual: &str,
        timings: &mut Timings,
        warming: &mut Vec<String>,
    ) -> QueryVectors {
        let Some(e) = self.embedder.clone() else {
            return QueryVectors::default();
        };
        let t = e.tables();
        let want_text = t.caption.is_some() || t.chunk.is_some();
        let want_image = t.image.is_some();
        let (et, ei) = (e.clone(), e);
        let (qt, qi) = (text.to_owned(), visual.to_owned());
        let (rt, ri) = tokio::join!(
            async {
                if want_text {
                    Some(within(EMBED_BUDGET, async move { et.text(&qt).await }).await)
                } else {
                    None
                }
            },
            async {
                if want_image {
                    Some(within(EMBED_BUDGET, async move { ei.image(&qi).await }).await)
                } else {
                    None
                }
            }
        );
        let mut v = QueryVectors::default();
        match rt {
            Some(Ok((x, ms))) => {
                v.text = Some(Arc::new(x));
                timings.embed_text_ms = Some(ms);
            }
            Some(Err(true)) => warming.push("text".into()),
            _ => {}
        }
        match ri {
            Some(Ok((x, ms))) => {
                v.image = Some(Arc::new(x));
                timings.embed_image_ms = Some(ms);
            }
            Some(Err(true)) => warming.push("image".into()),
            _ => {}
        }
        v
    }

    pub async fn search(&self, db: &Db, req: &SearchRequest) -> anyhow::Result<SearchResponse> {
        let started = Instant::now();
        let people: Vec<(i64, String)> =
            sqlx::query_as("SELECT id, name FROM people WHERE name IS NOT NULL AND name != ''")
                .fetch_all(db.pool())
                .await?;
        let ctx = ParseContext {
            today: req
                .today
                .unwrap_or_else(|| chrono::Local::now().date_naive()),
            people,
        };
        let mut parsed = parse(&req.query, &ctx);
        if let Some(extra) = &req.filters {
            parsed.filters.merge(extra);
        }
        let mut timings = Timings::default();
        let mut rewritten = None;
        // The rewrite's words are searched *next to* the typed ones (extra keyword lists),
        // so a rewrite can add synonyms but never lose an exact match.
        let mut alt_terms = None;
        if req.rewrite
            && parsed.has_text()
            && let Some(rw) = &self.rewriter
        {
            let t = Instant::now();
            if let Ok(Some(r)) = tokio::time::timeout(REWRITE_BUDGET, rw.rewrite(&parsed)).await {
                let again = parse(&r.text, &ctx);
                if again.has_text() {
                    alt_terms = Some(again.terms);
                    parsed.filters.merge(&again.filters);
                    parsed.filters.merge(&r.filters);
                    for c in again.chips {
                        if !parsed.chips.iter().any(|x| x.kind == c.kind) {
                            parsed.chips.push(c);
                        }
                    }
                    rewritten = Some(r);
                }
            }
            timings.rewrite_ms = t.elapsed().as_secs_f64() * 1000.0;
        }
        let mut warming = Vec::new();
        let vectors = match (req.keyword_only, vector::embed_text(&parsed)) {
            (false, Some(text)) => {
                let visual = rewritten
                    .as_ref()
                    .and_then(|r| r.visual.clone())
                    .filter(|v| !v.trim().is_empty())
                    .unwrap_or_else(|| text.clone());
                self.embed(&text, &visual, &mut timings, &mut warming).await
            }
            _ => QueryVectors::default(),
        };
        let mut used = Vec::new();
        if vectors.text.is_some() {
            used.push("text".to_owned());
        }
        if vectors.image.is_some() {
            used.push("image".to_owned());
        }
        let plan = Plan {
            parsed,
            candidates: CANDIDATES,
            vectors,
        };
        let mode = if plan.parsed.has_text() {
            "text"
        } else if !plan.filters().is_empty() {
            "filters"
        } else {
            "empty"
        };
        let t_retrieve = Instant::now();
        let mut lists = Vec::new();
        let mut ran = Vec::new();
        for r in &self.retrievers {
            if r.applies(&plan) {
                lists.push((r.weight(), r.retrieve(db, &plan).await?));
                ran.push(r.name().to_owned());
            }
        }
        if let Some(terms) = alt_terms {
            // Keyword lists only (no vectors in this plan): the text vectors already use
            // the typed query, the image list the rewrite's visual description.
            let mut parsed = plan.parsed.clone();
            parsed.terms = terms;
            let alt = Plan {
                parsed,
                candidates: CANDIDATES,
                vectors: QueryVectors::default(),
            };
            for r in &self.retrievers {
                if r.applies(&alt) {
                    lists.push((r.weight() * REWRITE_WEIGHT, r.retrieve(db, &alt).await?));
                    ran.push(format!("{}:rewrite", r.name()));
                }
            }
        }
        let mut fused = fuse::rrf(lists, fuse::RRF_K);
        timings.retrieve_ms = t_retrieve.elapsed().as_secs_f64() * 1000.0;
        let total = fused.len();
        let offset = req.offset.unwrap_or(0).min(total);
        let limit = req.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);

        // Clip info for every candidate is needed to sort by date; it's one query.
        let ids: Vec<i64> = {
            let mut v: Vec<i64> = fused.iter().map(|f| f.clip_id).collect();
            v.sort_unstable();
            v.dedup();
            v
        };
        let clips = clip_info(db, &ids).await?;
        let start_of = |id: i64| clips.get(&id).and_then(|c| c.start_utc).unwrap_or(i64::MIN);
        match (req.sort, mode) {
            (Sort::Newest, _) | (Sort::Relevance, "filters") => fused.sort_by(|a, b| {
                start_of(b.clip_id)
                    .cmp(&start_of(a.clip_id))
                    .then(b.clip_id.cmp(&a.clip_id))
                    .then(a.t0.total_cmp(&b.t0))
            }),
            (Sort::Oldest, _) => fused.sort_by(|a, b| {
                start_of(a.clip_id)
                    .cmp(&start_of(b.clip_id))
                    .then(a.clip_id.cmp(&b.clip_id))
                    .then(a.t0.total_cmp(&b.t0))
            }),
            // Equal scores (one retriever, equal rank): newer first.
            _ => fused.sort_by(|a, b| {
                b.score
                    .total_cmp(&a.score)
                    .then(start_of(b.clip_id).cmp(&start_of(a.clip_id)))
            }),
        }
        let page: Vec<fuse::Fused> = fused.into_iter().skip(offset).take(limit).collect();
        let page_ids: Vec<i64> = page.iter().map(|f| f.clip_id).collect();
        let people = clip_people(db, &page_ids).await?;
        let moments = page
            .into_iter()
            .filter_map(|f| {
                let clip = clips.get(&f.clip_id)?.clone();
                let factor = clip.slowmo_factor.filter(|x| *x > 1.0).unwrap_or(1.0);
                let at = f.focus.unwrap_or(f.t0);
                Some(Moment {
                    clip_id: f.clip_id,
                    t0: f.t0,
                    t1: f.t1,
                    seek: (at - SEEK_LEAD_S).max(0.0),
                    timecode: timecode(at),
                    at_utc: clip
                        .start_utc
                        .map(|s| s + (at / factor * 1000.0).round() as i64),
                    score: f.score,
                    signals: f.signals().into_iter().map(str::to_owned).collect(),
                    sources: f.sources.iter().map(|s| (*s).to_owned()).collect(),
                    matches: f.matches,
                    partial: f.partial,
                    low_conf: f.low_conf,
                    snippet: f.snippet,
                    caption: f.caption,
                    speakers: f.speakers,
                    people: people.get(&f.clip_id).cloned().unwrap_or_default(),
                    clip,
                })
            })
            .collect();
        Ok(SearchResponse {
            query: plan.parsed,
            moments,
            total,
            offset,
            mode: mode.into(),
            retrievers: ran,
            rewritten: rewritten.is_some(),
            rewrite: rewritten,
            vectors: used,
            warming,
            timings,
            took_ms: started.elapsed().as_secs_f64() * 1000.0,
        })
    }
}

/// Search with the keyword-only engine (no models needed). The app, the local API and
/// MCP use the service's hybrid engine (`dailies_service::Service::search_engine`).
pub async fn search(db: &Db, req: &SearchRequest) -> anyhow::Result<SearchResponse> {
    Engine::keyword().search(db, req).await
}

/// `HH:MM:SS.mmm`.
pub fn timecode(s: f64) -> String {
    let ms = (s.max(0.0) * 1000.0).round() as i64;
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        ms / 3_600_000,
        ms / 60_000 % 60,
        ms / 1000 % 60,
        ms % 1000
    )
}

async fn clip_info(db: &Db, ids: &[i64]) -> anyhow::Result<HashMap<i64, MomentClip>> {
    let mut out = HashMap::new();
    for chunk in ids.chunks(500) {
        let mut qb = QueryBuilder::<Sqlite>::new(
            "SELECT id, original_name, local_date, start_utc, tz_offset_min, duration_s,
                    color_profile, slowmo_factor, width, height FROM clips WHERE id IN (",
        );
        let mut sep = qb.separated(", ");
        for id in chunk {
            sep.push_bind(*id);
        }
        qb.push(")");
        #[derive(sqlx::FromRow)]
        struct Row {
            id: i64,
            #[sqlx(flatten)]
            clip: MomentClip,
        }
        for r in qb.build_query_as::<Row>().fetch_all(db.pool()).await? {
            out.insert(r.id, r.clip);
        }
    }
    Ok(out)
}

async fn clip_people(db: &Db, ids: &[i64]) -> anyhow::Result<HashMap<i64, Vec<String>>> {
    let mut out: HashMap<i64, Vec<String>> = HashMap::new();
    if ids.is_empty() {
        return Ok(out);
    }
    let mut qb = QueryBuilder::<Sqlite>::new(
        "SELECT DISTINCT x.clip_id, p.name FROM (
             SELECT clip_id, person_id FROM face_tracks WHERE person_id IS NOT NULL
             UNION SELECT clip_id, person_id FROM speaker_tracks WHERE person_id IS NOT NULL
         ) x JOIN people p ON p.id = x.person_id WHERE p.name IS NOT NULL AND x.clip_id IN (",
    );
    let mut sep = qb.separated(", ");
    for id in ids {
        sep.push_bind(*id);
    }
    qb.push(") ORDER BY p.name");
    let rows: Vec<(i64, String)> = qb.build_query_as().fetch_all(db.pool()).await?;
    for (c, n) in rows {
        out.entry(c).or_default().push(n);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    #[test]
    fn timecodes() {
        assert_eq!(super::timecode(0.0), "00:00:00.000");
        assert_eq!(super::timecode(3723.4567), "01:02:03.457");
    }
}
