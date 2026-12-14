//! A fake OpenAI-compatible server for tests (feature `fake-server`): chat completions
//! that answer the caption / event / day schemas with plausible, deterministic JSON, and
//! embeddings from hashed words. It stands in for the 20 GB VLM and the embedding model
//! in the default test run (`models.llm_base_url`, `vision.embed_base_url`).
//!
//! Captions pick a theme from the hour in the prompt ("Recorded …, 07:52"): 7 → beach,
//! 8 → kitchen, 9 → street, … so clips at different times get unlike captions and the
//! event grouping has something to split on.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::extract::State;
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{Value, json};

const THEMES: [&str; 6] = ["beach", "kitchen", "street", "garden", "museum", "train"];
pub const FAKE_DIM: usize = 64;

#[derive(Default)]
pub struct Counters {
    pub chat: AtomicUsize,
    pub captions: AtomicUsize,
    pub events: AtomicUsize,
    pub days: AtomicUsize,
    pub embeddings: AtomicUsize,
    pub images: AtomicUsize,
    /// Answer this many caption requests with broken JSON first (retry test).
    pub broken_left: AtomicUsize,
    pub broken_sent: AtomicUsize,
    /// Search query rewrites (P7-T1) answered, and a delay before each (budget tests).
    pub rewrites: AtomicUsize,
    pub rewrite_delay_ms: std::sync::atomic::AtomicU64,
}

pub struct FakeServer {
    pub url: String,
    pub counters: Arc<Counters>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for FakeServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Start the fake on 127.0.0.1 (a free port).
pub async fn start() -> FakeServer {
    let counters = Arc::new(Counters::default());
    let app = Router::new()
        .route("/v1/chat/completions", post(chat))
        .route("/v1/embeddings", post(embeddings))
        .with_state(counters.clone());
    let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .expect("bind");
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    FakeServer {
        url: format!("http://{addr}"),
        counters,
        task,
    }
}

fn hour_in(text: &str) -> Option<u32> {
    // "…, 07:52 (morning)"
    let i = text.find(" (")?;
    let hm = text.get(i.checked_sub(5)?..i)?;
    hm.get(0..2)?.parse().ok()
}

fn reply(content: String) -> Json<Value> {
    Json(json!({
        "choices": [{"message": {"role": "assistant", "content": content}}],
        "usage": {"prompt_tokens": 100, "completion_tokens": 50},
    }))
}

async fn chat(State(c): State<Arc<Counters>>, Json(body): Json<Value>) -> Json<Value> {
    c.chat.fetch_add(1, Ordering::SeqCst);
    let props = &body["response_format"]["json_schema"]["schema"]["properties"];
    let user = &body["messages"]
        .as_array()
        .and_then(|m| m.last())
        .cloned()
        .unwrap_or_default()["content"];
    let mut text = String::new();
    let mut images = 0;
    match user {
        Value::String(s) => text.push_str(s),
        Value::Array(parts) => {
            for p in parts {
                match p["type"].as_str() {
                    Some("text") => text.push_str(p["text"].as_str().unwrap_or("")),
                    Some("image_url") => images += 1,
                    _ => {}
                }
            }
        }
        _ => {}
    }
    c.images.fetch_add(images, Ordering::SeqCst);
    if props.get("visual").is_some() {
        // Query rewrite: "Query: <text>" → the words plus "outdoors", a visual sentence.
        let delay = c.rewrite_delay_ms.load(Ordering::SeqCst);
        if delay > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
        }
        c.rewrites.fetch_add(1, Ordering::SeqCst);
        let q = text
            .lines()
            .find_map(|l| l.strip_prefix("Query: "))
            .unwrap_or("")
            .trim()
            .to_owned();
        return reply(
            json!({"text": format!("{q} outdoors"), "visual": format!("a photo of {q}")})
                .to_string(),
        );
    }
    if props.get("caption").is_some() {
        if c.broken_left
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
        {
            c.broken_sent.fetch_add(1, Ordering::SeqCst);
            return reply("{\"caption\": \"cut off".into());
        }
        c.captions.fetch_add(1, Ordering::SeqCst);
        let theme = THEMES[hour_in(&text).unwrap_or(0) as usize % THEMES.len()];
        let first = text.contains("Scene 1 of");
        let cap = json!({
            "caption": format!("{theme} {theme} {theme}"),
            "activity": theme,
            "setting": theme,
            "objects": [theme],
            "people_count": 1,
            "people_descriptions": ["person in a red coat"],
            "mood": "calm",
            "shot_type": "wide",
            "camera_motion": "handheld",
            "notable": first,
            "tags": [theme, format!("{images} frames")],
        });
        return reply(cap.to_string());
    }
    if props.get("title").is_some() {
        c.events.fetch_add(1, Ordering::SeqCst);
        let theme = THEMES
            .iter()
            .find(|t| text.contains(*t))
            .copied()
            .unwrap_or("something");
        return reply(
            json!({"title": format!("Morning at the {theme}"), "summary": format!("We filmed the {theme}.")})
                .to_string(),
        );
    }
    c.days.fetch_add(1, Ordering::SeqCst);
    let events = text.lines().filter(|l| l.starts_with("- ")).count();
    reply(json!({"summary": format!("A day with {events} moments.")}).to_string())
}

/// Bag of hashed words, L2-normalised.
pub fn fake_vector(text: &str) -> Vec<f32> {
    let mut v = vec![0f32; FAKE_DIM];
    for w in text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
    {
        let mut h: u64 = 0xcbf29ce484222325;
        for b in w.to_lowercase().bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        v[(h % FAKE_DIM as u64) as usize] += 1.0;
    }
    crate::llm::normalize(v)
}

async fn embeddings(State(c): State<Arc<Counters>>, Json(body): Json<Value>) -> Json<Value> {
    let inputs: Vec<String> = match &body["input"] {
        Value::String(s) => vec![s.clone()],
        Value::Array(a) => a
            .iter()
            .map(|x| x.as_str().unwrap_or("").to_owned())
            .collect(),
        _ => vec![],
    };
    c.embeddings.fetch_add(inputs.len(), Ordering::SeqCst);
    let data: Vec<Value> = inputs
        .iter()
        .enumerate()
        .map(|(i, t)| json!({"index": i, "embedding": fake_vector(t)}))
        .collect();
    Json(json!({"data": data}))
}
