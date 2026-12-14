//! FCPXML 1.10 (Final Cut Pro 10.6+, DaVinci Resolve 18+, Premiere through its importer).
//!
//! One `<format>` per frame rate × frame size, one `<asset>` per clip pointing at the
//! original (`media-rep kind="original-media"`, `file://` URL) with the file's own
//! timecode as `start`, and one `<asset-clip>` per item on the spine. All times are exact
//! rationals on frame boundaries: a clip's `start` in its own frames, `offset`/`duration`
//! in sequence frames. Colour: the format's `colorSpace` is what the file is tagged with
//! (Rec.709 for SDR and both D-Log flavours, Rec.2020 HLG for HLG); log footage also gets a
//! `D-Log`/`D-Log2` keyword and a note naming the DJI LUT to apply, since FCPXML has no
//! portable "this is log" flag (the Resolve bridge applies the LUT itself, P11-T3).

use std::collections::BTreeMap;
use std::fmt::Write;

use crate::rate::Rate;
use crate::timeline::{Timeline, xml_escape};

pub const VERSION: &str = "1.10";

/// The FCPXML colour space string for a profile.
pub fn color_space(profile: &str) -> &'static str {
    match profile {
        "hlg" => "9-18-9 (Rec. 2020 HLG)",
        _ => "1-1-1 (Rec. 709)",
    }
}

/// Write the timeline as FCPXML. `luts` maps a profile (`dlog`, `dlog2`) to the LUT file
/// name the note should mention.
pub fn write(t: &Timeline, luts: &BTreeMap<String, String>) -> String {
    let mut x = String::new();
    let _ = writeln!(x, r#"<?xml version="1.0" encoding="UTF-8"?>"#);
    let _ = writeln!(x, "<!DOCTYPE fcpxml>");
    let _ = writeln!(x, r#"<fcpxml version="{VERSION}">"#);
    x.push_str("  <resources>\n");
    // Formats: the sequence's, then one per distinct clip (rate, size, colour space).
    let mut formats: Vec<(Rate, i64, i64, &'static str)> =
        vec![(t.rate, t.width, t.height, "1-1-1 (Rec. 709)")];
    let fmt_id = |formats: &mut Vec<(Rate, i64, i64, &'static str)>, k| match formats
        .iter()
        .position(|f| *f == k)
    {
        Some(i) => format!("r{}", i + 1),
        None => {
            formats.push(k);
            format!("r{}", formats.len())
        }
    };
    let clip_fmt: Vec<String> = t
        .clips
        .iter()
        .map(|c| {
            fmt_id(
                &mut formats,
                (c.rate, c.width, c.height, color_space(&c.profile)),
            )
        })
        .collect();
    for (i, (rate, w, h, cs)) in formats.iter().enumerate() {
        let _ = writeln!(
            x,
            r#"    <format id="r{}" frameDuration="{}" width="{w}" height="{h}" colorSpace="{cs}"/>"#,
            i + 1,
            rate.frame_duration_fcp()
        );
    }
    for (i, c) in t.clips.iter().enumerate() {
        let _ = write!(
            x,
            r#"    <asset id="a{}" name="{}" uid="dailies-clip-{}" start="{}" duration="{}" hasVideo="1" format="{}" videoSources="1""#,
            i + 1,
            xml_escape(c.stem()),
            c.clip_id,
            c.rate.frames_to_fcp(c.start_frame),
            c.rate.frames_to_fcp(c.frames),
            clip_fmt[i],
        );
        if c.has_audio {
            let _ = write!(
                x,
                r#" hasAudio="1" audioSources="1" audioChannels="{}" audioRate="{}""#,
                c.audio_channels.max(1),
                c.audio_rate
            );
        }
        x.push_str(">\n");
        let _ = writeln!(
            x,
            r#"      <media-rep kind="original-media" src="{}"/>"#,
            xml_escape(&c.url())
        );
        x.push_str("    </asset>\n");
    }
    x.push_str("  </resources>\n");
    x.push_str("  <library>\n");
    let _ = writeln!(x, r#"    <event name="Dailies">"#);
    let _ = writeln!(x, r#"      <project name="{}">"#, xml_escape(&t.title));
    let tc = if t.drop { "DF" } else { "NDF" };
    let _ = writeln!(
        x,
        r#"        <sequence format="r1" duration="{}" tcStart="{}" tcFormat="{tc}" audioLayout="stereo" audioRate="48k">"#,
        t.rate.frames_to_fcp(t.frames()),
        t.rate.frames_to_fcp(t.start_frame),
    );
    x.push_str("          <spine>\n");
    for it in &t.items {
        let c = t.clip(it);
        let _ = write!(
            x,
            r#"            <asset-clip ref="a{}" name="{}" offset="{}" start="{}" duration="{}" format="{}" tcFormat="{}""#,
            it.clip + 1,
            xml_escape(c.stem()),
            t.rate.frames_to_fcp(t.start_frame + it.rec_in),
            c.rate.frames_to_fcp(c.start_frame + it.src_in),
            t.rate.frames_to_fcp(it.rec_out - it.rec_in),
            clip_fmt[it.clip],
            if c.tc_drop { "DF" } else { "NDF" },
        );
        x.push_str(">\n");
        let mut note = Vec::new();
        if let Some(n) = &it.note {
            note.push(n.clone());
        }
        note.push(format!("Colour: {}", c.profile_label()));
        if c.is_log() {
            match luts.get(&c.profile) {
                Some(l) => note.push(format!("apply LUT {l}")),
                None => note.push(format!(
                    "apply the DJI {} to Rec.709 LUT",
                    c.profile_label()
                )),
            }
        }
        if let (Some(f), Some(cap)) = (c.slowmo_factor.filter(|f| *f > 1.0), c.capture_fps) {
            note.push(format!("slow motion {f:.0}x (shot at {cap:.2} fps)"));
        }
        let _ = writeln!(
            x,
            "              <note>{}</note>",
            xml_escape(&note.join("; "))
        );
        // Markers and keywords live in the clip's own time (its start + offset).
        let clip_start = c.start_frame + it.src_in;
        for m in &it.markers {
            // Sequence frames → the clip's frames.
            let at = if c.rate == t.rate {
                m.at
            } else {
                t.rate.convert(m.at, c.rate)
            };
            let len = if c.rate == t.rate {
                m.len
            } else {
                t.rate.convert(m.len, c.rate).max(1)
            };
            let tag = if m.notable {
                "chapter-marker"
            } else {
                "marker"
            };
            let _ = writeln!(
                x,
                r#"              <{tag} start="{}" duration="{}" value="{}"/>"#,
                c.rate.frames_to_fcp(clip_start + at),
                c.rate.frames_to_fcp(len),
                xml_escape(&truncate(&m.text, 240)),
            );
        }
        let src_len = it.src_out - it.src_in;
        let _ = writeln!(
            x,
            r#"              <keyword start="{}" duration="{}" value="{}"/>"#,
            c.rate.frames_to_fcp(clip_start),
            c.rate.frames_to_fcp(src_len),
            xml_escape(c.profile_label())
        );
        x.push_str("            </asset-clip>\n");
    }
    x.push_str("          </spine>\n");
    x.push_str("        </sequence>\n");
    x.push_str("      </project>\n");
    x.push_str("    </event>\n");
    x.push_str("  </library>\n");
    x.push_str("</fcpxml>\n");
    x
}

/// At most `n` characters, with an ellipsis.
pub fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        return s.to_owned();
    }
    let mut o: String = s.chars().take(n.saturating_sub(1)).collect();
    o.push('…');
    o
}
