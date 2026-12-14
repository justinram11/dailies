//! The local LLM / VLM (D23: Qwen3.6-35B-A3B + its vision projector) behind llama-server's
//! OpenAI-compatible API, and the text-embedding server (Qwen3-Embedding, `--embedding`).
//!
//! Both are supervised sidecars on 127.0.0.1: started on first use, restarted if they die,
//! stopped after `jobs.llm_idle_timeout_secs` without requests to free GPU memory. One VLM
//! process serves captions, event names and day summaries (one model loaded, not two);
//! the scheduler runs those jobs one at a time (`GpuHeavy`, cap 1) and never next to
//! Whisper or the embedder (`GpuLight`, exclusive classes). `models.llm_base_url` /
//! `vision.embed_base_url` point at an already-running server instead (tests use a fake).
//!
//! Requests turn Qwen's thinking off (`chat_template_kwargs.enable_thinking = false`,
//! P0-T4: otherwise slow and verbose) and constrain the answer with a JSON schema
//! (llama-server turns it into a grammar).

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context;
use base64::Engine;
use dailies_core::sidecar::{Supervisor, SupervisorConfig};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

/// Where a server comes from: a supervised llama-server, or a URL.
enum Backend {
    Supervised(Arc<Supervisor>),
    Url(String),
}

impl Backend {
    async fn base(&self) -> anyhow::Result<String> {
        match self {
            Backend::Supervised(s) => Ok(s.ensure_running().await?),
            Backend::Url(u) => Ok(u.trim_end_matches('/').to_owned()),
        }
    }
    async fn touch(&self) {
        if let Backend::Supervised(s) = self {
            s.touch().await;
        }
    }
    async fn stop(&self) {
        if let Backend::Supervised(s) = self {
            s.stop().await;
        }
    }
    fn supervisor(&self) -> Option<&Arc<Supervisor>> {
        match self {
            Backend::Supervised(s) => Some(s),
            Backend::Url(_) => None,
        }
    }
}

pub struct LlmOptions {
    pub program: PathBuf,
    pub model: PathBuf,
    pub mmproj: Option<PathBuf>,
    pub context: u32,
    pub idle_timeout: Option<Duration>,
    pub log_file: Option<PathBuf>,
    /// Use this server instead of starting one.
    pub base_url: Option<String>,
}

/// A chat answer and what it cost.
#[derive(Debug, Clone, Default)]
pub struct Answer {
    pub content: String,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub seconds: f64,
}

/// One part of a user message.
pub enum Part {
    Text(String),
    /// JPEG bytes.
    Jpeg(Vec<u8>),
}

pub struct Llm {
    backend: Backend,
    http: reqwest::Client,
    /// Requests being answered right now (captions, summaries, query rewrites).
    in_flight: std::sync::atomic::AtomicUsize,
    /// Model file stem (part of pipeline versions).
    pub model_name: String,
}

impl Llm {
    /// Create the client (needs a tokio runtime). Nothing starts until the first request.
    pub fn new(o: LlmOptions) -> Arc<Self> {
        let model_name = stem(&o.model);
        let backend = match o.base_url {
            Some(u) => Backend::Url(u),
            None => {
                let mut extra: Vec<OsString> = vec![
                    "-c".into(),
                    o.context.to_string().into(),
                    "-np".into(),
                    "1".into(),
                    "--jinja".into(),
                    "--no-webui".into(),
                ];
                if let Some(m) = &o.mmproj {
                    extra.extend(["--mmproj".into(), m.clone().into()]);
                }
                let mut cfg = SupervisorConfig::llama_server(o.program, o.model, extra);
                cfg.name = "llama-server (vlm)".into();
                cfg.idle_timeout = o.idle_timeout;
                cfg.log_file = o.log_file;
                Backend::Supervised(Supervisor::new(cfg))
            }
        };
        Arc::new(Self {
            backend,
            http: http_client(),
            in_flight: std::sync::atomic::AtomicUsize::new(0),
            model_name,
        })
    }

    pub fn supervisor(&self) -> Option<&Arc<Supervisor>> {
        self.backend.supervisor()
    }

