//! The People facade (P6-T3/T4/T5): one API over [`Faces`] and [`Voices`] for the People
//! UI, `dailiesd people` and tests. Every change is an `audit_log` row and undoable
//! (except "forget", which deletes data on purpose); links are re-derived after each.
//!
//! Locks: actions that touch both sides take the voices lock, then the faces lock.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use dailies_core::db::now_ms;
use dailies_core::{Db, Library};
use serde::Serialize;
use serde_json::{Value, json};
use sqlx::Row;

use super::joint::{self, LinkQuestion};
use super::service::{
    self, FaceClusterSummary, FaceRef, SharedFaces, audit, audit_row, face_ref, mark_undone,
};
use crate::voices::{
    Actor, ClusterSummary, EnrolSource, OperatorSuggestion, PersonTarget, PersonVoice, SharedVoices,
};

/// Shown on the People page and in the docs.
pub const NOTICE: &str = "Face and voice recognition runs on this computer only. Face and voice data (embeddings, exemplars) leave it only inside your library backup in your own Google Drive. The face models (InsightFace SCRFD and ArcFace) are licensed for non-commercial research use only.";

pub struct People {
    pub faces: SharedFaces,
    pub voices: SharedVoices,
}

pub type SharedPeople = Arc<People>;

/// `"seen"`, `"heard"` or `"seen + heard"`.
pub fn source_label(seen: bool, heard: bool) -> Option<&'static str> {
    match (seen, heard) {
        (true, true) => Some("seen + heard"),
        (true, false) => Some("seen"),
        (false, true) => Some("heard"),
        _ => None,
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PersonCard {
    pub person_id: i64,
    pub name: Option<String>,
    pub is_operator: bool,
    pub cover: Option<FaceRef>,
    pub face_tracks: i64,
    pub speaker_tracks: i64,
    pub clips: i64,
    pub seen_clips: i64,
    pub heard_clips: i64,
    pub first_date: Option<String>,
    pub last_date: Option<String>,
    pub source: Option<&'static str>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PeopleOverview {
    pub people: Vec<PersonCard>,
    /// Unnamed face clusters (not hidden or ignored), most faces first.
    pub face_clusters: Vec<FaceClusterSummary>,
    /// Unnamed voice clusters, most speech first.
    pub voice_clusters: Vec<ClusterSummary>,
    /// Face–voice links to confirm, and conflicts.
    pub questions: Vec<LinkQuestion>,
    pub operator: Option<OperatorSuggestion>,
    pub hidden_clusters: i64,
    pub ignored_clusters: i64,
    /// Faces too small to recognise, and tracks waiting for clustering.
    pub small_faces: i64,
    pub unclustered_faces: i64,
    pub notice: &'static str,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Range {
    pub t0: f64,
    pub t1: f64,
    /// `seen` or `heard`.
    pub source: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct Appearance {
    pub clip_id: i64,
    pub clip_name: String,
    pub local_date: Option<String>,
    pub start_utc: Option<i64>,
    pub tz_offset_min: Option<i64>,
    pub duration_s: Option<f64>,
    pub source: &'static str,
    pub ranges: Vec<Range>,
    /// The best face of the person in that clip.
    pub face: Option<FaceRef>,
}

#[derive(Debug, Clone, Serialize)]
pub struct OftenWith {
    pub person_id: i64,
    pub name: Option<String>,
    pub clips: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct PersonPage {
    pub card: PersonCard,
    pub notes: Option<String>,
    pub faces: Vec<FaceRef>,
    pub face_clusters: Vec<i64>,
    pub voice: PersonVoice,
    pub face_refs: i64,
    pub appearances: Vec<Appearance>,
    pub often_with: Vec<OftenWith>,
    /// Faces and voices that might be this person (candidates below the threshold).
    pub maybe_faces: Vec<FaceRef>,
}

/// A person seen or heard in a clip (the detail panel), or an unnamed face.
#[derive(Debug, Clone, Serialize)]
pub struct ClipPerson {
    pub person_id: Option<i64>,
    pub name: Option<String>,
    pub face_cluster_id: Option<i64>,
    pub source: &'static str,
    pub ranges: Vec<Range>,
    pub face: Option<FaceRef>,
    pub is_operator: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ActionRow {
    pub audit_id: i64,
    pub at: i64,
    pub actor: String,
    pub action: String,
    pub summary: String,
    pub undone: bool,
    pub undoable: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct Outcome {
    pub audit_id: i64,
    pub person_id: Option<i64>,
    pub tracks_changed: usize,
}

impl From<service::ActionOutcome> for Outcome {
    fn from(o: service::ActionOutcome) -> Self {
        Self {
            audit_id: o.audit_id,
            person_id: o.person_id,
            tracks_changed: o.tracks_changed,
        }
    }
}
impl From<crate::voices::ActionOutcome> for Outcome {
    fn from(o: crate::voices::ActionOutcome) -> Self {
        Self {
            audit_id: o.audit_id,
            person_id: o.person_id,
            tracks_changed: o.tracks_changed,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ForgetReport {
    pub person_id: i64,
    pub face_refs: u64,
    pub voice_refs: u64,
    pub face_tracks: u64,
    pub speaker_tracks: u64,
    pub thumbs_deleted: usize,
    pub audit_id: i64,
}

fn merge_ranges(mut v: Vec<Range>) -> Vec<Range> {
    v.sort_by(|a, b| a.t0.total_cmp(&b.t0).then(a.source.cmp(b.source)));
    let mut out: Vec<Range> = Vec::new();
    for r in v {
        if let Some(l) = out.iter_mut().rev().find(|l| l.source == r.source)
            && r.t0 <= l.t1 + 1.0
        {
            l.t1 = l.t1.max(r.t1);
            continue;
        }
        out.push(r);
    }
    out.sort_by(|a, b| a.t0.total_cmp(&b.t0));
    out
}

/// People cards; only clips still in the library count (D78).
const PERSON_SQL: &str = "WITH ft AS (SELECT clip_id, person_id FROM face_tracks
            WHERE clip_id IN (SELECT id FROM clips WHERE deleted_at IS NULL)),
          st AS (SELECT clip_id, person_id FROM speaker_tracks
            WHERE clip_id IN (SELECT id FROM clips WHERE deleted_at IS NULL))
     SELECT p.id, p.name, p.is_operator, p.cover_face, p.notes,
        (SELECT count(*) FROM ft f WHERE f.person_id = p.id) AS faces,
        (SELECT count(*) FROM st s WHERE s.person_id = p.id) AS speakers,
        (SELECT count(DISTINCT clip_id) FROM ft f WHERE f.person_id = p.id) AS seen,
        (SELECT count(DISTINCT clip_id) FROM st s WHERE s.person_id = p.id) AS heard,
        (SELECT count(DISTINCT clip_id) FROM (SELECT clip_id FROM ft WHERE person_id = p.id
            UNION SELECT clip_id FROM st WHERE person_id = p.id)) AS clips,
        (SELECT min(c.local_date) FROM clips c WHERE c.id IN (SELECT clip_id FROM ft WHERE person_id = p.id
            UNION SELECT clip_id FROM st WHERE person_id = p.id)) AS first_date,
        (SELECT max(c.local_date) FROM clips c WHERE c.id IN (SELECT clip_id FROM ft WHERE person_id = p.id
            UNION SELECT clip_id FROM st WHERE person_id = p.id)) AS last_date
     FROM people p";

async fn face_by_id(db: &Db, id: Option<i64>) -> anyhow::Result<Option<FaceRef>> {
    let Some(id) = id else { return Ok(None) };
    Ok(sqlx::query(
        "SELECT f.id, f.clip_id, coalesce(f.best_t, f.t0) AS t, f.t0, f.t1, f.best_thumb, f.quality, f.max_w,
            f.suspect, f.person_id, f.person_source, f.cluster_sim FROM face_tracks f WHERE f.id = ?1",
    )
    .bind(id)
    .fetch_optional(db.pool())
    .await?
    .map(|r| face_ref(&r)))
}

async fn card(db: &Db, r: &sqlx::sqlite::SqliteRow) -> anyhow::Result<PersonCard> {
    let id: i64 = r.get("id");
    let cover_id: Option<i64> = r.get("cover_face");
    // The stored cover if it is still theirs, else their best face.
    let mut cover = face_by_id(db, cover_id)
        .await?
        .filter(|f| f.person_id == Some(id));
    if cover.is_none() {
        cover = service::person_faces(db, id, 1).await?.into_iter().next();
    }
    let (seen, heard): (i64, i64) = (r.get("seen"), r.get("heard"));
    Ok(PersonCard {
        person_id: id,
        name: r.get("name"),
        is_operator: r.get::<i64, _>("is_operator") == 1,
        cover,
        face_tracks: r.get("faces"),
        speaker_tracks: r.get("speakers"),
        clips: r.get("clips"),
        seen_clips: seen,
        heard_clips: heard,
        first_date: r.get("first_date"),
        last_date: r.get("last_date"),
        source: source_label(seen > 0, heard > 0),
    })
}

impl People {
    pub fn new(faces: SharedFaces, voices: SharedVoices) -> SharedPeople {
        Arc::new(Self { faces, voices })
    }

    // ---- reads ----

    pub async fn overview(&self, db: &Db) -> anyhow::Result<PeopleOverview> {
        let pool = db.pool();
        let rows = sqlx::query(&format!("{PERSON_SQL} ORDER BY clips DESC, p.id"))
            .fetch_all(pool)
            .await?;
        let mut people = Vec::new();
        for r in &rows {
            people.push(card(db, r).await?);
        }
        let face_clusters: Vec<FaceClusterSummary> = self
            .faces
            .clusters(db, 1, false)
            .await?
            .into_iter()
            .filter(|c| c.person_id.is_none())
            .collect();
        let voice_clusters: Vec<ClusterSummary> = self
            .voices
            .clusters(db, 1)
            .await?
            .into_iter()
            .filter(|c| c.person_id.is_none())
            .collect();
        let operator = self.voices.suggest_operator(db).await?;
        let questions = joint::link_questions(db, operator.as_ref().map(|o| o.cluster_id))
            .await?
            .into_iter()
            .filter(|q| q.state != "weak")
            .collect();
        let n = |sql: &'static str| async move {
            sqlx::query_scalar::<_, i64>(sql).fetch_one(pool).await
        };
        Ok(PeopleOverview {
            people,
            face_clusters,
            voice_clusters,
            questions,
            operator,
            hidden_clusters: n("SELECT count(*) FROM face_clusters WHERE hidden = 1").await?,
            ignored_clusters: n("SELECT count(*) FROM face_clusters WHERE ignored = 1").await?,
            small_faces: n("SELECT count(*) FROM face_tracks WHERE small = 1").await?,
            unclustered_faces: n(
                "SELECT count(*) FROM face_tracks WHERE small = 0 AND ignored = 0 AND cluster_id IS NULL AND embedding_mean IS NOT NULL",
            )
            .await?,
            notice: NOTICE,
        })
    }

    pub async fn person(&self, db: &Db, id: i64) -> anyhow::Result<Option<PersonPage>> {
        let pool = db.pool();
        let Some(r) = sqlx::query(&format!("{PERSON_SQL} WHERE p.id = ?1"))
            .bind(id)
            .fetch_optional(pool)
            .await?
        else {
            return Ok(None);
        };
        let card = card(db, &r).await?;
        let faces = service::person_faces(db, id, 24).await?;
        let face_clusters: Vec<i64> = sqlx::query_scalar(
            "SELECT id FROM face_clusters WHERE person_id = ?1 ORDER BY tracks DESC",
        )
        .bind(id)
        .fetch_all(pool)
        .await?;
        let voice = self.voices.person_voice(db, id).await?;
        let face_refs: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM person_face_refs WHERE person_id = ?1 AND kind = 'positive'",
        )
        .bind(id)
        .fetch_one(pool)
        .await?;
        // Appearances, newest first.
        let seen: Vec<(i64, f64, f64)> = sqlx::query_as(
            "SELECT clip_id, t0, t1 FROM face_tracks WHERE person_id = ?1
                   AND clip_id IN (SELECT id FROM clips WHERE deleted_at IS NULL)",
        )
        .bind(id)
        .fetch_all(pool)
        .await?;
        let heard: Vec<(i64, f64, f64)> = sqlx::query_as(
            "SELECT t.clip_id, t.t0, t.t1 FROM speaker_turns t JOIN speaker_tracks s ON s.id = t.speaker_track_id
             WHERE s.person_id = ?1 AND t.clip_id IN (SELECT id FROM clips WHERE deleted_at IS NULL)",
        )
        .bind(id)
        .fetch_all(pool)
        .await?;
        let mut by_clip: BTreeMap<i64, Vec<Range>> = BTreeMap::new();
        for (c, a, b) in seen {
            by_clip.entry(c).or_default().push(Range {
                t0: a,
                t1: b,
                source: "seen",
            });
        }
        for (c, a, b) in heard {
            by_clip.entry(c).or_default().push(Range {
                t0: a,
                t1: b,
                source: "heard",
            });
        }
        let mut appearances = Vec::new();
        for (clip, ranges) in by_clip {
            let info: Option<(
                String,
                Option<String>,
                Option<i64>,
                Option<i64>,
                Option<f64>,
            )> = sqlx::query_as(
                "SELECT original_name, local_date, start_utc, tz_offset_min, duration_s FROM clips
                 WHERE id = ?1 AND deleted_at IS NULL",
            )
            .bind(clip)
            .fetch_optional(pool)
            .await?;
            let Some((name, date, start, tz, dur)) = info else {
                continue;
            };
            let ranges = merge_ranges(ranges);
            let s = source_label(
                ranges.iter().any(|r| r.source == "seen"),
                ranges.iter().any(|r| r.source == "heard"),
            )
            .unwrap_or("seen");
            let face = sqlx::query(
                "SELECT f.id, f.clip_id, coalesce(f.best_t, f.t0) AS t, f.t0, f.t1, f.best_thumb, f.quality, f.max_w,
                    f.suspect, f.person_id, f.person_source, f.cluster_sim FROM face_tracks f
                 WHERE f.person_id = ?1 AND f.clip_id = ?2 ORDER BY f.quality DESC LIMIT 1",
            )
            .bind(id)
            .bind(clip)
            .fetch_optional(pool)
            .await?
            .map(|r| face_ref(&r));
            appearances.push(Appearance {
                clip_id: clip,
                clip_name: name,
                local_date: date,
                start_utc: start,
                tz_offset_min: tz,
                duration_s: dur,
                source: s,
                ranges,
                face,
            });
        }
        appearances.sort_by(|a, b| {
            b.start_utc
                .cmp(&a.start_utc)
                .then(b.clip_id.cmp(&a.clip_id))
        });
        let often_with: Vec<OftenWith> = sqlx::query_as::<_, (i64, Option<String>, i64)>(
            "SELECT p.id, p.name, count(DISTINCT x.clip_id) AS n FROM (
                SELECT clip_id, person_id FROM face_tracks WHERE person_id IS NOT NULL
                UNION SELECT clip_id, person_id FROM speaker_tracks WHERE person_id IS NOT NULL) x
             JOIN people p ON p.id = x.person_id
             WHERE x.person_id != ?1 AND p.is_operator = 0
               AND x.clip_id IN (SELECT id FROM clips WHERE deleted_at IS NULL) AND x.clip_id IN (
                SELECT clip_id FROM face_tracks WHERE person_id = ?1
                UNION SELECT clip_id FROM speaker_tracks WHERE person_id = ?1)
             GROUP BY p.id ORDER BY n DESC, p.id LIMIT 12",
        )
        .bind(id)
        .fetch_all(pool)
        .await?
        .into_iter()
        .map(|(person_id, name, clips)| OftenWith {
            person_id,
            name,
            clips,
        })
        .collect();
        let maybe_faces: Vec<FaceRef> = sqlx::query(
            "SELECT f.id, f.clip_id, coalesce(f.best_t, f.t0) AS t, f.t0, f.t1, f.best_thumb, f.quality, f.max_w,
                f.suspect, f.person_id, f.person_source, f.cluster_sim FROM face_candidates c
             JOIN face_tracks f ON f.id = c.face_track_id
             WHERE c.person_id = ?1 AND c.rank = 1 AND c.assigned = 0 AND f.person_id IS NULL
               AND f.clip_id IN (SELECT id FROM clips WHERE deleted_at IS NULL)
             ORDER BY c.score DESC LIMIT 12",
        )
        .bind(id)
        .fetch_all(pool)
        .await?
        .iter()
        .map(face_ref)
        .collect();
        Ok(Some(PersonPage {
            card,
            notes: r.get("notes"),
            faces,
            face_clusters,
            voice,
            face_refs,
            appearances,
            often_with,
            maybe_faces,
        }))
    }

    /// Who is seen or heard in a clip, with time ranges, plus the clip's unnamed faces
    /// (by cluster). For the detail panel and MCP.
    pub async fn clip_people(&self, db: &Db, clip: i64) -> anyhow::Result<Vec<ClipPerson>> {
        clip_people(db, clip).await
    }

    // ---- actions ----

    pub async fn name_face_cluster(
        &self,
        db: &Db,
        cluster: i64,
        target: PersonTarget,
        actor: Actor,
    ) -> anyhow::Result<Outcome> {
        Ok(self
            .faces
            .name_cluster(db, cluster, target, actor)
            .await?
            .into())
    }

    pub async fn name_voice_cluster(
        &self,
        db: &Db,
        cluster: i64,
        target: PersonTarget,
        actor: Actor,
    ) -> anyhow::Result<Outcome> {
        let o = self.voices.name_cluster(db, cluster, target, actor).await?;
        // Face candidates whose lips move with this voice may now be named.
        self.faces.rematch(db).await?;
        Ok(o.into())
    }

    pub async fn merge_voice_clusters(
        &self,
        db: &Db,
        keep: i64,
        other: i64,
        actor: Actor,
    ) -> anyhow::Result<Outcome> {
        let o = self.voices.merge_clusters(db, keep, other, actor).await?;
        self.faces.rematch(db).await?;
        Ok(o.into())
    }

    pub async fn enrol_operator(
        &self,
        db: &Db,
        voice_cluster: i64,
        name: &str,
        actor: Actor,
    ) -> anyhow::Result<Outcome> {
        let o = self
            .voices
            .enrol_operator(
                db,
                EnrolSource::Cluster(voice_cluster),
                PersonTarget::New { name: name.into() },
                actor,
            )
            .await?;
        self.faces.refresh_evidence(db).await?;
        Ok(o.into())
    }

    pub async fn reject_voice_track(
        &self,
        db: &Db,
        track: i64,
        person: i64,
        actor: Actor,
    ) -> anyhow::Result<Outcome> {
        let o = self.voices.reject_track(db, track, person, actor).await?;
        self.faces.rematch(db).await?;
        Ok(o.into())
    }

    /// Confirm a face–voice link question: the voice cluster is named after the face's
    /// person, or the face cluster after the voice's, or both after `name` when neither is
    /// named yet. One undoable action.
    pub async fn confirm_link(
        &self,
        db: &Db,
        face_cluster: i64,
        voice_cluster: i64,
        name: Option<&str>,
        actor: Actor,
    ) -> anyhow::Result<Outcome> {
        let pool = db.pool();
        let fp: Option<i64> = sqlx::query_scalar::<_, Option<i64>>(
            "SELECT person_id FROM face_clusters WHERE id = ?1",
        )
        .bind(face_cluster)
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| anyhow::anyhow!("no face cluster {face_cluster}"))?;
        let vp: Option<i64> = sqlx::query_scalar::<_, Option<i64>>(
            "SELECT person_id FROM voice_clusters WHERE id = ?1",
        )
        .bind(voice_cluster)
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| anyhow::anyhow!("no voice cluster {voice_cluster}"))?;
        let mut children = Vec::new();
        let person = match (fp, vp) {
            (Some(p), Some(q)) if p != q => {
                anyhow::bail!(
                    "the face and the voice are already named as two different people; merge the people first"
                )
            }
            (Some(p), Some(_)) => p,
            (Some(p), None) => {
                let o = self
                    .voices
                    .name_cluster(db, voice_cluster, PersonTarget::Existing(p), actor)
                    .await?;
                children.push(o.audit_id);
                p
            }
            (None, Some(q)) => {
                let o = self
                    .faces
                    .name_cluster(db, face_cluster, PersonTarget::Existing(q), actor)
                    .await?;
                children.push(o.audit_id);
                q
            }
            (None, None) => {
                let name = name
                    .map(str::trim)
                    .filter(|n| !n.is_empty())
                    .ok_or_else(|| anyhow::anyhow!("neither is named yet: give a name"))?;
                let f = self
                    .faces
                    .name_cluster(
                        db,
                        face_cluster,
                        PersonTarget::New { name: name.into() },
                        actor,
                    )
                    .await?;
                children.push(f.audit_id);
                let p = f.person_id.expect("naming returns the person");
                let v = self
                    .voices
                    .name_cluster(db, voice_cluster, PersonTarget::Existing(p), actor)
                    .await?;
                children.push(v.audit_id);
                p
            }
        };
        self.faces.rematch(db).await?;
        let mut c = pool.acquire().await?;
        let id = audit(
            &mut c,
            actor,
            "link.confirm",
            &json!({"face_cluster_id": face_cluster, "voice_cluster_id": voice_cluster}),
            &json!({"person_id": person, "children": children}),
        )
        .await?;
        Ok(Outcome {
            audit_id: id,
            person_id: Some(person),
            tracks_changed: 0,
        })
    }

    /// "Not the same person": the question isn't asked again.
    pub async fn reject_link(
        &self,
        db: &Db,
        face_cluster: i64,
        voice_cluster: i64,
        actor: Actor,
    ) -> anyhow::Result<Outcome> {
        let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
        let id = audit(
            &mut tx,
            actor,
            "link.reject",
            &json!({}),
            &json!({"face_cluster_id": face_cluster, "voice_cluster_id": voice_cluster}),
        )
        .await?;
        sqlx::query(
            "INSERT OR IGNORE INTO link_rejections (face_cluster_id, voice_cluster_id, audit_id, created_at)
             VALUES (?1, ?2, ?3, ?4)",
        )
        .bind(face_cluster)
        .bind(voice_cluster)
        .bind(id)
        .bind(now_ms())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Outcome {
            audit_id: id,
            person_id: None,
            tracks_changed: 0,
        })
    }

    pub async fn rename_person(
        &self,
        db: &Db,
        person: i64,
        name: &str,
        actor: Actor,
    ) -> anyhow::Result<Outcome> {
        let name = name.trim();
        anyhow::ensure!(!name.is_empty(), "a name is needed");
        let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
        let old: Option<Option<String>> =
            sqlx::query_scalar("SELECT name FROM people WHERE id = ?1")
                .bind(person)
                .fetch_optional(&mut *tx)
                .await?;
        let Some(old) = old else {
            anyhow::bail!("no person {person}")
        };
        let id = audit(
            &mut tx,
            actor,
            "person.rename",
            &json!({"person_id": person, "name": old}),
            &json!({"name": name}),
        )
        .await?;
        sqlx::query("UPDATE people SET name = ?1 WHERE id = ?2")
            .bind(name)
            .bind(person)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(Outcome {
            audit_id: id,
            person_id: Some(person),
            tracks_changed: 0,
        })
    }

    /// Merge two people (named twice, or a face and a voice named separately): `other`'s
    /// exemplars move to `keep` and `other` goes. Undoable.
    pub async fn merge_people(
        &self,
        db: &Db,
        keep: i64,
        other: i64,
        actor: Actor,
    ) -> anyhow::Result<Outcome> {
        anyhow::ensure!(keep != other, "a person can't be merged with themself");
        let id = {
            let _v = self.voices.lock.lock().await;
            let _f = self.faces.lock.lock().await;
            let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
            let row = |id: i64| {
                sqlx::query_as::<_, (Option<String>, i64, Option<String>, Option<i64>, i64)>(
                    "SELECT name, is_operator, notes, cover_face, created_at FROM people WHERE id = ?1",
                )
                .bind(id)
            };
            let k = row(keep)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or_else(|| anyhow::anyhow!("no person {keep}"))?;
            let o = row(other)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or_else(|| anyhow::anyhow!("no person {other}"))?;
            let face_refs: Vec<i64> =
                sqlx::query_scalar("SELECT id FROM person_face_refs WHERE person_id = ?1")
                    .bind(other)
                    .fetch_all(&mut *tx)
                    .await?;
            let voice_refs: Vec<i64> =
                sqlx::query_scalar("SELECT id FROM person_voice_refs WHERE person_id = ?1")
                    .bind(other)
                    .fetch_all(&mut *tx)
                    .await?;
            let id = audit(
                &mut tx,
                actor,
                "person.merge",
                &json!({"person_id": other, "name": o.0, "is_operator": o.1, "notes": o.2, "cover_face": o.3,
                        "created_at": o.4, "keep_is_operator": k.1, "face_refs": face_refs, "voice_refs": voice_refs}),
                &json!({"person_id": keep}),
            )
            .await?;
            sqlx::query("UPDATE person_face_refs SET person_id = ?1 WHERE person_id = ?2")
                .bind(keep)
                .bind(other)
                .execute(&mut *tx)
                .await?;
            sqlx::query("UPDATE person_voice_refs SET person_id = ?1 WHERE person_id = ?2")
                .bind(keep)
                .bind(other)
                .execute(&mut *tx)
                .await?;
            if o.1 == 1 {
                sqlx::query("UPDATE people SET is_operator = 1 WHERE id = ?1")
                    .bind(keep)
                    .execute(&mut *tx)
                    .await?;
            }
            sqlx::query("DELETE FROM people WHERE id = ?1")
                .bind(other)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            id
        };
        self.voices.rematch(db).await?;
        self.faces.rematch(db).await?;
        Ok(Outcome {
            audit_id: id,
            person_id: Some(keep),
            tracks_changed: 0,
        })
    }

    /// Undo any people action (face, voice, link, person) by its audit id.
    pub async fn undo(&self, db: &Db, audit_id: i64, actor: Actor) -> anyhow::Result<Outcome> {
        let action: Option<String> =
            sqlx::query_scalar("SELECT action FROM audit_log WHERE id = ?1")
                .bind(audit_id)
                .fetch_optional(db.pool())
                .await?;
        let Some(action) = action else {
            anyhow::bail!("no audit entry {audit_id}")
        };
        if action.starts_with("voice.") {
            let o = self.voices.undo(db, audit_id, actor).await?;
            self.faces.rematch(db).await?;
            return Ok(o.into());
        }
        if action.starts_with("face.") {
            return Ok(self.faces.undo(db, audit_id, actor).await?.into());
        }
        match action.as_str() {
            "link.confirm" => {
                let mut c = db.pool().acquire().await?;
                let (_, _, after) = audit_row(&mut c, audit_id).await?;
                drop(c);
                let mut children: Vec<i64> = after["children"]
                    .as_array()
                    .map(|a| a.iter().filter_map(Value::as_i64).collect())
                    .unwrap_or_default();
                children.reverse();
                for ch in children {
                    let a: Option<(String, Option<i64>)> =
                        sqlx::query_as("SELECT action, undone_at FROM audit_log WHERE id = ?1")
                            .bind(ch)
                            .fetch_optional(db.pool())
                            .await?;
                    match a {
                        Some((a, None)) if a.starts_with("voice.") => {
                            self.voices.undo(db, ch, actor).await?;
                        }
                        Some((a, None)) if a.starts_with("face.") => {
                            self.faces.undo(db, ch, actor).await?;
                        }
                        _ => {}
                    }
                }
                self.faces.rematch(db).await?;
                let mut c = db.pool().acquire().await?;
                let id = mark_undone(&mut c, actor, audit_id, &action, 0, 0).await?;
                Ok(Outcome {
                    audit_id: id,
                    person_id: after["person_id"].as_i64(),
                    tracks_changed: 0,
                })
            }
            "link.reject" => {
                let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
                audit_row(&mut tx, audit_id).await?;
                sqlx::query("DELETE FROM link_rejections WHERE audit_id = ?1")
                    .bind(audit_id)
                    .execute(&mut *tx)
                    .await?;
                let id = mark_undone(&mut tx, actor, audit_id, &action, 0, 0).await?;
                tx.commit().await?;
                Ok(Outcome {
                    audit_id: id,
                    person_id: None,
                    tracks_changed: 0,
                })
            }
            "person.rename" => {
                let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
                let (_, before, _) = audit_row(&mut tx, audit_id).await?;
                let pid = before["person_id"].as_i64();
                sqlx::query("UPDATE people SET name = ?1 WHERE id = ?2")
                    .bind(before["name"].as_str())
                    .bind(pid)
                    .execute(&mut *tx)
                    .await?;
                let id = mark_undone(&mut tx, actor, audit_id, &action, 0, 0).await?;
                tx.commit().await?;
                Ok(Outcome {
                    audit_id: id,
                    person_id: pid,
                    tracks_changed: 0,
                })
            }
            "person.merge" => {
                let id = {
                    let _v = self.voices.lock.lock().await;
                    let _f = self.faces.lock.lock().await;
                    let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
                    let (_, b, a) = audit_row(&mut tx, audit_id).await?;
                    let other = b["person_id"].as_i64().unwrap_or_default();
                    let keep = a["person_id"].as_i64().unwrap_or_default();
                    let taken: i64 =
                        sqlx::query_scalar("SELECT count(*) FROM people WHERE id = ?1")
                            .bind(other)
                            .fetch_one(&mut *tx)
                            .await?;
                    anyhow::ensure!(
                        taken == 0,
                        "person {other} exists again; can't undo the merge"
                    );
                    sqlx::query(
                        "INSERT INTO people (id, name, is_operator, notes, cover_face, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    )
                    .bind(other)
                    .bind(b["name"].as_str())
                    .bind(b["is_operator"].as_i64().unwrap_or(0))
                    .bind(b["notes"].as_str())
                    .bind(b["cover_face"].as_i64())
                    .bind(b["created_at"].as_i64().unwrap_or_else(now_ms))
                    .execute(&mut *tx)
                    .await?;
                    for (table, key) in [
                        ("person_face_refs", "face_refs"),
                        ("person_voice_refs", "voice_refs"),
                    ] {
                        for r in b[key]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(Value::as_i64)
                        {
                            sqlx::query(&format!(
                                "UPDATE {table} SET person_id = ?1 WHERE id = ?2 AND person_id = ?3"
                            ))
                            .bind(other)
                            .bind(r)
                            .bind(keep)
                            .execute(&mut *tx)
                            .await?;
                        }
                    }
                    sqlx::query("UPDATE people SET is_operator = ?1 WHERE id = ?2")
                        .bind(b["keep_is_operator"].as_i64().unwrap_or(0))
                        .bind(keep)
                        .execute(&mut *tx)
                        .await?;
                    let id = mark_undone(&mut tx, actor, audit_id, &action, 0, 0).await?;
                    tx.commit().await?;
                    id
                };
                self.voices.rematch(db).await?;
                self.faces.rematch(db).await?;
                Ok(Outcome {
                    audit_id: id,
                    person_id: None,
                    tracks_changed: 0,
                })
            }
            "person.forget" => {
                anyhow::bail!("forgetting a person deletes their data and can't be undone")
            }
            other => anyhow::bail!("audit entry {audit_id} ({other}) is not a people action"),
        }
    }

    /// Recent people actions (newest first) for the undo list.
    pub async fn history(&self, db: &Db, limit: i64) -> anyhow::Result<Vec<ActionRow>> {
        let rows = sqlx::query(
            "SELECT id, at, actor, action, before_json, after_json, undone_at FROM audit_log
             WHERE action != 'undo' AND (action LIKE 'face.%' OR action LIKE 'voice.%'
                OR action LIKE 'person.%' OR action LIKE 'link.%')
             ORDER BY id DESC LIMIT ?1",
        )
        .bind(limit)
        .fetch_all(db.pool())
        .await?;
        let names: BTreeMap<i64, Option<String>> =
            sqlx::query_as::<_, (i64, Option<String>)>("SELECT id, name FROM people")
                .fetch_all(db.pool())
                .await?
                .into_iter()
                .collect();
        Ok(rows
            .iter()
            .map(|r| {
                let action: String = r.get("action");
                let parse = |c: &str| {
                    r.get::<Option<String>, _>(c)
                        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                        .unwrap_or(Value::Null)
                };
                let (b, a) = (parse("before_json"), parse("after_json"));
                let who = a["person_id"]
                    .as_i64()
                    .and_then(|p| names.get(&p).cloned().flatten())
                    .unwrap_or_else(|| "someone".into());
                // "a face" or "3 faces" (multi-select actions carry a list).
                let faces = |v: &Value| match v.as_array().map_or(1, |v| v.len()) {
                    1 => "a face".to_string(),
                    n => format!("{n} faces"),
                };
                let summary = match action.as_str() {
                    "face.name_cluster" => format!("Named a face group {who}"),
                    "voice.name_cluster" => format!("Named a voice {who}"),
                    "face.confirm_track" => {
                        format!("Confirmed {} as {who}", faces(&a["face_track_ids"]))
                    }
                    "voice.confirm_track" => format!("Confirmed a voice as {who}"),
                    "face.reject_track" if a["face_track_ids"].is_array() => {
                        format!("Said {} are not {who}", faces(&a["face_track_ids"]))
                    }
                    "face.reject_track" | "voice.reject_track" => format!(
                        "Said a {} is not {who}",
                        if action.starts_with("face") {
                            "face"
                        } else {
                            "voice"
                        }
                    ),
                    "face.merge_clusters" => "Merged two face groups".into(),
                    "voice.merge_clusters" => "Merged two voices".into(),
                    "face.split" => format!(
                        "Moved {} out of a group into a group of their own",
                        faces(&b["face_track_ids"])
                    ),
                    "face.ignore" => {
                        let n = b["tracks"].as_array().map_or(0, |v| v.len());
                        if a["ignored"].as_bool() == Some(true) && n > 0 {
                            format!("Marked {} as not a person", faces(&b["tracks"]))
                        } else if a["ignored"].as_bool() == Some(true) {
                            "Marked a face group as not a person".into()
                        } else {
                            "Marked faces as a person again".into()
                        }
                    }
                    "face.hide" => {
                        if a["hidden"].as_bool() == Some(true) {
                            "Hid a stranger".into()
                        } else {
                            "Showed a hidden group".into()
                        }
                    }
                    "voice.enrol_operator" => format!("Enrolled {who} as the camera operator"),
                    "link.confirm" => format!("Linked a face and a voice as {who}"),
                    "link.reject" => "Said a face and a voice are different people".into(),
                    "person.rename" => format!(
                        "Renamed {} to {}",
                        b["name"].as_str().unwrap_or("someone"),
                        a["name"].as_str().unwrap_or("")
                    ),
                    "person.merge" => format!(
                        "Merged {} into {who}",
                        b["name"].as_str().unwrap_or("someone")
                    ),
                    "person.forget" => {
                        "Forgot a person (their face and voice data were deleted)".into()
                    }
                    other => other.to_owned(),
                };
                let undone = r.get::<Option<i64>, _>("undone_at").is_some();
                ActionRow {
                    audit_id: r.get("id"),
                    at: r.get("at"),
                    actor: r.get("actor"),
                    undoable: !undone && action != "person.forget",
                    action,
                    summary,
                    undone,
                }
            })
            .collect())
    }

    /// "Forget this person" (P6-T5): their face and voice exemplars, the embeddings of every
    /// face and speaker track linked to them and their face crops are deleted, the tracks
    /// stay as anonymous, ignored faces / unclustered speech, and the person goes. The DB
    /// pages are overwritten (`secure_delete`) and the WAL truncated, so the data is gone
    /// locally; the next library backup snapshot no longer has it (older snapshots age out,
    /// or are purged right away by the backup's "purge now"). Not undoable.
    pub async fn forget_person(
        &self,
        db: &Db,
        library: &Library,
        person: i64,
        actor: Actor,
    ) -> anyhow::Result<ForgetReport> {
        let _v = self.voices.lock.lock().await;
        let _f = self.faces.lock.lock().await;
        let mut c = db.pool().acquire().await?;
        sqlx::query("PRAGMA secure_delete = ON")
            .execute(&mut *c)
            .await?;
        let r = forget_in(&mut c, library, person, actor).await;
        let _ = sqlx::query("PRAGMA secure_delete = OFF")
            .execute(&mut *c)
            .await;
        drop(c);
        let r = r?;
        // Best effort: move everything out of the WAL and truncate it.
        let _ = sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
            .execute(db.pool())
            .await;
        drop((_f, _v));
        self.voices.rematch(db).await?;
        self.faces.rematch(db).await?;
        Ok(r)
    }
}

async fn forget_in(
    c: &mut sqlx::SqliteConnection,
    library: &Library,
    person: i64,
    actor: Actor,
) -> anyhow::Result<ForgetReport> {
    sqlx::query("BEGIN IMMEDIATE").execute(&mut *c).await?;
    let r = async {
        let n: i64 = sqlx::query_scalar("SELECT count(*) FROM people WHERE id = ?1")
            .bind(person)
            .fetch_one(&mut *c)
            .await?;
        anyhow::ensure!(n == 1, "no person {person}");
        // Their faces: assigned to them, or in a cluster that is theirs.
        let faces: Vec<(i64, Option<String>)> = sqlx::query_as(
            "SELECT id, best_thumb FROM face_tracks WHERE person_id = ?1
                OR cluster_id IN (SELECT id FROM face_clusters WHERE person_id = ?1)",
        )
        .bind(person)
        .fetch_all(&mut *c)
        .await?;
        let mut thumbs = 0;
        for (_, t) in &faces {
            if let Some(p) = t.as_deref().and_then(|t| library.join_relative(t).ok())
                && std::fs::remove_file(p).is_ok()
            {
                thumbs += 1;
            }
        }
        let mut face_tracks = 0;
        for (id, _) in &faces {
            face_tracks += sqlx::query(
                "UPDATE face_tracks SET embedding_mean = NULL, embedding_model = NULL, best_thumb = NULL,
                    best_frame = NULL, cluster_id = NULL, cluster_sim = NULL, person_id = NULL,
                    person_conf = NULL, person_source = NULL, ignored = 1 WHERE id = ?1",
            )
            .bind(id)
            .execute(&mut *c)
            .await?
            .rows_affected();
        }
        let speaker_tracks = sqlx::query(
            "UPDATE speaker_tracks SET embedding = NULL, voice_cluster_id = NULL, cluster_sim = NULL,
                person_id = NULL, person_conf = NULL, person_source = NULL
             WHERE person_id = ?1 OR voice_cluster_id IN (SELECT id FROM voice_clusters WHERE person_id = ?1)",
        )
        .bind(person)
        .execute(&mut *c)
        .await?
        .rows_affected();
        let face_refs = sqlx::query("DELETE FROM person_face_refs WHERE person_id = ?1")
            .bind(person)
            .execute(&mut *c)
            .await?
            .rows_affected();
        let voice_refs = sqlx::query("DELETE FROM person_voice_refs WHERE person_id = ?1")
            .bind(person)
            .execute(&mut *c)
            .await?
            .rows_affected();
        // Empty clusters go (their centroids were made from this person's embeddings).
        let clusters: Vec<i64> = sqlx::query_scalar("SELECT id FROM face_clusters WHERE person_id = ?1")
            .bind(person)
            .fetch_all(&mut *c)
            .await?;
        for k in clusters {
            service::refresh_cluster(c, k).await?;
        }
        sqlx::query(
            "DELETE FROM voice_clusters WHERE person_id = ?1
                OR id NOT IN (SELECT voice_cluster_id FROM speaker_tracks WHERE voice_cluster_id IS NOT NULL)",
        )
        .bind(person)
        .execute(&mut *c)
        .await?;
        sqlx::query("DELETE FROM people WHERE id = ?1")
            .bind(person)
            .execute(&mut *c)
            .await?;
        // Past actions about them can't be undone any more.
        let id = audit(
            c,
            actor,
            "person.forget",
            &json!({"person_id": person}),
            &json!({"face_refs": face_refs, "voice_refs": voice_refs, "face_tracks": face_tracks, "speaker_tracks": speaker_tracks}),
        )
        .await?;
        sqlx::query(
            "UPDATE audit_log SET undone_at = ?1, undone_by = ?2
             WHERE undone_at IS NULL AND id != ?2 AND json_extract(after_json, '$.person_id') = ?3",
        )
        .bind(now_ms())
        .bind(id)
        .bind(person)
        .execute(&mut *c)
        .await?;
        Ok(ForgetReport {
            person_id: person,
            face_refs,
            voice_refs,
            face_tracks,
            speaker_tracks,
            thumbs_deleted: thumbs,
            audit_id: id,
        })
    }
    .await;
    match &r {
        Ok(_) => {
            sqlx::query("COMMIT").execute(&mut *c).await?;
        }
        Err(_) => {
            let _ = sqlx::query("ROLLBACK").execute(&mut *c).await;
        }
    }
    r
}

/// Who is seen or heard in a clip (see [`People::clip_people`]).
pub async fn clip_people(db: &Db, clip: i64) -> anyhow::Result<Vec<ClipPerson>> {
    let pool = db.pool();
    let faces = sqlx::query(
        "SELECT f.id, f.clip_id, coalesce(f.best_t, f.t0) AS t, f.t0, f.t1, f.best_thumb, f.quality, f.max_w,
            f.suspect, f.person_id, f.person_source, f.cluster_sim, f.cluster_id, f.small, f.ignored
         FROM face_tracks f WHERE f.clip_id = ?1 ORDER BY f.t0",
    )
    .bind(clip)
    .fetch_all(pool)
    .await?;
    let heard: Vec<(i64, f64, f64)> = sqlx::query_as(
        "SELECT s.person_id, t.t0, t.t1 FROM speaker_turns t JOIN speaker_tracks s ON s.id = t.speaker_track_id
         WHERE t.clip_id = ?1 AND s.person_id IS NOT NULL",
    )
    .bind(clip)
    .fetch_all(pool)
    .await?;
    let people: BTreeMap<i64, (Option<String>, bool)> =
        sqlx::query_as::<_, (i64, Option<String>, i64)>("SELECT id, name, is_operator FROM people")
            .fetch_all(pool)
            .await?
            .into_iter()
            .map(|(i, n, o)| (i, (n, o == 1)))
            .collect();
    // Named people: their face ranges and speech.
    let mut named: BTreeMap<i64, (Vec<Range>, Option<FaceRef>)> = BTreeMap::new();
    let mut unnamed: BTreeMap<i64, (Vec<Range>, Option<FaceRef>)> = BTreeMap::new();
    for r in &faces {
        if r.get::<i64, _>("small") == 1 || r.get::<i64, _>("ignored") == 1 {
            continue;
        }
        let f = face_ref(r);
        let range = Range {
            t0: f.t0,
            t1: f.t1,
            source: "seen",
        };
        let slot = match (f.person_id, r.get::<Option<i64>, _>("cluster_id")) {
            (Some(p), _) => named.entry(p).or_default(),
            (None, Some(k)) => unnamed.entry(k).or_default(),
            (None, None) => continue,
        };
        slot.0.push(range);
        if slot.1.as_ref().is_none_or(|b| f.quality > b.quality) {
            slot.1 = Some(f);
        }
    }
    for (p, a, b) in heard {
        named.entry(p).or_default().0.push(Range {
            t0: a,
            t1: b,
            source: "heard",
        });
    }
    let mut out: Vec<ClipPerson> = Vec::new();
    for (p, (ranges, face)) in named {
        let ranges = merge_ranges(ranges);
        let (name, op) = people.get(&p).cloned().unwrap_or((None, false));
        out.push(ClipPerson {
            person_id: Some(p),
            name,
            face_cluster_id: None,
            source: source_label(
                ranges.iter().any(|r| r.source == "seen"),
                ranges.iter().any(|r| r.source == "heard"),
            )
            .unwrap_or("seen"),
            ranges,
            face,
            is_operator: op,
        });
    }
    for (k, (ranges, face)) in unnamed {
        out.push(ClipPerson {
            person_id: None,
            name: None,
            face_cluster_id: Some(k),
            source: "seen",
            ranges: merge_ranges(ranges),
            face,
            is_operator: false,
        });
    }
    out.sort_by(|a, b| {
        a.person_id.is_none().cmp(&b.person_id.is_none()).then(
            a.ranges
                .first()
                .map_or(0.0, |r| r.t0)
                .total_cmp(&b.ranges.first().map_or(0.0, |r| r.t0)),
        )
    });
    Ok(out)
}

/// Clip ids with a person in them (any source).
pub async fn person_clips(db: &Db, person: i64) -> anyhow::Result<BTreeSet<i64>> {
    Ok(sqlx::query_scalar::<_, i64>(
        "SELECT clip_id FROM face_tracks WHERE person_id = ?1 UNION SELECT clip_id FROM speaker_tracks WHERE person_id = ?1",
    )
    .bind(person)
    .fetch_all(db.pool())
    .await?
    .into_iter()
    .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_merge_per_source() {
        let r = merge_ranges(vec![
            Range {
                t0: 0.0,
                t1: 2.0,
                source: "seen",
            },
            Range {
                t0: 2.5,
                t1: 4.0,
                source: "seen",
            },
            Range {
                t0: 1.0,
                t1: 1.5,
                source: "heard",
            },
            Range {
                t0: 9.0,
                t1: 10.0,
                source: "seen",
            },
        ]);
        assert_eq!(r.len(), 3, "{r:?}");
        assert_eq!((r[0].t0, r[0].t1, r[0].source), (0.0, 4.0, "seen"));
        assert_eq!(source_label(true, true), Some("seen + heard"));
    }
}
