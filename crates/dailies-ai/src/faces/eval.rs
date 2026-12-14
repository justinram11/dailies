//! The labelled people test set (P6-T6): who is visible and who is speaking, per time range,
//! scored against what the library says. Used to tune the face and voice thresholds and to
//! check the Phase 6 exit criteria; rerun whenever a model or threshold changes
//! (`dailiesd people-eval <labels.toml>`).
//!
//! Format (TOML; `crates/dailies-ai/eval/people-example.toml` is the seed):
//!
//! ```toml
//! [[person]]
//! key = "kid_a"            # used in the ranges below
//! name = "Kid A"           # the name given when "naming each person once"
//! operator = false         # the camera operator (heard, rarely seen)
//!
//! [[clip]]
//! file = "DJI_20261125075231_0002_D.MP4"
//! complete = true          # every face that can be recognised is labelled
//! visible = [ { who = "kid_a", t0 = 0.0, t1 = 6.5, tags = ["child"], box = [0.3, 0.2, 0.6, 0.7] } ]
//! speaking = [ { who = "operator", t0 = 1.0, t1 = 2.5 } ]
//! ```
//!
//! `who` is a person key, `stranger` (must stay unnamed) or `screen` (a face on a TV,
//! phone, poster or photo: must stay unnamed). Tags (`child`, `sunglasses`, `profile`,
//! `background`, `small`, `partial`, `photo`) are reported per tag; `small` and `partial`
//! (cut by the frame, covered by a hand) ranges don't count against recall (faces under
//! the minimum size are never named, by design).
//!
//! `box` (optional, fractions of the frame) says roughly where that face is; give it when
//! several faces share the screen, or a time range can't tell them apart.
//!
//! Scoring: a face track's truth is the visible range whose time overlaps it best (temporal
//! IoU, at least half of the shorter of the two covered) and whose `box`, if any, holds the
//! track's cover face, else `stranger` in a `complete` clip, else it is not scored. Per person: track
//! precision and recall, and **appearance recall** (labelled ranges at least half covered
//! by tracks named after that person: the exit criterion's "appearances tagged"). False
//! names = tracks of strangers / screens that got any name. Speech the same way on speaker
//! tracks; the operator check counts operator speech attributed to anyone else.
//!
//! "Name each person once" ([`name_once`]) names, for every labelled person, the face
//! cluster that holds most of their labelled appearances (and the voice cluster with most
//! of their speech; the operator's voice is enrolled as the operator), through the same
//! People API the UI uses, then the score shows what that one naming propagated to.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use dailies_core::Db;
use serde::{Deserialize, Serialize};

use super::people::People;
use crate::voices::{Actor, PersonTarget};