    pub async fn stop(&self) {
        self.backend.stop().await;
    }

    /// Requests in flight through this client.
    pub fn in_flight(&self) -> usize {
        self.in_flight.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// The server's URL if the model is loaded **and** nothing is being answered: what the
    /// search query rewrite needs (P7-T1: never start the 20 GB model for a search, never
    /// queue behind a caption). An external server (`base_url`) counts as loaded.
    pub fn idle_url(&self) -> Option<String> {
        if self.in_flight() > 0 {
            return None;
        }
        match &self.backend {
            Backend::Supervised(s) => s.running_url(),
            Backend::Url(u) => Some(u.trim_end_matches('/').to_owned()),
        }
    }

    /// One chat completion: an optional system prompt and one user message, the answer
    /// constrained by `schema` (JSON Schema) when given.
    pub async fn chat(
        &self,
        system: Option<&str>,
        user: &[Part],
        schema: Option<&Value>,
        max_tokens: u32,
        temperature: f32,
    ) -> anyhow::Result<Answer> {
        let b64 = base64::engine::general_purpose::STANDARD;
        let content: Vec<Value> = user
            .iter()
            .map(|p| match p {
                Part::Text(t) => json!({"type": "text", "text": t}),
                Part::Jpeg(j) => json!({
                    "type": "image_url",
                    "image_url": {"url": format!("data:image/jpeg;base64,{}", b64.encode(j))}
                }),
            })
            .collect();
        let mut messages = Vec::new();
        if let Some(s) = system {
            messages.push(json!({"role": "system", "content": s}));
        }
        messages.push(json!({"role": "user", "content": content}));
        let mut body = json!({
            "model": self.model_name,
            "messages": messages,
            "max_tokens": max_tokens,
            "temperature": temperature,
            "seed": 42,
            "stream": false,
            "chat_template_kwargs": {"enable_thinking": false},
        });
        if let Some(s) = schema {
            body["response_format"] = json!({
                "type": "json_schema",
                "json_schema": {"name": "answer", "strict": true, "schema": s},
            });
        }
        let base = self.backend.base().await?;
        self.post_chat(&base, &body, None).await
    }

    /// [`chat`](Self::chat) against an already-running server at `base` (from
    /// [`idle_url`](Self::idle_url)), giving up after `timeout`: never starts the server.
    pub async fn chat_at(
        &self,
        base: &str,
        system: Option<&str>,
        user: &str,
        schema: &Value,
        max_tokens: u32,
        timeout: Duration,
    ) -> anyhow::Result<Answer> {
        let mut messages = Vec::new();
        if let Some(s) = system {
            messages.push(json!({"role": "system", "content": s}));
        }
        messages.push(json!({"role": "user", "content": user}));
        let body = json!({
            "model": self.model_name,
            "messages": messages,
            "max_tokens": max_tokens,
            "temperature": 0.0,
            "seed": 42,
            "stream": false,
            "chat_template_kwargs": {"enable_thinking": false},
            "response_format": {
                "type": "json_schema",
                "json_schema": {"name": "answer", "strict": true, "schema": schema},
            },
        });
        self.post_chat(base, &body, Some(timeout)).await
    }

    async fn post_chat(
        &self,
        base: &str,
        body: &Value,
        timeout: Option<Duration>,
    ) -> anyhow::Result<Answer> {
        struct InFlight<'a>(&'a std::sync::atomic::AtomicUsize);
        impl Drop for InFlight<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            }
        }
        self.in_flight
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let _guard = InFlight(&self.in_flight);
        let started = Instant::now();
        let mut req = self
            .http
            .post(format!("{base}/v1/chat/completions"))
            .json(body);
        if let Some(t) = timeout {
            req = req.timeout(t);
        }
        let r = req.send().await.context("llama-server request")?;
        self.backend.touch().await;
        let status = r.status();
        let text = r.text().await?;
        anyhow::ensure!(
            status.is_success(),
            "llama-server: {status}: {}",
            &text[..text.len().min(500)]
        );
        let v: Value = serde_json::from_str(&text)
            .with_context(|| format!("llama-server returned {}", &text[..text.len().min(300)]))?;
        let content = v["choices"][0]["message"]["content"]
            .as_str()
            .context("no message content in the answer")?
            .to_owned();
        Ok(Answer {
            content,
            prompt_tokens: v["usage"]["prompt_tokens"].as_u64().unwrap_or(0),
            completion_tokens: v["usage"]["completion_tokens"].as_u64().unwrap_or(0),
            seconds: started.elapsed().as_secs_f64(),
        })
    }

    /// [`chat`](Self::chat) with a schema, parsed into `T`. An answer that isn't valid
    /// JSON for `T` is retried (up to `attempts` times, a little warmer each time).
    pub async fn chat_json<T: DeserializeOwned>(
        &self,
        system: Option<&str>,
        user: &[Part],
        schema: &Value,
        max_tokens: u32,
        attempts: u32,
    ) -> anyhow::Result<(T, Answer, u32)> {
        let mut last_err = None;
        let mut total = Answer::default();
        for i in 0..attempts.max(1) {
            let a = self
                .chat(system, user, Some(schema), max_tokens, 0.2 + 0.2 * i as f32)
                .await?;
            total.prompt_tokens += a.prompt_tokens;
            total.completion_tokens += a.completion_tokens;
            total.seconds += a.seconds;
            match parse_json::<T>(&a.content) {
                Ok(v) => {
                    total.content = a.content;
                    return Ok((v, total, i + 1));
                }
                Err(e) => {
                    tracing::warn!(attempt = i + 1, error = %e, "LLM answer was not valid JSON; retrying");
                    last_err = Some(e);
                }
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("no answer")))
            .context("the model never returned valid JSON")
    }
}

