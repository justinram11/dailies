//! Joint face + voice identity (P6-T3): per-clip evidence that a face track and a speaker
//! track are the same person, and the cross-clip "is this voice that face?" questions.
//!
//! **The camera operator comes first.** The operator is the most frequent voice and is
//! almost never on screen, so "one face visible while one voice talks" would glue their
//! voice to whoever they film. Speech matched to the enrolled operator (`people.is_operator`,
//! P4-T4 `enrol_operator`), and the voice cluster `suggest_operator` points at while no
//! operator is enrolled, never count as evidence; and plain co-occurrence is only *weak*
//! evidence that never makes a question on its own.
//!
//! Evidence per clip, strongest first:
//! 1. `mic`: a close-miked voice (a DJI Mic channel, or a one-mic clip) while exactly one
//!    face is on screen for most of its speech and its lips aren't measurably still: the
//!    mic wearer.
//! 2. `lips`: the face's mouth moves more while that voice speaks than when it doesn't
//!    (effect size ≥ [`LIP_D`]), clearly more than any other face on screen.
//! 3. `cooccur`: the only face on screen while the only voice of the clip speaks (weak).
//!
//! A face cluster and a voice cluster become a **proposed** link when evidence agrees in at
//! least [`MIN_CLIPS`] clips, at least one of them strong, and no other face cluster has
//! evidence for that voice (or other voice for that face); competing evidence is a
//! **conflict** question, never resolved silently. The user confirms or rejects it once
//! (`People::confirm_link`, which names the voice cluster after the face's person or the
//! other way round).

use std::collections::{BTreeMap, BTreeSet};

use dailies_core::{ClipId, Db};
use serde::Serialize;
use serde_json::json;
use sqlx::{Row, SqliteConnection};

/// Lip-activity effect size (Cohen's d of mouth change while the voice speaks vs not).
pub const LIP_D: f32 = 0.8;
/// How far ahead of the next face the lip winner must be.
pub const LIP_MARGIN: f32 = 0.4;
/// A face is "on screen during the speech" when it covers this share of it (or 2 s).
pub const VISIBLE_SHARE: f64 = 0.3;
/// Mic and co-occurrence evidence need the face for this share of the speech.
pub const SOLE_SHARE: f64 = 0.5;
/// Mic evidence is dropped when the face's lips are measurably still during the speech.
pub const MIC_MIN_LIP_D: f32 = 0.3;
/// Clips with evidence a proposal needs.
pub const MIN_CLIPS: usize = 3;

#[derive(Debug, Clone)]
pub struct FaceIn {
    pub id: i64,
    pub t0: f64,
    pub t1: f64,
    /// `(t, mouth activity since the previous sample)`.
    pub samples: Vec<(f64, f32)>,
}

