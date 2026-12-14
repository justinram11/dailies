//! Cross-clip voice clusters and voice → person links (P4-T4, M5). The voice side of
//! Phase 6: P6-T3 combines what is here with faces, P6-T4 drives it from the People UI.
//!
//! **Clusters.** Every speaker track with an embedding (`diarize`, P4-T3) belongs to at
//! most one `voice_clusters` row of its embedding model. The `voices` stage (per clip,
//! after `diarize`) assigns the clip's tracks **incrementally**: each track joins the
//! cluster whose centroid is most similar if the cosine is ≥ `voices.join_similarity`
//! (`join_short_similarity` for tracks under `min_speech_s`, which never start a cluster),
//! with the clip's tracks kept apart (diarization already decided they are different
//! voices); a long unmatched track starts a new cluster. A merge pass then folds clusters
//! that drifted together (centroids ≥ `merge_similarity`, never in the same clip). When the
//! track count of a model has grown by `recluster_growth` since the last full run, the
//! whole model is re-clustered from scratch in capture order (deterministic) and cluster
//! ids are carried over by member overlap. [`Voices::recluster`] runs that on demand.
//!
//! **People.** A person's voice is a set of confirmed exemplars, `person_voice_refs`, each
//! with its own copy of the embedding and its capture date (tracks are re-made by a
//! `diarize` re-run; refs survive). Naming a cluster turns its tracks into refs; confirming
//! or rejecting a single track adds a positive or negative ref; enrolling the operator adds
//! refs to the `is_operator` person. Every such action is one `audit_log` row and every
//! ref it added carries that row's id, so [`Voices::undo`] removes exactly those refs.
//! Track → person links are always **derived** from the refs ([`Voices::rematch`]): a
//! track's score for a person is its best ref cosine minus a small penalty for refs
//! captured years apart (children's voices change); the best person is assigned only when
//! the score is ≥ `assign_similarity`, `margin` ahead of the next person, not closer to a
//! negative ref, and no louder claim on that person exists in the same clip. Everything
//! ≥ `candidate_similarity` is kept in `voice_candidates` with its evidence, so a question
//! ("is this Priya?") can be asked instead of guessing. A cluster's `person_id` is the
//! person most of its speech is assigned to.
//!
//! **Operator.** The camera operator is the most frequent voice and is rarely on screen.
//! [`Voices::clusters`] reports an [`OperatorHint`] per cluster (share of speech clips,
//! share heard on the built-in mic, how often it is the loudest voice of its clip) and
//! [`Voices::suggest_operator`] proposes one cluster, never assigning it; the user enrols
//! it with [`Voices::enrol_operator`].
//!
//! Every change runs in one `BEGIN IMMEDIATE` transaction under the service's lock (other
//! stages write the same tables concurrently). Re-deriving links rewrites every track's
//! candidates, which is fine for tens of thousands of tracks; P10-T4 can make it
//! incremental.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use dailies_core::config::VoicesConfig;
use dailies_core::db::now_ms;
use dailies_core::{ClipId, Config, Db};
use dailies_jobs::{JobCtx, ResourceClass, Stage};
use serde::Serialize;
use serde_json::{Value, json};
use sqlx::{Row, SqliteConnection};

use crate::sherpa::{cosine, normalize};

pub const VOICES_RECIPE: &str = "voice-v1";
/// Weight of a track in a centroid: its speech, capped (one long monologue must not drown
/// the rest) and floored.
const MAX_WEIGHT_S: f64 = 30.0;
const MIN_WEIGHT_S: f64 = 0.5;
/// Refs taken from one cluster when it is named (spread over time, longest first).
const MAX_REFS_PER_NAMING: usize = 24;
/// Score penalty per year between a track and a ref beyond the first year, capped.
const AGE_PENALTY_PER_YEAR: f32 = 0.02;
const AGE_PENALTY_MAX: f32 = 0.1;
/// A track shorter than this is never assigned to a person (candidates only).
const MIN_ASSIGN_SPEECH_S: f64 = 0.5;
/// How much louder than every other voice of its clip a track must be to count as "the
/// loudest" (operator hint).
const LOUDEST_DB: f64 = 3.0;
const YEAR_MS: f64 = 365.25 * 24.0 * 3600.0 * 1000.0;

/// Who did an audited action (`audit_log.actor`); shared with the curation and colour
/// actions (P8-T3).
pub use dailies_core::audit::Actor;

/// The person a naming action is for.
#[derive(Debug, Clone)]
pub enum PersonTarget {
    New { name: String },
    Existing(i64),
}

/// Thresholds (from `[voices]`).
#[derive(Debug, Clone)]
pub struct VoiceParams {
    pub join: f32,
    pub join_short: f32,
    pub merge: f32,
    pub assign: f32,
    pub candidate: f32,
    pub margin: f32,
    pub min_speech_s: f64,
    pub recluster_growth: f64,
}

impl From<&VoicesConfig> for VoiceParams {
    fn from(c: &VoicesConfig) -> Self {
        Self {
            join: c.join_similarity,
            join_short: c.join_short_similarity,
            merge: c.merge_similarity,
            assign: c.assign_similarity,
            candidate: c.candidate_similarity,
            margin: c.margin,
            min_speech_s: c.min_speech_s,
            recluster_growth: c.recluster_growth,
        }
    }
}

// ---------------------------------------------------------------------------------------
// Pure parts (unit-tested below).

/// Decode a little-endian f32 blob.
pub fn decode(blob: &[u8]) -> Vec<f32> {
    blob.as_chunks::<4>()
        .0
        .iter()
        .map(|b| f32::from_le_bytes(*b))
        .collect()
}

pub fn encode(v: &[f32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_le_bytes()).collect()
}

fn weight(speech_s: f64) -> f32 {
    speech_s.clamp(MIN_WEIGHT_S, MAX_WEIGHT_S) as f32
}

/// The normalised weighted mean of `(embedding, speech_s)`.
pub fn centroid<'a>(members: impl IntoIterator<Item = (&'a [f32], f64)>) -> Option<Vec<f32>> {
    let mut sum: Option<Vec<f32>> = None;
    for (e, s) in members {
        let w = weight(s);
        match &mut sum {
            None => sum = Some(e.iter().map(|x| x * w).collect()),
            Some(acc) if acc.len() == e.len() => {
                for (a, x) in acc.iter_mut().zip(e) {
                    *a += x * w;
                }
            }
            Some(_) => {}
        }
    }
    sum.map(normalize)
}

/// Assign one clip's tracks to clusters: the most similar (track, cluster) pairs first,
/// each cluster taking at most one track of the clip, a pair only above the track's join
/// threshold (`long[i]` picks `join`, else `join_short`). Returns, per track, the cluster
/// index and cosine.
pub fn assign_clip_tracks(
    tracks: &[&[f32]],
    long: &[bool],
    centroids: &[&[f32]],
    p: &VoiceParams,
) -> Vec<Option<(usize, f32)>> {
    let mut pairs: Vec<(f32, usize, usize)> = Vec::new();
    for (i, t) in tracks.iter().enumerate() {
        let th = if long[i] { p.join } else { p.join_short };
        for (k, c) in centroids.iter().enumerate() {
            if c.len() != t.len() {
                continue;
            }
            let s = cosine(t, c);
            if s >= th {
                pairs.push((s, i, k));
            }
        }
    }
    pairs.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
    let mut out = vec![None; tracks.len()];
    let mut taken = vec![false; centroids.len()];
    for (s, i, k) in pairs {
        if out[i].is_none() && !taken[k] {
            out[i] = Some((k, s));
            taken[k] = true;
        }
    }
    out
}

/// A person's voice refs of one model, as used for matching.
#[derive(Debug, Clone)]
pub struct RefVec {
    pub id: i64,
    pub person_id: i64,
    pub negative: bool,
    pub embedding: Vec<f32>,
    pub captured_at: Option<i64>,
}

/// One person's score for a track.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Score {
    pub person_id: i64,
    pub score: f32,
    /// Raw cosine to the best ref, its id, and the years between the two captures.
    pub ref_sim: f32,
    pub best_ref: i64,
    pub age_years: Option<f32>,
    /// Refs of this person at least `assign` similar.
    pub refs_above: usize,
    /// Best cosine to one of this person's negative refs.
    pub negative_sim: Option<f32>,
}

fn age_penalty(a: Option<i64>, b: Option<i64>) -> (f32, Option<f32>) {
    match (a, b) {
        (Some(a), Some(b)) => {
            let years = ((a - b).abs() as f64 / YEAR_MS) as f32;
            (
                ((years - 1.0).max(0.0) * AGE_PENALTY_PER_YEAR).min(AGE_PENALTY_MAX),
                Some((years * 100.0).round() / 100.0),
            )
        }
        _ => (0.0, None),
    }
}

/// Scores of every person with positive refs for one track embedding, best first.
pub fn score_people(
    emb: &[f32],
    captured_at: Option<i64>,
    refs: &[RefVec],
    p: &VoiceParams,
) -> Vec<Score> {
    let mut by: BTreeMap<i64, Score> = BTreeMap::new();
    let mut neg: BTreeMap<i64, f32> = BTreeMap::new();
    for r in refs {
        if r.embedding.len() != emb.len() {
            continue;
        }
        let c = cosine(emb, &r.embedding);
        if r.negative {
            let e = neg.entry(r.person_id).or_insert(f32::MIN);
            *e = e.max(c);
            continue;
        }
        let (pen, years) = age_penalty(captured_at, r.captured_at);
        let s = c - pen;
        let e = by.entry(r.person_id).or_insert(Score {
            person_id: r.person_id,
            score: f32::MIN,
            ref_sim: 0.0,
            best_ref: r.id,
            age_years: None,
            refs_above: 0,
            negative_sim: None,
        });
        if c >= p.assign {
            e.refs_above += 1;
        }
        if s > e.score {
            e.score = s;
            e.ref_sim = c;
            e.best_ref = r.id;
            e.age_years = years;
        }
    }
    let mut v: Vec<Score> = by
        .into_values()
        .map(|mut s| {
            s.negative_sim = neg.get(&s.person_id).copied();
            s.score = (s.score * 1000.0).round() / 1000.0;
            s
        })
        .collect();
    v.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then(a.person_id.cmp(&b.person_id))
    });
    v
}

/// Why a track did or didn't get its best person.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Assigned,
    BelowThreshold,
    Ambiguous,
    Negative,
    TooShort,
    SameClipConflict,
}

/// The decision for a track's best person (before the same-clip rule).
pub fn decide(scores: &[Score], speech_s: f64, p: &VoiceParams) -> Decision {
    let Some(best) = scores.first() else {
        return Decision::BelowThreshold;
    };
    if best.score < p.assign {
        return Decision::BelowThreshold;
    }
    if scores
        .get(1)
        .is_some_and(|s| best.score - s.score < p.margin)
    {
        return Decision::Ambiguous;
    }
    if best.negative_sim.is_some_and(|n| n >= best.ref_sim) {
        return Decision::Negative;
    }
    if speech_s < MIN_ASSIGN_SPEECH_S {
        return Decision::TooShort;
    }
    Decision::Assigned
}