/// Parse a JSON answer, tolerating a Markdown code fence around it.
pub fn parse_json<T: DeserializeOwned>(s: &str) -> anyhow::Result<T> {
    let t = s.trim();
    let t = t
        .strip_prefix("```json")
        .or_else(|| t.strip_prefix("```"))
        .map(|x| x.trim_end().trim_end_matches("```"))
        .unwrap_or(t);
    serde_json::from_str(t.trim())
        .with_context(|| format!("invalid JSON: {}", &s[..s.len().min(200)]))
}

fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(600))
        .no_proxy()
        .build()
        .expect("http client")
}

fn stem(p: &std::path::Path) -> String {
    p.file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// The text-embedding server (Qwen3-Embedding via `llama-server --embedding`, last-token
/// pooling, 1024-d). Vectors come back L2-normalised.
pub struct Embedder {
    backend: Backend,
    http: reqwest::Client,
    pub model_name: String,
}

/// Qwen3-Embedding's query instruction (documents are embedded without one).
pub const QUERY_INSTRUCTION: &str = "Given a search query about home videos, retrieve scene descriptions and transcript passages that match it";

impl Embedder {
    pub fn new(
        program: PathBuf,
        model: PathBuf,
        idle_timeout: Option<Duration>,
        log_file: Option<PathBuf>,
        base_url: Option<String>,
    ) -> Arc<Self> {
        let model_name = stem(&model);
        let backend = match base_url {
            Some(u) => Backend::Url(u),
            None => {
                let extra: Vec<OsString> = [
                    "--embedding",
                    "--pooling",
                    "last",
                    "-c",
                    "8192",
                    "-b",
                    "8192",
                    "-ub",
                    "8192",
                    "-np",
                    "1",
                    "--no-webui",
                ]
                .iter()
                .map(OsString::from)
                .collect();
                let mut cfg = SupervisorConfig::llama_server(program, model, extra);
                cfg.name = "llama-server (embed)".into();
                cfg.idle_timeout = idle_timeout;
                cfg.log_file = log_file;
                Backend::Supervised(Supervisor::new(cfg))
            }
        };
        Arc::new(Self {
            backend,
            http: http_client(),
            model_name,
        })
    }

    pub fn supervisor(&self) -> Option<&Arc<Supervisor>> {
        self.backend.supervisor()
    }

    pub async fn stop(&self) {
        self.backend.stop().await;
    }

    /// Embed documents (captions, transcript chunks), in batches.
    pub async fn embed_documents(&self, texts: &[String]) -> anyhow::Result<Vec<Vec<f32>>> {
        let mut out = Vec::with_capacity(texts.len());
        for batch in texts.chunks(16) {
            out.extend(self.embed_raw(batch).await?);
        }
        Ok(out)
    }

    /// Embed a search query, with Qwen3-Embedding's instruction prefix (P7).
    pub async fn embed_query(&self, query: &str) -> anyhow::Result<Vec<f32>> {
        let text = format!("Instruct: {QUERY_INSTRUCTION}\nQuery: {query}");
        let mut v = self.embed_raw(&[text]).await?;
        v.pop().context("no embedding returned")
    }

    async fn embed_raw(&self, texts: &[String]) -> anyhow::Result<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let base = self.backend.base().await?;
        let r = self
            .http
            .post(format!("{base}/v1/embeddings"))
            .json(&json!({"model": self.model_name, "input": texts}))
            .send()
            .await
            .context("embedding request")?;
        self.backend.touch().await;
        let status = r.status();
        let text = r.text().await?;
        anyhow::ensure!(
            status.is_success(),
            "embedding server: {status}: {}",
            &text[..text.len().min(500)]
        );
        let v: Value = serde_json::from_str(&text)?;
        let data = v["data"].as_array().context("no data in the answer")?;
        anyhow::ensure!(
            data.len() == texts.len(),
            "asked for {} embeddings, got {}",
            texts.len(),
            data.len()
        );
        let mut out = vec![Vec::new(); texts.len()];
        for (i, d) in data.iter().enumerate() {
            let idx = d["index"].as_u64().map(|x| x as usize).unwrap_or(i);
            let e: Vec<f32> = serde_json::from_value(d["embedding"].clone())?;
            anyhow::ensure!(idx < out.len(), "bad index {idx}");
            out[idx] = normalize(e);
        }
        Ok(out)
    }
}

