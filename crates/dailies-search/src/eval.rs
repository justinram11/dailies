//! Retrieval eval (P7 exit criterion): a query set with the moments each query should
//! find, run through an [`Engine`], scored as **success@k** ("the right moment in the top
//! k", the exit criterion, k = 5), **recall@k** (share of a query's targets in the top k)
//! and **MRR** (1 / rank of the first right moment), keyword-only vs hybrid.
//!
//! Query files are TOML (or JSON with the same shape), so the user can add their own:
//!
//! ```toml
//! today = "2026-11-25"          # optional: resolves "yesterday", "last weekend", ...
//!
//! [[query]]
//! q = "the other microphone"
//! kind = "said"                 # free text: said / seen / both / filter (for the report)
//! expect = [{ clip = "0017", t = 9.5 }]
//!
//! [[query]]
//! q = "kids on a bench"
//! kind = "seen"
//! expect = [{ clip = "0003" }, { clip = "0005" }]   # any of these counts
//! ```
//!
//! A target's `clip` is a substring of the clip's file name (`0017`, `DJI_..._0017_D`);
//! `t` (seconds) must fall inside the moment (± [`T_SLACK_S`]); `range = [a, b]` must
//! overlap it; with neither, any moment of the clip counts.

use std::path::Path;

use chrono::NaiveDate;
use dailies_core::Db;
use serde::{Deserialize, Serialize};

use crate::{Engine, Moment, SearchRequest};

/// A target time may be this far outside a moment and still count (seeks lead by 0.25 s,
/// word times are ±0.3 s, scene cuts are a sample apart).
pub const T_SLACK_S: f64 = 2.0;

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct EvalSet {
    #[serde(default)]
    pub today: Option<NaiveDate>,
    #[serde(default, rename = "query")]
    pub queries: Vec<EvalQuery>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct EvalQuery {
    pub q: String,
    #[serde(default)]
    pub kind: String,
    pub expect: Vec<Target>,
    #[serde(default)]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Target {
    pub clip: String,
    #[serde(default)]
    pub t: Option<f64>,
    #[serde(default)]
    pub range: Option<[f64; 2]>,
}

impl Target {
    pub fn matches(&self, m: &Moment) -> bool {
        if !m.clip.original_name.contains(&self.clip) {
            return false;
        }
        if let Some(t) = self.t {
            return t >= m.t0 - T_SLACK_S && t <= m.t1 + T_SLACK_S;
        }
        if let Some([a, b]) = self.range {
            return a < m.t1 && b > m.t0;
        }
        true
    }
}

/// Read a query set (`.json` as JSON, anything else as TOML).
pub fn load(path: &Path) -> anyhow::Result<EvalSet> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| anyhow::anyhow!("reading {}: {e}", path.display()))?;
    let set: EvalSet = if path.extension().is_some_and(|e| e == "json") {
        serde_json::from_str(&text)?
    } else {
        toml::from_str(&text)?
    };
    anyhow::ensure!(!set.queries.is_empty(), "{}: no [[query]]", path.display());
    for q in &set.queries {
        anyhow::ensure!(!q.expect.is_empty(), "query {:?} expects nothing", q.q);
    }
    Ok(set)
}

#[derive(Debug, Clone, Serialize)]
pub struct QueryOutcome {
    pub q: String,
    pub kind: String,
    /// Rank (1-based) of the first right moment, if it came back at all.
    pub rank: Option<usize>,
    /// Targets found in the top k / targets.
    pub found: usize,
    pub targets: usize,
    /// The top k as `clip@timecode[signals]`.
    pub top: Vec<String>,
    pub took_ms: f64,
    pub embed_ms: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub mode: String,
    pub k: usize,
    pub queries: usize,
    pub success_at_k: f64,
    pub recall_at_k: f64,
    pub mrr: f64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub outcomes: Vec<QueryOutcome>,
}

fn short_name(n: &str) -> &str {
    // DJI_20261125084401_0017_D.MP4 → 0017_D
    let stem = n.rsplit_once('.').map(|x| x.0).unwrap_or(n);
    match stem.match_indices('_').nth(1) {
        Some((i, _)) => &stem[i + 1..],
        None => stem,
    }
}

/// p-quantile of sorted values.
pub fn quantile(sorted: &[f64], q: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    sorted[((sorted.len() as f64 - 1.0) * q).round() as usize]
}

