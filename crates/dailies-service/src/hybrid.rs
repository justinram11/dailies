//! The service's search engine (P7, M4): the keyword lists plus kNN over the installed
//! vector models ([`EmbedQueries`] wraps `dailies_ai::EmbedModels`), and the LLM query
//! rewrite ([`LlmRewriter`]) over the shared VLM, used only when it is already loaded and
//! idle (D53).
//!
//! The app, the local API (`/search`), MCP and `dailiesd search` all go through
//! [`crate::Service::search`] / [`engine`], so they rank alike.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use dailies_ai::{EmbedModels, SharedLlm};
use dailies_core::db::VecKind;
use dailies_search::{
    Engine, ParsedQuery, QueryEmbedder, QueryRewriter, REWRITE_BUDGET, Rewrite, VecTables,
    VectorSettings,
};
use serde::Deserialize;
use serde_json::json;

/// Query vectors from the embedding models the `embed` stage uses.
pub struct EmbedQueries(pub Arc<EmbedModels>);

#[async_trait]
impl QueryEmbedder for EmbedQueries {
    fn tables(&self) -> VecTables {
        let mut t = VecTables::default();
        for (kind, name) in self.0.tables() {
            match kind {
                VecKind::SegmentText => t.caption = Some(name),
                VecKind::TranscriptChunk => t.chunk = Some(name),
                VecKind::SegmentImage => t.image = Some(name),
                _ => {}
            }
        }
        t
    }
    async fn text(&self, q: &str) -> anyhow::Result<Vec<f32>> {
        self.0.text_query(q).await
    }
    async fn image(&self, q: &str) -> anyhow::Result<Vec<f32>> {
        self.0.image_query(q).await
    }
    async fn warm(&self) {
        let (a, b) = tokio::join!(
            async {
                if self.0.has_text() {
                    let _ = self.0.text_query("warm up").await;
                }
            },
            async {
                if self.0.has_image() {
                    let _ = self.0.image_query("warm up").await;
                }
            }
        );
        let _ = (a, b);
    }
}

const REWRITE_SYSTEM: &str = "You turn a search query over someone's home videos into what to look for. \
Each video has a transcript of what was said and a caption of what is visible. Answer JSON: \
`text` = up to 8 plain keywords a transcript or caption would contain (synonyms welcome, keep the user's important words, no dates, no quotes); \
`visual` = one short sentence (at most 15 words) describing what the scene looks like, or \"\" if the query is only about words spoken.";

#[derive(Deserialize)]
struct RewriteOut {
    text: String,
    visual: String,
}

/// Cached rewrites (by the query's text part) at most.
const CACHE_MAX: usize = 256;

/// Rewrites fuzzy queries with the shared VLM (Qwen3.6-35B-A3B, thinking off), **only
/// when it is already loaded and idle**: a stopped model, one being started, or one busy
/// with a caption or summary means `None` at once (never a cold start of the 20 GB model
/// for a search, never queueing behind captioning).
pub struct LlmRewriter {
    llm: Arc<SharedLlm>,
    cache: Mutex<HashMap<String, Option<Rewrite>>>,
}

impl LlmRewriter {
    pub fn new(llm: Arc<SharedLlm>) -> Self {
        Self {
            llm,
            cache: Mutex::new(HashMap::new()),
        }
    }

    /// The client, if one exists without loading anything: the VLM's client is created by
    /// the first caption/summary job (an external `llm_base_url` server always counts).
    async fn client(&self) -> Option<Arc<dailies_ai::llm::Llm>> {
        if let Some(l) = self.llm.started() {
            return Some(l);
        }
        if self.llm.model_id().starts_with("url+") {
            return self.llm.get().await.ok();
        }
        None
    }
}

#[async_trait]
impl QueryRewriter for LlmRewriter {
    async fn rewrite(&self, parsed: &ParsedQuery) -> Option<Rewrite> {
        let key = parsed.text();
        if let Some(hit) = self.cache.lock().unwrap().get(&key) {
            return hit.clone();
        }
        let llm = self.client().await?;
        let base = llm.idle_url()?;
        let schema = json!({
            "type": "object",
            "properties": {"text": {"type": "string"}, "visual": {"type": "string"}},
            "required": ["text", "visual"],
            "additionalProperties": false,
        });
        let user = format!("Query: {key}");
        let ans = match llm
            .chat_at(
                &base,
                Some(REWRITE_SYSTEM),
                &user,
                &schema,
                96,
                REWRITE_BUDGET,
            )
            .await
        {
            Ok(a) => a,
            Err(e) => {
                tracing::debug!(error = %e, "query rewrite failed");
                return None;
            }
        };
        let out: RewriteOut = dailies_ai::llm::parse_json(&ans.content).ok()?;
        tracing::debug!(query = %key, text = %out.text, visual = %out.visual, seconds = ans.seconds, "query rewritten");
        let rw = (!out.text.trim().is_empty()).then(|| Rewrite {
            text: out.text.trim().to_owned(),
            visual: Some(out.visual.trim().to_owned()).filter(|v| !v.is_empty()),
            ..Default::default()
        });
        let mut c = self.cache.lock().unwrap();
        if c.len() >= CACHE_MAX {
            c.clear();
        }
        c.insert(key, rw.clone());
        rw
    }
}