#[derive(Debug, Clone)]
pub struct SpeakerIn {
    pub id: i64,
    pub close_mic: bool,
    pub turns: Vec<(f64, f64)>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Evidence {
    pub face_track_id: i64,
    pub speaker_track_id: i64,
    pub kind: &'static str,
    pub score: f32,
    pub overlap_s: f64,
    pub coverage: f64,
    pub lip_d: Option<f32>,
}

fn merge_spans(mut v: Vec<(f64, f64)>) -> Vec<(f64, f64)> {
    v.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut out: Vec<(f64, f64)> = Vec::new();
    for (a, b) in v {
        match out.last_mut() {
            Some(l) if a <= l.1 => l.1 = l.1.max(b),
            _ => out.push((a, b)),
        }
    }
    out
}

fn inside(spans: &[(f64, f64)], t: f64) -> bool {
    spans.iter().any(|(a, b)| t >= *a && t < *b)
}

fn overlap(spans: &[(f64, f64)], a: f64, b: f64) -> f64 {
    spans
        .iter()
        .map(|(x, y)| (y.min(b) - x.max(a)).max(0.0))
        .sum()
}

/// Lip effect size of a face for a set of speech spans: mouth change inside vs outside.
pub fn lip_d(samples: &[(f64, f32)], speech: &[(f64, f64)]) -> Option<f32> {
    let (inn, out): (Vec<f32>, Vec<f32>) = {
        let mut i = Vec::new();
        let mut o = Vec::new();
        for (t, m) in samples {
            if inside(speech, *t) {
                i.push(*m);
            } else {
                o.push(*m);
            }
        }
        (i, o)
    };
    if inn.len() < 3 || out.len() < 3 {
        return None;
    }
    let mv = |v: &[f32]| {
        let m = v.iter().sum::<f32>() / v.len() as f32;
        let var = v.iter().map(|x| (x - m).powi(2)).sum::<f32>() / v.len() as f32;
        (m, var)
    };
    let ((mi, vi), (mo, vo)) = (mv(&inn), mv(&out));
    // A floor of 1 luma level² keeps two flat series from looking significant.
    Some((mi - mo) / ((vi + vo) / 2.0 + 1.0).sqrt())
}

/// The evidence of one clip (pure).
pub fn evidence(faces: &[FaceIn], speakers: &[SpeakerIn]) -> Vec<Evidence> {
    let talking: Vec<&SpeakerIn> = speakers
        .iter()
        .filter(|s| {
            merge_spans(s.turns.clone())
                .iter()
                .map(|(a, b)| b - a)
                .sum::<f64>()
                >= 0.5
        })
        .collect();
    let mut out = Vec::new();
    for s in &talking {
        let speech = merge_spans(s.turns.clone());
        let len: f64 = speech.iter().map(|(a, b)| b - a).sum();
        let vis: Vec<(&FaceIn, f64)> = faces
            .iter()
            .map(|f| (f, overlap(&speech, f.t0, f.t1)))
            .filter(|(_, o)| *o / len >= VISIBLE_SHARE || *o >= 2.0)
            .collect();
        if vis.is_empty() {
            continue;
        }
        let lips: Vec<(i64, Option<f32>)> = vis
            .iter()
            .map(|(f, _)| (f.id, lip_d(&f.samples, &speech)))
            .collect();
        let mut ranked: Vec<(i64, f32)> = lips
            .iter()
            .filter_map(|(i, d)| d.map(|d| (*i, d)))
            .collect();
        ranked.sort_by(|a, b| b.1.total_cmp(&a.1));
        let lip_winner = ranked
            .first()
            .filter(|(_, d)| *d >= LIP_D)
            .and_then(|(i, d)| {
                let second = ranked.get(1).map(|x| x.1);
                second.is_none_or(|s2| d - s2 >= LIP_MARGIN).then_some(*i)
            });
        let sole = vis.len() == 1 && vis[0].1 / len >= SOLE_SHARE;
        for (f, o) in &vis {
            let d = lips.iter().find(|x| x.0 == f.id).and_then(|x| x.1);
            let cov = o / len;
            // The mic wearer talks on camera, so their lips can't be still while they speak
            // (an operator wearing the mic while filming someone silent is not the face).
            let (kind, score) = if sole && s.close_mic && d.is_none_or(|d| d >= MIC_MIN_LIP_D) {
                ("mic", cov as f32)
            } else if lip_winner == Some(f.id) {
                ("lips", d.unwrap_or(0.0))
            } else if sole && talking.len() == 1 {
                ("cooccur", cov as f32)
            } else {
                continue;
            };
            out.push(Evidence {
                face_track_id: f.id,
                speaker_track_id: s.id,
                kind,
                score: (score * 1000.0).round() / 1000.0,
                overlap_s: (o * 1000.0).round() / 1000.0,
                coverage: (cov * 1000.0).round() / 1000.0,
                lip_d: d.map(|d| (d * 1000.0).round() / 1000.0),
            });
        }
    }
    out
}

/// Recompute and store one clip's evidence. Returns the rows written.
pub(crate) async fn clip_evidence(
    tx: &mut SqliteConnection,
    clip: ClipId,
) -> anyhow::Result<usize> {
    sqlx::query("DELETE FROM face_voice_evidence WHERE clip_id = ?1")
        .bind(clip)
        .execute(&mut *tx)
        .await?;
    let faces: Vec<(i64, f64, f64)> = sqlx::query_as(
        "SELECT id, t0, t1 FROM face_tracks
         WHERE clip_id = ?1 AND small = 0 AND ignored = 0 AND suspect IS NULL ORDER BY id",
    )
    .bind(clip)
    .fetch_all(&mut *tx)
    .await?;
    if faces.is_empty() {
        return Ok(0);
    }
    let samples: Vec<(i64, f64, f64)> = sqlx::query_as(
        "SELECT d.track_id, d.t, d.mouth FROM face_detections d JOIN face_tracks f ON f.id = d.track_id
         WHERE f.clip_id = ?1 AND d.mouth IS NOT NULL ORDER BY d.track_id, d.t",
    )
    .bind(clip)
    .fetch_all(&mut *tx)
    .await?;
    let mut by: BTreeMap<i64, Vec<(f64, f32)>> = BTreeMap::new();
    for (id, t, m) in samples {
        by.entry(id).or_default().push((t, m as f32));
    }
    let faces: Vec<FaceIn> = faces
        .into_iter()
        .map(|(id, t0, t1)| FaceIn {
            id,
            t0,
            t1,
            samples: by.remove(&id).unwrap_or_default(),
        })
        .collect();
    let speakers = sqlx::query(
        "SELECT s.id, s.channel, coalesce(a.setup, c.audio_setup) AS setup FROM speaker_tracks s
         JOIN clips c ON c.id = s.clip_id LEFT JOIN audio_tracks a ON a.clip_id = s.clip_id
         WHERE s.clip_id = ?1 ORDER BY s.id",
    )
    .bind(clip)
    .fetch_all(&mut *tx)
    .await?;
    let turns: Vec<(i64, f64, f64)> = sqlx::query_as(
        "SELECT speaker_track_id, t0, t1 FROM speaker_turns WHERE clip_id = ?1 AND speaker_track_id IS NOT NULL",
    )
    .bind(clip)
    .fetch_all(&mut *tx)
    .await?;
    let speakers: Vec<SpeakerIn> = speakers
        .iter()
        .map(|r| {
            let id: i64 = r.get("id");
            let ch: Option<i64> = r.get("channel");
            let setup: Option<String> = r.get("setup");
            SpeakerIn {
                id,
                close_mic: ch.is_some() || matches!(setup.as_deref(), Some("one_mic" | "two_mics")),
                turns: turns
                    .iter()
                    .filter(|t| t.0 == id)
                    .map(|t| (t.1, t.2))
                    .collect(),
            }
        })
        .collect();
    let ev = evidence(&faces, &speakers);
    for e in &ev {
        sqlx::query(
            "INSERT INTO face_voice_evidence (face_track_id, speaker_track_id, clip_id, kind, score, overlap_s, detail_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )
        .bind(e.face_track_id)
        .bind(e.speaker_track_id)
        .bind(clip)
        .bind(e.kind)
        .bind(e.score as f64)
        .bind(e.overlap_s)
        .bind(json!({"coverage": e.coverage, "lip_d": e.lip_d}).to_string())
        .execute(&mut *tx)
        .await?;
    }
    Ok(ev.len())
}

// ---------------------------------------------------------------------------------------
// Cross-clip questions.

#[derive(Debug, Clone, Serialize)]
pub struct PersonName {
    pub person_id: i64,
    pub name: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct LinkQuestion {
    pub voice_cluster_id: i64,
    pub face_cluster_id: i64,
    /// `proposed` (ask the user to confirm), `conflict` (one voice, several faces, or two
    /// different people: a question, never resolved silently) or `weak` (co-occurrence
    /// only, or too few clips: shown, not asked).
    pub state: &'static str,
    pub clips: usize,
    pub strong_clips: usize,
    pub mic_clips: usize,
    pub lip_clips: usize,
    pub cooccur_clips: usize,
    pub face_person: Option<PersonName>,
    pub voice_person: Option<PersonName>,
    /// Other face clusters with evidence for the same voice (or voices for the same face).
    pub competing: Vec<i64>,
    pub why: String,
    /// A clip + time to show (the strongest piece of evidence).
    pub example_clip: i64,
    pub example_t: f64,
}

#[derive(Default)]
struct Pair {
    clips: BTreeSet<i64>,
    mic: BTreeSet<i64>,
    lips: BTreeSet<i64>,
    cooccur: BTreeSet<i64>,
    example: Option<(f32, i64, f64)>,
}

/// Face–voice link questions over the whole library. `operator_cluster` = the voice
/// cluster `Voices::suggest_operator` points at (excluded like an enrolled operator).
pub async fn link_questions(
    db: &Db,
    operator_cluster: Option<i64>,
) -> anyhow::Result<Vec<LinkQuestion>> {
    let pool = db.pool();
    let rows = sqlx::query(
        "SELECT e.clip_id, e.kind, e.score, f.cluster_id AS fc, s.voice_cluster_id AS vc, f.t0 AS ft0,
            coalesce(sp.is_operator, 0) AS track_op, coalesce(vp.is_operator, 0) AS cluster_op
         FROM face_voice_evidence e
         JOIN face_tracks f ON f.id = e.face_track_id
         JOIN speaker_tracks s ON s.id = e.speaker_track_id
         JOIN face_clusters k ON k.id = f.cluster_id
         JOIN voice_clusters v ON v.id = s.voice_cluster_id
         LEFT JOIN people sp ON sp.id = s.person_id
         LEFT JOIN people vp ON vp.id = v.person_id
         WHERE k.ignored = 0 AND f.ignored = 0",
    )
    .fetch_all(pool)
    .await?;
    let mut pairs: BTreeMap<(i64, i64), Pair> = BTreeMap::new();
    for r in &rows {
        if r.get::<i64, _>("track_op") == 1 || r.get::<i64, _>("cluster_op") == 1 {
            continue;
        }
        let vc: i64 = r.get("vc");
        if Some(vc) == operator_cluster {
            continue;
        }
        let fc: i64 = r.get("fc");
        let clip: i64 = r.get("clip_id");
        let kind: String = r.get("kind");
        let score: f64 = r.get("score");
        let p = pairs.entry((vc, fc)).or_default();
        p.clips.insert(clip);
        let strength = match kind.as_str() {
            "mic" => {
                p.mic.insert(clip);
                3.0
            }
            "lips" => {
                p.lips.insert(clip);
                2.0
            }
            _ => {
                p.cooccur.insert(clip);
                1.0
            }
        } + score as f32 / 10.0;
        if p.example.is_none_or(|e| strength > e.0) {
            p.example = Some((strength, clip, r.get("ft0")));
        }
    }
    let rejected: BTreeSet<(i64, i64)> = sqlx::query_as::<_, (i64, i64)>(
        "SELECT voice_cluster_id, face_cluster_id FROM link_rejections",
    )
    .fetch_all(pool)
    .await?
    .into_iter()
    .collect();
    let person_of = |sql: &'static str| async move {
        let v: Vec<(i64, Option<i64>, Option<String>)> =
            sqlx::query_as(sql).fetch_all(pool).await?;
        Ok::<_, anyhow::Error>(
            v.into_iter()
                .map(|(c, p, n)| {
                    (
                        c,
                        p.map(|p| PersonName {
                            person_id: p,
                            name: n,
                        }),
                    )
                })
                .collect::<BTreeMap<i64, Option<PersonName>>>(),
        )
    };
    let face_people = person_of(
        "SELECT k.id, k.person_id, p.name FROM face_clusters k LEFT JOIN people p ON p.id = k.person_id",
    )
    .await?;
    let voice_people = person_of(
        "SELECT v.id, v.person_id, p.name FROM voice_clusters v LEFT JOIN people p ON p.id = v.person_id",
    )
    .await?;
    let counts = |p: &Pair| (p.clips.len(), p.mic.union(&p.lips).count());
    // Competition: anything with strong evidence or ≥ 2 clips.
    let serious = |p: &Pair| {
        let (n, s) = counts(p);
        s >= 1 || n >= 2
    };
    let mut out = Vec::new();
    for ((vc, fc), p) in &pairs {
        if rejected.contains(&(*vc, *fc)) {
            continue;
        }
        let fp = face_people.get(fc).cloned().flatten();
        let vp = voice_people.get(vc).cloned().flatten();
        if let (Some(a), Some(b)) = (&fp, &vp)
            && a.person_id == b.person_id
        {
            continue; // already the same person
        }
        let mut competing: Vec<i64> = pairs
            .iter()
            .filter(|((v2, f2), q)| v2 == vc && f2 != fc && serious(q))
            .map(|((_, f2), _)| *f2)
            .collect();
        let voice_rivals: Vec<i64> = pairs
            .iter()
            .filter(|((v2, f2), q)| f2 == fc && v2 != vc && serious(q))
            .map(|((v2, _), _)| *v2)
            .collect();
        let (n, strong) = counts(p);
        let different = matches!((&fp, &vp), (Some(_), Some(_)));
        let state = if n >= MIN_CLIPS && strong >= 1 {
            if competing.is_empty() && voice_rivals.is_empty() && !different {
                "proposed"
            } else {
                "conflict"
            }
        } else {
            "weak"
        };
        let why = match state {
            "proposed" => format!(
                "Seen while this voice speaks in {n} clips ({} by mic, {} by lip movement, {} only together)",
                p.mic.len(),
                p.lips.len(),
                p.cooccur.len()
            ),
            "conflict" if different => {
                "Linked by the footage, but the face and the voice are named as different people"
                    .into()
            }
            "conflict" => format!(
                "This voice also goes with {} other face(s); which one is it?",
                competing.len() + voice_rivals.len()
            ),
            _ => format!("Only {n} clip(s) of evidence, {strong} strong: not enough to ask"),
        };
        competing.extend(voice_rivals.iter().map(|v| -v));
        let (_, ex_clip, ex_t) = p.example.unwrap_or((0.0, 0, 0.0));
        out.push(LinkQuestion {
            voice_cluster_id: *vc,
            face_cluster_id: *fc,
            state,
            clips: n,
            strong_clips: strong,
            mic_clips: p.mic.len(),
            lip_clips: p.lips.len(),
            cooccur_clips: p.cooccur.len(),
            face_person: fp,
            voice_person: vp,
            competing,
            why,
            example_clip: ex_clip,
            example_t: ex_t,
        });
    }
    let rank = |s: &str| match s {
        "proposed" => 0,
        "conflict" => 1,
        _ => 2,
    };
    out.sort_by(|a, b| {
        rank(a.state)
            .cmp(&rank(b.state))
            .then(b.strong_clips.cmp(&a.strong_clips))
            .then(b.clips.cmp(&a.clips))
            .then(a.voice_cluster_id.cmp(&b.voice_cluster_id))
    });
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A face whose mouth moves during `talk` and is still otherwise, sampled at 3 fps.
    fn face(id: i64, t1: f64, talk: &[(f64, f64)]) -> FaceIn {
        let samples = (1..(t1 * 3.0) as usize)
            .map(|k| {
                let t = k as f64 / 3.0;
                let m = if inside(talk, t) {
                    8.0 + (k % 3) as f32
                } else {
                    1.0 + (k % 2) as f32 * 0.5
                };
                (t, m)
            })
            .collect();
        FaceIn {
            id,
            t0: 0.0,
            t1,
            samples,
        }
    }

    #[test]
    fn lips_pick_the_speaker() {
        let a_talks = [(1.0, 4.0), (8.0, 11.0)];
        let b_talks = [(4.5, 7.5)];
        let faces = [face(1, 12.0, &a_talks), face(2, 12.0, &b_talks)];
        let speakers = [
            SpeakerIn {
                id: 10,
                close_mic: false,
                turns: a_talks.to_vec(),
            },
            SpeakerIn {
                id: 20,
                close_mic: false,
                turns: b_talks.to_vec(),
            },
        ];
        let ev = evidence(&faces, &speakers);
        assert!(
            ev.iter()
                .any(|e| e.face_track_id == 1 && e.speaker_track_id == 10 && e.kind == "lips"),
            "{ev:?}"
        );
        assert!(
            ev.iter()
                .any(|e| e.face_track_id == 2 && e.speaker_track_id == 20 && e.kind == "lips")
        );
        assert!(
            !ev.iter()
                .any(|e| e.face_track_id == 1 && e.speaker_track_id == 20)
        );
    }

    #[test]
    fn operator_off_screen_is_only_cooccurrence() {
        // The operator talks; the filmed child's mouth doesn't move with it.
        let faces = [face(1, 12.0, &[])];
        let speakers = [SpeakerIn {
            id: 10,
            close_mic: false,
            turns: vec![(1.0, 5.0), (7.0, 10.0)],
        }];
        let ev = evidence(&faces, &speakers);
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].kind, "cooccur");
        // A DJI Mic voice while the only face on screen talks: the mic wearer.
        let turns = vec![(1.0, 5.0), (7.0, 10.0)];
        let speakers = [SpeakerIn {
            id: 10,
            close_mic: true,
            turns: turns.clone(),
        }];
        assert_eq!(evidence(&[face(1, 12.0, &turns)], &speakers)[0].kind, "mic");
        // The operator wearing the mic while filming someone silent: not the mic wearer.
        assert_eq!(evidence(&faces, &speakers)[0].kind, "cooccur");
        // No face on screen: nothing.
        assert!(evidence(&[], &speakers).is_empty());
    }
}
