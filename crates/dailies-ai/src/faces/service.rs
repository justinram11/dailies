//! Face clusters and face → person links (P6-T2), and the face actions the People UI calls
//! (P6-T4). The face side of [`crate::voices`]: same shape, same rules (D54, D56).
//!
//! **Clusters.** Every face track with an embedding that is not `small` belongs to at most
//! one `face_clusters` row of its embedding model. The `people` stage assigns a clip's
//! tracks **incrementally**: each joins the cluster whose centroid is most similar if the
//! cosine is ≥ `faces.join_similarity`; two tracks visible at the same time are never put
//! in one cluster (they are two people); an unmatched track of at least `low_quality`
//! starts a cluster. A merge pass folds clusters that drifted together (≥
//! `merge_similarity`, never two faces on screen at once). When a model's track count has
//! grown by `recluster_growth`, everything is re-clustered in capture order (deterministic)
//! with ids carried over by member overlap.
//!
//! **People.** A person's face is a set of exemplars (`person_face_refs`) with their own
//! embedding and capture date; naming a cluster turns up to 24 of its good tracks (quality
//! ≥ `exemplar_quality`, not suspect, spread over time) into exemplars. Links are always
//! **derived** ([`Faces::rematch`]): a track's score for a person is its best exemplar
//! cosine minus 0.02 per year apart beyond the first (children grow up: the exemplar
//! nearest in time counts most). Assigned (source `face`) at ≥ `assign_similarity` (plus
//! `low_quality_extra` for low-quality tracks), `margin` ahead of the next person and not
//! closer to a negative exemplar. Then, inside a cluster mostly assigned to one person,
//! members that score as a candidate for that person and nobody else follow it (source
//! `face_cluster`: naming a cluster once names all of it). Then a candidate whose lips
//! move with (or who is the only face filmed by the DJI Mic of) a voice assigned to that
//! person gets +0.1 and is assigned when that reaches the threshold (source `face_voice`).
//! Suspect (screen / photo), ignored and small tracks are never assigned; two tracks on
//! screen together are never the same person.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Instant;

use dailies_core::config::FacesConfig;
use dailies_core::db::now_ms;
use dailies_core::{ClipId, Db};
use serde::Serialize;
use serde_json::{Value, json};
use sqlx::{Row, SqliteConnection};

use super::{decode, encode, joint};
use crate::sherpa::{cosine, normalize};
use crate::voices::{Actor, PersonTarget, RefVec, Score, VoiceParams, score_people};

/// Exemplars taken from one cluster when it is named.
const MAX_REFS_PER_NAMING: usize = 24;
/// Score added to a face candidate when a voice assigned to the same person is linked to
/// it in that clip by lips or a DJI Mic.
pub const VOICE_BONUS: f32 = 0.1;
/// A cluster follows its majority person when at least this share of its assignable
/// tracks are assigned to them by exemplars.
const CLUSTER_MAJORITY: f64 = 0.5;

#[derive(Debug, Clone)]
pub struct FaceParams {
    pub join: f32,
    pub merge: f32,
    pub assign: f32,
    pub candidate: f32,
    pub margin: f32,
    pub exemplar_quality: f32,
    pub low_quality: f32,
    pub low_quality_extra: f32,
    pub recluster_growth: f64,
}

impl From<&FacesConfig> for FaceParams {
    fn from(c: &FacesConfig) -> Self {
        Self {
            join: c.join_similarity,
            merge: c.merge_similarity,
            assign: c.assign_similarity,
            candidate: c.candidate_similarity,
            margin: c.margin,
            exemplar_quality: c.exemplar_quality,
            low_quality: c.low_quality,
            low_quality_extra: c.low_quality_extra,
            recluster_growth: c.recluster_growth,
        }
    }
}

impl FaceParams {
    fn voice_like(&self) -> VoiceParams {
        VoiceParams {
            join: self.join,
            join_short: self.join,
            merge: self.merge,
            assign: self.assign,
            candidate: self.candidate,
            margin: self.margin,
            min_speech_s: 0.0,
            recluster_growth: self.recluster_growth,
        }
    }
}

/// Why a face track did or didn't get its best person.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FaceDecision {
    Assigned,
    /// The user said so (a positive exemplar from this very track).
    Confirmed,
    ClusterMajority,
    FaceVoice,
    BelowThreshold,
    Ambiguous,
    Negative,
    Suspect,
    SameTimeConflict,
}

impl FaceDecision {
    fn assigned(self) -> bool {
        matches!(
            self,
            FaceDecision::Assigned
                | FaceDecision::Confirmed
                | FaceDecision::ClusterMajority
                | FaceDecision::FaceVoice
        )
    }
    fn source(self) -> Option<&'static str> {
        match self {
            FaceDecision::Assigned | FaceDecision::Confirmed => Some("face"),
            FaceDecision::ClusterMajority => Some("face_cluster"),
            FaceDecision::FaceVoice => Some("face_voice"),
            _ => None,
        }
    }
}

/// The decision for a track's best person from its exemplar scores alone.
pub fn decide(scores: &[Score], quality: f32, suspect: bool, p: &FaceParams) -> FaceDecision {
    let Some(best) = scores.first() else {
        return FaceDecision::BelowThreshold;
    };
    let need = p.assign
        + if quality < p.low_quality {
            p.low_quality_extra
        } else {
            0.0
        };
    if best.score < need {
        return FaceDecision::BelowThreshold;
    }
    if scores
        .get(1)
        .is_some_and(|s| best.score - s.score < p.margin)
    {
        return FaceDecision::Ambiguous;
    }
    if best.negative_sim.is_some_and(|n| n >= best.ref_sim) {
        return FaceDecision::Negative;
    }
    if suspect {
        return FaceDecision::Suspect;
    }
    FaceDecision::Assigned
}

fn overlaps(a: (f64, f64), b: (f64, f64)) -> bool {
    a.0 < b.1 && b.0 < a.1
}

/// Assign one clip's tracks to clusters: most similar (track, cluster) pairs first, a
/// cluster never taking two tracks that are on screen together. Returns per track the
/// cluster index and cosine.
pub fn assign_clip_tracks(
    tracks: &[(&[f32], (f64, f64))],
    centroids: &[&[f32]],
    join: f32,
) -> Vec<Option<(usize, f32)>> {
    let mut pairs: Vec<(f32, usize, usize)> = Vec::new();
    for (i, (e, _)) in tracks.iter().enumerate() {
        for (k, c) in centroids.iter().enumerate() {
            if c.len() != e.len() {
                continue;
            }
            let s = cosine(e, c);
            if s >= join {
                pairs.push((s, i, k));
            }
        }
    }
    pairs.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
    let mut out = vec![None; tracks.len()];
    let mut taken: HashMap<usize, Vec<(f64, f64)>> = HashMap::new();
    for (s, i, k) in pairs {
        if out[i].is_some() {
            continue;
        }
        let span = tracks[i].1;
        let t = taken.entry(k).or_default();
        if t.iter().any(|o| overlaps(*o, span)) {
            continue;
        }
        t.push(span);
        out[i] = Some((k, s));
    }
    out
}

// ---------------------------------------------------------------------------------------
// Rows.

#[derive(Debug, Clone)]
struct FTrack {
    id: i64,
    clip_id: i64,
    t0: f64,
    t1: f64,
    quality: f32,
    small: bool,
    suspect: Option<String>,
    ignored: bool,
    cluster: Option<i64>,
    cluster_ignored: bool,
    emb: Option<Vec<f32>>,
    model: Option<String>,
    start_utc: Option<i64>,
    person: Option<i64>,
}

impl FTrack {
    fn span(&self) -> (f64, f64) {
        (self.t0, self.t1)
    }
    fn is_ignored(&self) -> bool {
        self.ignored || self.cluster_ignored
    }
    /// Captured at: the clip start plus the track's offset.
    fn at(&self) -> Option<i64> {
        self.start_utc.map(|s| s + (self.t0 * 1000.0) as i64)
    }
    fn assignable(&self) -> bool {
        self.emb.is_some() && !self.small && !self.is_ignored()
    }
}

const FTRACK_SELECT: &str = "SELECT f.id, f.clip_id, f.t0, f.t1, f.quality, f.small, f.suspect,
        f.ignored, f.cluster_id, coalesce(k.ignored, 0) AS cluster_ignored, f.embedding_mean,
        f.embedding_model, c.start_utc, f.person_id
     FROM face_tracks f JOIN clips c ON c.id = f.clip_id
     LEFT JOIN face_clusters k ON k.id = f.cluster_id";

fn ftrack(r: &sqlx::sqlite::SqliteRow) -> FTrack {
    FTrack {
        id: r.get("id"),
        clip_id: r.get("clip_id"),
        t0: r.get("t0"),
        t1: r.get("t1"),
        quality: r.get::<f64, _>("quality") as f32,
        small: r.get::<i64, _>("small") == 1,
        suspect: r.get("suspect"),
        ignored: r.get::<i64, _>("ignored") == 1,
        cluster: r.get("cluster_id"),
        cluster_ignored: r.get::<i64, _>("cluster_ignored") == 1,
        emb: r
            .get::<Option<Vec<u8>>, _>("embedding_mean")
            .map(|b| decode(&b)),
        model: r.get("embedding_model"),
        start_utc: r.get("start_utc"),
        person: r.get("person_id"),
    }
}

async fn load_tracks(
    tx: &mut SqliteConnection,
    filter: &str,
    bind: Option<i64>,
) -> anyhow::Result<Vec<FTrack>> {
    let sql = format!(
        "{FTRACK_SELECT} {filter} ORDER BY c.start_utc IS NULL, c.start_utc, f.clip_id, f.t0, f.id"
    );
    let q = sqlx::query(&sql);
    let q = match bind {
        Some(b) => q.bind(b),
        None => q,
    };
    Ok(q.fetch_all(&mut *tx).await?.iter().map(ftrack).collect())
}

// ---------------------------------------------------------------------------------------
// Public results.

