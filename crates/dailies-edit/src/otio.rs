//! OpenTimelineIO JSON (`.otio`, `Timeline.1` / `Clip.2`, read by OTIO 0.15+, Resolve 18.5+
//! and Premiere / Avid through OTIO's adapters).
//!
//! One video track (and one audio track mirroring the clips that have sound, with gaps for
//! those that don't, e.g. slow motion), clips referencing the originals with
//! `ExternalReference` + `available_range` at the file's own rate and timecode, so a
//! source range reads as the camera's timecode. Markers carry scene captions and
//! transcript lines. Colour and slow-motion facts go into `metadata.dailies`
//! (`color_profile`, `lut`, `colorspace`), which OTIO round-trips untouched.

use std::collections::BTreeMap;

use serde_json::{Value, json};

use crate::rate::Rate;
use crate::timeline::{EditClip, Timeline};

fn rt(value: i64, rate: Rate) -> Value {
    json!({"OTIO_SCHEMA": "RationalTime.1", "rate": rate.fps(), "value": value as f64})
}

fn tr(start: i64, dur: i64, rate: Rate) -> Value {
    json!({"OTIO_SCHEMA": "TimeRange.1", "start_time": rt(start, rate), "duration": rt(dur, rate)})
}

/// The colour facts every format carries for a clip.
pub fn color_metadata(c: &EditClip, luts: &BTreeMap<String, String>) -> Value {
    json!({
        "color_profile": c.profile,
        "colorspace": match c.profile.as_str() {
            "dlog" => "DJI D-Log",
            "dlog2" => "DJI D-Log2",
            "hlg" => "Rec.2100 HLG",
            "rec709" => "Rec.709",
            _ => "unknown",
        },
        "lut": luts.get(&c.profile),
    })
}

fn media_ref(c: &EditClip) -> Value {
    json!({
        "OTIO_SCHEMA": "ExternalReference.1",
        "name": c.name,
        "target_url": c.url(),
        "available_range": tr(c.start_frame, c.frames, c.rate),
        "available_image_bounds": null,
        "metadata": {},
    })
}

fn clip(t: &Timeline, i: usize, luts: &BTreeMap<String, String>, with_markers: bool) -> Value {
    let it = &t.items[i];
    let c = t.clip(it);
    let markers: Vec<Value> = if with_markers {
        it.markers
            .iter()
            .map(|m| {
                let (at, len) = if c.rate == t.rate {
                    (m.at, m.len)
                } else {
                    (t.rate.convert(m.at, c.rate), t.rate.convert(m.len, c.rate).max(1))
                };
                json!({
                    "OTIO_SCHEMA": "Marker.2",
                    "name": crate::fcpxml::truncate(&m.text, 120),
                    "marked_range": tr(c.start_frame + it.src_in + at, len, c.rate),
                    "color": if m.notable { "RED" } else if m.kind == "speech" { "BLUE" } else { "GREEN" },
                    "comment": m.text,
                    "metadata": {"dailies": {"kind": m.kind, "notable": m.notable}},
                })
            })
            .collect()
    } else {
        Vec::new()
    };
    json!({
        "OTIO_SCHEMA": "Clip.2",
        "name": c.stem(),
        "source_range": tr(c.start_frame + it.src_in, it.src_out - it.src_in, c.rate),
        "effects": [],
        "markers": markers,
        "enabled": true,
        "media_references": {"DEFAULT_MEDIA": media_ref(c)},
        "active_media_reference_key": "DEFAULT_MEDIA",
        "metadata": {
            "dailies": {
                "clip_id": c.clip_id,
                "item_id": it.item_id,
                "t0": it.t0,
                "t1": it.t1,
                "note": it.note,
                "timecode": c.timecode,
                "fps": c.rate.to_string(),
                "slowmo_factor": c.slowmo_factor,
                "capture_fps": c.capture_fps,
                "color": color_metadata(c, luts),
                "camera": c.camera,
            }
        },
    })
}

fn gap(len: i64, rate: Rate) -> Value {
    json!({
        "OTIO_SCHEMA": "Gap.1",
        "name": "",
        "source_range": tr(0, len, rate),
        "effects": [],
        "markers": [],
        "enabled": true,
        "metadata": {},
    })
}

/// Write the timeline as OTIO JSON.
pub fn write(t: &Timeline, luts: &BTreeMap<String, String>) -> String {
    let video: Vec<Value> = (0..t.items.len()).map(|i| clip(t, i, luts, true)).collect();
    let audio: Vec<Value> = t
        .items
        .iter()
        .enumerate()
        .map(|(i, it)| {
            if t.clip(it).has_audio {
                clip(t, i, luts, false)
            } else {
                gap(it.rec_out - it.rec_in, t.rate)
            }
        })
        .collect();
    let track = |name: &str, kind: &str, children: Vec<Value>| {
        json!({
            "OTIO_SCHEMA": "Track.1",
            "name": name,
            "kind": kind,
            "source_range": null,
            "effects": [],
            "markers": [],
            "enabled": true,
            "children": children,
            "metadata": {},
        })
    };
    let v = json!({
        "OTIO_SCHEMA": "Timeline.1",
        "name": t.title,
        "global_start_time": rt(t.start_frame, t.rate),
        "metadata": {
            "dailies": {
                "sequence_id": t.sequence_id,
                "fps": t.rate.to_string(),
                "drop_frame": t.drop,
                "width": t.width,
                "height": t.height,
            }
        },
        "tracks": {
            "OTIO_SCHEMA": "Stack.1",
            "name": "tracks",
            "source_range": null,
            "effects": [],
            "markers": [],
            "enabled": true,
            "metadata": {},
            "children": [track("V1", "Video", video), track("A1", "Audio", audio)],
        },
    });
    serde_json::to_string_pretty(&v).unwrap_or_default()
}
