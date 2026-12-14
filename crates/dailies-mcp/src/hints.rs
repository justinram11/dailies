//! `next_steps` hints (P8-T4): one to four short suggestions per read result, with the
//! actual ids filled in, so an agent can chain tools without re-reading the descriptions.

use serde_json::{Value, json};

fn first_i64(v: &Value, list: &str, key: &str) -> Option<i64> {
    v[list].as_array()?.first()?[key].as_i64()
}

fn more(v: &Value, tool: &str, out: &mut Vec<String>) {
    if let Some(n) = v["next_offset"].as_i64() {
        out.push(format!(
            "{tool} again with \"offset\": {n} for the next page"
        ));
    }
}

/// Add `next_steps` to a read tool's result object.
pub fn add(tool: &str, v: &mut Value) {
    let mut s: Vec<String> = Vec::new();
    match tool {
        "search" => {
            if let Some(m) = v["moments"].as_array().and_then(|m| m.first()) {
                let (c, t0, t1) = (&m["clip_id"], &m["t0"], &m["t1"]);
                s.push(format!(
                    "get_frames({{\"clip_id\": {c}, \"times\": [{t0}]}}) to look at the first moment"
                ));
                s.push(format!(
                    "get_transcript({{\"clip_id\": {c}, \"t0\": {t0}, \"t1\": {t1}}}) for the words around it"
                ));
                s.push(format!(
                    "get_clip({{\"clip_id\": {c}}}) for the clip's details"
                ));
            } else {
                s.push("no match: try fewer or different words, drop a filter, or browse with list_days / get_day".into());
            }
            more(v, "search", &mut s);
        }
        "list_days" => {
            if let Some(d) = v["days"]
                .as_array()
                .and_then(|d| d.first())
                .and_then(|d| d["date"].as_str())
            {
                s.push(format!(
                    "get_day({{\"date\": \"{d}\"}}) for that day's summary, events, people and clips"
                ));
            }
            more(v, "list_days", &mut s);
        }
        "get_day" => {
            if let Some(e) = first_i64(v, "events", "event_id") {
                s.push(format!(
                    "get_event({{\"id\": {e}}}) for an event's clips and who was there"
                ));
            }
            if let Some(p) = first_i64(v, "people", "person_id") {
                s.push(format!(
                    "get_person({{\"id\": {p}}}) for where else this person appears"
                ));
            }
            if let Some(c) = first_i64(v, "clips", "clip_id") {
                s.push(format!(
                    "get_clip({{\"clip_id\": {c}}}) / get_transcript / get_frames to dig into a clip"
                ));
            }
            if let Some(d) = v["date"].as_str() {
                s.push(format!(
                    "search({{\"query\": \"...\", \"filters\": {{\"date_from\": \"{d}\", \"date_to\": \"{d}\"}}}}) to find something in this day"
                ));
            }
        }
        "get_event" => {
            if let Some(c) = first_i64(v, "clips", "clip_id") {
                s.push(format!(
                    "get_clip({{\"clip_id\": {c}}}) or get_frames to look at a clip"
                ));
            }
            if let Some(p) = first_i64(v, "people", "person_id") {
                s.push(format!("get_person({{\"id\": {p}}})"));
            }
        }
        "list_clips" => {
            if let Some(c) = first_i64(v, "clips", "clip_id") {
                s.push(format!("get_clip({{\"clip_id\": {c}}}) for details"));
            }
            more(v, "list_clips", &mut s);
        }
        "get_clip" => {
            if let Some(c) = v["clip_id"].as_i64() {
                s.push(format!(
                    "get_transcript({{\"clip_id\": {c}}}) for what was said"
                ));
                s.push(format!(
                    "get_frames({{\"clip_id\": {c}, \"times\": [0.5]}}) to look (use a scene's t0)"
                ));
                s.push(format!(
                    "tag_clip / set_rating / add_to_collection with clip_ids [{c}] to curate"
                ));
            }
        }
        "get_transcript" => {
            if let (Some(c), Some(t0)) = (
                v["clip_id"].as_i64(),
                v["lines"]
                    .as_array()
                    .and_then(|l| l.first())
                    .and_then(|l| l["t0"].as_f64()),
            ) {
                s.push(format!(
                    "get_frames({{\"clip_id\": {c}, \"times\": [{t0}]}}) to see who is speaking"
                ));
            }
            more(v, "get_transcript", &mut s);
        }
        "list_people" => {
            if let Some(p) = first_i64(v, "people", "person_id") {
                s.push(format!(
                    "get_person({{\"id\": {p}}}) for their days and appearances"
                ));
                s.push(format!(
                    "search({{\"query\": \"\", \"filters\": {{\"people\": [{p}]}}}}) for their moments"
                ));
            }
        }
        "get_person" => {
            if let Some(p) = v["person_id"].as_i64() {
                s.push(format!(
                    "search({{\"query\": \"\", \"filters\": {{\"people\": [{p}]}}}}) for every moment they are seen or heard"
                ));
            }
            if let Some(d) = v["days"]
                .as_array()
                .and_then(|d| d.first())
                .and_then(|d| d["date"].as_str())
            {
                s.push(format!(
                    "get_day({{\"date\": \"{d}\"}}) for their latest day"
                ));
            }
        }
        "library_stats" => {
            s.push("list_days to browse by day, search to find something".into());
        }
        _ => {}
    }
    if !s.is_empty()
        && let Value::Object(m) = v
    {
        m.insert("next_steps".into(), json!(s));
    }
}