#[derive(Debug, Clone, Default, Serialize)]
pub struct ClipReport {
    pub tracks: usize,
    pub joined: usize,
    pub new_clusters: usize,
    pub unclustered: usize,
    pub merged: usize,
    pub assigned: usize,
    pub evidence: usize,
    pub full_recluster: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ReclusterReport {
    pub embedding_model: String,
    pub tracks: usize,
    pub clusters: usize,
    pub unclustered: usize,
    pub kept_ids: usize,
    pub merges: usize,
    pub seconds: f64,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct RematchReport {
    pub tracks: usize,
    pub assigned: usize,
    pub by_cluster: usize,
    pub by_voice: usize,
    pub candidates: usize,
    pub changed: usize,
}

/// Result of an audited face action.
#[derive(Debug, Clone, Serialize)]
pub struct ActionOutcome {
    pub audit_id: i64,
    pub person_id: Option<i64>,
    pub person_created: bool,
    pub refs_added: usize,
    pub tracks_changed: usize,
    /// Face tracks assigned to the person afterwards.
    pub person_tracks: i64,
}

/// A face shown in the UI: a track's cover crop and where it is.
#[derive(Debug, Clone, Serialize)]
pub struct FaceRef {
    pub track_id: i64,
    pub clip_id: i64,
    pub t: f64,
    pub t0: f64,
    pub t1: f64,
    pub thumb: Option<String>,
    pub quality: f64,
    pub max_w: f64,
    pub suspect: Option<String>,
    pub person_id: Option<i64>,
    pub person_source: Option<String>,
    pub cluster_sim: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct FaceClusterSummary {
    pub cluster_id: i64,
    pub tracks: i64,
    pub clips: i64,
    pub seen_s: f64,
    pub first_utc: Option<i64>,
    pub last_utc: Option<i64>,
    pub person_id: Option<i64>,
    pub person_name: Option<String>,
    pub ignored: bool,
    pub hidden: bool,
    /// Member tracks assigned to anyone / flagged suspect.
    pub assigned_tracks: i64,
    pub suspect_tracks: i64,
    /// Up to 8 member faces, best first (the mosaic).
    pub faces: Vec<FaceRef>,
    /// The person the cluster's best unassigned members look most like, if any (a
    /// question for the UI, never an assignment).
    pub suggestion: Option<Suggestion>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Suggestion {
    pub person_id: i64,
    pub name: Option<String>,
    pub score: f64,
    pub tracks: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct FaceCandidate {
    pub person_id: i64,
    pub name: Option<String>,
    pub rank: i64,
    pub score: f64,
    pub assigned: bool,
    pub evidence: Value,
}

// ---------------------------------------------------------------------------------------

/// The face clustering and linking service: one per process, shared by the `people` stage
/// and the People UI. Its lock serialises every change.
pub struct Faces {
    params: FaceParams,
    /// Taken after the voices lock by People actions that touch both.
    pub(crate) lock: tokio::sync::Mutex<()>,
}

pub type SharedFaces = Arc<Faces>;

impl Faces {
    pub fn new(config: &FacesConfig) -> SharedFaces {
        Arc::new(Self {
            params: config.into(),
            lock: tokio::sync::Mutex::new(()),
        })
    }

    pub fn params(&self) -> &FaceParams {
        &self.params
    }

    /// The `people` stage's work for one clip: face–voice evidence, cluster assignment (or
    /// a full re-cluster when the model has grown enough), merge pass, person links.
    pub async fn process_clip(&self, db: &Db, clip: ClipId) -> anyhow::Result<ClipReport> {
        let _g = self.lock.lock().await;
        let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
        let mut rep = ClipReport::default();
        refresh_dirty(&mut tx).await?;
        rep.evidence = joint::clip_evidence(&mut tx, clip).await?;
        let tracks = load_tracks(&mut tx, "WHERE f.clip_id = ?1", Some(clip)).await?;
        rep.tracks = tracks.len();
        let models: BTreeSet<String> = tracks.iter().filter_map(|t| t.model.clone()).collect();
        let mut touched: BTreeSet<i64> = BTreeSet::new();
        for m in &models {
            if self.needs_full(&mut tx, m).await? {
                self.recluster_model(&mut tx, m).await?;
                rep.full_recluster = true;
                continue;
            }
            let mine: Vec<&FTrack> = tracks
                .iter()
                .filter(|t| t.model.as_deref() == Some(m.as_str()))
                .collect();
            touched.extend(self.assign_incremental(&mut tx, m, &mine, &mut rep).await?);
        }
        let r = if rep.full_recluster {
            self.rematch_tracks(&mut tx, None).await?
        } else {
            // This clip's tracks and the members of the clusters they touched.
            let mut ids: BTreeSet<i64> = tracks.iter().map(|t| t.id).collect();
            for c in &touched {
                let m: Vec<i64> =
                    sqlx::query_scalar("SELECT id FROM face_tracks WHERE cluster_id = ?1")
                        .bind(c)
                        .fetch_all(&mut *tx)
                        .await?;
                ids.extend(m);
            }
            self.rematch_tracks(&mut tx, Some(&ids)).await?
        };
        rep.assigned = r.assigned;
        refresh_cluster_people(&mut tx).await?;
        tx.commit().await?;
        Ok(rep)
    }

    /// After a clip's face tracks were deleted with its footage (D78): recompute the
    /// clusters that lost members (dropping empty ones, unless ignored) and each cluster's
    /// person. Returns the clusters touched.
    pub async fn refresh_after_delete(&self, db: &Db) -> anyhow::Result<()> {
        let _g = self.lock.lock().await;
        let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
        refresh_dirty(&mut tx).await?;
        refresh_cluster_people(&mut tx).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn needs_full(&self, tx: &mut SqliteConnection, model: &str) -> anyhow::Result<bool> {
        let total: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM face_tracks WHERE embedding_model = ?1 AND embedding_mean IS NOT NULL AND small = 0",
        )
        .bind(model)
        .fetch_one(&mut *tx)
        .await?;
        let last: Option<i64> =
            sqlx::query_scalar("SELECT full_tracks FROM face_state WHERE embedding_model = ?1")
                .bind(model)
                .fetch_optional(&mut *tx)
                .await?;
        Ok(match last {
            None => total >= 8,
            Some(n) => total >= 8 && total as f64 >= n.max(8) as f64 * self.params.recluster_growth,
        })
    }

    async fn assign_incremental(
        &self,
        tx: &mut SqliteConnection,
        model: &str,
        tracks: &[&FTrack],
        rep: &mut ClipReport,
    ) -> anyhow::Result<BTreeSet<i64>> {
        let mut touched: BTreeSet<i64> = BTreeSet::new();
        for t in tracks {
            if let Some(c) = t.cluster {
                touched.insert(c);
            }
            sqlx::query(
                "UPDATE face_tracks SET cluster_id = NULL, cluster_sim = NULL WHERE id = ?1",
            )
            .bind(t.id)
            .execute(&mut *tx)
            .await?;
        }
        for c in std::mem::take(&mut touched) {
            refresh_cluster(tx, c).await?;
        }
        let elig: Vec<&&FTrack> = tracks
            .iter()
            .filter(|t| t.emb.is_some() && !t.small && !t.ignored)
            .collect();
        let clusters = load_clusters(tx, model).await?;
        let cents: Vec<&[f32]> = clusters.iter().map(|c| c.1.as_slice()).collect();
        let input: Vec<(&[f32], (f64, f64))> = elig
            .iter()
            .map(|t| (t.emb.as_deref().unwrap(), t.span()))
            .collect();
        let a = assign_clip_tracks(&input, &cents, self.params.join);
        let now = now_ms();
        // New clusters started by this clip, with the spans they hold.
        let mut fresh: Vec<(i64, Vec<f32>, Vec<(f64, f64)>)> = Vec::new();
        for (i, t) in elig.iter().enumerate() {
            let emb = t.emb.as_deref().unwrap();
            let (cid, sim) = match a[i] {
                Some((k, s)) => {
                    rep.joined += 1;
                    (clusters[k].0, s)
                }
                None => {
                    // A face of this clip that started a cluster a moment ago (re-entry).
                    let again = fresh
                        .iter_mut()
                        .filter(|f| !f.2.iter().any(|s| overlaps(*s, t.span())))
                        .map(|f| (cosine(emb, &f.1), f))
                        .filter(|(s, _)| *s >= self.params.join)
                        .max_by(|a, b| a.0.total_cmp(&b.0));
                    if let Some((s, f)) = again {
                        f.2.push(t.span());
                        rep.joined += 1;
                        (f.0, s)
                    } else if t.quality >= self.params.low_quality {
                        rep.new_clusters += 1;
                        let id: i64 = sqlx::query_scalar(
                            "INSERT INTO face_clusters (embedding_model, centroid, created_at, updated_at)
                             VALUES (?1, ?2, ?3, ?3) RETURNING id",
                        )
                        .bind(model)
                        .bind(encode(emb))
                        .bind(now)
                        .fetch_one(&mut *tx)
                        .await?;
                        fresh.push((id, emb.to_vec(), vec![t.span()]));
                        (id, 1.0)
                    } else {
                        rep.unclustered += 1;
                        continue;
                    }
                }
            };
            sqlx::query("UPDATE face_tracks SET cluster_id = ?1, cluster_sim = ?2 WHERE id = ?3")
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
        let (n, after) = self.merge_pass(tx, model, &touched).await?;
        rep.merged += n;
        Ok(after)
    }

    /// Merge touched clusters with any other of the model at least `merge` similar that
    /// never has a face on screen together with it. Returns merges and the touched set.
    async fn merge_pass(
        &self,
        tx: &mut SqliteConnection,
        model: &str,
        touched: &BTreeSet<i64>,
    ) -> anyhow::Result<(usize, BTreeSet<i64>)> {
        let mut merges = 0;
        let mut touched = touched.clone();
        loop {
            let clusters = load_clusters(tx, model).await?;
            let flags: HashMap<i64, (bool, bool)> = sqlx::query_as::<_, (i64, i64, i64)>(
                "SELECT id, ignored, hidden FROM face_clusters WHERE embedding_model = ?1",
            )
            .bind(model)
            .fetch_all(&mut *tx)
            .await?
            .into_iter()
            .map(|(i, a, b)| (i, (a == 1, b == 1)))
            .collect();
            let mut best: Option<(f32, i64, i64)> = None;
            for a in clusters.iter().filter(|c| touched.contains(&c.0)) {
                for b in &clusters {
                    if a.0 == b.0 || a.1.len() != b.1.len() || flags.get(&a.0) != flags.get(&b.0) {
                        continue;
                    }
                    let s = cosine(&a.1, &b.1);
                    if s >= self.params.merge && best.is_none_or(|x| s > x.0) {
                        if co_visible(tx, a.0, b.0).await? {
                            continue;
                        }
                        best = Some((s, a.0, b.0));
                    }
                }
            }
            let Some((_, a, b)) = best else {
                return Ok((merges, touched));
            };
            let (keep, gone) = keep_of(tx, a, b).await?;
            sqlx::query("UPDATE face_tracks SET cluster_id = ?1 WHERE cluster_id = ?2")
                .bind(keep)
                .bind(gone)
                .execute(&mut *tx)
                .await?;
            sqlx::query("DELETE FROM face_clusters WHERE id = ?1")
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

    /// Re-cluster every embedding model from scratch (deterministic), keep ids where
    /// members stay together, then re-derive person links.
    pub async fn recluster(&self, db: &Db) -> anyhow::Result<Vec<ReclusterReport>> {
        let _g = self.lock.lock().await;
        let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
        refresh_dirty(&mut tx).await?;
        let models: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT embedding_model FROM face_tracks
             WHERE embedding_mean IS NOT NULL AND embedding_model IS NOT NULL ORDER BY 1",
        )
        .fetch_all(&mut *tx)
        .await?;
        let mut out = Vec::new();
        for m in models {
            out.push(self.recluster_model(&mut tx, &m).await?);
        }
        self.rematch_tracks(&mut tx, None).await?;
        refresh_cluster_people(&mut tx).await?;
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
            "{FTRACK_SELECT} WHERE f.embedding_model = ?1 AND f.embedding_mean IS NOT NULL
               AND f.small = 0 AND f.ignored = 0
             ORDER BY c.start_utc IS NULL, c.start_utc, f.clip_id, f.t0, f.id"
        ))
        .bind(model)
        .fetch_all(&mut *tx)
        .await?;
        let tracks: Vec<FTrack> = rows.iter().map(ftrack).collect();
        let p = &self.params;
        let dim = tracks
            .iter()
            .find_map(|t| t.emb.as_ref().map(|e| e.len()))
            .unwrap_or(0);
        // In-memory clusters: weighted sum, members, (clip, span) of members.
        struct W {
            sum: Vec<f32>,
            members: Vec<usize>,
            spans: Vec<(i64, (f64, f64))>,
        }
        impl W {
            fn add(&mut self, k: usize, t: &FTrack) {
                let w = t.quality.max(0.05);
                for (a, x) in self.sum.iter_mut().zip(t.emb.as_ref().unwrap()) {
                    *a += x * w;
                }
                self.members.push(k);
                self.spans.push((t.clip_id, t.span()));
            }
            fn centroid(&self) -> Vec<f32> {
                normalize(self.sum.clone())
            }
            fn clash(&self, other: &[(i64, (f64, f64))]) -> bool {
                self.spans
                    .iter()
                    .any(|(c, s)| other.iter().any(|(c2, s2)| c == c2 && overlaps(*s, *s2)))
            }
        }
        let mut work: Vec<W> = Vec::new();
        let mut of: Vec<Option<usize>> = vec![None; tracks.len()];
        // Good tracks first (they may start clusters), then the rest join only.
        for pass_good in [true, false] {
            for (k, t) in tracks.iter().enumerate() {
                if of[k].is_some() || t.emb.as_ref().map(|e| e.len()) != Some(dim) {
                    continue;
                }
                let good = t.quality >= p.low_quality;
                if pass_good != good {
                    continue;
                }
                let e = t.emb.as_ref().unwrap();
                let me = [(t.clip_id, t.span())];
                let best = work
                    .iter()
                    .enumerate()
                    .filter(|(_, w)| !w.clash(&me))
                    .map(|(i, w)| (cosine(e, &w.centroid()), i))
                    .filter(|(s, _)| *s >= p.join)
                    .max_by(|a, b| a.0.total_cmp(&b.0).then(b.1.cmp(&a.1)));
                match best {
                    Some((_, i)) => {
                        work[i].add(k, t);
                        of[k] = Some(i);
                    }
                    None if pass_good => {
                        let mut w = W {
                            sum: vec![0.0; dim],
                            members: Vec::new(),
                            spans: Vec::new(),
                        };
                        w.add(k, t);
                        of[k] = Some(work.len());
                        work.push(w);
                    }
                    None => {}
                }
            }
        }
        // Merge to convergence.
        let mut merges = 0;
        let mut alive = vec![true; work.len()];
        loop {
            let cents: Vec<Vec<f32>> = work.iter().map(W::centroid).collect();
            let mut best: Option<(f32, usize, usize)> = None;
            for a in 0..work.len() {
                if !alive[a] {
                    continue;
                }
                for b in (a + 1)..work.len() {
                    if !alive[b] {
                        continue;
                    }
                    let s = cosine(&cents[a], &cents[b]);
                    if s >= p.merge
                        && best.is_none_or(|x| s > x.0)
                        && !work[a].clash(&work[b].spans)
                    {
                        best = Some((s, a, b));
                    }
                }
            }
            let Some((_, a, b)) = best else { break };
            let moved = std::mem::take(&mut work[b].members);
            work[b].spans.clear();
            for k in moved {
                work[a].add(k, &tracks[k]);
                of[k] = Some(a);
            }
            alive[b] = false;
            merges += 1;
        }
        // Carry ids (and the user's flags with them) by member overlap.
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
        sqlx::query("UPDATE face_tracks SET cluster_id = NULL, cluster_sim = NULL WHERE embedding_model = ?1")
            .bind(model)
            .execute(&mut *tx)
            .await?;
        // An ignored cluster keeps its id (and flag) even when nothing maps to it, so
        // "not a person" isn't lost by a re-cluster; it is refreshed below.
        let old: Vec<(i64, i64)> =
            sqlx::query_as("SELECT id, ignored FROM face_clusters WHERE embedding_model = ?1")
                .bind(model)
                .fetch_all(&mut *tx)
                .await?;
        for (o, _) in &old {
            if !used.contains(o) {
                sqlx::query("DELETE FROM face_clusters WHERE id = ?1")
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
                    "INSERT INTO face_clusters (embedding_model, centroid, created_at, updated_at)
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
                    "UPDATE face_tracks SET cluster_id = ?1, cluster_sim = ?2 WHERE id = ?3",
                )
                .bind(id)
                .bind(r3(cosine(tracks[k].emb.as_ref().unwrap(), &cent)))
                .bind(tracks[k].id)
                .execute(&mut *tx)
                .await?;
            }
            refresh_cluster(tx, id).await?;
        }
        sqlx::query(
            "INSERT INTO face_state (embedding_model, full_at, full_tracks) VALUES (?1, ?2, ?3)
             ON CONFLICT(embedding_model) DO UPDATE SET full_at = excluded.full_at, full_tracks = excluded.full_tracks",
        )
        .bind(model)
        .bind(now)
        .bind(tracks.len() as i64)
        .execute(&mut *tx)
        .await?;
        Ok(ReclusterReport {
            embedding_model: model.to_owned(),
            tracks: tracks.len(),
            clusters: n_clusters,
            unclustered: of.iter().filter(|c| c.is_none()).count(),
            kept_ids,
            merges,
            seconds: t0.elapsed().as_secs_f64(),
        })
    }

    // ---- people ----

    /// Re-derive every face track's person (after an exemplar or voice change).
    pub async fn rematch(&self, db: &Db) -> anyhow::Result<RematchReport> {
        let _g = self.lock.lock().await;
        let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
        let r = self.rematch_tracks(&mut tx, None).await?;
        refresh_cluster_people(&mut tx).await?;
        tx.commit().await?;
        Ok(r)
    }

    /// Recompute the face–voice evidence of every clip (after a re-diarization outside the
    /// stage, or in tests), then re-derive links.
    pub async fn refresh_evidence(&self, db: &Db) -> anyhow::Result<usize> {
        let _g = self.lock.lock().await;
        let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
        let clips: Vec<i64> =
            sqlx::query_scalar("SELECT DISTINCT clip_id FROM face_tracks ORDER BY 1")
                .fetch_all(&mut *tx)
                .await?;
        let mut n = 0;
        for c in clips {
            n += joint::clip_evidence(&mut tx, c).await?;
        }
        self.rematch_tracks(&mut tx, None).await?;
        refresh_cluster_people(&mut tx).await?;
        tx.commit().await?;
        Ok(n)
    }

    async fn rematch_tracks(
        &self,
        tx: &mut SqliteConnection,
        only: Option<&BTreeSet<i64>>,
    ) -> anyhow::Result<RematchReport> {
        let p = &self.params;
        let vp = p.voice_like();
        // Only the tracks asked for (a clip and its clusters), not every embedding.
        let tracks = match only {
            Some(o) => {
                let ids = serde_json::to_string(&o.iter().collect::<Vec<_>>())?;
                let sql = format!(
                    "{FTRACK_SELECT} WHERE f.id IN (SELECT value FROM json_each(?1))
                     ORDER BY c.start_utc IS NULL, c.start_utc, f.clip_id, f.t0, f.id"
                );
                sqlx::query(&sql)
                    .bind(ids)
                    .fetch_all(&mut *tx)
                    .await?
                    .iter()
                    .map(ftrack)
                    .collect()
            }
            None => load_tracks(tx, "", None).await?,
        };
        let mut refs: HashMap<String, Vec<RefVec>> = HashMap::new();
        for r in sqlx::query(
            "SELECT id, person_id, kind, embedding, embedding_model, captured_at FROM person_face_refs",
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
        // Voices linked to face tracks by lips / mic in the same clip, by their person.
        let voice_links: HashMap<i64, Vec<(i64, String, f64)>> = {
            let rows: Vec<(i64, i64, String, f64)> = sqlx::query_as(
                "SELECT e.face_track_id, s.person_id, e.kind, e.score FROM face_voice_evidence e
                 JOIN speaker_tracks s ON s.id = e.speaker_track_id
                 JOIN people p ON p.id = s.person_id
                 WHERE e.kind IN ('lips', 'mic') AND p.is_operator = 0",
            )
            .fetch_all(&mut *tx)
            .await?;
            let mut m: HashMap<i64, Vec<(i64, String, f64)>> = HashMap::new();
            for (f, person, kind, score) in rows {
                m.entry(f).or_default().push((person, kind, score));
            }
            m
        };
        // Tracks the user said are someone ("Yes, it's them"): the latest track exemplar
        // made from the track itself is positive. Their word beats the derived rules.
        let confirmed: HashMap<i64, i64> = {
            let rows: Vec<(i64, i64, String)> = sqlx::query_as(
                "SELECT face_track_id, person_id, kind FROM person_face_refs
                 WHERE source = 'track' AND face_track_id IS NOT NULL ORDER BY id",
            )
            .fetch_all(&mut *tx)
            .await?;
            let mut m: HashMap<i64, (i64, bool)> = HashMap::new();
            for (t, person, kind) in rows {
                m.insert(t, (person, kind == "positive"));
            }
            m.into_iter()
                .filter_map(|(t, (person, pos))| pos.then_some((t, person)))
                .collect()
        };
        let none = Vec::new();
        let mut decided: Vec<(Vec<Score>, FaceDecision)> = tracks
            .iter()
            .map(|t| {
                if !t.assignable() {
                    return (Vec::new(), FaceDecision::BelowThreshold);
                }
                let mut s: Vec<Score> = score_people(
                    t.emb.as_ref().unwrap(),
                    t.at(),
                    t.model.as_ref().and_then(|m| refs.get(m)).unwrap_or(&none),
                    &vp,
                )
                .into_iter()
                .filter(|s| s.score >= p.candidate)
                .take(3)
                .collect();
                if let Some(&person) = confirmed.get(&t.id)
                    && let Some(i) = s.iter().position(|x| x.person_id == person)
                {
                    let c = s.remove(i);
                    s.insert(0, c);
                    return (s, FaceDecision::Confirmed);
                }
                let d = decide(&s, t.quality, t.suspect.is_some(), p);
                (s, d)
            })
            .collect();
        // Cluster majority: clusters mostly assigned to one person take their candidates.
        let mut by_cluster: HashMap<i64, (usize, HashMap<i64, usize>)> = HashMap::new();
        for (k, t) in tracks.iter().enumerate() {
            let Some(c) = t.cluster else { continue };
            if !t.assignable() || t.suspect.is_some() {
                continue;
            }
            let e = by_cluster.entry(c).or_default();
            e.0 += 1;
            if matches!(
                decided[k].1,
                FaceDecision::Assigned | FaceDecision::Confirmed
            ) {
                *e.1.entry(decided[k].0[0].person_id).or_default() += 1;
            }
        }
        let majority: HashMap<i64, i64> = by_cluster
            .iter()
            .filter_map(|(c, (n, m))| {
                let (p, k) = m.iter().max_by(|a, b| a.1.cmp(b.1).then(b.0.cmp(a.0)))?;
                (*k as f64 >= CLUSTER_MAJORITY * *n as f64).then_some((*c, *p))
            })
            .collect();
        let mut rep = RematchReport {
            tracks: tracks.len(),
            ..Default::default()
        };
        for (k, t) in tracks.iter().enumerate() {
            let (scores, d) = &mut decided[k];
            if *d != FaceDecision::BelowThreshold || scores.is_empty() || t.suspect.is_some() {
                continue;
            }
            let best = &scores[0];
            let clear = scores
                .get(1)
                .is_none_or(|s| best.score - s.score >= p.margin)
                && best.negative_sim.is_none_or(|n| n < best.ref_sim);
            if !clear {
                continue;
            }
            if t.cluster.and_then(|c| majority.get(&c)) == Some(&best.person_id) {
                *d = FaceDecision::ClusterMajority;
                rep.by_cluster += 1;
                continue;
            }
            let need = p.assign
                + if t.quality < p.low_quality {
                    p.low_quality_extra
                } else {
                    0.0
                };
            if best.score + VOICE_BONUS >= need
                && voice_links
                    .get(&t.id)
                    .is_some_and(|v| v.iter().any(|(person, _, _)| *person == best.person_id))
            {
                *d = FaceDecision::FaceVoice;
                rep.by_voice += 1;
            }
        }
        // Two faces on screen together are never the same person: the higher score keeps it.
        // A face the user confirmed is out of this (often the same face, tracked twice).
        let mut by_clip: BTreeMap<(i64, i64), Vec<usize>> = BTreeMap::new();
        for (k, t) in tracks.iter().enumerate() {
            if decided[k].1.assigned() && decided[k].1 != FaceDecision::Confirmed {
                by_clip
                    .entry((t.clip_id, decided[k].0[0].person_id))
                    .or_default()
                    .push(k);
            }
        }
        for ks in by_clip.values() {
            let mut ks = ks.clone();
            ks.sort_by(|&a, &b| {
                decided[b].0[0]
                    .score
                    .total_cmp(&decided[a].0[0].score)
                    .then(a.cmp(&b))
            });
            let mut kept: Vec<(f64, f64)> = Vec::new();
            for k in ks {
                if kept.iter().any(|s| overlaps(*s, tracks[k].span())) {
                    decided[k].1 = FaceDecision::SameTimeConflict;
                } else {
                    kept.push(tracks[k].span());
                }
            }
        }
        for (k, t) in tracks.iter().enumerate() {
            let (scores, d) = &decided[k];
            sqlx::query("DELETE FROM face_candidates WHERE face_track_id = ?1")
                .bind(t.id)
                .execute(&mut *tx)
                .await?;
            let assigned = d.assigned().then(|| &scores[0]);
            for (rank, s) in scores.iter().enumerate() {
                let ev = json!({
                    "source": "face_refs",
                    "decision": if rank == 0 { json!(d) } else { Value::Null },
                    "ref_sim": r3(s.ref_sim),
                    "best_ref": s.best_ref,
                    "age_years": s.age_years,
                    "refs_above": s.refs_above,
                    "negative_sim": s.negative_sim.map(r3),
                    "margin": scores.get(rank + 1).map(|n| r3(s.score - n.score)),
                    "cluster_id": t.cluster,
                    "quality": r3(t.quality),
                    "suspect": t.suspect,
                    "voice": voice_links.get(&t.id).map(|v| v.iter().filter(|x| x.0 == s.person_id).map(|x| json!({"kind": x.1, "score": x.2})).collect::<Vec<_>>()),
                });
                sqlx::query(
                    "INSERT INTO face_candidates (face_track_id, person_id, rank, score, assigned, evidence_json)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                )
                .bind(t.id)
                .bind(s.person_id)
                .bind(rank as i64 + 1)
                .bind(s.score as f64)
                .bind((rank == 0 && assigned.is_some()) as i64)
                .bind(ev.to_string())
                .execute(&mut *tx)
                .await?;
                rep.candidates += 1;
            }
            let after = assigned.map(|s| s.person_id);
            if after != t.person {
                rep.changed += 1;
            }
            rep.assigned += after.is_some() as usize;
            let conf = assigned.map(|s| {
                (s.score
                    + if *d == FaceDecision::FaceVoice {
                        VOICE_BONUS
                    } else {
                        0.0
                    }) as f64
            });
            sqlx::query("UPDATE face_tracks SET person_id = ?1, person_conf = ?2, person_source = ?3 WHERE id = ?4")
                .bind(after)
                .bind(conf.map(r3f))
                .bind(d.source().filter(|_| after.is_some()))
                .bind(t.id)
                .execute(&mut *tx)
                .await?;
        }
        Ok(rep)
    }

    /// Name a cluster: its good tracks (up to 24, spread over time) become exemplars of the
    /// person (created if new), then every track is re-matched. Audited and undoable.
    pub async fn name_cluster(
        &self,
        db: &Db,
        cluster_id: i64,
        target: PersonTarget,
        actor: Actor,
    ) -> anyhow::Result<ActionOutcome> {
        let _g = self.lock.lock().await;
        let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
        let members = load_tracks(&mut tx, "WHERE f.cluster_id = ?1", Some(cluster_id)).await?;
        anyhow::ensure!(
            !members.is_empty(),
            "face cluster {cluster_id} has no tracks"
        );
        let picked = pick_refs(&members, self.params.exemplar_quality, MAX_REFS_PER_NAMING);
        let r = self
            .add_refs_action(
                &mut tx,
                actor,
                "face.name_cluster",
                json!({"cluster_id": cluster_id}),
                target,
                &picked,
                "cluster",
                "positive",
            )
            .await?;
        tx.commit().await?;
        Ok(r)
    }

    /// Confirm that one face track is this person (an exemplar from it, whatever its
    /// quality: the user said so).
    pub async fn confirm_track(
        &self,
        db: &Db,
        track_id: i64,
        target: PersonTarget,
        actor: Actor,
    ) -> anyhow::Result<ActionOutcome> {
        self.confirm_tracks(db, &[track_id], target, actor).await
    }

    /// Confirm several face tracks at once (a multi-select): one audit entry, one undo.
    pub async fn confirm_tracks(
        &self,
        db: &Db,
        track_ids: &[i64],
        target: PersonTarget,
        actor: Actor,
    ) -> anyhow::Result<ActionOutcome> {
        self.track_refs_action(
            db,
            track_ids,
            target,
            actor,
            "face.confirm_track",
            "positive",
        )
        .await
    }

    async fn track_refs_action(
        &self,
        db: &Db,
        track_ids: &[i64],
        target: PersonTarget,
        actor: Actor,
        action: &str,
        kind: &str,
    ) -> anyhow::Result<ActionOutcome> {
        anyhow::ensure!(!track_ids.is_empty(), "no faces selected");
        let ids: Vec<i64> = track_ids
            .iter()
            .copied()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let _g = self.lock.lock().await;
        let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
        let mut tracks = Vec::new();
        for id in &ids {
            tracks.push(one_track(&mut tx, *id).await?);
        }
        let what = match ids.as_slice() {
            [one] => json!({"face_track_id": one}),
            many => json!({"face_track_ids": many}),
        };
        let r = self
            .add_refs_action(&mut tx, actor, action, what, target, &tracks, "track", kind)
            .await?;
        tx.commit().await?;
        Ok(r)
    }

    /// Say a track is **not** this person (a negative exemplar).
    pub async fn reject_track(
        &self,
        db: &Db,
        track_id: i64,
        person_id: i64,
        actor: Actor,
    ) -> anyhow::Result<ActionOutcome> {
        self.reject_tracks(db, &[track_id], person_id, actor).await
    }

    /// Say several tracks are not this person (a multi-select): one audit entry, one undo.
    pub async fn reject_tracks(
        &self,
        db: &Db,
        track_ids: &[i64],
        person_id: i64,
        actor: Actor,
    ) -> anyhow::Result<ActionOutcome> {
        self.track_refs_action(
            db,
            track_ids,
            PersonTarget::Existing(person_id),
            actor,
            "face.reject_track",
            "negative",
        )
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
        tracks: &[FTrack],
        source: &str,
        kind: &str,
    ) -> anyhow::Result<ActionOutcome> {
        let before = links(tx).await?;
        let now = now_ms();
        let (person_id, created) = resolve_target(tx, target, now).await?;
        let audit_id = audit(tx, actor, action, &json!({"links": before}), &json!({})).await?;
        let mut ref_ids = Vec::new();
        for t in tracks {
            let Some(e) = &t.emb else { continue };
            let id: i64 = sqlx::query_scalar(
                "INSERT INTO person_face_refs (person_id, kind, source, embedding, embedding_model, quality,
                    clip_id, face_track_id, t, captured_at, audit_id, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12) RETURNING id",
            )
            .bind(person_id)
            .bind(kind)
            .bind(source)
            .bind(encode(e))
            .bind(t.model.as_deref().unwrap_or(""))
            .bind(r3(t.quality))
            .bind(t.clip_id)
            .bind(t.id)
            .bind(r3f(t.t0))
            .bind(t.at())
            .bind(audit_id)
            .bind(now)
            .fetch_one(&mut *tx)
            .await?;
            ref_ids.push(id);
        }
        anyhow::ensure!(!ref_ids.is_empty(), "no face with an embedding to use");
        self.rematch_tracks(tx, None).await?;
        refresh_cluster_people(tx).await?;
        if created {
            set_cover(tx, person_id).await?;
        }
        let after = links(tx).await?;
        let changed = diff_links(&before, &after);
        let mut a = json!({
            "person_id": person_id,
            "person_created": created,
            "kind": kind,
            "refs": ref_ids,
            "tracks_changed": changed.len(),
        });
        if let (Some(o), Some(w)) = (a.as_object_mut(), what.as_object()) {
            o.extend(w.clone());
        }
        set_after(tx, audit_id, &a).await?;
        Ok(ActionOutcome {
            audit_id,
            person_id: Some(person_id),
            person_created: created,
            refs_added: ref_ids.len(),
            tracks_changed: changed.len(),
            person_tracks: person_face_tracks(tx, person_id).await?,
        })
    }

    /// Merge two face clusters by hand: `other`'s tracks move into `keep`. Undoable.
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
                "SELECT embedding_model FROM face_clusters WHERE id = ?1",
            )
            .bind(id)
        };
        let (mk, mo) = (
            model(keep).fetch_optional(&mut *tx).await?,
            model(other).fetch_optional(&mut *tx).await?,
        );
        let (Some(mk), Some(mo)) = (mk, mo) else {
            anyhow::bail!("no such face cluster");
        };
        anyhow::ensure!(mk == mo, "clusters of different models can't merge");
        let before = links(&mut tx).await?;
        let moved: Vec<i64> =
            sqlx::query_scalar("SELECT id FROM face_tracks WHERE cluster_id = ?1 ORDER BY id")
                .bind(other)
                .fetch_all(&mut *tx)
                .await?;
        let flags: (i64, i64) =
            sqlx::query_as("SELECT ignored, hidden FROM face_clusters WHERE id = ?1")
                .bind(other)
                .fetch_one(&mut *tx)
                .await?;
        let audit_id = audit(
            &mut tx,
            actor,
            "face.merge_clusters",
            &json!({"cluster_id": other, "face_track_ids": moved, "ignored": flags.0, "hidden": flags.1, "links": before}),
            &json!({"cluster_id": keep}),
        )
        .await?;
        sqlx::query("UPDATE face_tracks SET cluster_id = ?1 WHERE cluster_id = ?2")
            .bind(keep)
            .bind(other)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM face_clusters WHERE id = ?1")
            .bind(other)
            .execute(&mut *tx)
            .await?;
        refresh_cluster(&mut tx, keep).await?;
        refresh_sims(&mut tx, keep).await?;
        self.rematch_tracks(&mut tx, None).await?;
        refresh_cluster_people(&mut tx).await?;
        let after = links(&mut tx).await?;
        tx.commit().await?;
        Ok(ActionOutcome {
            audit_id,
            person_id: None,
            person_created: false,
            refs_added: 0,
            tracks_changed: diff_links(&before, &after).len().max(moved.len()),
            person_tracks: 0,
        })
    }

    /// Split faces out of a cluster ("select bad faces → remove"): the tracks move to a new
    /// cluster of their own, and when the cluster is someone's, they become negative
    /// exemplars of that person so they stop being named after them. Undoable.
    pub async fn split(
        &self,
        db: &Db,
        cluster_id: i64,
        track_ids: &[i64],
        actor: Actor,
    ) -> anyhow::Result<ActionOutcome> {
        anyhow::ensure!(!track_ids.is_empty(), "no faces selected");
        let _g = self.lock.lock().await;
        let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
        let members = load_tracks(&mut tx, "WHERE f.cluster_id = ?1", Some(cluster_id)).await?;
        let picked: Vec<FTrack> = members
            .iter()
            .filter(|t| track_ids.contains(&t.id))
            .cloned()
            .collect();
        anyhow::ensure!(
            picked.len() == track_ids.len(),
            "every selected face must be in cluster {cluster_id}"
        );
        anyhow::ensure!(
            picked.len() < members.len(),
            "that would empty the cluster; use \"not a person\" or merge instead"
        );
        let model: String =
            sqlx::query_scalar("SELECT embedding_model FROM face_clusters WHERE id = ?1")
                .bind(cluster_id)
                .fetch_one(&mut *tx)
                .await?;
        let person: Option<i64> =
            sqlx::query_scalar("SELECT person_id FROM face_clusters WHERE id = ?1")
                .bind(cluster_id)
                .fetch_one(&mut *tx)
                .await?;
        let before = links(&mut tx).await?;
        let now = now_ms();
        let audit_id = audit(
            &mut tx,
            actor,
            "face.split",
            &json!({"cluster_id": cluster_id, "face_track_ids": track_ids, "links": before}),
            &json!({}),
        )
        .await?;
        let new_id: i64 = sqlx::query_scalar(
            "INSERT INTO face_clusters (embedding_model, centroid, created_at, updated_at)
             VALUES (?1, x'', ?2, ?2) RETURNING id",
        )
        .bind(&model)
        .bind(now)
        .fetch_one(&mut *tx)
        .await?;
        for t in &picked {
            sqlx::query("UPDATE face_tracks SET cluster_id = ?1 WHERE id = ?2")
                .bind(new_id)
                .bind(t.id)
                .execute(&mut *tx)
                .await?;
        }
        let mut refs = Vec::new();
        if let Some(pid) = person {
            for t in &picked {
                let Some(e) = &t.emb else { continue };
                let id: i64 = sqlx::query_scalar(
                    "INSERT INTO person_face_refs (person_id, kind, source, embedding, embedding_model, quality,
                        clip_id, face_track_id, t, captured_at, audit_id, created_at)
                     VALUES (?1, 'negative', 'track', ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10) RETURNING id",
                )
                .bind(pid)
                .bind(encode(e))
                .bind(&model)
                .bind(r3(t.quality))
                .bind(t.clip_id)
                .bind(t.id)
                .bind(r3f(t.t0))
                .bind(t.at())
                .bind(audit_id)
                .bind(now)
                .fetch_one(&mut *tx)
                .await?;
                refs.push(id);
            }
        }
        for c in [cluster_id, new_id] {
            refresh_cluster(&mut tx, c).await?;
            refresh_sims(&mut tx, c).await?;
        }
        self.rematch_tracks(&mut tx, None).await?;
        refresh_cluster_people(&mut tx).await?;
        let after = links(&mut tx).await?;
        let changed = diff_links(&before, &after);
        set_after(
            &mut tx,
            audit_id,
            &json!({"new_cluster_id": new_id, "person_id": person, "refs": refs, "tracks_changed": changed.len()}),
        )
        .await?;
        tx.commit().await?;
        Ok(ActionOutcome {
            audit_id,
            person_id: person,
            person_created: false,
            refs_added: refs.len(),
            tracks_changed: changed.len(),
            person_tracks: 0,
        })
    }

    /// "Not a person / ignore" (or undo that by hand with `ignored = false`): a whole
    /// cluster (also its future members) or single tracks. Ignored faces are never named.
    pub async fn set_ignored(
        &self,
        db: &Db,
        cluster_id: Option<i64>,
        track_ids: &[i64],
        ignored: bool,
        actor: Actor,
    ) -> anyhow::Result<ActionOutcome> {
        let _g = self.lock.lock().await;
        let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
        let before = links(&mut tx).await?;
        // (track, ignored, cluster) before: an ignored face leaves its cluster (as a
        // re-cluster would do), so the group it was in no longer shows it; undo puts it back.
        let mut prev_tracks: Vec<(i64, i64, Option<i64>)> = Vec::new();
        for id in track_ids {
            let v: Option<(i64, Option<i64>)> =
                sqlx::query_as("SELECT ignored, cluster_id FROM face_tracks WHERE id = ?1")
                    .bind(id)
                    .fetch_optional(&mut *tx)
                    .await?;
            let Some((v, c)) = v else {
                anyhow::bail!("no face track {id}")
            };
            prev_tracks.push((*id, v, c));
        }
        let prev_cluster: Option<i64> = match cluster_id {
            Some(c) => Some(
                sqlx::query_scalar::<_, i64>("SELECT ignored FROM face_clusters WHERE id = ?1")
                    .bind(c)
                    .fetch_optional(&mut *tx)
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("no face cluster {c}"))?,
            ),
            None => None,
        };
        let audit_id = audit(
            &mut tx,
            actor,
            "face.ignore",
            &json!({"cluster_id": cluster_id, "cluster_ignored": prev_cluster, "tracks": prev_tracks, "links": before}),
            &json!({"ignored": ignored}),
        )
        .await?;
        if let Some(c) = cluster_id {
            sqlx::query("UPDATE face_clusters SET ignored = ?1 WHERE id = ?2")
                .bind(ignored as i64)
                .bind(c)
                .execute(&mut *tx)
                .await?;
        }
        let mut touched: BTreeSet<i64> = BTreeSet::new();
        for (id, _, cluster) in &prev_tracks {
            if ignored {
                sqlx::query(
                    "UPDATE face_tracks SET ignored = 1, cluster_id = NULL, cluster_sim = NULL WHERE id = ?1",
                )
                .bind(id)
                .execute(&mut *tx)
                .await?;
                touched.extend(*cluster);
            } else {
                sqlx::query("UPDATE face_tracks SET ignored = 0 WHERE id = ?1")
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        for c in touched {
            refresh_cluster(&mut tx, c).await?;
            refresh_sims(&mut tx, c).await?;
        }
        self.rematch_tracks(&mut tx, None).await?;
        refresh_cluster_people(&mut tx).await?;
        let after = links(&mut tx).await?;
        tx.commit().await?;
        Ok(ActionOutcome {
            audit_id,
            person_id: None,
            person_created: false,
            refs_added: 0,
            tracks_changed: diff_links(&before, &after).len(),
            person_tracks: 0,
        })
    }

    /// Hide (or show) a cluster on the People page: a stranger the user doesn't care about.
    pub async fn set_hidden(
        &self,
        db: &Db,
        cluster_id: i64,
        hidden: bool,
        actor: Actor,
    ) -> anyhow::Result<ActionOutcome> {
        let _g = self.lock.lock().await;
        let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
        let prev: i64 =
            sqlx::query_scalar::<_, i64>("SELECT hidden FROM face_clusters WHERE id = ?1")
                .bind(cluster_id)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or_else(|| anyhow::anyhow!("no face cluster {cluster_id}"))?;
        let audit_id = audit(
            &mut tx,
            actor,
            "face.hide",
            &json!({"cluster_id": cluster_id, "hidden": prev}),
            &json!({"hidden": hidden}),
        )
        .await?;
        sqlx::query("UPDATE face_clusters SET hidden = ?1 WHERE id = ?2")
            .bind(hidden as i64)
            .bind(cluster_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(ActionOutcome {
            audit_id,
            person_id: None,
            person_created: false,
            refs_added: 0,
            tracks_changed: 0,
            person_tracks: 0,
        })
    }

    /// Undo one audited face action, then re-derive every link. Recorded as an `undo` row.
    pub async fn undo(
        &self,
        db: &Db,
        audit_id: i64,
        actor: Actor,
    ) -> anyhow::Result<ActionOutcome> {
        let _g = self.lock.lock().await;
        let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
        let (action, before, after) = audit_row(&mut tx, audit_id).await?;
        let before_links = links(&mut tx).await?;
        let mut person_id = None;
        let mut refs_removed = 0;
        match action.as_str() {
            "face.name_cluster" | "face.confirm_track" | "face.reject_track" => {
                person_id = after["person_id"].as_i64();
                refs_removed = delete_refs_of(&mut tx, audit_id).await?;
                if let Some(pid) = person_id
                    && after["person_created"].as_bool() == Some(true)
                {
                    delete_person_if_unused(&mut tx, pid).await?;
                }
            }
            "face.merge_clusters" => {
                let other = before["cluster_id"].as_i64().unwrap_or_default();
                let keep = after["cluster_id"].as_i64().unwrap_or_default();
                let ids: Vec<i64> = ids_of(&before["face_track_ids"]);
                let model: Option<String> =
                    sqlx::query_scalar("SELECT embedding_model FROM face_clusters WHERE id = ?1")
                        .bind(keep)
                        .fetch_optional(&mut *tx)
                        .await?;
                if let Some(model) = model {
                    let id = recreate_cluster(&mut tx, other, &model).await?;
                    sqlx::query("UPDATE face_clusters SET ignored = ?1, hidden = ?2 WHERE id = ?3")
                        .bind(before["ignored"].as_i64().unwrap_or(0))
                        .bind(before["hidden"].as_i64().unwrap_or(0))
                        .bind(id)
                        .execute(&mut *tx)
                        .await?;
                    for t in &ids {
                        sqlx::query("UPDATE face_tracks SET cluster_id = ?1 WHERE id = ?2 AND cluster_id = ?3")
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
            "face.split" => {
                refs_removed = delete_refs_of(&mut tx, audit_id).await?;
                let old = before["cluster_id"].as_i64().unwrap_or_default();
                let new = after["new_cluster_id"].as_i64().unwrap_or_default();
                let model: Option<String> = sqlx::query_scalar(
                    "SELECT embedding_model FROM face_clusters WHERE id IN (?1, ?2) LIMIT 1",
                )
                .bind(old)
                .bind(new)
                .fetch_optional(&mut *tx)
                .await?;
                if let Some(model) = model {
                    let id = recreate_cluster(&mut tx, old, &model).await?;
                    for t in ids_of(&before["face_track_ids"]) {
                        sqlx::query("UPDATE face_tracks SET cluster_id = ?1 WHERE id = ?2 AND cluster_id = ?3")
                            .bind(id)
                            .bind(t)
                            .bind(new)
                            .execute(&mut *tx)
                            .await?;
                    }
                    for c in [id, new] {
                        refresh_cluster(&mut tx, c).await?;
                        refresh_sims(&mut tx, c).await?;
                    }
                }
            }
            "face.ignore" => {
                if let (Some(c), Some(v)) = (
                    before["cluster_id"].as_i64(),
                    before["cluster_ignored"].as_i64(),
                ) {
                    sqlx::query("UPDATE face_clusters SET ignored = ?1 WHERE id = ?2")
                        .bind(v)
                        .bind(c)
                        .execute(&mut *tx)
                        .await?;
                }
                let mut touched: BTreeSet<i64> = BTreeSet::new();
                for t in before["tracks"].as_array().into_iter().flatten() {
                    let (Some(id), Some(v)) = (t[0].as_i64(), t[1].as_i64()) else {
                        continue;
                    };
                    sqlx::query("UPDATE face_tracks SET ignored = ?1 WHERE id = ?2")
                        .bind(v)
                        .bind(id)
                        .execute(&mut *tx)
                        .await?;
                    // Back into the cluster it left (entries before that was recorded have
                    // no third element: those tracks never left).
                    let Some(old) = t.get(2).and_then(Value::as_i64) else {
                        continue;
                    };
                    let cur: Option<(Option<i64>, Option<String>)> = sqlx::query_as(
                        "SELECT cluster_id, embedding_model FROM face_tracks WHERE id = ?1",
                    )
                    .bind(id)
                    .fetch_optional(&mut *tx)
                    .await?;
                    let Some((None, Some(model))) = cur else {
                        continue;
                    };
                    let c = recreate_cluster(&mut tx, old, &model).await?;
                    sqlx::query("UPDATE face_tracks SET cluster_id = ?1 WHERE id = ?2")
                        .bind(c)
                        .bind(id)
                        .execute(&mut *tx)
                        .await?;
                    touched.insert(c);
                }
                for c in touched {
                    refresh_cluster(&mut tx, c).await?;
                    refresh_sims(&mut tx, c).await?;
                }
            }
            "face.hide" => {
                if let (Some(c), Some(v)) =
                    (before["cluster_id"].as_i64(), before["hidden"].as_i64())
                {
                    sqlx::query("UPDATE face_clusters SET hidden = ?1 WHERE id = ?2")
                        .bind(v)
                        .bind(c)
                        .execute(&mut *tx)
                        .await?;
                }
            }
            other => anyhow::bail!("audit entry {audit_id} ({other}) is not a face action"),
        }
        self.rematch_tracks(&mut tx, None).await?;
        refresh_cluster_people(&mut tx).await?;
        let after_links = links(&mut tx).await?;
        let changed = diff_links(&before_links, &after_links);
        let undo_id = mark_undone(
            &mut tx,
            actor,
            audit_id,
            &action,
            refs_removed,
            changed.len(),
        )
        .await?;
        let person_tracks = match person_id {
            Some(p) => person_face_tracks(&mut tx, p).await?,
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

    /// Face clusters, most tracks first, with a mosaic and the person they look like.
    /// `min_tracks` hides singletons when > 1; hidden and ignored clusters are included
    /// (flagged) only when `all`.
    pub async fn clusters(
        &self,
        db: &Db,
        min_tracks: i64,
        all: bool,
    ) -> anyhow::Result<Vec<FaceClusterSummary>> {
        let pool = db.pool();
        let rows = sqlx::query(
            "SELECT k.id, k.tracks, k.clips, k.seen_s, k.first_utc, k.last_utc, k.person_id, p.name,
                k.ignored, k.hidden,
                (SELECT count(*) FROM face_tracks f WHERE f.cluster_id = k.id AND f.person_id IS NOT NULL) AS assigned,
                (SELECT count(*) FROM face_tracks f WHERE f.cluster_id = k.id AND f.suspect IS NOT NULL) AS suspect
             FROM face_clusters k LEFT JOIN people p ON p.id = k.person_id
             WHERE k.tracks >= ?1 AND (?2 OR (k.ignored = 0 AND k.hidden = 0))
               AND EXISTS (SELECT 1 FROM face_tracks f WHERE f.cluster_id = k.id AND f.ignored = 0
                           AND f.clip_id IN (SELECT id FROM clips WHERE deleted_at IS NULL))
             ORDER BY k.tracks DESC, k.seen_s DESC, k.id",
        )
        .bind(min_tracks)
        .bind(all)
        .fetch_all(pool)
        .await?;
        let mut out = Vec::new();
        for r in rows {
            let id: i64 = r.get("id");
            let faces = cluster_faces(db, id, 8).await?;
            let suggestion = sqlx::query(
                "SELECT c.person_id, p.name, max(c.score) AS score, count(*) AS n FROM face_candidates c
                 JOIN face_tracks f ON f.id = c.face_track_id JOIN people p ON p.id = c.person_id
                 WHERE f.cluster_id = ?1 AND c.rank = 1 AND f.person_id IS NULL
                 GROUP BY c.person_id ORDER BY n DESC, score DESC LIMIT 1",
            )
            .bind(id)
            .fetch_optional(pool)
            .await?
            .map(|s| Suggestion {
                person_id: s.get("person_id"),
                name: s.get("name"),
                score: r3f(s.get("score")),
                tracks: s.get("n"),
            });
            out.push(FaceClusterSummary {
                cluster_id: id,
                tracks: r.get("tracks"),
                clips: r.get("clips"),
                seen_s: r.get("seen_s"),
                first_utc: r.get("first_utc"),
                last_utc: r.get("last_utc"),
                person_id: r.get("person_id"),
                person_name: r.get("name"),
                ignored: r.get::<i64, _>("ignored") == 1,
                hidden: r.get::<i64, _>("hidden") == 1,
                assigned_tracks: r.get("assigned"),
                suspect_tracks: r.get("suspect"),
                faces,
                suggestion,
            });
        }
        Ok(out)
    }

    /// Every face of a cluster (best first).
    pub async fn cluster_members(&self, db: &Db, cluster_id: i64) -> anyhow::Result<Vec<FaceRef>> {
        cluster_faces(db, cluster_id, i64::MAX).await
    }

    pub async fn candidates(&self, db: &Db, track_id: i64) -> anyhow::Result<Vec<FaceCandidate>> {
        Ok(sqlx::query(
            "SELECT c.person_id, p.name, c.rank, c.score, c.assigned, c.evidence_json
             FROM face_candidates c JOIN people p ON p.id = c.person_id
             WHERE c.face_track_id = ?1 ORDER BY c.rank",
        )
        .bind(track_id)
        .fetch_all(db.pool())
        .await?
        .iter()
        .map(|r| FaceCandidate {
            person_id: r.get("person_id"),
            name: r.get("name"),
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
}

// ---------------------------------------------------------------------------------------
// Shared helpers (also used by the People facade).

const FACE_REF_SELECT: &str = "SELECT f.id, f.clip_id, coalesce(f.best_t, f.t0) AS t, f.t0, f.t1, f.best_thumb,
        f.quality, f.max_w, f.suspect, f.person_id, f.person_source, f.cluster_sim FROM face_tracks f";

pub(crate) fn face_ref(r: &sqlx::sqlite::SqliteRow) -> FaceRef {
    FaceRef {
        track_id: r.get("id"),
        clip_id: r.get("clip_id"),
        t: r.get("t"),
        t0: r.get("t0"),
        t1: r.get("t1"),
        thumb: r.get("best_thumb"),
        quality: r.get("quality"),
        max_w: r.get("max_w"),
        suspect: r.get("suspect"),
        person_id: r.get("person_id"),
        person_source: r.get("person_source"),
        cluster_sim: r.get("cluster_sim"),
    }
}

async fn cluster_faces(db: &Db, cluster: i64, limit: i64) -> anyhow::Result<Vec<FaceRef>> {
    Ok(sqlx::query(&format!(
        "{FACE_REF_SELECT} WHERE f.cluster_id = ?1 AND f.ignored = 0
           AND f.clip_id IN (SELECT id FROM clips WHERE deleted_at IS NULL) ORDER BY f.suspect IS NOT NULL, f.quality DESC, f.id LIMIT ?2"
    ))
    .bind(cluster)
    .bind(limit)
    .fetch_all(db.pool())
    .await?
    .iter()
    .map(face_ref)
    .collect())
}

/// Faces of a person (best first).
pub async fn person_faces(db: &Db, person: i64, limit: i64) -> anyhow::Result<Vec<FaceRef>> {
    Ok(sqlx::query(&format!(
        "{FACE_REF_SELECT} WHERE f.person_id = ?1 AND f.clip_id IN (SELECT id FROM clips WHERE deleted_at IS NULL)
         ORDER BY f.quality DESC, f.id LIMIT ?2"
    ))
    .bind(person)
    .bind(limit)
    .fetch_all(db.pool())
    .await?
    .iter()
    .map(face_ref)
    .collect())
}

fn r3(x: f32) -> f64 {
    (x as f64 * 1000.0).round() / 1000.0
}
fn r3f(x: f64) -> f64 {
    (x * 1000.0).round() / 1000.0
}

fn ids_of(v: &Value) -> Vec<i64> {
    v.as_array()
        .map(|a| a.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default()
}

async fn load_clusters(
    tx: &mut SqliteConnection,
    model: &str,
) -> anyhow::Result<Vec<(i64, Vec<f32>)>> {
    Ok(sqlx::query_as::<_, (i64, Vec<u8>)>(
        "SELECT id, centroid FROM face_clusters WHERE embedding_model = ?1 AND tracks > 0 AND ignored = 0 ORDER BY id",
    )
    .bind(model)
    .fetch_all(&mut *tx)
    .await?
    .into_iter()
    .map(|(id, c)| (id, decode(&c)))
    .chain(
        // Ignored clusters still collect their look-alikes (so "not a person" holds for
        // future faces too), compared last.
        sqlx::query_as::<_, (i64, Vec<u8>)>(
            "SELECT id, centroid FROM face_clusters WHERE embedding_model = ?1 AND tracks > 0 AND ignored = 1 ORDER BY id",
        )
        .bind(model)
        .fetch_all(&mut *tx)
        .await?
        .into_iter()
        .map(|(id, c)| (id, decode(&c))),
    )
    .collect())
}

/// Recompute a cluster's centroid, counts and cover from its members; drop it when empty
/// (unless the user ignored it: the flag must survive).
pub(crate) async fn refresh_cluster(tx: &mut SqliteConnection, id: i64) -> anyhow::Result<()> {
    let rows: Vec<(i64, Vec<u8>, f64, i64, f64, f64, Option<i64>)> = sqlx::query_as(
        "SELECT f.id, f.embedding_mean, f.quality, f.clip_id, f.t0, f.t1, c.start_utc FROM face_tracks f
         JOIN clips c ON c.id = f.clip_id WHERE f.cluster_id = ?1 AND f.embedding_mean IS NOT NULL",
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await?;
    if rows.is_empty() {
        sqlx::query("UPDATE face_tracks SET cluster_id = NULL WHERE cluster_id = ?1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM face_clusters WHERE id = ?1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        return Ok(());
    }
    let mut sum: Vec<f32> = Vec::new();
    for (_, e, q, ..) in &rows {
        let e = decode(e);
        let w = (*q as f32).max(0.05);
        if sum.is_empty() {
            sum = vec![0.0; e.len()];
        }
        if sum.len() == e.len() {
            for (a, x) in sum.iter_mut().zip(&e) {
                *a += x * w;
            }
        }
    }
    let c = normalize(sum);
    let clips: BTreeSet<i64> = rows.iter().map(|r| r.3).collect();
    let seen: f64 = rows.iter().map(|r| r.5 - r.4).sum();
    let first = rows.iter().filter_map(|r| r.6).min();
    let last = rows.iter().filter_map(|r| r.6).max();
    let cover = rows
        .iter()
        .max_by(|a, b| a.2.total_cmp(&b.2).then(b.0.cmp(&a.0)))
        .map(|r| r.0);
    sqlx::query(
        "UPDATE face_clusters SET centroid = ?1, tracks = ?2, clips = ?3, seen_s = ?4, first_utc = ?5,
            last_utc = ?6, cover_track = ?7, updated_at = ?8 WHERE id = ?9",
    )
    .bind(encode(&c))
    .bind(rows.len() as i64)
    .bind(clips.len() as i64)
    .bind(r3f(seen))
    .bind(first)
    .bind(last)
    .bind(cover)
    .bind(now_ms())
    .bind(id)
    .execute(&mut *tx)
    .await?;
    Ok(())
}

async fn refresh_sims(tx: &mut SqliteConnection, id: i64) -> anyhow::Result<()> {
    let c: Option<Vec<u8>> = sqlx::query_scalar("SELECT centroid FROM face_clusters WHERE id = ?1")
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
    let Some(c) = c.map(|b| decode(&b)) else {
        return Ok(());
    };
    let rows: Vec<(i64, Vec<u8>)> = sqlx::query_as(
        "SELECT id, embedding_mean FROM face_tracks WHERE cluster_id = ?1 AND embedding_mean IS NOT NULL",
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await?;
    for (t, e) in rows {
        sqlx::query("UPDATE face_tracks SET cluster_sim = ?1 WHERE id = ?2")
            .bind(r3(cosine(&decode(&e), &c)))
            .bind(t)
            .execute(&mut *tx)
            .await?;
    }
    Ok(())
}

/// Clusters whose stored count is stale (a clip's tracks were re-made or deleted).
async fn refresh_dirty(tx: &mut SqliteConnection) -> anyhow::Result<()> {
    // Faces marked "not a person" one by one before they left their cluster for it.
    sqlx::query(
        "UPDATE face_tracks SET cluster_id = NULL, cluster_sim = NULL
         WHERE ignored = 1 AND cluster_id IS NOT NULL",
    )
    .execute(&mut *tx)
    .await?;
    let dirty: Vec<i64> = sqlx::query_scalar(
        "SELECT k.id FROM face_clusters k
         WHERE k.tracks != (SELECT count(*) FROM face_tracks f WHERE f.cluster_id = k.id)",
    )
    .fetch_all(&mut *tx)
    .await?;
    for id in dirty {
        refresh_cluster(tx, id).await?;
    }
    Ok(())
}

/// Do two clusters ever have faces on screen at the same time (then they are two people)?
async fn co_visible(tx: &mut SqliteConnection, a: i64, b: i64) -> anyhow::Result<bool> {
    let n: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM face_tracks x JOIN face_tracks y ON y.clip_id = x.clip_id
         WHERE x.cluster_id = ?1 AND y.cluster_id = ?2 AND x.t0 < y.t1 AND y.t0 < x.t1",
    )
    .bind(a)
    .bind(b)
    .fetch_one(&mut *tx)
    .await?;
    Ok(n > 0)
}

async fn keep_of(tx: &mut SqliteConnection, a: i64, b: i64) -> anyhow::Result<(i64, i64)> {
    let n = |id: i64| {
        sqlx::query_scalar::<_, i64>("SELECT tracks FROM face_clusters WHERE id = ?1").bind(id)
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

/// Each cluster's person: who most of its tracks are assigned to (≥ half), else none.
pub(crate) async fn refresh_cluster_people(tx: &mut SqliteConnection) -> anyhow::Result<()> {
    let rows: Vec<(i64, Option<i64>, i64)> = sqlx::query_as(
        "SELECT cluster_id, person_id, count(*) FROM face_tracks
         WHERE cluster_id IS NOT NULL GROUP BY cluster_id, person_id",
    )
    .fetch_all(&mut *tx)
    .await?;
    let mut by: BTreeMap<i64, (i64, Option<(i64, i64)>)> = BTreeMap::new();
    for (c, p, n) in rows {
        let e = by.entry(c).or_insert((0, None));
        e.0 += n;
        if let Some(p) = p
            && e.1.is_none_or(|b| n > b.1)
        {
            e.1 = Some((p, n));
        }
    }
    let ids: Vec<i64> = sqlx::query_scalar("SELECT id FROM face_clusters")
        .fetch_all(&mut *tx)
        .await?;
    for id in ids {
        let person = by
            .get(&id)
            .and_then(|(total, best)| best.filter(|b| b.1 * 2 >= *total).map(|b| b.0));
        sqlx::query(
            "UPDATE face_clusters SET person_id = ?1 WHERE id = ?2 AND person_id IS NOT ?1",
        )
        .bind(person)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    }
    Ok(())
}

async fn one_track(tx: &mut SqliteConnection, id: i64) -> anyhow::Result<FTrack> {
    sqlx::query(&format!("{FTRACK_SELECT} WHERE f.id = ?1"))
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .map(|r| ftrack(&r))
        .filter(|t| t.emb.is_some())
        .ok_or_else(|| {
            anyhow::anyhow!("no face track {id} with an embedding (too small faces have none)")
        })
}

/// Up to `max` good tracks spread over capture time (each time slice gives its best);
/// with none good enough, the single best one.
fn pick_refs(members: &[FTrack], min_quality: f32, max: usize) -> Vec<FTrack> {
    let mut good: Vec<&FTrack> = members
        .iter()
        .filter(|t| {
            t.emb.is_some() && t.quality >= min_quality && t.suspect.is_none() && !t.is_ignored()
        })
        .collect();
    if good.is_empty() {
        return members
            .iter()
            .filter(|t| t.emb.is_some())
            .max_by(|a, b| a.quality.total_cmp(&b.quality))
            .cloned()
            .into_iter()
            .collect();
    }
    if good.len() <= max {
        return good.into_iter().cloned().collect();
    }
    good.sort_by_key(|t| (t.at().unwrap_or(0), t.id));
    let n = good.len();
    let mut picked: BTreeSet<usize> = BTreeSet::new();
    for s in 0..max {
        let (a, b) = (s * n / max, ((s + 1) * n / max).max(s * n / max + 1));
        if let Some(k) = (a..b.min(n)).max_by(|&x, &y| good[x].quality.total_cmp(&good[y].quality))
        {
            picked.insert(k);
        }
    }
    picked.into_iter().map(|k| good[k].clone()).collect()
}

/// Every face track's person (audit before/after, change counts).
async fn links(tx: &mut SqliteConnection) -> anyhow::Result<Vec<(i64, i64)>> {
    Ok(sqlx::query_as(
        "SELECT id, person_id FROM face_tracks WHERE person_id IS NOT NULL ORDER BY id",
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

async fn person_face_tracks(tx: &mut SqliteConnection, p: i64) -> anyhow::Result<i64> {
    Ok(
        sqlx::query_scalar("SELECT count(*) FROM face_tracks WHERE person_id = ?1")
            .bind(p)
            .fetch_one(&mut *tx)
            .await?,
    )
}

/// The person an action is for: created (named, trimmed, non-empty) or checked.
pub(crate) async fn resolve_target(
    tx: &mut SqliteConnection,
    target: PersonTarget,
    now: i64,
) -> anyhow::Result<(i64, bool)> {
    match target {
        PersonTarget::New { name } => {
            let name = name.trim();
            anyhow::ensure!(!name.is_empty(), "a name is needed");
            let id: i64 = sqlx::query_scalar(
                "INSERT INTO people (name, created_at) VALUES (?1, ?2) RETURNING id",
            )
            .bind(name)
            .bind(now)
            .fetch_one(&mut *tx)
            .await?;
            Ok((id, true))
        }
        PersonTarget::Existing(id) => {
            let n: i64 = sqlx::query_scalar("SELECT count(*) FROM people WHERE id = ?1")
                .bind(id)
                .fetch_one(&mut *tx)
                .await?;
            anyhow::ensure!(n == 1, "no person {id}");
            Ok((id, false))
        }
    }
}

/// A new person's cover: their best face.
pub(crate) async fn set_cover(tx: &mut SqliteConnection, person: i64) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE people SET cover_face = (SELECT id FROM face_tracks WHERE person_id = ?1
            ORDER BY quality DESC, id LIMIT 1) WHERE id = ?1 AND cover_face IS NULL",
    )
    .bind(person)
    .execute(&mut *tx)
    .await?;
    Ok(())
}

pub(crate) async fn audit(
    tx: &mut SqliteConnection,
    actor: Actor,
    action: &str,
    before: &Value,
    after: &Value,
) -> anyhow::Result<i64> {
    dailies_core::audit::record(tx, actor, action, before, after).await
}

pub(crate) async fn set_after(
    tx: &mut SqliteConnection,
    id: i64,
    after: &Value,
) -> anyhow::Result<()> {
    dailies_core::audit::set_after(tx, id, after).await
}

/// `(action, before, after)` of an audit row that is not undone yet.
pub(crate) async fn audit_row(
    tx: &mut SqliteConnection,
    id: i64,
) -> anyhow::Result<(String, Value, Value)> {
    dailies_core::audit::row(tx, id).await
}

pub(crate) async fn mark_undone(
    tx: &mut SqliteConnection,
    actor: Actor,
    audit_id: i64,
    action: &str,
    refs_removed: usize,
    changed: usize,
) -> anyhow::Result<i64> {
    dailies_core::audit::mark_undone(tx, actor, audit_id, action, refs_removed, changed).await
}

async fn delete_refs_of(tx: &mut SqliteConnection, audit_id: i64) -> anyhow::Result<usize> {
    Ok(
        sqlx::query("DELETE FROM person_face_refs WHERE audit_id = ?1")
            .bind(audit_id)
            .execute(&mut *tx)
            .await?
            .rows_affected() as usize,
    )
}

/// Delete a person an undone action created, if nothing else refers to them.
pub(crate) async fn delete_person_if_unused(
    tx: &mut SqliteConnection,
    pid: i64,
) -> anyhow::Result<bool> {
    let used: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM person_voice_refs WHERE person_id = ?1)
              + (SELECT count(*) FROM person_face_refs WHERE person_id = ?1)
              + (SELECT count(*) FROM speaker_tracks WHERE person_id = ?1
                   AND coalesce(person_source, '') != 'voice')
              + (SELECT count(*) FROM people WHERE id = ?1 AND is_operator = 1)",
    )
    .bind(pid)
    .fetch_one(&mut *tx)
    .await?;
    if used == 0 {
        sqlx::query("UPDATE face_tracks SET person_id = NULL, person_conf = NULL, person_source = NULL WHERE person_id = ?1")
            .bind(pid)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM people WHERE id = ?1")
            .bind(pid)
            .execute(&mut *tx)
            .await?;
    }
    Ok(used == 0)
}

/// A cluster under `id` again (or a fresh id if that one is taken).
async fn recreate_cluster(tx: &mut SqliteConnection, id: i64, model: &str) -> anyhow::Result<i64> {
    let taken: i64 = sqlx::query_scalar("SELECT count(*) FROM face_clusters WHERE id = ?1")
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    let now = now_ms();
    Ok(if taken == 0 {
        sqlx::query_scalar(
            "INSERT INTO face_clusters (id, embedding_model, centroid, created_at, updated_at)
             VALUES (?1, ?2, x'', ?3, ?3) RETURNING id",
        )
        .bind(id)
        .bind(model)
        .bind(now)
        .fetch_one(&mut *tx)
        .await?
    } else {
        // The old id exists (a merge undo where `other` was re-created already): keep it.
        id
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(x: &[f32]) -> Vec<f32> {
        normalize(x.to_vec())
    }

    #[test]
    fn faces_on_screen_together_get_different_clusters() {
        let a = v(&[1.0, 0.0, 0.0]);
        let b = v(&[0.95, 0.3, 0.0]);
        let c1 = v(&[1.0, 0.1, 0.0]);
        // Both look like c1 but are on screen at the same time: only the closer joins.
        let r = assign_clip_tracks(&[(&a, (0.0, 5.0)), (&b, (2.0, 6.0))], &[&c1], 0.42);
        assert_eq!(r[0].map(|x| x.0), Some(0));
        assert_eq!(r[1], None);
        // One after the other (left and came back): both join.
        let r = assign_clip_tracks(&[(&a, (0.0, 5.0)), (&b, (6.0, 9.0))], &[&c1], 0.42);
        assert!(r[0].is_some() && r[1].is_some());
    }

    fn sc(person: i64, score: f32) -> Score {
        Score {
            person_id: person,
            score,
            ref_sim: score,
            best_ref: 1,
            age_years: None,
            refs_above: 1,
            negative_sim: None,
        }
    }

    #[test]
    fn decisions() {
        let p: FaceParams = (&FacesConfig::default()).into();
        assert_eq!(
            decide(&[sc(1, 0.6)], 0.8, false, &p),
            FaceDecision::Assigned
        );
        assert_eq!(decide(&[sc(1, 0.6)], 0.8, true, &p), FaceDecision::Suspect);
        assert_eq!(
            decide(&[sc(1, 0.4)], 0.8, false, &p),
            FaceDecision::BelowThreshold
        );
        assert_eq!(
            decide(&[sc(1, 0.6), sc(2, 0.57)], 0.8, false, &p),
            FaceDecision::Ambiguous
        );
        // Low quality needs more.
        assert_eq!(
            decide(&[sc(1, 0.5)], 0.1, false, &p),
            FaceDecision::BelowThreshold
        );
        assert_eq!(
            decide(&[sc(1, 0.6)], 0.1, false, &p),
            FaceDecision::Assigned
        );
        let mut n = sc(1, 0.6);
        n.negative_sim = Some(0.7);
        assert_eq!(decide(&[n], 0.8, false, &p), FaceDecision::Negative);
    }
}