#[derive(Debug, Clone, Deserialize)]
pub struct Labels {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub person: Vec<LabelPerson>,
    #[serde(default)]
    pub clip: Vec<LabelClip>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LabelPerson {
    pub key: String,
    pub name: String,
    #[serde(default)]
    pub operator: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LabelClip {
    pub file: String,
    #[serde(default)]
    pub complete: bool,
    #[serde(default)]
    pub visible: Vec<LabelRange>,
    #[serde(default)]
    pub speaking: Vec<LabelRange>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LabelRange {
    pub who: String,
    pub t0: f64,
    pub t1: f64,
    #[serde(default)]
    pub tags: Vec<String>,
    /// Where the face roughly is, as fractions of the frame `[x0, y0, x1, y1]`: needed
    /// when several faces are on screen at the same time.
    #[serde(default, rename = "box")]
    pub area: Option<[f64; 4]>,
}

impl LabelRange {
    /// Does a face box (`[x, y, w, h]` in pixels of a `w × h` frame) belong to this range's
    /// area (its centre inside), if the range has one?
    fn holds(&self, bbox: Option<[f64; 4]>, w: f64, h: f64) -> bool {
        match (self.area, bbox) {
            (Some(a), Some(b)) => {
                let (cx, cy) = ((b[0] + b[2] / 2.0) / w, (b[1] + b[3] / 2.0) / h);
                cx >= a[0] && cx <= a[2] && cy >= a[1] && cy <= a[3]
            }
            _ => true,
        }
    }
}

pub fn load(path: &Path) -> anyhow::Result<Labels> {
    let text = std::fs::read_to_string(path)?;
    let l: Labels = toml::from_str(text.trim_start_matches('\u{feff}'))?;
    let keys: BTreeSet<&str> = l.person.iter().map(|p| p.key.as_str()).collect();
    for c in &l.clip {
        for r in c.visible.iter().chain(&c.speaking) {
            anyhow::ensure!(
                keys.contains(r.who.as_str()) || r.who == "stranger" || r.who == "screen",
                "{}: unknown person {:?}",
                c.file,
                r.who
            );
            anyhow::ensure!(r.t1 > r.t0, "{}: empty range {}–{}", c.file, r.t0, r.t1);
        }
    }
    Ok(l)
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct PersonScore {
    pub key: String,
    pub name: String,
    pub tp: usize,
    pub fp: usize,
    pub fn_: usize,
    pub precision: Option<f64>,
    pub recall: Option<f64>,
    pub appearances: usize,
    pub appearances_found: usize,
    pub appearance_recall: Option<f64>,
}

impl PersonScore {
    fn finish(&mut self) {
        let p = self.tp + self.fp;
        let r = self.tp + self.fn_;
        self.precision = (p > 0).then(|| self.tp as f64 / p as f64);
        self.recall = (r > 0).then(|| self.tp as f64 / r as f64);
        self.appearance_recall =
            (self.appearances > 0).then(|| self.appearances_found as f64 / self.appearances as f64);
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct EvalReport {
    pub clips: usize,
    pub clips_missing: Vec<String>,
    pub face_tracks_scored: usize,
    pub faces: Vec<PersonScore>,
    pub voices: Vec<PersonScore>,
    /// Stranger / screen tracks that got a name.
    pub false_names_on_strangers: usize,
    pub stranger_tracks: usize,
    /// Operator speech attributed to someone else.
    pub operator_misattributed: usize,
    pub operator_tracks: usize,
    /// Per tag: (labelled ranges, found).
    pub tags: BTreeMap<String, (usize, usize)>,
    /// What [`name_once`] did.
    pub named: Vec<String>,
}

fn overlap(a: (f64, f64), b: (f64, f64)) -> f64 {
    (a.1.min(b.1) - a.0.max(b.0)).max(0.0)
}

/// Clip ids by file name.
async fn clip_ids(db: &Db, labels: &Labels) -> anyhow::Result<BTreeMap<String, i64>> {
    let mut m = BTreeMap::new();
    for c in &labels.clip {
        let id: Option<i64> = sqlx::query_scalar("SELECT id FROM clips WHERE original_name = ?1")
            .bind(&c.file)
            .fetch_optional(db.pool())
            .await?;
        if let Some(id) = id {
            m.insert(c.file.clone(), id);
        }
    }
    Ok(m)
}

/// Name every labelled person once (see the module docs). Returns what was named.
pub async fn name_once(db: &Db, people: &People, labels: &Labels) -> anyhow::Result<Vec<String>> {
    let ids = clip_ids(db, labels).await?;
    let mut done = Vec::new();
    for p in &labels.person {
        // Face cluster with the most labelled time of this person.
        let mut face_votes: BTreeMap<i64, f64> = BTreeMap::new();
        let mut voice_votes: BTreeMap<i64, f64> = BTreeMap::new();
        for c in &labels.clip {
            let Some(&clip) = ids.get(&c.file) else {
                continue;
            };
            let (fw, fh): (f64, f64) = sqlx::query_as::<_, (i64, i64)>(
                "SELECT width, height FROM proxies WHERE clip_id = ?1",
            )
            .bind(clip)
            .fetch_optional(db.pool())
            .await?
            .map(|(w, h)| (w as f64, h as f64))
            .unwrap_or((1920.0, 1080.0));
            let tracks: Vec<(f64, f64, Option<i64>, Option<String>)> = sqlx::query_as(
                "SELECT t0, t1, cluster_id, best_bbox FROM face_tracks WHERE clip_id = ?1 AND small = 0",
            )
            .bind(clip)
            .fetch_all(db.pool())
            .await?;
            for r in c.visible.iter().filter(|r| r.who == p.key) {
                for (a, b, k, bb) in &tracks {
                    let bb = bb
                        .as_deref()
                        .and_then(|j| serde_json::from_str::<Vec<f64>>(j).ok())
                        .filter(|v| v.len() == 4)
                        .map(|v| [v[0], v[1], v[2], v[3]]);
                    if let Some(k) = k
                        && r.holds(bb, fw, fh)
                    {
                        *face_votes.entry(*k).or_default() += overlap((*a, *b), (r.t0, r.t1));
                    }
                }
            }
            let turns: Vec<(f64, f64, Option<i64>)> = sqlx::query_as(
                "SELECT t.t0, t.t1, s.voice_cluster_id FROM speaker_turns t
                 JOIN speaker_tracks s ON s.id = t.speaker_track_id WHERE t.clip_id = ?1",
            )
            .bind(clip)
            .fetch_all(db.pool())
            .await?;
            for r in c.speaking.iter().filter(|r| r.who == p.key) {
                for (a, b, k) in &turns {
                    if let Some(k) = k {
                        *voice_votes.entry(*k).or_default() += overlap((*a, *b), (r.t0, r.t1));
                    }
                }
            }
        }
        let best = |m: &BTreeMap<i64, f64>| {
            m.iter()
                .filter(|(_, v)| **v > 0.0)
                .max_by(|a, b| a.1.total_cmp(b.1).then(b.0.cmp(a.0)))
                .map(|(k, _)| *k)
        };
        let mut person: Option<i64> = None;
        if p.operator {
            if let Some(v) = best(&voice_votes) {
                let o = people.enrol_operator(db, v, &p.name, Actor::System).await?;
                person = o.person_id;
                done.push(format!(
                    "{}: voice cluster {v} enrolled as the operator",
                    p.key
                ));
            }
        } else if let Some(v) = best(&voice_votes) {
            let o = people
                .name_voice_cluster(
                    db,
                    v,
                    PersonTarget::New {
                        name: p.name.clone(),
                    },
                    Actor::System,
                )
                .await?;
            person = o.person_id;
            done.push(format!("{}: voice cluster {v}", p.key));
        }
        if let Some(f) = best(&face_votes) {
            let target = match person {
                Some(id) => PersonTarget::Existing(id),
                None => PersonTarget::New {
                    name: p.name.clone(),
                },
            };
            people
                .name_face_cluster(db, f, target, Actor::System)
                .await?;
            done.push(format!("{}: face cluster {f}", p.key));
        }
    }
    Ok(done)
}

/// Score the library against the labels.
pub async fn evaluate(db: &Db, labels: &Labels) -> anyhow::Result<EvalReport> {
    let ids = clip_ids(db, labels).await?;
    let mut rep = EvalReport {
        clips: ids.len(),
        clips_missing: labels
            .clip
            .iter()
            .filter(|c| !ids.contains_key(&c.file))
            .map(|c| c.file.clone())
            .collect(),
        ..Default::default()
    };
    let names: BTreeMap<i64, String> =
        sqlx::query_as::<_, (i64, Option<String>)>("SELECT id, name FROM people")
            .fetch_all(db.pool())
            .await?
            .into_iter()
            .map(|(i, n)| (i, n.unwrap_or_default().to_lowercase()))
            .collect();
    let key_of_name: BTreeMap<String, String> = labels
        .person
        .iter()
        .map(|p| (p.name.to_lowercase(), p.key.clone()))
        .collect();
    let key_of = |pid: Option<i64>| -> Option<String> {
        let n = names.get(&pid?)?;
        Some(
            key_of_name
                .get(n)
                .cloned()
                .unwrap_or_else(|| format!("?{n}")),
        )
    };
    let mut faces: BTreeMap<String, PersonScore> = BTreeMap::new();
    let mut voices: BTreeMap<String, PersonScore> = BTreeMap::new();
    for p in &labels.person {
        for m in [&mut faces, &mut voices] {
            m.insert(
                p.key.clone(),
                PersonScore {
                    key: p.key.clone(),
                    name: p.name.clone(),
                    ..Default::default()
                },
            );
        }
    }
    let operator_keys: BTreeSet<&str> = labels
        .person
        .iter()
        .filter(|p| p.operator)
        .map(|p| p.key.as_str())
        .collect();
    for c in &labels.clip {
        let Some(&clip) = ids.get(&c.file) else {
            continue;
        };
        let (fw, fh): (f64, f64) =
            sqlx::query_as::<_, (i64, i64)>("SELECT width, height FROM proxies WHERE clip_id = ?1")
                .bind(clip)
                .fetch_optional(db.pool())
                .await?
                .map(|(w, h)| (w as f64, h as f64))
                .unwrap_or((1920.0, 1080.0));
        let rows: Vec<(f64, f64, Option<i64>, Option<String>)> = sqlx::query_as(
            "SELECT t0, t1, person_id, best_bbox FROM face_tracks WHERE clip_id = ?1 AND small = 0 ORDER BY t0",
        )
        .bind(clip)
        .fetch_all(db.pool())
        .await?;
        let tracks: Vec<(f64, f64, Option<i64>, Option<[f64; 4]>)> = rows
            .into_iter()
            .map(|(a, b, p, bb)| {
                let bb = bb
                    .and_then(|j| serde_json::from_str::<Vec<f64>>(&j).ok())
                    .filter(|v| v.len() == 4)
                    .map(|v| [v[0], v[1], v[2], v[3]]);
                (a, b, p, bb)
            })
            .collect();
        for (a, b, pid, bb) in &tracks {
            let len = (b - a).max(1e-3);
            let truth = c
                .visible
                .iter()
                .filter(|r| r.holds(*bb, fw, fh))
                .map(|r| {
                    let o = overlap((*a, *b), (r.t0, r.t1));
                    let union = (b.max(r.t1) - a.min(r.t0)).max(1e-3);
                    (o, o / union, r)
                })
                .filter(|(o, _, r)| *o >= 0.5 * len.min(r.t1 - r.t0))
                .max_by(|x, y| x.1.total_cmp(&y.1))
                .map(|(_, _, r)| r.who.clone());
            let truth = match truth {
                Some(t) => t,
                None if c.complete => "stranger".to_owned(),
                None => continue,
            };
            rep.face_tracks_scored += 1;
            let pred = key_of(*pid);
            if truth == "stranger" || truth == "screen" {
                rep.stranger_tracks += 1;
                if let Some(p) = &pred {
                    rep.false_names_on_strangers += 1;
                    if let Some(s) = faces.get_mut(p) {
                        s.fp += 1;
                    }
                }
                continue;
            }
            match &pred {
                Some(p) if *p == truth => faces.get_mut(&truth).unwrap().tp += 1,
                Some(p) => {
                    faces.get_mut(&truth).unwrap().fn_ += 1;
                    if let Some(s) = faces.get_mut(p) {
                        s.fp += 1;
                    }
                }
                None => faces.get_mut(&truth).unwrap().fn_ += 1,
            }
        }
        // Appearances.
        for r in &c.visible {
            let found = faces.contains_key(&r.who) && {
                let covered: f64 = tracks
                    .iter()
                    .filter(|t| {
                        key_of(t.2).as_deref() == Some(r.who.as_str()) && r.holds(t.3, fw, fh)
                    })
                    .map(|t| overlap((t.0, t.1), (r.t0, r.t1)))
                    .sum();
                covered >= 0.5 * (r.t1 - r.t0)
            };
            let small = r.tags.iter().any(|t| t == "small" || t == "partial");
            if let Some(s) = faces.get_mut(&r.who)
                && !small
            {
                s.appearances += 1;
                s.appearances_found += found as usize;
            }
            for t in &r.tags {
                let e = rep.tags.entry(t.clone()).or_default();
                e.0 += 1;
                e.1 += found as usize;
            }
        }
        // Speech.
        let st: Vec<(i64, Option<i64>)> = sqlx::query_as(
            "SELECT id, person_id FROM speaker_tracks WHERE clip_id = ?1 ORDER BY id",
        )
        .bind(clip)
        .fetch_all(db.pool())
        .await?;
        for (sid, pid) in st {
            let turns: Vec<(f64, f64)> =
                sqlx::query_as("SELECT t0, t1 FROM speaker_turns WHERE speaker_track_id = ?1")
                    .bind(sid)
                    .fetch_all(db.pool())
                    .await?;
            let speech: f64 = turns.iter().map(|(a, b)| b - a).sum();
            let truth = c
                .speaking
                .iter()
                .map(|r| {
                    (
                        turns.iter().map(|t| overlap(*t, (r.t0, r.t1))).sum::<f64>(),
                        r,
                    )
                })
                .filter(|(o, _)| *o >= 0.5 * speech.max(1e-3))
                .max_by(|x, y| x.0.total_cmp(&y.0))
                .map(|(_, r)| r.who.clone());
            let Some(truth) = truth else { continue };
            let pred = key_of(pid);
            if operator_keys.contains(truth.as_str()) {
                rep.operator_tracks += 1;
                if pred.as_deref().is_some_and(|p| p != truth) {
                    rep.operator_misattributed += 1;
                }
            }
            if !voices.contains_key(&truth) {
                if let Some(p) = &pred
                    && let Some(s) = voices.get_mut(p)
                {
                    s.fp += 1;
                }
                continue;
            }
            match &pred {
                Some(p) if *p == truth => voices.get_mut(&truth).unwrap().tp += 1,
                Some(p) => {
                    voices.get_mut(&truth).unwrap().fn_ += 1;
                    if let Some(s) = voices.get_mut(p) {
                        s.fp += 1;
                    }
                }
                None => voices.get_mut(&truth).unwrap().fn_ += 1,
            }
        }
    }
    for m in [&mut faces, &mut voices] {
        for s in m.values_mut() {
            s.finish();
        }
    }
    rep.faces = faces.into_values().collect();
    rep.voices = voices
        .into_values()
        .filter(|s| s.tp + s.fp + s.fn_ > 0)
        .collect();
    Ok(rep)
}

fn pct(x: Option<f64>) -> String {
    x.map_or("–".into(), |v| format!("{:.0} %", v * 100.0))
}

/// The report as Markdown.
pub fn markdown(r: &EvalReport) -> String {
    let mut s = String::new();
    s.push_str(&format!(
        "Clips scored: {} (missing from the library: {})\nFace tracks scored: {}\n\n",
        r.clips,
        if r.clips_missing.is_empty() {
            "none".into()
        } else {
            r.clips_missing.join(", ")
        },
        r.face_tracks_scored
    ));
    if !r.named.is_empty() {
        s.push_str("Named once:\n");
        for n in &r.named {
            s.push_str(&format!("- {n}\n"));
        }
        s.push('\n');
    }
    s.push_str("| Face | precision | recall | TP | FP | FN | appearances found |\n|---|---|---|---|---|---|---|\n");
    for p in &r.faces {
        s.push_str(&format!(
            "| {} | {} | {} | {} | {} | {} | {}/{} ({}) |\n",
            p.name,
            pct(p.precision),
            pct(p.recall),
            p.tp,
            p.fp,
            p.fn_,
            p.appearances_found,
            p.appearances,
            pct(p.appearance_recall)
        ));
    }
    if !r.voices.is_empty() {
        s.push_str("\n| Voice | precision | recall | TP | FP | FN |\n|---|---|---|---|---|---|\n");
        for p in &r.voices {
            s.push_str(&format!(
                "| {} | {} | {} | {} | {} | {} |\n",
                p.name,
                pct(p.precision),
                pct(p.recall),
                p.tp,
                p.fp,
                p.fn_
            ));
        }
    }
    s.push_str(&format!(
        "\nFalse names on strangers / screens: {} of {} tracks\nOperator speech attributed to someone else: {} of {} tracks\n",
        r.false_names_on_strangers, r.stranger_tracks, r.operator_misattributed, r.operator_tracks
    ));
    if !r.tags.is_empty() {
        s.push_str("\nBy tag (labelled ranges found): ");
        s.push_str(
            &r.tags
                .iter()
                .map(|(t, (n, f))| format!("{t} {f}/{n}"))
                .collect::<Vec<_>>()
                .join(", "),
        );
        s.push('\n');
    }
    s
}