/// The engine for this install: vectors for the installed models, the rewriter when the
/// VLM is installed (it still only runs when loaded and idle).
pub fn engine(embed: &Arc<EmbedModels>, llm: &Arc<SharedLlm>) -> Engine {
    let mut e = if embed.has_text() || embed.has_image() {
        Engine::hybrid(
            Arc::new(EmbedQueries(embed.clone())),
            VectorSettings::default(),
        )
    } else {
        Engine::keyword()
    };
    if llm.unavailable().is_none() {
        e = e.with_rewriter(Arc::new(LlmRewriter::new(llm.clone())));
    }
    e
}

/// An engine for a process that doesn't run the service (`dailiesd search` without a
/// running app, `dailiesd search-eval`): the installed vector models, no LLM rewrite.
/// Stop the returned models when done (the text embedder is a llama-server).
pub fn offline_engine(
    config: &dailies_core::Config,
    logs_dir: std::path::PathBuf,
) -> (Engine, Arc<EmbedModels>) {
    let embed = EmbedModels::new(config, logs_dir);
    let e = if embed.has_text() || embed.has_image() {
        Engine::hybrid(
            Arc::new(EmbedQueries(embed.clone())),
            VectorSettings::default(),
        )
    } else {
        Engine::keyword()
    };
    (e, embed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use dailies_search::{ParseContext, parse};
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};

    fn config(url: &str) -> dailies_core::Config {
        let mut c = dailies_core::Config::default();
        c.models.llm_base_url = Some(url.to_owned());
        c
    }

    #[tokio::test]
    async fn rewriter_uses_an_idle_model_caches_and_respects_the_budget() {
        let fake = dailies_ai::fake::start().await;
        let dir = tempfile::tempdir().unwrap();
        let llm = SharedLlm::new(&config(&fake.url), dir.path().to_owned());
        let rw = LlmRewriter::new(llm.clone());
        let p = parse("that time we got lost hiking", &ParseContext::default());
        let r = rw.rewrite(&p).await.expect("rewrite");
        assert_eq!(r.text, "that time we got lost hiking outdoors");
        assert_eq!(
            r.visual.as_deref(),
            Some("a photo of that time we got lost hiking")
        );
        // Cached: no second request.
        assert_eq!(rw.rewrite(&p).await, Some(r));
        assert_eq!(fake.counters.rewrites.load(Ordering::SeqCst), 1);

        // Busy (a caption in flight): no rewrite, and no waiting.
        let client = llm.get().await.unwrap();
        fake.counters.rewrite_delay_ms.store(800, Ordering::SeqCst);
        let busy = {
            let c = client.clone();
            let url = fake.url.clone();
            tokio::spawn(async move {
                let schema =
                    json!({"type": "object", "properties": {"visual": {"type": "string"}}});
                c.chat_at(&url, None, "Query: x", &schema, 8, Duration::from_secs(5))
                    .await
            })
        };
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(client.in_flight(), 1);
        let t = Instant::now();
        let p2 = parse("kids by the scooter", &ParseContext::default());
        assert_eq!(rw.rewrite(&p2).await, None);
        assert!(t.elapsed() < Duration::from_millis(100));
        busy.await.unwrap().unwrap();
        assert_eq!(client.in_flight(), 0);

        // Too slow for the budget: the search goes on without it.
        fake.counters.rewrite_delay_ms.store(3000, Ordering::SeqCst);
        let e = Engine::keyword().with_rewriter(Arc::new(LlmRewriter::new(llm.clone())));
        let lib = dailies_core::Library::new(dir.path().join("lib"));
        lib.create_tree().unwrap();
        let db = dailies_core::Db::open(&lib).await.unwrap();
        let mut req = dailies_search::SearchRequest::new("a slow fuzzy question");
        req.rewrite = true;
        let t = Instant::now();
        let resp = e.search(&db, &req).await.unwrap();
        assert!(!resp.rewritten);
        assert!(
            t.elapsed() < Duration::from_millis(2200),
            "{:?}",
            t.elapsed()
        );
        // Fast again: applied, its words searched.
        fake.counters.rewrite_delay_ms.store(0, Ordering::SeqCst);
        let resp = e.search(&db, &req).await.unwrap();
        assert!(resp.rewritten);
        assert_eq!(
            resp.rewrite.map(|r| r.text).as_deref(),
            Some("a slow fuzzy question outdoors")
        );
        assert!(resp.retrievers.iter().any(|r| r == "transcript:rewrite"));
    }

    #[tokio::test]
    async fn rewriter_never_starts_the_model() {
        // A local VLM that was never started (no client yet): no rewrite, nothing spawned.
        let dir = tempfile::tempdir().unwrap();
        let llm = SharedLlm::new(&dailies_core::Config::default(), dir.path().to_owned());
        let rw = LlmRewriter::new(llm.clone());
        let p = parse("that time we got lost hiking", &ParseContext::default());
        assert_eq!(rw.rewrite(&p).await, None);
        assert!(llm.started().is_none());
    }
}