// ---------------------------------------------------------------------------------------
// Public results.

/// What the stage did for one clip.
#[derive(Debug, Clone, Default, Serialize)]
pub struct ClipReport {
    pub tracks: usize,
    pub joined: usize,
    pub new_clusters: usize,
    pub unclustered: usize,
    pub merged: usize,
    pub assigned: usize,
    pub full_recluster: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ReclusterReport {
    pub embedding_model: String,
    pub tracks: usize,
    pub clusters: usize,
    pub unclustered: usize,
    /// Clusters that kept an id from before.
    pub kept_ids: usize,
    pub merges: usize,
    pub seconds: f64,
}

/// A stretch of a clip where a voice speaks (to play a sample).
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct VoiceSample {
    pub clip_id: i64,
    pub speaker_track_id: i64,
    pub t0: f64,
    pub t1: f64,
}

/// Evidence that a cluster is the camera operator (voice side only; P6-T3 adds "never on
/// screen"). `score` = clip_share × (½ + ½ builtin_share) × (½ + ½ loudest_share).
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct OperatorHint {
    /// Share of the clips with speech (this model) the voice is heard in.
    pub clip_share: f64,
    /// Share of its speech recorded on the camera's built-in mic.
    pub builtin_share: f64,
    /// Of its tracks in clips with several voices: share where it is ≥ 3 dB louder than
    /// every other voice (near the camera).
    pub loudest_share: Option<f64>,
    pub median_level_db: Option<f64>,
    pub score: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ClusterSummary {
    pub cluster_id: i64,
    pub embedding_model: String,
    pub tracks: i64,
    pub clips: i64,
    pub speech_s: f64,
    pub first_utc: Option<i64>,
    pub last_utc: Option<i64>,
    pub person_id: Option<i64>,
    pub person_name: Option<String>,
    pub is_operator: bool,
    /// Member tracks assigned to a person.
    pub assigned_tracks: i64,
    /// Share of member tracks heard on a DJI Mic (a two-mic channel or a one-mic clip;
    /// the mic wearer, P6-T3's strongest link evidence).
    pub close_mic_share: f64,
    pub sample: Option<VoiceSample>,
    pub operator: OperatorHint,
}

#[derive(Debug, Clone, Serialize)]
pub struct ClusterMember {
    pub speaker_track_id: i64,
    pub clip_id: i64,
    pub clip_name: String,
    pub local_label: String,
    pub channel: Option<i64>,
    pub setup: Option<String>,
    pub speech_s: f64,
    pub level_db: Option<f64>,
    pub cluster_sim: Option<f64>,
    pub person_id: Option<i64>,
    pub person_conf: Option<f64>,
    pub start_utc: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Candidate {
    pub person_id: i64,
    pub name: Option<String>,
    pub is_operator: bool,
    pub rank: i64,
    pub score: f64,
    pub assigned: bool,
    pub evidence: Value,
}

#[derive(Debug, Clone, Serialize)]
pub struct VoiceRef {
    pub ref_id: i64,
    pub kind: String,
    pub source: String,
    pub embedding_model: String,
    pub clip_id: Option<i64>,
    pub t0: Option<f64>,
    pub t1: Option<f64>,
    pub speech_s: Option<f64>,
    pub captured_at: Option<i64>,
    pub audit_id: Option<i64>,
}

/// A person's voice: refs, the clusters mostly assigned to them, tracks assigned.
#[derive(Debug, Clone, Serialize)]
pub struct PersonVoice {
    pub person_id: i64,
    pub refs: Vec<VoiceRef>,
    pub clusters: Vec<i64>,
    pub tracks: i64,
    pub clips: i64,
    pub speech_s: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct OperatorSuggestion {
    pub cluster_id: i64,
    pub hint: OperatorHint,
    /// The next best cluster's score (the suggestion needs a clear lead).
    pub runner_up: Option<f64>,
}

/// Result of an audited action.
#[derive(Debug, Clone, Serialize)]
pub struct ActionOutcome {
    pub audit_id: i64,
    pub person_id: Option<i64>,
    pub person_created: bool,
    pub refs_added: usize,
    /// Tracks whose person changed through this action (any direction).
    pub tracks_changed: usize,
    /// Tracks assigned to the person afterwards (all clips).
    pub person_tracks: i64,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct RematchReport {
    pub tracks: usize,
    pub assigned: usize,
    pub candidates: usize,
    pub changed: usize,
}

// ---------------------------------------------------------------------------------------
// Rows.

#[derive(Debug, Clone)]
struct TrackRow {
    id: i64,
    clip_id: i64,
    model: String,
    emb: Vec<f32>,
    speech_s: f64,
    channel: Option<i64>,
    setup: Option<String>,
    level_db: Option<f64>,
    start_utc: Option<i64>,
    cluster: Option<i64>,
}

const TRACK_SELECT: &str = "SELECT s.id, s.clip_id, s.embedding_model, s.embedding, s.speech_s,
        s.channel, s.level_db, s.voice_cluster_id, c.start_utc,
        coalesce(a.setup, c.audio_setup) AS setup
     FROM speaker_tracks s JOIN clips c ON c.id = s.clip_id
     LEFT JOIN audio_tracks a ON a.clip_id = s.clip_id
     WHERE s.embedding IS NOT NULL AND s.embedding_model IS NOT NULL";

fn track_row(r: &sqlx::sqlite::SqliteRow) -> TrackRow {
    TrackRow {
        id: r.get("id"),
        clip_id: r.get("clip_id"),
        model: r.get("embedding_model"),
        emb: decode(&r.get::<Vec<u8>, _>("embedding")),
        speech_s: r.get::<Option<f64>, _>("speech_s").unwrap_or(0.0),
        channel: r.get("channel"),
        setup: r.get("setup"),
        level_db: r.get("level_db"),
        start_utc: r.get("start_utc"),
        cluster: r.get("voice_cluster_id"),
    }
}

fn is_close_mic(t: &TrackRow) -> bool {
    t.channel.is_some() || matches!(t.setup.as_deref(), Some("one_mic" | "two_mics"))
}

#[derive(Debug, Clone)]
struct ClusterRow {
    id: i64,
    centroid: Vec<f32>,
}

/// In-memory cluster during a full re-cluster.
struct Work {
    sum: Vec<f32>,
    members: Vec<usize>,
    clips: BTreeSet<i64>,
}

impl Work {
    fn centroid(&self) -> Vec<f32> {
        normalize(self.sum.clone())
    }
    fn add(&mut self, i: usize, t: &TrackRow) {
        let w = weight(t.speech_s);
        for (a, x) in self.sum.iter_mut().zip(&t.emb) {
            *a += x * w;
        }
        self.members.push(i);
        self.clips.insert(t.clip_id);
    }
}

// ---------------------------------------------------------------------------------------

/// The voice clustering and linking service. One per process (its lock serialises every
/// change to clusters and links); shared by the `voices` stage and the People UI / MCP.
pub struct Voices {
    params: VoiceParams,
    /// Serialises every change (the People facade takes it, then the faces lock, for
    /// actions that touch both).
    pub(crate) lock: tokio::sync::Mutex<()>,
}

pub type SharedVoices = Arc<Voices>;

impl Voices {
    pub fn new(config: &VoicesConfig) -> SharedVoices {
        Arc::new(Self {
            params: config.into(),
            lock: tokio::sync::Mutex::new(()),
        })
    }

    pub fn params(&self) -> &VoiceParams {
        &self.params
    }

    // ---- clustering ----

    /// After a clip's speaker tracks were deleted with its footage (D78): recompute the
    /// clusters that lost members (empty ones go) and each cluster's person.
    pub async fn refresh_after_delete(&self, db: &Db) -> anyhow::Result<()> {
        let _g = self.lock.lock().await;
        let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
        refresh_dirty(&mut tx).await?;
        refresh_cluster_people(&mut tx, None).await?;
        tx.commit().await?;
        Ok(())
    }

    /// The stage's work for one clip: assign its tracks (or re-cluster the whole model when
    /// it has grown enough), merge drifted clusters, then match the clip's tracks to people.
    pub async fn process_clip(&self, db: &Db, clip: ClipId) -> anyhow::Result<ClipReport> {
        let _g = self.lock.lock().await;
        let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
        let mut rep = ClipReport::default();
        refresh_dirty(&mut tx).await?;
        let rows = sqlx::query(&format!("{TRACK_SELECT} AND s.clip_id = ?1 ORDER BY s.id"))
            .bind(clip)
            .fetch_all(&mut *tx)
            .await?;
        let tracks: Vec<TrackRow> = rows.iter().map(track_row).collect();
        rep.tracks = tracks.len();
        let models: BTreeSet<String> = tracks.iter().map(|t| t.model.clone()).collect();
        for m in &models {
            if self.needs_full(&mut tx, m).await? {
                self.recluster_model(&mut tx, m).await?;
                rep.full_recluster = true;
                continue;
            }
            let mine: Vec<&TrackRow> = tracks.iter().filter(|t| &t.model == m).collect();
            self.assign_incremental(&mut tx, m, &mine, &mut rep).await?;
        }
        let r = self.rematch_tracks(&mut tx, Some(clip)).await?;
        rep.assigned = r.assigned;
        refresh_cluster_people(&mut tx, None).await?;
        tx.commit().await?;
        Ok(rep)
    }

    async fn needs_full(&self, tx: &mut SqliteConnection, model: &str) -> anyhow::Result<bool> {
        let total: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM speaker_tracks WHERE embedding_model = ?1 AND embedding IS NOT NULL",
        )
        .bind(model)
        .fetch_one(&mut *tx)
        .await?;
        let last: Option<i64> =
            sqlx::query_scalar("SELECT full_tracks FROM voice_state WHERE embedding_model = ?1")
                .bind(model)
                .fetch_optional(&mut *tx)
                .await?;
        // A small library is cheap to redo; after that, once it has grown enough.
        Ok(match last {
            None => total >= 8,
            Some(n) => total >= 8 && total as f64 >= n.max(8) as f64 * self.params.recluster_growth,
        })
    }

    async fn assign_incremental(
        &self,
        tx: &mut SqliteConnection,
        model: &str,
        tracks: &[&TrackRow],
        rep: &mut ClipReport,
    ) -> anyhow::Result<()> {
        // The clip's tracks start unassigned (a re-run, or new tracks).
        let mut touched: BTreeSet<i64> = BTreeSet::new();
        for t in tracks {
            if let Some(c) = t.cluster {
                touched.insert(c);
            }
            sqlx::query(
                "UPDATE speaker_tracks SET voice_cluster_id = NULL, cluster_sim = NULL WHERE id = ?1",
            )
            .bind(t.id)
            .execute(&mut *tx)
            .await?;
        }
        for c in std::mem::take(&mut touched) {
            refresh_cluster(tx, c).await?;
        }
        let clusters = load_clusters(tx, model).await?;
        let embs: Vec<&[f32]> = tracks.iter().map(|t| t.emb.as_slice()).collect();
        let long: Vec<bool> = tracks
            .iter()
            .map(|t| t.speech_s >= self.params.min_speech_s)
            .collect();
        let cents: Vec<&[f32]> = clusters.iter().map(|c| c.centroid.as_slice()).collect();
        let a = assign_clip_tracks(&embs, &long, &cents, &self.params);
        let now = now_ms();
        for (i, t) in tracks.iter().enumerate() {
            let (cid, sim) = match a[i] {
                Some((k, s)) => {
                    rep.joined += 1;
                    (clusters[k].id, s)
                }
                None if long[i] => {
                    rep.new_clusters += 1;
                    let id: i64 = sqlx::query_scalar(
                        "INSERT INTO voice_clusters (embedding_model, centroid, created_at, updated_at)
                         VALUES (?1, ?2, ?3, ?3) RETURNING id",
                    )
                    .bind(model)
                    .bind(encode(&t.emb))
                    .bind(now)
                    .fetch_one(&mut *tx)
                    .await?;
                    (id, 1.0)
                }
                None => {
                    rep.unclustered += 1;
                    continue;
                }
            };
            sqlx::query(
                "UPDATE speaker_tracks SET voice_cluster_id = ?1, cluster_sim = ?2 WHERE id = ?3",
            )
            .bind(cid)
            .bind(r3(sim))
            .bind(t.id)
            .execute(&mut *tx)
            .await?;
            touched.insert(cid);
        }
        for c in &touched {
            refresh_cluster(tx, *c).await?;
        }
        rep.merged += self.merge_pass(tx, model, &touched).await?;
        Ok(())
    }

    /// Merge each touched cluster with any other of the model whose centroid is at least
    /// `merge` similar and that shares no clip with it (most similar pair first, repeat).
    async fn merge_pass(
        &self,
        tx: &mut SqliteConnection,
        model: &str,
        touched: &BTreeSet<i64>,
    ) -> anyhow::Result<usize> {
        let mut merges = 0;
        let mut touched = touched.clone();
        loop {
            let clusters = load_clusters(tx, model).await?;
            let mut best: Option<(f32, i64, i64)> = None;
            for a in clusters.iter().filter(|c| touched.contains(&c.id)) {
                for b in &clusters {
                    if a.id == b.id || a.centroid.len() != b.centroid.len() {
                        continue;
                    }
                    let s = cosine(&a.centroid, &b.centroid);
                    if s >= self.params.merge && best.is_none_or(|x| s > x.0) {
                        if share_clip(tx, a.id, b.id).await? {
                            continue;
                        }
                        best = Some((s, a.id, b.id));
                    }
                }
            }
            let Some((_, a, b)) = best else {
                return Ok(merges);
            };
            let (keep, gone) = keep_of(tx, a, b).await?;
            sqlx::query(
                "UPDATE speaker_tracks SET voice_cluster_id = ?1 WHERE voice_cluster_id = ?2",
            )
            .bind(keep)
            .bind(gone)
            .execute(&mut *tx)
            .await?;
            sqlx::query("DELETE FROM voice_clusters WHERE id = ?1")
                .bind(gone)
                .execute(&mut *tx)
                .await?;
            refresh_cluster(tx, keep).await?;
            refresh_sims(tx, keep).await?;
            touched.remove(&gone);
            touched.insert(keep);
            merges += 1;
        }
    }

    /// Re-cluster every embedding model from scratch (deterministic: capture order), keep
    /// cluster ids where members stay together, then re-derive person links.
    pub async fn recluster(&self, db: &Db) -> anyhow::Result<Vec<ReclusterReport>> {
        let _g = self.lock.lock().await;
        let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
        refresh_dirty(&mut tx).await?;
        let models: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT embedding_model FROM speaker_tracks
             WHERE embedding IS NOT NULL AND embedding_model IS NOT NULL ORDER BY 1",
        )
        .fetch_all(&mut *tx)
        .await?;
        let mut out = Vec::new();
        for m in models {
            out.push(self.recluster_model(&mut tx, &m).await?);
        }
        self.rematch_tracks(&mut tx, None).await?;
        refresh_cluster_people(&mut tx, None).await?;
        tx.commit().await?;
        Ok(out)
    }

    async fn recluster_model(
        &self,
        tx: &mut SqliteConnection,
        model: &str,
    ) -> anyhow::Result<ReclusterReport> {
        let t0 = Instant::now();
        let rows = sqlx::query(&format!(
            "{TRACK_SELECT} AND s.embedding_model = ?1
             ORDER BY c.start_utc IS NULL, c.start_utc, s.clip_id, s.id"
        ))
        .bind(model)
        .fetch_all(&mut *tx)
        .await?;
        let tracks: Vec<TrackRow> = rows.iter().map(track_row).collect();
        let dim = tracks.first().map(|t| t.emb.len()).unwrap_or(0);
        let p = &self.params;
        let mut work: Vec<Work> = Vec::new();
        let mut of: Vec<Option<usize>> = vec![None; tracks.len()];
        // Long tracks first (they may start clusters), then short ones; clip by clip.
        for pass_long in [true, false] {
            let mut i = 0;
            while i < tracks.len() {
                let clip = tracks[i].clip_id;
                let mut j = i;
                while j < tracks.len() && tracks[j].clip_id == clip {
                    j += 1;
                }
                let idx: Vec<usize> = (i..j)
                    .filter(|&k| {
                        tracks[k].emb.len() == dim
                            && (tracks[k].speech_s >= p.min_speech_s) == pass_long
                    })
                    .collect();
                if !idx.is_empty() {
                    let cents: Vec<Vec<f32>> = work.iter().map(Work::centroid).collect();
                    let cref: Vec<&[f32]> = cents.iter().map(|c| c.as_slice()).collect();
                    // Clusters already holding a track of this clip are off limits.
                    let blocked: Vec<bool> = work.iter().map(|w| w.clips.contains(&clip)).collect();
                    let embs: Vec<&[f32]> = idx.iter().map(|&k| tracks[k].emb.as_slice()).collect();
                    let long = vec![pass_long; idx.len()];
                    let open: Vec<&[f32]> = cref
                        .iter()
                        .zip(&blocked)
                        .map(|(c, b)| if *b { &[][..] } else { *c })
                        .collect();
                    let a = assign_clip_tracks(&embs, &long, &open, p);
                    for (n, &k) in idx.iter().enumerate() {
                        match a[n] {
                            Some((c, _)) => {
                                work[c].add(k, &tracks[k]);
                                of[k] = Some(c);
                            }
                            None if pass_long => {
                                let mut w = Work {
                                    sum: vec![0.0; dim],
                                    members: Vec::new(),
                                    clips: BTreeSet::new(),
                                };
                                w.add(k, &tracks[k]);
                                of[k] = Some(work.len());
                                work.push(w);
                            }
                            None => {}
                        }
                    }
                }
                i = j;
            }
        }
        // Merge pass to convergence (most similar pair first, never two clusters sharing a
        // clip).
        let mut merges = 0;
        let mut alive: Vec<bool> = vec![true; work.len()];
        loop {
            let cents: Vec<Vec<f32>> = work.iter().map(Work::centroid).collect();
            let mut best: Option<(f32, usize, usize)> = None;
            for a in 0..work.len() {
                if !alive[a] {
                    continue;
                }
                for b in (a + 1)..work.len() {
                    if !alive[b] || !work[a].clips.is_disjoint(&work[b].clips) {
                        continue;
                    }
                    let s = cosine(&cents[a], &cents[b]);
                    if s >= p.merge && best.is_none_or(|x| s > x.0) {
                        best = Some((s, a, b));
                    }
                }
            }
            let Some((_, a, b)) = best else { break };
            let moved = std::mem::take(&mut work[b].members);
            for k in moved {
                work[a].add(k, &tracks[k]);
                of[k] = Some(a);
            }
            alive[b] = false;
            merges += 1;
        }
        // Carry ids over: biggest member overlap first.
        let mut overlap: BTreeMap<(usize, i64), usize> = BTreeMap::new();
        for (k, t) in tracks.iter().enumerate() {
            if let (Some(c), Some(old)) = (of[k], t.cluster) {
                *overlap.entry((c, old)).or_default() += 1;
            }
        }
        let mut pairs: Vec<(usize, usize, i64)> =
            overlap.into_iter().map(|((c, o), n)| (n, c, o)).collect();
        pairs.sort_by(|a, b| b.0.cmp(&a.0).then(a.2.cmp(&b.2)).then(a.1.cmp(&b.1)));
        let mut id_of: HashMap<usize, i64> = HashMap::new();
        let mut used: BTreeSet<i64> = BTreeSet::new();
        for (_, c, o) in pairs {
            if alive[c] && !id_of.contains_key(&c) && !used.contains(&o) {
                id_of.insert(c, o);
                used.insert(o);
            }
        }
        let kept_ids = id_of.len();
        // Write.
        sqlx::query(
            "UPDATE speaker_tracks SET voice_cluster_id = NULL, cluster_sim = NULL WHERE embedding_model = ?1",
        )
        .bind(model)
        .execute(&mut *tx)
        .await?;
        let old: Vec<i64> =
            sqlx::query_scalar("SELECT id FROM voice_clusters WHERE embedding_model = ?1")
                .bind(model)
                .fetch_all(&mut *tx)
                .await?;
        for o in old {
            if !used.contains(&o) {
                sqlx::query("DELETE FROM voice_clusters WHERE id = ?1")
                    .bind(o)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        let now = now_ms();
        let mut n_clusters = 0;
        for (c, w) in work.iter().enumerate() {
            if !alive[c] || w.members.is_empty() {
                continue;
            }
            n_clusters += 1;
            let cent = w.centroid();
            let id = match id_of.get(&c) {
                Some(&id) => id,
                None => sqlx::query_scalar(
                    "INSERT INTO voice_clusters (embedding_model, centroid, created_at, updated_at)
                         VALUES (?1, ?2, ?3, ?3) RETURNING id",
                )
                .bind(model)
                .bind(encode(&cent))
                .bind(now)
                .fetch_one(&mut *tx)
                .await?,
            };
            for &k in &w.members {
                sqlx::query(
                    "UPDATE speaker_tracks SET voice_cluster_id = ?1, cluster_sim = ?2 WHERE id = ?3",
                )
                .bind(id)
                .bind(r3(cosine(&tracks[k].emb, &cent)))
                .bind(tracks[k].id)
                .execute(&mut *tx)
                .await?;
            }
            refresh_cluster(tx, id).await?;
        }
        sqlx::query(
            "INSERT INTO voice_state (embedding_model, full_at, full_tracks) VALUES (?1, ?2, ?3)
             ON CONFLICT(embedding_model) DO UPDATE SET full_at = excluded.full_at, full_tracks = excluded.full_tracks",
        )
        .bind(model)
        .bind(now)
        .bind(tracks.len() as i64)
        .execute(&mut *tx)
        .await?;
        let unclustered = of.iter().filter(|c| c.is_none()).count();
        Ok(ReclusterReport {
            embedding_model: model.to_owned(),
            tracks: tracks.len(),
            clusters: n_clusters,
            unclustered,
            kept_ids,
            merges,
            seconds: t0.elapsed().as_secs_f64(),
        })
    }

    // ---- people ----

    /// Re-derive every track's person from the voice refs (after a ref change).
    pub async fn rematch(&self, db: &Db) -> anyhow::Result<RematchReport> {
        let _g = self.lock.lock().await;
        let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
        let r = self.rematch_tracks(&mut tx, None).await?;
        refresh_cluster_people(&mut tx, None).await?;
        tx.commit().await?;
        Ok(r)
    }

    /// Match tracks (one clip, or all) against the refs; write person links and
    /// candidates. Links set by something other than voice matching are left alone.
    async fn rematch_tracks(
        &self,
        tx: &mut SqliteConnection,
        clip: Option<ClipId>,
    ) -> anyhow::Result<RematchReport> {
        let p = &self.params;
        let rows = match clip {
            Some(c) => {
                sqlx::query(&format!("{TRACK_SELECT} AND s.clip_id = ?1 ORDER BY s.id"))
                    .bind(c)
                    .fetch_all(&mut *tx)
                    .await?
            }
            None => {
                sqlx::query(&format!("{TRACK_SELECT} ORDER BY s.clip_id, s.id"))
                    .fetch_all(&mut *tx)
                    .await?
            }
        };
        let tracks: Vec<TrackRow> = rows.iter().map(track_row).collect();
        let mut refs: HashMap<String, Vec<RefVec>> = HashMap::new();
        for r in sqlx::query(
            "SELECT id, person_id, kind, embedding, embedding_model, captured_at FROM person_voice_refs",
        )
        .fetch_all(&mut *tx)
        .await?
        {
            refs.entry(r.get("embedding_model")).or_default().push(RefVec {
                id: r.get("id"),
                person_id: r.get("person_id"),
                negative: r.get::<String, _>("kind") == "negative",
                embedding: decode(&r.get::<Vec<u8>, _>("embedding")),
                captured_at: r.get("captured_at"),
            });
        }
        let cluster_person: HashMap<i64, Option<i64>> =
            sqlx::query_as::<_, (i64, Option<i64>)>("SELECT id, person_id FROM voice_clusters")
                .fetch_all(&mut *tx)
                .await?
                .into_iter()
                .collect();
        let none = Vec::new();
        // Per track: scores, decision.
        let mut decided: Vec<(Vec<Score>, Decision)> = tracks
            .iter()
            .map(|t| {
                let s: Vec<Score> =
                    score_people(&t.emb, t.start_utc, refs.get(&t.model).unwrap_or(&none), p)
                        .into_iter()
                        .filter(|s| s.score >= p.candidate)
                        .take(3)
                        .collect();
                let d = decide(&s, t.speech_s, p);
                (s, d)
            })
            .collect();
        // One person per clip: the higher score keeps it.
        let mut claim: HashMap<(i64, i64), usize> = HashMap::new();
        for (k, t) in tracks.iter().enumerate() {
            if decided[k].1 != Decision::Assigned {
                continue;
            }
            let pid = decided[k].0[0].person_id;
            match claim.get(&(t.clip_id, pid)) {
                Some(&o) if decided[o].0[0].score >= decided[k].0[0].score => {
                    decided[k].1 = Decision::SameClipConflict;
                }
                Some(&o) => {
                    decided[o].1 = Decision::SameClipConflict;
                    claim.insert((t.clip_id, pid), k);
                }
                None => {
                    claim.insert((t.clip_id, pid), k);
                }
            }
        }
        let mut rep = RematchReport {
            tracks: tracks.len(),
            ..Default::default()
        };
        for (k, t) in tracks.iter().enumerate() {
            let (scores, d) = &decided[k];
            let before: (Option<i64>, Option<String>) =
                sqlx::query_as("SELECT person_id, person_source FROM speaker_tracks WHERE id = ?1")
                    .bind(t.id)
                    .fetch_one(&mut *tx)
                    .await?;
            sqlx::query("DELETE FROM voice_candidates WHERE speaker_track_id = ?1")
                .bind(t.id)
                .execute(&mut *tx)
                .await?;
            let ours = before.1.as_deref().is_none_or(|s| s == "voice");
            let assigned = (*d == Decision::Assigned).then(|| &scores[0]);
            for (rank, s) in scores.iter().enumerate() {
                let is_assigned = rank == 0 && assigned.is_some() && ours;
                let ev = json!({
                    "source": "voice_refs",
                    "decision": if rank == 0 { json!(d) } else { Value::Null },
                    "ref_sim": r3(s.ref_sim),
                    "best_ref": s.best_ref,
                    "age_years": s.age_years,
                    "refs_above": s.refs_above,
                    "negative_sim": s.negative_sim.map(r3),
                    "margin": scores.get(rank + 1).map(|n| r3(s.score - n.score)),
                    "cluster_id": t.cluster,
                    "cluster_person": t.cluster.and_then(|c| cluster_person.get(&c).copied().flatten()) == Some(s.person_id),
                    "close_mic": is_close_mic(t),
                    "setup": t.setup,
                    "channel": t.channel,
                    "speech_s": t.speech_s,
                });
                sqlx::query(
                    "INSERT INTO voice_candidates (speaker_track_id, person_id, rank, score, assigned, evidence_json)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                )
                .bind(t.id)
                .bind(s.person_id)
                .bind(rank as i64 + 1)
                .bind(s.score as f64)
                .bind(is_assigned as i64)
                .bind(ev.to_string())
                .execute(&mut *tx)
                .await?;
                rep.candidates += 1;
            }
            if !ours {
                continue;
            }
            let after = assigned.map(|s| s.person_id);
            if after != before.0 {
                rep.changed += 1;
            }
            if after.is_some() {
                rep.assigned += 1;
            }
            sqlx::query(
                "UPDATE speaker_tracks SET person_id = ?1, person_conf = ?2, person_source = ?3 WHERE id = ?4",
            )
            .bind(after)
            .bind(assigned.map(|s| s.score as f64))
            .bind(after.map(|_| "voice"))
            .bind(t.id)
            .execute(&mut *tx)
            .await?;
        }
        Ok(rep)
    }

    /// Name a cluster: its tracks (with enough speech; up to 24, spread over time) become
    /// voice refs of the person (created if new), then every track is re-matched. Audited
    /// and undoable.
    pub async fn name_cluster(
        &self,
        db: &Db,
        cluster_id: i64,
        target: PersonTarget,
        actor: Actor,
    ) -> anyhow::Result<ActionOutcome> {
        let _g = self.lock.lock().await;
        let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
        let members = cluster_tracks(&mut tx, cluster_id).await?;
        anyhow::ensure!(
            !members.is_empty(),
            "voice cluster {cluster_id} has no tracks"
        );
        let picked = pick_refs(&members, self.params.min_speech_s, MAX_REFS_PER_NAMING);
        self.add_refs_action(
            &mut tx,
            actor,
            "voice.name_cluster",
            json!({"cluster_id": cluster_id}),
            target,
            false,
            &picked,
            "cluster",
            "positive",
        )
        .await
        .and_then_commit(tx)
        .await
    }

    /// Confirm that one track is this person (a positive ref from it).
    pub async fn confirm_track(
        &self,
        db: &Db,
        track_id: i64,
        target: PersonTarget,
        actor: Actor,
    ) -> anyhow::Result<ActionOutcome> {
        let _g = self.lock.lock().await;
        let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
        let t = one_track(&mut tx, track_id).await?;
        self.add_refs_action(
            &mut tx,
            actor,
            "voice.confirm_track",
            json!({"speaker_track_id": track_id}),
            target,
            false,
            &[t],
            "track",
            "positive",
        )
        .await
        .and_then_commit(tx)
        .await
    }

    /// Say that one track is **not** this person (a negative ref): tracks closer to it than
    /// to any of the person's positive refs are no longer assigned to them.
    pub async fn reject_track(
        &self,
        db: &Db,
        track_id: i64,
        person_id: i64,
        actor: Actor,
    ) -> anyhow::Result<ActionOutcome> {
        let _g = self.lock.lock().await;
        let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
        let t = one_track(&mut tx, track_id).await?;
        self.add_refs_action(
            &mut tx,
            actor,
            "voice.reject_track",
            json!({"speaker_track_id": track_id}),
            PersonTarget::Existing(person_id),
            false,
            &[t],
            "track",
            "negative",
        )
        .await
        .and_then_commit(tx)
        .await
    }

    /// Enrol the camera operator's voice from a cluster or from tracks where only they
    /// speak: refs go to the `is_operator` person (created with `name` if there is none;
    /// an existing person named `target` is marked as the operator).
    pub async fn enrol_operator(
        &self,
        db: &Db,
        from: EnrolSource,
        target: PersonTarget,
        actor: Actor,
    ) -> anyhow::Result<ActionOutcome> {
        let _g = self.lock.lock().await;
        let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
        let tracks = match &from {
            EnrolSource::Cluster(c) => {
                let m = cluster_tracks(&mut tx, *c).await?;
                pick_refs(&m, self.params.min_speech_s, MAX_REFS_PER_NAMING)
            }
            EnrolSource::Tracks(ids) => {
                let mut v = Vec::new();
                for id in ids {
                    v.push(one_track(&mut tx, *id).await?);
                }
                v
            }
        };
        anyhow::ensure!(!tracks.is_empty(), "nothing to enrol");
        let existing: Option<i64> =
            sqlx::query_scalar("SELECT id FROM people WHERE is_operator = 1 ORDER BY id LIMIT 1")
                .fetch_optional(&mut *tx)
                .await?;
        let target = match (existing, target) {
            (Some(op), PersonTarget::New { .. }) => PersonTarget::Existing(op),
            (_, t) => t,
        };
        let what = match &from {
            EnrolSource::Cluster(c) => json!({"cluster_id": c}),
            EnrolSource::Tracks(ids) => json!({"speaker_track_ids": ids}),
        };
        self.add_refs_action(
            &mut tx,
            actor,
            "voice.enrol_operator",
            what,
            target,
            true,
            &tracks,
            "enrol",
            "positive",
        )
        .await
        .and_then_commit(tx)
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn add_refs_action(
        &self,
        tx: &mut SqliteConnection,
        actor: Actor,
        action: &str,
        what: Value,
        target: PersonTarget,
        operator: bool,
        tracks: &[TrackRow],
        source: &str,
        kind: &str,
    ) -> anyhow::Result<ActionOutcome> {
        let before_links = links(tx).await?;
        let now = now_ms();
        let (person_id, created, was_operator) = match target {
            PersonTarget::New { name } => {
                let id: i64 = sqlx::query_scalar(
                    "INSERT INTO people (name, is_operator, created_at) VALUES (?1, ?2, ?3) RETURNING id",
                )
                .bind(name.trim())
                .bind(operator as i64)
                .bind(now)
                .fetch_one(&mut *tx)
                .await?;
                (id, true, false)
            }
            PersonTarget::Existing(id) => {
                let op: Option<bool> =
                    sqlx::query_scalar("SELECT is_operator FROM people WHERE id = ?1")
                        .bind(id)
                        .fetch_optional(&mut *tx)
                        .await?;
                let Some(op) = op else {
                    anyhow::bail!("no person {id}");
                };
                if operator && !op {
                    sqlx::query("UPDATE people SET is_operator = 1 WHERE id = ?1")
                        .bind(id)
                        .execute(&mut *tx)
                        .await?;
                }
                (id, false, op)
            }
        };
        let audit_id: i64 = sqlx::query_scalar(
            "INSERT INTO audit_log (at, actor, action, before_json, after_json) VALUES (?1, ?2, ?3, ?4, '{}') RETURNING id",
        )
        .bind(now)
        .bind(actor.as_str())
        .bind(action)
        .bind(json!({"is_operator": was_operator, "links": before_links}).to_string())
        .fetch_one(&mut *tx)
        .await?;
        let mut ref_ids = Vec::new();
        for t in tracks {
            let (t0, t1) = longest_turn(tx, t.id).await?;
            let id: i64 = sqlx::query_scalar(
                "INSERT INTO person_voice_refs (person_id, kind, source, embedding, embedding_model, speech_s,
                    clip_id, speaker_track_id, t0, t1, captured_at, audit_id, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13) RETURNING id",
            )
            .bind(person_id)
            .bind(kind)
            .bind(source)
            .bind(encode(&t.emb))
            .bind(&t.model)
            .bind(t.speech_s)
            .bind(t.clip_id)
            .bind(t.id)
            .bind(t0)
            .bind(t1)
            .bind(t.start_utc)
            .bind(audit_id)
            .bind(now)
            .fetch_one(&mut *tx)
            .await?;
            ref_ids.push(id);
        }
        self.rematch_tracks(tx, None).await?;
        refresh_cluster_people(tx, None).await?;
        let after_links = links(tx).await?;
        let changed = diff_links(&before_links, &after_links);
        let person_tracks: i64 =
            sqlx::query_scalar("SELECT count(*) FROM speaker_tracks WHERE person_id = ?1")
                .bind(person_id)
                .fetch_one(&mut *tx)
                .await?;
        let mut after = json!({
            "person_id": person_id,
            "person_created": created,
            "operator": operator,
            "kind": kind,
            "refs": ref_ids,
            "tracks_changed": changed.len(),
        });
        if let (Some(o), Some(w)) = (after.as_object_mut(), what.as_object()) {
            o.extend(w.clone());
        }
        sqlx::query("UPDATE audit_log SET after_json = ?1 WHERE id = ?2")
            .bind(after.to_string())
            .bind(audit_id)
            .execute(&mut *tx)
            .await?;
        Ok(ActionOutcome {
            audit_id,
            person_id: Some(person_id),
            person_created: created,
            refs_added: ref_ids.len(),
            tracks_changed: changed.len(),
            person_tracks,
        })
    }

    /// Merge two clusters by hand (the People UI's "merge"): `other`'s tracks move into
    /// `keep`. Undoable while the moved tracks exist.
    pub async fn merge_clusters(
        &self,
        db: &Db,
        keep: i64,
        other: i64,
        actor: Actor,
    ) -> anyhow::Result<ActionOutcome> {
        anyhow::ensure!(keep != other, "a cluster can't be merged with itself");
        let _g = self.lock.lock().await;
        let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
        let model = |id: i64| {
            sqlx::query_scalar::<_, String>(
                "SELECT embedding_model FROM voice_clusters WHERE id = ?1",
            )
            .bind(id)
        };
        let (mk, mo) = (
            model(keep).fetch_optional(&mut *tx).await?,
            model(other).fetch_optional(&mut *tx).await?,
        );
        let (Some(mk), Some(mo)) = (mk, mo) else {
            anyhow::bail!("no such voice cluster");
        };
        anyhow::ensure!(
            mk == mo,
            "clusters of different embedding models can't merge"
        );
        let moved: Vec<i64> = sqlx::query_scalar(
            "SELECT id FROM speaker_tracks WHERE voice_cluster_id = ?1 ORDER BY id",
        )
        .bind(other)
        .fetch_all(&mut *tx)
        .await?;
        let now = now_ms();
        let audit_id: i64 = sqlx::query_scalar(
            "INSERT INTO audit_log (at, actor, action, before_json, after_json) VALUES (?1, ?2, 'voice.merge_clusters', ?3, ?4) RETURNING id",
        )
        .bind(now)
        .bind(actor.as_str())
        .bind(json!({"cluster_id": other, "speaker_track_ids": moved}).to_string())
        .bind(json!({"cluster_id": keep}).to_string())
        .fetch_one(&mut *tx)
        .await?;
        sqlx::query("UPDATE speaker_tracks SET voice_cluster_id = ?1 WHERE voice_cluster_id = ?2")
            .bind(keep)
            .bind(other)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM voice_clusters WHERE id = ?1")
            .bind(other)
            .execute(&mut *tx)
            .await?;
        refresh_cluster(&mut tx, keep).await?;
        refresh_sims(&mut tx, keep).await?;
        self.rematch_tracks(&mut tx, None).await?;
        refresh_cluster_people(&mut tx, None).await?;
        tx.commit().await?;
        Ok(ActionOutcome {
            audit_id,
            person_id: None,
            person_created: false,
            refs_added: 0,
            tracks_changed: moved.len(),
            person_tracks: 0,
        })
    }

    /// Undo one audited voice action: its refs are deleted (a person it created goes too,
    /// if nothing else refers to them; an operator flag it set is cleared), a manual merge
    /// is split again; then every link is re-derived. Recorded as an `undo` audit row.
    pub async fn undo(
        &self,
        db: &Db,
        audit_id: i64,
        actor: Actor,
    ) -> anyhow::Result<ActionOutcome> {
        let _g = self.lock.lock().await;
        let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
        let row: Option<AuditRow> = sqlx::query_as(
            "SELECT action, before_json, after_json, undone_at FROM audit_log WHERE id = ?1",
        )
        .bind(audit_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((action, before, after, undone)) = row else {
            anyhow::bail!("no audit entry {audit_id}");
        };
        anyhow::ensure!(undone.is_none(), "audit entry {audit_id} is already undone");
        let before: Value = before
            .as_deref()
            .map(serde_json::from_str)
            .transpose()?
            .unwrap_or(Value::Null);
        let after: Value = after
            .as_deref()
            .map(serde_json::from_str)
            .transpose()?
            .unwrap_or(Value::Null);
        let before_links = links(&mut tx).await?;
        let mut person_id = None;
        let mut refs_removed = 0;
        match action.as_str() {
            "voice.name_cluster"
            | "voice.confirm_track"
            | "voice.reject_track"
            | "voice.enrol_operator" => {
                let pid = after["person_id"].as_i64();
                person_id = pid;
                refs_removed = sqlx::query("DELETE FROM person_voice_refs WHERE audit_id = ?1")
                    .bind(audit_id)
                    .execute(&mut *tx)
                    .await?
                    .rows_affected() as usize;
                if let Some(pid) = pid {
                    if after["operator"].as_bool() == Some(true)
                        && before["is_operator"].as_bool() == Some(false)
                    {
                        sqlx::query("UPDATE people SET is_operator = 0 WHERE id = ?1")
                            .bind(pid)
                            .execute(&mut *tx)
                            .await?;
                    }
                    if after["person_created"].as_bool() == Some(true) {
                        let used: i64 = sqlx::query_scalar(
                            "SELECT (SELECT count(*) FROM person_voice_refs WHERE person_id = ?1)
                                  + (SELECT count(*) FROM person_face_refs WHERE person_id = ?1)
                                  + (SELECT count(*) FROM face_tracks WHERE person_id = ?1)
                                  + (SELECT count(*) FROM speaker_tracks WHERE person_id = ?1
                                       AND coalesce(person_source, '') != 'voice')",
                        )
                        .bind(pid)
                        .fetch_one(&mut *tx)
                        .await?;
                        if used == 0 {
                            sqlx::query("DELETE FROM people WHERE id = ?1")
                                .bind(pid)
                                .execute(&mut *tx)
                                .await?;
                        }
                    }
                }
            }
            "voice.merge_clusters" => {
                let other = before["cluster_id"].as_i64().unwrap_or_default();
                let keep = after["cluster_id"].as_i64().unwrap_or_default();
                let ids: Vec<i64> = before["speaker_track_ids"]
                    .as_array()
                    .map(|a| a.iter().filter_map(Value::as_i64).collect())
                    .unwrap_or_default();
                let model: Option<String> =
                    sqlx::query_scalar("SELECT embedding_model FROM voice_clusters WHERE id = ?1")
                        .bind(keep)
                        .fetch_optional(&mut *tx)
                        .await?;
                if let Some(model) = model {
                    let free: i64 =
                        sqlx::query_scalar("SELECT count(*) FROM voice_clusters WHERE id = ?1")
                            .bind(other)
                            .fetch_one(&mut *tx)
                            .await?;
                    let now = now_ms();
                    let id: i64 = if free == 0 {
                        sqlx::query_scalar(
                            "INSERT INTO voice_clusters (id, embedding_model, centroid, created_at, updated_at)
                             VALUES (?1, ?2, x'', ?3, ?3) RETURNING id",
                        )
                        .bind(other)
                        .bind(&model)
                        .bind(now)
                        .fetch_one(&mut *tx)
                        .await?
                    } else {
                        sqlx::query_scalar(
                            "INSERT INTO voice_clusters (embedding_model, centroid, created_at, updated_at)
                             VALUES (?1, x'', ?2, ?2) RETURNING id",
                        )
                        .bind(&model)
                        .bind(now)
                        .fetch_one(&mut *tx)
                        .await?
                    };
                    for t in &ids {
                        sqlx::query(
                            "UPDATE speaker_tracks SET voice_cluster_id = ?1 WHERE id = ?2 AND voice_cluster_id = ?3",
                        )
                        .bind(id)
                        .bind(t)
                        .bind(keep)
                        .execute(&mut *tx)
                        .await?;
                    }
                    for c in [keep, id] {
                        refresh_cluster(&mut tx, c).await?;
                        refresh_sims(&mut tx, c).await?;
                    }
                }
            }
            other => anyhow::bail!("audit entry {audit_id} ({other}) is not a voice action"),
        }
        self.rematch_tracks(&mut tx, None).await?;
        refresh_cluster_people(&mut tx, None).await?;
        let after_links = links(&mut tx).await?;
        let changed = diff_links(&before_links, &after_links);
        let now = now_ms();
        let undo_id: i64 = sqlx::query_scalar(
            "INSERT INTO audit_log (at, actor, action, before_json, after_json) VALUES (?1, ?2, 'undo', ?3, ?4) RETURNING id",
        )
        .bind(now)
        .bind(actor.as_str())
        .bind(json!({"audit_id": audit_id, "action": action}).to_string())
        .bind(json!({"refs_removed": refs_removed, "tracks_changed": changed.len()}).to_string())
        .fetch_one(&mut *tx)
        .await?;
        sqlx::query("UPDATE audit_log SET undone_at = ?1, undone_by = ?2 WHERE id = ?3")
            .bind(now)
            .bind(undo_id)
            .bind(audit_id)
            .execute(&mut *tx)
            .await?;
        let person_tracks: i64 = match person_id {
            Some(p) => {
                sqlx::query_scalar("SELECT count(*) FROM speaker_tracks WHERE person_id = ?1")
                    .bind(p)
                    .fetch_one(&mut *tx)
                    .await?
            }
            None => 0,
        };
        tx.commit().await?;
        Ok(ActionOutcome {
            audit_id: undo_id,
            person_id,
            person_created: false,
            refs_added: 0,
            tracks_changed: changed.len(),
            person_tracks,
        })
    }

    // ---- queries (no lock: read-only) ----

    /// Voice clusters, most speech first, with their person, a sample to play and the
    /// operator hint. `min_tracks` hides singletons when > 1.
    pub async fn clusters(&self, db: &Db, min_tracks: i64) -> anyhow::Result<Vec<ClusterSummary>> {
        let pool = db.pool();
        let rows = sqlx::query(
            "SELECT v.id, v.embedding_model, v.tracks, v.clips, v.speech_s, v.first_utc, v.last_utc,
                v.person_id, p.name, coalesce(p.is_operator, 0) AS is_operator
             FROM voice_clusters v LEFT JOIN people p ON p.id = v.person_id
             WHERE v.tracks >= ?1 ORDER BY v.speech_s DESC, v.id",
        )
        .bind(min_tracks)
        .fetch_all(pool)
        .await?;
        let all: Vec<TrackRow> = sqlx::query(TRACK_SELECT)
            .fetch_all(pool)
            .await?
            .iter()
            .map(track_row)
            .collect();
        let assigned: HashMap<i64, Option<i64>> =
            sqlx::query_as::<_, (i64, Option<i64>)>("SELECT id, person_id FROM speaker_tracks")
                .fetch_all(pool)
                .await?
                .into_iter()
                .collect();
        let hints = operator_hints(&all);
        // Clips in Recently deleted are hidden from People (D78).
        let deleted: std::collections::HashSet<i64> =
            sqlx::query_scalar("SELECT id FROM clips WHERE deleted_at IS NOT NULL")
                .fetch_all(pool)
                .await?
                .into_iter()
                .collect();
        let mut out = Vec::new();
        for r in rows {
            let id: i64 = r.get("id");
            let members: Vec<&TrackRow> = all
                .iter()
                .filter(|t| t.cluster == Some(id) && !deleted.contains(&t.clip_id))
                .collect();
            if members.is_empty() && r.get::<i64, _>("tracks") > 0 {
                continue;
            }
            let person: Option<i64> = r.get("person_id");
            let close = members.iter().filter(|t| is_close_mic(t)).count();
            let best = members
                .iter()
                .max_by(|a, b| a.speech_s.total_cmp(&b.speech_s).then(b.id.cmp(&a.id)));
            let sample = match best {
                Some(t) => {
                    let (t0, t1) = longest_turn_pool(db, t.id).await?;
                    t0.zip(t1).map(|(t0, t1)| VoiceSample {
                        clip_id: t.clip_id,
                        speaker_track_id: t.id,
                        t0,
                        t1,
                    })
                }
                None => None,
            };
            out.push(ClusterSummary {
                cluster_id: id,
                embedding_model: r.get("embedding_model"),
                tracks: r.get("tracks"),
                clips: r.get("clips"),
                speech_s: r.get("speech_s"),
                first_utc: r.get("first_utc"),
                last_utc: r.get("last_utc"),
                person_id: person,
                person_name: r.get("name"),
                is_operator: r.get::<i64, _>("is_operator") == 1,
                assigned_tracks: members
                    .iter()
                    .filter(|t| assigned.get(&t.id).copied().flatten().is_some())
                    .count() as i64,
                close_mic_share: if members.is_empty() {
                    0.0
                } else {
                    r3f(close as f64 / members.len() as f64)
                },
                sample,
                operator: hints.get(&id).cloned().unwrap_or_default(),
            });
        }
        Ok(out)
    }

    pub async fn cluster_members(
        &self,
        db: &Db,
        cluster_id: i64,
    ) -> anyhow::Result<Vec<ClusterMember>> {
        let rows = sqlx::query(
            "SELECT s.id, s.clip_id, c.original_name, s.local_label, s.channel,
                coalesce(a.setup, c.audio_setup) AS setup, coalesce(s.speech_s, 0) AS speech_s,
                s.level_db, s.cluster_sim, s.person_id, s.person_conf, c.start_utc
             FROM speaker_tracks s JOIN clips c ON c.id = s.clip_id
             LEFT JOIN audio_tracks a ON a.clip_id = s.clip_id
             WHERE s.voice_cluster_id = ?1 AND c.deleted_at IS NULL
             ORDER BY c.start_utc, s.clip_id, s.id",
        )
        .bind(cluster_id)
        .fetch_all(db.pool())
        .await?;
        Ok(rows
            .iter()
            .map(|r| ClusterMember {
                speaker_track_id: r.get("id"),
                clip_id: r.get("clip_id"),
                clip_name: r.get("original_name"),
                local_label: r.get("local_label"),
                channel: r.get("channel"),
                setup: r.get("setup"),
                speech_s: r.get("speech_s"),
                level_db: r.get("level_db"),
                cluster_sim: r.get("cluster_sim"),
                person_id: r.get("person_id"),
                person_conf: r.get("person_conf"),
                start_utc: r.get("start_utc"),
            })
            .collect())
    }

    /// The people a track might be (best first), with scores and evidence; `assigned`
    /// marks the one it is linked to.
    pub async fn candidates(&self, db: &Db, track_id: i64) -> anyhow::Result<Vec<Candidate>> {
        let rows = sqlx::query(
            "SELECT v.person_id, p.name, p.is_operator, v.rank, v.score, v.assigned, v.evidence_json
             FROM voice_candidates v JOIN people p ON p.id = v.person_id
             WHERE v.speaker_track_id = ?1 ORDER BY v.rank",
        )
        .bind(track_id)
        .fetch_all(db.pool())
        .await?;
        Ok(rows
            .iter()
            .map(|r| Candidate {
                person_id: r.get("person_id"),
                name: r.get("name"),
                is_operator: r.get::<i64, _>("is_operator") == 1,
                rank: r.get("rank"),
                score: r3f(r.get("score")),
                assigned: r.get::<i64, _>("assigned") == 1,
                evidence: r
                    .get::<Option<String>, _>("evidence_json")
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or(Value::Null),
            })
            .collect())
    }

    pub async fn person_voice(&self, db: &Db, person_id: i64) -> anyhow::Result<PersonVoice> {
        let pool = db.pool();
        let refs = sqlx::query(
            "SELECT id, kind, source, embedding_model, clip_id, t0, t1, speech_s, captured_at, audit_id
             FROM person_voice_refs WHERE person_id = ?1 ORDER BY captured_at, id",
        )
        .bind(person_id)
        .fetch_all(pool)
        .await?
        .iter()
        .map(|r| VoiceRef {
            ref_id: r.get("id"),
            kind: r.get("kind"),
            source: r.get("source"),
            embedding_model: r.get("embedding_model"),
            clip_id: r.get("clip_id"),
            t0: r.get("t0"),
            t1: r.get("t1"),
            speech_s: r.get("speech_s"),
            captured_at: r.get("captured_at"),
            audit_id: r.get("audit_id"),
        })
        .collect();
        let clusters: Vec<i64> =
            sqlx::query_scalar("SELECT id FROM voice_clusters WHERE person_id = ?1 ORDER BY id")
                .bind(person_id)
                .fetch_all(pool)
                .await?;
        let (tracks, clips, speech): (i64, i64, Option<f64>) = sqlx::query_as(
            "SELECT count(*), count(DISTINCT clip_id), sum(speech_s) FROM speaker_tracks WHERE person_id = ?1",
        )
        .bind(person_id)
        .fetch_one(pool)
        .await?;
        Ok(PersonVoice {
            person_id,
            refs,
            clusters,
            tracks,
            clips,
            speech_s: speech.unwrap_or(0.0),
        })
    }

    /// The cluster most likely to be the camera operator, if one stands out (heard in at
    /// least 3 clips and 30 % of the clips with speech, score 1.25× the next), and no
    /// operator is enrolled yet. Never assigned automatically.
    pub async fn suggest_operator(&self, db: &Db) -> anyhow::Result<Option<OperatorSuggestion>> {
        let enrolled: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM people p WHERE p.is_operator = 1
               AND EXISTS (SELECT 1 FROM person_voice_refs r WHERE r.person_id = p.id)",
        )
        .fetch_one(db.pool())
        .await?;
        if enrolled > 0 {
            return Ok(None);
        }
        let cl = self.clusters(db, 1).await?;
        let mut v: Vec<&ClusterSummary> = cl.iter().collect();
        v.sort_by(|a, b| {
            b.operator
                .score
                .total_cmp(&a.operator.score)
                .then(a.cluster_id.cmp(&b.cluster_id))
        });
        let Some(best) = v.first() else {
            return Ok(None);
        };
        let runner = v.get(1).map(|c| c.operator.score);
        let ok = best.clips >= 3
            && best.operator.clip_share >= 0.3
            && runner.is_none_or(|r| best.operator.score >= 1.25 * r);
        Ok(ok.then(|| OperatorSuggestion {
            cluster_id: best.cluster_id,
            hint: best.operator.clone(),
            runner_up: runner,
        }))
    }
}

/// Where an operator enrolment takes its voice from.
#[derive(Debug, Clone)]
pub enum EnrolSource {
    Cluster(i64),
    Tracks(Vec<i64>),
}

trait CommitExt {
    async fn and_then_commit(
        self,
        tx: sqlx::Transaction<'static, sqlx::Sqlite>,
    ) -> anyhow::Result<ActionOutcome>;
}

impl CommitExt for anyhow::Result<ActionOutcome> {
    async fn and_then_commit(
        self,
        tx: sqlx::Transaction<'static, sqlx::Sqlite>,
    ) -> anyhow::Result<ActionOutcome> {
        let v = self?;
        tx.commit().await?;
        Ok(v)
    }
}

// ---------------------------------------------------------------------------------------
// DB helpers.

/// action, before_json, after_json, undone_at
type AuditRow = (String, Option<String>, Option<String>, Option<i64>);
/// embedding, speech_s, clip_id, start_utc
type MemberRow = (Vec<u8>, Option<f64>, i64, Option<i64>);

fn r3(x: f32) -> f64 {
    (x as f64 * 1000.0).round() / 1000.0
}
fn r3f(x: f64) -> f64 {
    (x * 1000.0).round() / 1000.0
}

async fn load_clusters(tx: &mut SqliteConnection, model: &str) -> anyhow::Result<Vec<ClusterRow>> {
    Ok(sqlx::query_as::<_, (i64, Vec<u8>)>(
        "SELECT id, centroid FROM voice_clusters WHERE embedding_model = ?1 AND tracks > 0 ORDER BY id",
    )
    .bind(model)
    .fetch_all(&mut *tx)
    .await?
    .into_iter()
    .map(|(id, c)| ClusterRow { id, centroid: decode(&c) })
    .collect())
}

/// Recompute a cluster's centroid and counts from its members; drop it when empty.
async fn refresh_cluster(tx: &mut SqliteConnection, id: i64) -> anyhow::Result<()> {
    let rows: Vec<MemberRow> = sqlx::query_as(
        "SELECT s.embedding, s.speech_s, s.clip_id, c.start_utc FROM speaker_tracks s
         JOIN clips c ON c.id = s.clip_id WHERE s.voice_cluster_id = ?1 AND s.embedding IS NOT NULL",
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await?;
    if rows.is_empty() {
        sqlx::query(
            "UPDATE speaker_tracks SET voice_cluster_id = NULL WHERE voice_cluster_id = ?1",
        )
        .bind(id)
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM voice_clusters WHERE id = ?1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        return Ok(());
    }
    let embs: Vec<(Vec<f32>, f64)> = rows
        .iter()
        .map(|r| (decode(&r.0), r.1.unwrap_or(0.0)))
        .collect();
    let c = centroid(embs.iter().map(|(e, s)| (e.as_slice(), *s))).unwrap_or_default();
    let clips: BTreeSet<i64> = rows.iter().map(|r| r.2).collect();
    let speech: f64 = rows.iter().map(|r| r.1.unwrap_or(0.0)).sum();
    let first = rows.iter().filter_map(|r| r.3).min();
    let last = rows.iter().filter_map(|r| r.3).max();
    sqlx::query(
        "UPDATE voice_clusters SET centroid = ?1, tracks = ?2, clips = ?3, speech_s = ?4,
            first_utc = ?5, last_utc = ?6, updated_at = ?7 WHERE id = ?8",
    )
    .bind(encode(&c))
    .bind(rows.len() as i64)
    .bind(clips.len() as i64)
    .bind(r3f(speech))
    .bind(first)
    .bind(last)
    .bind(now_ms())
    .bind(id)
    .execute(&mut *tx)
    .await?;
    Ok(())
}

/// Members' cosine to the (new) centroid.
async fn refresh_sims(tx: &mut SqliteConnection, id: i64) -> anyhow::Result<()> {
    let c: Option<Vec<u8>> =
        sqlx::query_scalar("SELECT centroid FROM voice_clusters WHERE id = ?1")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some(c) = c.map(|b| decode(&b)) else {
        return Ok(());
    };
    let rows: Vec<(i64, Vec<u8>)> =
        sqlx::query_as("SELECT id, embedding FROM speaker_tracks WHERE voice_cluster_id = ?1")
            .bind(id)
            .fetch_all(&mut *tx)
            .await?;
    for (t, e) in rows {
        sqlx::query("UPDATE speaker_tracks SET cluster_sim = ?1 WHERE id = ?2")
            .bind(r3(cosine(&decode(&e), &c)))
            .bind(t)
            .execute(&mut *tx)
            .await?;
    }
    Ok(())
}

/// Clusters whose stored member count is stale (a clip's tracks were re-made by `diarize`
/// or deleted with the clip) get their centroid and counts recomputed.
async fn refresh_dirty(tx: &mut SqliteConnection) -> anyhow::Result<()> {
    let dirty: Vec<i64> = sqlx::query_scalar(
        "SELECT v.id FROM voice_clusters v
         WHERE v.tracks != (SELECT count(*) FROM speaker_tracks s WHERE s.voice_cluster_id = v.id)",
    )
    .fetch_all(&mut *tx)
    .await?;
    for id in dirty {
        refresh_cluster(tx, id).await?;
    }
    Ok(())
}

async fn share_clip(tx: &mut SqliteConnection, a: i64, b: i64) -> anyhow::Result<bool> {
    let n: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM speaker_tracks x JOIN speaker_tracks y ON y.clip_id = x.clip_id
         WHERE x.voice_cluster_id = ?1 AND y.voice_cluster_id = ?2",
    )
    .bind(a)
    .bind(b)
    .fetch_one(&mut *tx)
    .await?;
    Ok(n > 0)
}

/// Which of two clusters survives a merge: the bigger (by tracks), else the older.
async fn keep_of(tx: &mut SqliteConnection, a: i64, b: i64) -> anyhow::Result<(i64, i64)> {
    let n = |id: i64| {
        sqlx::query_scalar::<_, i64>("SELECT tracks FROM voice_clusters WHERE id = ?1").bind(id)
    };
    let (na, nb) = (
        n(a).fetch_one(&mut *tx).await?,
        n(b).fetch_one(&mut *tx).await?,
    );
    Ok(if na > nb || (na == nb && a < b) {
        (a, b)
    } else {
        (b, a)
    })
}

/// Each cluster's person: who most of its speech is assigned to (≥ half), else none.
async fn refresh_cluster_people(
    tx: &mut SqliteConnection,
    only: Option<&[i64]>,
) -> anyhow::Result<()> {
    let rows: Vec<(i64, Option<i64>, f64)> = sqlx::query_as(
        "SELECT voice_cluster_id, person_id, coalesce(sum(speech_s), 0) FROM speaker_tracks
         WHERE voice_cluster_id IS NOT NULL GROUP BY voice_cluster_id, person_id",
    )
    .fetch_all(&mut *tx)
    .await?;
    let mut by: BTreeMap<i64, (f64, Option<(i64, f64)>)> = BTreeMap::new();
    for (c, p, s) in rows {
        let e = by.entry(c).or_insert((0.0, None));
        e.0 += s;
        if let Some(p) = p
            && e.1.is_none_or(|b| s > b.1)
        {
            e.1 = Some((p, s));
        }
    }
    let ids: Vec<i64> = sqlx::query_scalar("SELECT id FROM voice_clusters")
        .fetch_all(&mut *tx)
        .await?;
    for id in ids {
        if only.is_some_and(|o| !o.contains(&id)) {
            continue;
        }
        let person = by
            .get(&id)
            .and_then(|(total, best)| best.filter(|b| b.1 >= 0.5 * total.max(1e-9)).map(|b| b.0));
        sqlx::query(
            "UPDATE voice_clusters SET person_id = ?1 WHERE id = ?2 AND person_id IS NOT ?1",
        )
        .bind(person)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    }
    Ok(())
}

async fn cluster_tracks(tx: &mut SqliteConnection, cluster: i64) -> anyhow::Result<Vec<TrackRow>> {
    Ok(sqlx::query(&format!(
        "{TRACK_SELECT} AND s.voice_cluster_id = ?1 ORDER BY s.id"
    ))
    .bind(cluster)
    .fetch_all(&mut *tx)
    .await?
    .iter()
    .map(track_row)
    .collect())
}

async fn one_track(tx: &mut SqliteConnection, id: i64) -> anyhow::Result<TrackRow> {
    sqlx::query(&format!("{TRACK_SELECT} AND s.id = ?1"))
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .map(|r| track_row(&r))
        .ok_or_else(|| anyhow::anyhow!("no speaker track {id} with a voice embedding"))
}

/// Up to `max` tracks with enough speech, spread over capture time: the time range is cut
/// into `max` slices and each slice gives its longest track; leftover slots go to the
/// longest remaining tracks. With no track long enough, the longest one.
fn pick_refs(members: &[TrackRow], min_speech_s: f64, max: usize) -> Vec<TrackRow> {
    let mut long: Vec<&TrackRow> = members
        .iter()
        .filter(|t| t.speech_s >= min_speech_s)
        .collect();
    if long.is_empty() {
        return members
            .iter()
            .max_by(|a, b| a.speech_s.total_cmp(&b.speech_s))
            .cloned()
            .into_iter()
            .collect();
    }
    if long.len() <= max {
        return long.into_iter().cloned().collect();
    }
    long.sort_by_key(|t| (t.start_utc.unwrap_or(0), t.id));
    let mut picked: BTreeSet<usize> = BTreeSet::new();
    let n = long.len();
    for s in 0..max {
        let (a, b) = (s * n / max, ((s + 1) * n / max).max(s * n / max + 1));
        if let Some(k) =
            (a..b.min(n)).max_by(|&x, &y| long[x].speech_s.total_cmp(&long[y].speech_s))
        {
            picked.insert(k);
        }
    }
    picked.into_iter().map(|k| long[k].clone()).collect()
}

async fn longest_turn(
    tx: &mut SqliteConnection,
    track: i64,
) -> anyhow::Result<(Option<f64>, Option<f64>)> {
    Ok(sqlx::query_as::<_, (f64, f64)>(
        "SELECT t0, t1 FROM speaker_turns WHERE speaker_track_id = ?1 ORDER BY t1 - t0 DESC, t0 LIMIT 1",
    )
    .bind(track)
    .fetch_optional(&mut *tx)
    .await?
    .map(|(a, b)| (Some(a), Some(b)))
    .unwrap_or((None, None)))
}

async fn longest_turn_pool(db: &Db, track: i64) -> anyhow::Result<(Option<f64>, Option<f64>)> {
    let mut c = db.pool().acquire().await?;
    longest_turn(&mut c, track).await
}

/// Every track's person (for audit before/after and change counts).
async fn links(tx: &mut SqliteConnection) -> anyhow::Result<Vec<(i64, i64)>> {
    Ok(sqlx::query_as(
        "SELECT id, person_id FROM speaker_tracks WHERE person_id IS NOT NULL ORDER BY id",
    )
    .fetch_all(&mut *tx)
    .await?)
}

fn diff_links(a: &[(i64, i64)], b: &[(i64, i64)]) -> Vec<i64> {
    let (ma, mb): (HashMap<i64, i64>, HashMap<i64, i64>) =
        (a.iter().copied().collect(), b.iter().copied().collect());
    let ids: BTreeSet<i64> = ma.keys().chain(mb.keys()).copied().collect();
    ids.into_iter().filter(|i| ma.get(i) != mb.get(i)).collect()
}

/// Operator hints for every cluster (see [`OperatorHint`]).
fn operator_hints(all: &[TrackRow]) -> HashMap<i64, OperatorHint> {
    let mut by_clip: BTreeMap<i64, Vec<&TrackRow>> = BTreeMap::new();
    for t in all {
        by_clip.entry(t.clip_id).or_default().push(t);
    }
    let speech_clips: BTreeMap<&str, usize> = {
        let mut m: BTreeMap<&str, BTreeSet<i64>> = BTreeMap::new();
        for t in all {
            m.entry(t.model.as_str()).or_default().insert(t.clip_id);
        }
        m.into_iter().map(|(k, v)| (k, v.len())).collect()
    };
    let mut by_cluster: BTreeMap<i64, Vec<&TrackRow>> = BTreeMap::new();
    for t in all {
        if let Some(c) = t.cluster {
            by_cluster.entry(c).or_default().push(t);
        }
    }
    let mut out = HashMap::new();
    for (c, members) in by_cluster {
        let n_clips: BTreeSet<i64> = members.iter().map(|t| t.clip_id).collect();
        let total_clips = speech_clips
            .get(members[0].model.as_str())
            .copied()
            .unwrap_or(1)
            .max(1);
        let clip_share = n_clips.len() as f64 / total_clips as f64;
        let speech: f64 = members.iter().map(|t| t.speech_s).sum();
        let builtin: f64 = members
            .iter()
            .filter(|t| t.setup.as_deref() == Some("builtin"))
            .map(|t| t.speech_s)
            .sum();
        let builtin_share = if speech > 0.0 {
            (builtin / speech).max(0.0)
        } else {
            0.0
        };
        let (mut multi, mut loudest) = (0usize, 0usize);
        for t in &members {
            let others: Vec<&&TrackRow> = by_clip[&t.clip_id]
                .iter()
                .filter(|o| o.id != t.id)
                .collect();
            if others.is_empty() {
                continue;
            }
            if let Some(l) = t.level_db {
                multi += 1;
                if others
                    .iter()
                    .all(|o| o.level_db.is_none_or(|ol| l >= ol + LOUDEST_DB))
                {
                    loudest += 1;
                }
            }
        }
        let loudest_share = (multi > 0).then(|| loudest as f64 / multi as f64);
        let mut levels: Vec<f64> = members.iter().filter_map(|t| t.level_db).collect();
        levels.sort_by(f64::total_cmp);
        let median = (!levels.is_empty()).then(|| levels[levels.len() / 2]);
        let score =
            clip_share * (0.5 + 0.5 * builtin_share) * (0.5 + 0.5 * loudest_share.unwrap_or(0.0));
        out.insert(
            c,
            OperatorHint {
                clip_share: r3f(clip_share),
                builtin_share: r3f(builtin_share),
                loudest_share: loudest_share.map(r3f),
                median_level_db: median,
                score: r3f(score),
            },
        );
    }
    out
}

// ---------------------------------------------------------------------------------------
// The stage.

/// The `voices` stage (per clip, after `diarize`): [`Voices::process_clip`].
pub struct VoicesStage {
    voices: SharedVoices,
    version: String,
    available: bool,
}

impl VoicesStage {
    /// `diarize_available`: the stage only applies where `diarize` does (D41).
    pub fn new(config: &Config, voices: SharedVoices, diarize_available: bool) -> Self {
        let v = &config.voices;
        Self {
            version: format!(
                "{VOICES_RECIPE}+j{}+js{}+m{}+a{}+c{}+g{}+s{}",
                v.join_similarity,
                v.join_short_similarity,
                v.merge_similarity,
                v.assign_similarity,
                v.candidate_similarity,
                v.margin,
                v.min_speech_s
            ),
            voices,
            available: v.enabled && diarize_available,
        }
    }
}

#[async_trait]
impl Stage for VoicesStage {
    fn name(&self) -> &'static str {
        dailies_core::stage_names::VOICES
    }
    fn version(&self) -> String {
        self.version.clone()
    }
    fn deps(&self) -> &'static [&'static str] {
        &[dailies_core::stage_names::DIARIZE]
    }
    fn resource_class(&self) -> ResourceClass {
        ResourceClass::Cpu
    }
    fn applies_to(&self, _source_profile: &str) -> bool {
        self.available
    }
    fn max_attempts(&self) -> i64 {
        3
    }
    async fn run(&self, ctx: &JobCtx) -> anyhow::Result<()> {
        let t = Instant::now();
        let r = self.voices.process_clip(&ctx.db, ctx.clip_id).await?;
        tracing::info!(
            clip = ctx.clip_id,
            tracks = r.tracks,
            joined = r.joined,
            new = r.new_clusters,
            merged = r.merged,
            assigned = r.assigned,
            full = r.full_recluster,
            seconds = t.elapsed().as_secs_f64(),
            "voices"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p() -> VoiceParams {
        (&VoicesConfig::default()).into()
    }

    fn v(x: &[f32]) -> Vec<f32> {
        normalize(x.to_vec())
    }

    #[test]
    fn clip_tracks_take_distinct_clusters() {
        let a = v(&[1.0, 0.0, 0.0]);
        let b = v(&[0.9, 0.3, 0.0]);
        let c1 = v(&[1.0, 0.05, 0.0]);
        let c2 = v(&[0.0, 0.0, 1.0]);
        // Both tracks are closest to c1; only the closer one gets it.
        let r = assign_clip_tracks(&[&a, &b], &[true, true], &[&c1, &c2], &p());
        assert_eq!(r[0].map(|x| x.0), Some(0));
        assert_eq!(r[1], None, "b would need c1 too");
        // A short track needs the higher threshold.
        let weak = v(&[0.55, 0.0, 0.835]);
        let r = assign_clip_tracks(&[&weak], &[false], &[&c1, &c2], &p());
        assert_eq!(r[0].map(|x| x.0), Some(1), "{r:?}");
        let r = assign_clip_tracks(&[&v(&[0.6, 0.0, 0.8])], &[false], &[&c1], &p());
        assert_eq!(r[0], None);
    }

    #[test]
    fn centroids_weight_by_capped_speech() {
        let a = v(&[1.0, 0.0]);
        let b = v(&[0.0, 1.0]);
        let c = centroid([(a.as_slice(), 300.0), (b.as_slice(), 30.0)]).unwrap();
        assert!((c[0] - c[1]).abs() < 1e-6, "long monologue capped: {c:?}");
    }

    fn rv(id: i64, person: i64, neg: bool, e: &[f32], at: Option<i64>) -> RefVec {
        RefVec {
            id,
            person_id: person,
            negative: neg,
            embedding: v(e),
            captured_at: at,
        }
    }

    #[test]
    fn people_are_assigned_only_above_threshold_and_margin() {
        let pp = p();
        let refs = vec![
            rv(1, 10, false, &[1.0, 0.0, 0.0], None),
            rv(2, 20, false, &[0.0, 1.0, 0.0], None),
        ];
        let t = v(&[0.9, 0.2, 0.0]);
        let s = score_people(&t, None, &refs, &pp);
        assert_eq!(s[0].person_id, 10);
        assert_eq!(decide(&s, 5.0, &pp), Decision::Assigned);
        // Below the threshold: a candidate at most.
        let t = v(&[0.5, 0.3, 0.8]);
        let s = score_people(&t, None, &refs, &pp);
        assert_eq!(decide(&s, 5.0, &pp), Decision::BelowThreshold);
        // Between two people: ambiguous.
        let t = v(&[0.7, 0.69, 0.0]);
        let s = score_people(&t, None, &refs, &pp);
        assert_eq!(decide(&s, 5.0, &pp), Decision::Ambiguous);
        // Too short.
        let t = v(&[1.0, 0.0, 0.0]);
        let s = score_people(&t, None, &refs, &pp);
        assert_eq!(decide(&s, 0.3, &pp), Decision::TooShort);
        // A negative ref closer than the positives blocks.
        let mut refs2 = refs.clone();
        refs2.push(rv(3, 10, true, &[0.8, 0.0, 0.6], None));
        let t = v(&[0.8, 0.0, 0.55]);
        let s = score_people(&t, None, &refs2, &pp);
        assert_eq!(s[0].person_id, 10);
        assert_eq!(decide(&s, 5.0, &pp), Decision::Negative, "{s:?}");
    }

    #[test]
    fn older_refs_count_a_little_less() {
        let pp = p();
        let y = YEAR_MS as i64;
        let refs = vec![
            rv(1, 10, false, &[1.0, 0.1, 0.0], Some(0)),
            rv(2, 10, false, &[1.0, 0.0, 0.1], Some(6 * y)),
        ];
        // Equally similar to both: the ref captured near the track wins.
        let t = v(&[1.0, 0.05, 0.05]);
        let s = score_people(&t, Some(6 * y), &refs, &pp);
        assert_eq!(s[0].best_ref, 2);
        let s0 = score_people(&t, Some(0), &refs, &pp);
        assert_eq!(s0[0].best_ref, 1);
        // The penalty is capped.
        let (pen, yrs) = age_penalty(Some(0), Some(20 * y));
        assert!((pen - AGE_PENALTY_MAX).abs() < 1e-6 && yrs.unwrap() > 19.0);
    }

    #[test]
    fn refs_are_spread_over_time() {
        let mk = |id: i64, at: i64, s: f64| TrackRow {
            id,
            clip_id: id,
            model: "m".into(),
            emb: vec![1.0],
            speech_s: s,
            channel: None,
            setup: None,
            level_db: None,
            start_utc: Some(at),
            cluster: None,
        };
        let ms: Vec<TrackRow> = (0..10)
            .map(|i| mk(i, i * 100, 3.0 + (i % 3) as f64))
            .collect();
        let p = pick_refs(&ms, 2.0, 3);
        assert_eq!(p.len(), 3);
        let at: Vec<i64> = p.iter().map(|t| t.start_utc.unwrap()).collect();
        assert!(at[0] < 400 && at[2] >= 600, "{at:?}");
        // Nothing long enough: the longest one.
        let short: Vec<TrackRow> = vec![mk(1, 0, 0.5), mk(2, 0, 1.0)];
        assert_eq!(pick_refs(&short, 2.0, 3)[0].id, 2);
    }

    #[test]
    fn operator_hint_prefers_the_loud_frequent_builtin_voice() {
        let mk = |id: i64, clip: i64, cl: i64, setup: &str, lvl: f64| TrackRow {
            id,
            clip_id: clip,
            model: "m".into(),
            emb: vec![1.0],
            speech_s: 5.0,
            channel: None,
            setup: Some(setup.into()),
            level_db: Some(lvl),
            start_utc: None,
            cluster: Some(cl),
        };
        let all = vec![
            mk(1, 1, 100, "builtin", -18.0),
            mk(2, 1, 200, "builtin", -32.0),
            mk(3, 2, 100, "builtin", -20.0),
            mk(4, 3, 100, "builtin", -19.0),
            mk(5, 3, 300, "builtin", -30.0),
            mk(6, 4, 200, "two_mics", -22.0),
        ];
        let h = operator_hints(&all);
        assert!(h[&100].score > 2.0 * h[&200].score, "{h:?}");
        assert_eq!(h[&100].loudest_share, Some(1.0));
        assert_eq!(h[&100].clip_share, 0.75);
    }
}