/// L2-normalise a vector (a zero vector stays zero).
pub fn normalize(mut v: Vec<f32>) -> Vec<f32> {
    let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if n > 0.0 {
        for x in &mut v {
            *x /= n;
        }
    }
    v
}

/// Cosine similarity of two L2-normalised vectors.
pub fn cosine(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

/// FNV-1a, for prompt hashes in pipeline versions.
pub fn fnv1a(bytes: &[u8]) -> u32 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_fenced_json() {
        let v: Value = parse_json("```json\n{\"a\": 1}\n```").unwrap();
        assert_eq!(v["a"], 1);
        let v: Value = parse_json(" {\"a\": 2} ").unwrap();
        assert_eq!(v["a"], 2);
        assert!(parse_json::<Value>("{\"a\": ").is_err());
    }

    #[test]
    fn normalizes() {
        let v = normalize(vec![3.0, 4.0]);
        assert!((v[0] - 0.6).abs() < 1e-6 && (cosine(&v, &v) - 1.0).abs() < 1e-6);
        assert_eq!(normalize(vec![0.0, 0.0]), vec![0.0, 0.0]);
    }

    #[tokio::test]
    async fn idle_url_never_starts_a_supervised_server() {
        let llm = Llm::new(LlmOptions {
            program: PathBuf::from("no-such-llama-server"),
            model: PathBuf::from("model.gguf"),
            mmproj: None,
            context: 4096,
            idle_timeout: None,
            log_file: None,
            base_url: None,
        });
        assert_eq!(llm.idle_url(), None);
        assert_eq!(llm.supervisor().unwrap().starts().await, 0);
        let ext = Llm::new(LlmOptions {
            program: PathBuf::new(),
            model: PathBuf::from("model.gguf"),
            mmproj: None,
            context: 4096,
            idle_timeout: None,
            log_file: None,
            base_url: Some("http://127.0.0.1:9/".into()),
        });
        assert_eq!(ext.idle_url().as_deref(), Some("http://127.0.0.1:9"));
    }
}
