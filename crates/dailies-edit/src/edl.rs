//! CMX 3600 EDL, the lowest common denominator (every NLE imports it).
//!
//! One event per item: reel `AX` (the NLE matches media by the `* FROM CLIP NAME` /
//! `* SOURCE FILE` comments), `V` or `AA/V`, cut, source in/out as the file's own
//! timecode, record in/out from 01:00:00:00 at the sequence rate. EDL is single-rate
//! (`FCM:` for the record side): a clip at another frame rate (23.976 in a 29.97 edit) has
//! its source in/out counted at the sequence rate so durations match, with its camera
//! timecode in a `* SOURCE TC AT` comment; a clip's own drop-frame mode is kept. Captions become `* LOC:` markers
//! (the Avid / OTIO marker syntax) and the colour profile a comment.

use std::collections::BTreeMap;
use std::fmt::Write;

use crate::timeline::Timeline;

/// EDL titles and comments are plain ASCII, one line.
fn ascii(s: &str, n: usize) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_graphic() || c == ' ' {
                c
            } else {
                '_'
            }
        })
        .take(n)
        .collect()
}

pub fn write(t: &Timeline, luts: &BTreeMap<String, String>) -> String {
    let rec_fmt = t.tc_format();
    let mut e = String::new();
    let _ = writeln!(e, "TITLE: {}", ascii(&t.title, 70));
    let _ = writeln!(
        e,
        "FCM: {}",
        if rec_fmt.drop {
            "DROP FRAME"
        } else {
            "NON-DROP FRAME"
        }
    );
    e.push('\n');
    for (n, it) in t.items.iter().enumerate() {
        let c = t.clip(it);
        let src = c.tc_format();
        // CMX 3600 is single-rate: a clip at the sequence rate keeps its camera timecode;
        // one at another rate gets the same instants counted at the sequence rate (so source
        // and record durations agree, as strict readers require), and its camera timecode
        // goes in a comment.
        let (s_in, s_out, s_fmt) = if c.rate == t.rate {
            (c.start_frame + it.src_in, c.start_frame + it.src_out, src)
        } else {
            let a = c.rate.convert(c.start_frame + it.src_in, t.rate);
            (a, a + (it.rec_out - it.rec_in), rec_fmt)
        };
        let track = if c.has_audio { "AA/V" } else { "V" };
        let _ = writeln!(
            e,
            "{:03}  {:<8} {track:<5} C        {} {} {} {}",
            n + 1,
            "AX",
            s_fmt.format(s_in),
            s_fmt.format(s_out),
            rec_fmt.format(t.start_frame + it.rec_in),
            rec_fmt.format(t.start_frame + it.rec_out),
        );
        let _ = writeln!(e, "* FROM CLIP NAME: {}", ascii(&c.name, 200));
        let _ = writeln!(
            e,
            "* SOURCE FILE: {}",
            ascii(&c.path.to_string_lossy(), 250)
        );
        if c.rate != t.rate {
            let _ = writeln!(
                e,
                "* SOURCE TC AT {} {}: {} {} (converted to {} above)",
                c.rate.label(),
                if src.drop { "DF" } else { "NDF" },
                src.format(c.start_frame + it.src_in),
                src.format(c.start_frame + it.src_out),
                t.rate.label(),
            );
        }
        let mut col = format!("* COLOUR: {}", c.profile_label());
        if c.is_log()
            && let Some(l) = luts.get(&c.profile)
        {
            let _ = write!(col, " - LUT {}", ascii(l, 120));
        }
        let _ = writeln!(e, "{col}");
        if let Some(f) = c.slowmo_factor.filter(|f| *f > 1.0) {
            let _ = writeln!(e, "* SLOW MOTION {f:.0}X");
        }
        if let Some(note) = &it.note {
            let _ = writeln!(e, "* COMMENT: {}", ascii(note, 200));
        }
        for m in &it.markers {
            let colour = if m.notable {
                "RED"
            } else if m.kind == "speech" {
                "BLUE"
            } else {
                "GREEN"
            };
            let _ = writeln!(
                e,
                "* LOC: {} {colour} {}",
                rec_fmt.format(t.start_frame + it.rec_in + m.at),
                ascii(&m.text, 120)
            );
        }
        e.push('\n');
    }
    e
}
