//! Resources (P8-T2): `dailies://day/{date}` and `dailies://clip/{id}` as readable markdown
//! summaries, built from the same read models as the tools.

use std::fmt::Write as _;

use rmcp::ErrorData;
use rmcp::model::{
    ListResourceTemplatesResult, ListResourcesResult, ReadResourceResult, Resource,
    ResourceContents, ResourceTemplate,
};
use serde_json::Value;

use crate::read::{self, ToolError};
use crate::{ListDaysArgs, McpContext, TranscriptArgs};

const DAY: &str = "dailies://day/";
const CLIP: &str = "dailies://clip/";
const MARKDOWN: &str = "text/markdown";

pub fn templates() -> ListResourceTemplatesResult {
    ListResourceTemplatesResult::with_all_items(vec![
        ResourceTemplate::new("dailies://day/{date}", "day")
            .with_title("A day of footage")
            .with_description("Clips of one local date (YYYY-MM-DD) in time order, with what was said first in each.")
            .with_mime_type(MARKDOWN),
        ResourceTemplate::new("dailies://clip/{id}", "clip")
            .with_title("A clip")
            .with_description("One clip's metadata, files and full transcript.")
            .with_mime_type(MARKDOWN),
    ])
}

/// The 30 most recent days, so clients that only browse listed resources see something.
pub async fn list(ctx: &McpContext) -> Result<ListResourcesResult, ErrorData> {
    let days = read::list_days(
        ctx,
        ListDaysArgs {
            from: None,
            to: None,
            limit: Some(30),
            offset: None,
        },
    )
    .await
    .map_err(err)?;
    let items = days["days"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|d| {
                    let date = d["date"].as_str()?;
                    Some(
                        Resource::new(format!("{DAY}{date}"), format!("day {date}"))
                            .with_description(format!("{} clips", d["clips"]))
                            .with_mime_type(MARKDOWN),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(ListResourcesResult::with_all_items(items))
}

fn err(e: ToolError) -> ErrorData {
    match e {
        ToolError::NotFound(m) | ToolError::NotAvailable(m) => {
            ErrorData::resource_not_found(m, None)
        }
        ToolError::Invalid(m) => ErrorData::invalid_params(m, None),
        ToolError::Internal(e) => ErrorData::internal_error(format!("{e:#}"), None),
    }
}

pub async fn read(ctx: &McpContext, uri: &str) -> Result<ReadResourceResult, ErrorData> {
    let text = if let Some(date) = uri.strip_prefix(DAY) {
        day_md(&read::get_day(ctx, date).await.map_err(err)?)
    } else if let Some(id) = uri.strip_prefix(CLIP) {
        let id: i64 = id
            .parse()
            .map_err(|_| ErrorData::invalid_params(format!("bad clip id in {uri}"), None))?;
        let clip = read::get_clip(ctx, id).await.map_err(err)?;
        let tr = read::get_transcript(
            ctx,
            TranscriptArgs {
                clip_id: id,
                t0: None,
                t1: None,
                words: false,
                limit: Some(1000),
                offset: None,
            },
        )
        .await
        .map_err(err)?;
        clip_md(&clip, &tr)
    } else {
        return Err(ErrorData::resource_not_found(
            format!("unknown resource {uri}; use dailies://day/YYYY-MM-DD or dailies://clip/ID"),
            None,
        ));
    };
    Ok(ReadResourceResult::new(vec![
        ResourceContents::text(text, uri).with_mime_type(MARKDOWN),
    ]))
}

fn s(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "?".into(),
        v => v.to_string(),
    }
}

fn hms(at: &Value) -> String {
    at.as_str()
        .and_then(|a| a.get(11..19))
        .unwrap_or("--:--:--")
        .to_owned()
}

fn day_md(d: &Value) -> String {
    let mut o = String::new();
    let _ = writeln!(
        o,
        "# {} ({})\n\n{} clips, {:.0} s of footage.\n",
        s(&d["date"]),
        s(&d["weekday"]),
        s(&d["clips_total"]),
        d["footage_s"].as_f64().unwrap_or(0.0)
    );
    if let Some(sum) = d["summary"].as_str() {
        let _ = writeln!(o, "{sum}\n");
    }
    let _ = writeln!(
        o,
        "| time | clip_id | clip | length | profile | speech |\n|---|---|---|---|---|---|"
    );
    for c in d["clips"].as_array().into_iter().flatten() {
        let speech = match &c["speech"] {
            Value::Bool(true) => c["first_line"]
                .as_str()
                .map(|l| format!("\"{}\"", l.replace('|', "/")))
                .unwrap_or_else(|| "yes".into()),
            Value::Bool(false) => "none".into(),
            _ => "not transcribed".into(),
        };
        let mut profile = s(&c["profile"]);
        if let Some(f) = c["slowmo"].as_f64() {
            let _ = write!(profile, ", {f}x slow-mo");
        }
        let _ = writeln!(
            o,
            "| {} | {} | {} | {:.1} s | {} | {} |",
            hms(&c["at"]),
            s(&c["clip_id"]),
            s(&c["clip"]),
            c["duration_s"].as_f64().unwrap_or(0.0),
            profile,
            speech
        );
    }
    o
}

fn clip_md(c: &Value, tr: &Value) -> String {
    let mut o = String::new();
    let _ = writeln!(o, "# {} (clip {})\n", s(&c["clip"]), s(&c["clip_id"]));
    let _ = writeln!(
        o,
        "- Recorded: {} (time source: {})",
        s(&c["at"]),
        s(&c["time_source"])
    );
    let _ = writeln!(o, "- Length: {} s", s(&c["duration_s"]));
    let mut fmt = format!("{} @ {} fps", s(&c["resolution"]), s(&c["fps"]));
    if let Some(f) = c["slowmo"].as_f64() {
        let _ = write!(fmt, ", {f}x slow motion");
    }
    let _ = writeln!(o, "- Format: {fmt}");
    let _ = writeln!(
        o,
        "- Colour: {} ({})",
        s(&c["color_profile"]),
        s(&c["color_profile_source"])
    );
    let _ = writeln!(o, "- Audio: {}", s(&c["audio_setup"]));
    let _ = writeln!(
        o,
        "- Storage: original {}, backup {}",
        s(&c["storage"]["original"]),
        s(&c["storage"]["backup"])
    );
    for f in c["files"].as_array().into_iter().flatten() {
        let _ = writeln!(o, "  - {}: `{}`", s(&f["role"]), s(&f["path"]));
    }
    let _ = writeln!(o, "\n## Transcript\n");
    let lines = tr["lines"].as_array().cloned().unwrap_or_default();
    if lines.is_empty() {
        let _ = writeln!(
            o,
            "{}",
            tr["note"].as_str().unwrap_or("No speech in this range.")
        );
    }
    for l in lines {
        let who = l["speaker"]
            .as_str()
            .map(|w| format!("**{w}:** "))
            .unwrap_or_default();
        let _ = writeln!(o, "- `{}` {who}{}", s(&l["timecode"]), s(&l["text"]));
    }
    o
}