/// Run every query once (`keyword_only` = the M3 engine's lists only).
pub async fn run(
    engine: &Engine,
    db: &Db,
    set: &EvalSet,
    k: usize,
    keyword_only: bool,
) -> anyhow::Result<Report> {
    let mut outcomes = Vec::new();
    for eq in &set.queries {
        let mut req = SearchRequest::new(&eq.q);
        req.today = set.today;
        req.limit = Some(50);
        req.keyword_only = keyword_only;
        let r = engine.search(db, &req).await?;
        let rank = r
            .moments
            .iter()
            .position(|m| eq.expect.iter().any(|t| t.matches(m)))
            .map(|i| i + 1);
        let top_k = &r.moments[..r.moments.len().min(k)];
        let found = eq
            .expect
            .iter()
            .filter(|t| top_k.iter().any(|m| t.matches(m)))
            .count();
        let embed_ms = match (r.timings.embed_text_ms, r.timings.embed_image_ms) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        outcomes.push(QueryOutcome {
            q: eq.q.clone(),
            kind: eq.kind.clone(),
            rank,
            found,
            targets: eq.expect.len(),
            top: top_k
                .iter()
                .map(|m| {
                    format!(
                        "{}@{:.0}[{}]",
                        short_name(&m.clip.original_name),
                        m.t0,
                        m.signals.join("+")
                    )
                })
                .collect(),
            took_ms: r.took_ms,
            embed_ms,
        });
    }
    let n = outcomes.len().max(1) as f64;
    let mut times: Vec<f64> = outcomes.iter().map(|o| o.took_ms).collect();
    times.sort_by(f64::total_cmp);
    Ok(Report {
        mode: if keyword_only { "keyword" } else { "hybrid" }.into(),
        k,
        queries: outcomes.len(),
        success_at_k: outcomes
            .iter()
            .filter(|o| o.rank.is_some_and(|r| r <= k))
            .count() as f64
            / n,
        recall_at_k: outcomes
            .iter()
            .map(|o| o.found as f64 / o.targets.max(1) as f64)
            .sum::<f64>()
            / n,
        mrr: outcomes
            .iter()
            .map(|o| o.rank.map(|r| 1.0 / r as f64).unwrap_or(0.0))
            .sum::<f64>()
            / n,
        p50_ms: quantile(&times, 0.5),
        p95_ms: quantile(&times, 0.95),
        outcomes,
    })
}

/// Markdown: a summary row per report, then one row per query with each report's rank.
pub fn render(reports: &[Report]) -> String {
    let mut s = String::from(
        "| mode | queries | success@k | recall@k | MRR | p50 ms | p95 ms |\n|---|---|---|---|---|---|---|\n",
    );
    for r in reports {
        s.push_str(&format!(
            "| {} | {} | {:.0}% (k={}) | {:.0}% | {:.3} | {:.1} | {:.1} |\n",
            r.mode,
            r.queries,
            r.success_at_k * 100.0,
            r.k,
            r.recall_at_k * 100.0,
            r.mrr,
            r.p50_ms,
            r.p95_ms
        ));
    }
    let Some(first) = reports.first() else {
        return s;
    };
    s.push_str("\n| query | kind |");
    for r in reports {
        s.push_str(&format!(" {} rank |", r.mode));
    }
    s.push_str(" top (last mode) |\n|---|---|");
    for _ in reports {
        s.push_str("---|");
    }
    s.push_str("---|\n");
    for (i, o) in first.outcomes.iter().enumerate() {
        s.push_str(&format!("| {} | {} |", o.q.replace('|', "/"), o.kind));
        for r in reports {
            let rank = r.outcomes[i]
                .rank
                .map(|x| x.to_string())
                .unwrap_or_else(|| "–".into());
            s.push_str(&format!(" {rank} |"));
        }
        let last = &reports[reports.len() - 1].outcomes[i];
        s.push_str(&format!(" {} |\n", last.top.join(", ")));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_files_parse() {
        let set: EvalSet = toml::from_str(
            r#"
            today = "2026-11-25"
            [[query]]
            q = "the other microphone"
            kind = "said"
            expect = [{ clip = "0017", t = 9.5 }]
            [[query]]
            q = "kids"
            expect = [{ clip = "0003" }, { clip = "0011", range = [15.0, 23.0] }]
            "#,
        )
        .unwrap();
        assert_eq!(set.queries.len(), 2);
        assert_eq!(set.queries[1].expect[1].range, Some([15.0, 23.0]));
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("eval/example.toml");
        let set = load(&fixture).unwrap();
        assert!(!set.queries.is_empty());
        assert_eq!(short_name("DJI_20261125084401_0017_D.MP4"), "0017_D");
    }
}
