//! People (Phase 6) for the app and `dailiesd`: one action type over the People facade
//! (`dailies_ai::faces::People`), the read models with face crops made sure to exist, and
//! "forget this person" plus "purge old backups now" (P6-T5).
//!
//! Payloads are the `dailies_ai` structs as they are (snake_case JSON), like the voices API.

use dailies_ai::faces::people::{ClipPerson, ForgetReport, Outcome, PeopleOverview, PersonPage};
use dailies_ai::faces::service::FaceRef;
use dailies_ai::voices::{Actor, PersonTarget};
use serde::Deserialize;

use crate::Service;

/// Something the People UI asks for. `person_id` picks an existing person, else `name`
/// creates one.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PeopleAction {
    NameFaceCluster {
        cluster_id: i64,
        person_id: Option<i64>,
        name: Option<String>,
    },
    NameVoiceCluster {
        cluster_id: i64,
        person_id: Option<i64>,
        name: Option<String>,
    },
    /// One face (`track_id`) or a multi-select (`track_ids`): one change, one undo.
    ConfirmFace {
        track_id: Option<i64>,
        #[serde(default)]
        track_ids: Vec<i64>,
        person_id: Option<i64>,
        name: Option<String>,
    },
    RejectFace {
        track_id: Option<i64>,
        #[serde(default)]
        track_ids: Vec<i64>,
        person_id: i64,
    },
    RejectVoice {
        track_id: i64,
        person_id: i64,
    },
    MergeFaceClusters {
        keep: i64,
        other: i64,
    },
    MergeVoiceClusters {
        keep: i64,
        other: i64,
    },
    SplitFaceCluster {
        cluster_id: i64,
        track_ids: Vec<i64>,
    },
    IgnoreFaces {
        cluster_id: Option<i64>,
        #[serde(default)]
        track_ids: Vec<i64>,
        ignored: bool,
    },
    HideFaceCluster {
        cluster_id: i64,
        hidden: bool,
    },
    ConfirmLink {
        face_cluster_id: i64,
        voice_cluster_id: i64,
        name: Option<String>,
    },
    RejectLink {
        face_cluster_id: i64,
        voice_cluster_id: i64,
    },
    RenamePerson {
        person_id: i64,
        name: String,
    },
    MergePeople {
        keep: i64,
        other: i64,
    },
    EnrolOperator {
        voice_cluster_id: i64,
        name: String,
    },
    Undo {
        audit_id: i64,
    },
}

fn target(person_id: Option<i64>, name: Option<String>) -> anyhow::Result<PersonTarget> {
    match (person_id, name) {
        (Some(id), _) => Ok(PersonTarget::Existing(id)),
        (None, Some(n)) if !n.trim().is_empty() => Ok(PersonTarget::New { name: n }),
        _ => anyhow::bail!("say who: a person or a new name"),
    }
}

/// `track_id` and/or `track_ids` as one list.
fn face_ids(one: Option<i64>, mut many: Vec<i64>) -> Vec<i64> {
    many.extend(one);
    many
}

/// Run a People action (audited; everything but "forget" is undoable).
pub async fn act(svc: &Service, a: PeopleAction, actor: Actor) -> anyhow::Result<Outcome> {
    let p = svc.people();
    let db = svc.db();
    use PeopleAction as A;
    match a {
        A::NameFaceCluster {
            cluster_id,
            person_id,
            name,
        } => {
            p.name_face_cluster(db, cluster_id, target(person_id, name)?, actor)
                .await
        }
        A::NameVoiceCluster {
            cluster_id,
            person_id,
            name,
        } => {
            p.name_voice_cluster(db, cluster_id, target(person_id, name)?, actor)
                .await
        }
        A::ConfirmFace {
            track_id,
            track_ids,
            person_id,
            name,
        } => Ok(p
            .faces
            .confirm_tracks(
                db,
                &face_ids(track_id, track_ids),
                target(person_id, name)?,
                actor,
            )
            .await?
            .into()),
        A::RejectFace {
            track_id,
            track_ids,
            person_id,
        } => Ok(p
            .faces
            .reject_tracks(db, &face_ids(track_id, track_ids), person_id, actor)
            .await?
            .into()),
        A::RejectVoice {
            track_id,
            person_id,
        } => p.reject_voice_track(db, track_id, person_id, actor).await,
        A::MergeFaceClusters { keep, other } => {
            Ok(p.faces.merge_clusters(db, keep, other, actor).await?.into())
        }
        A::MergeVoiceClusters { keep, other } => {
            p.merge_voice_clusters(db, keep, other, actor).await
        }
        A::SplitFaceCluster {
            cluster_id,
            track_ids,
        } => Ok(p
            .faces
            .split(db, cluster_id, &track_ids, actor)
            .await?
            .into()),
        A::IgnoreFaces {
            cluster_id,
            track_ids,
            ignored,
        } => Ok(p
            .faces
            .set_ignored(db, cluster_id, &track_ids, ignored, actor)
            .await?
            .into()),
        A::HideFaceCluster { cluster_id, hidden } => Ok(p
            .faces
            .set_hidden(db, cluster_id, hidden, actor)
            .await?
            .into()),
        A::ConfirmLink {
            face_cluster_id,
            voice_cluster_id,
            name,
        } => {
            p.confirm_link(
                db,
                face_cluster_id,
                voice_cluster_id,
                name.as_deref(),
                actor,
            )
            .await
        }
        A::RejectLink {
            face_cluster_id,
            voice_cluster_id,
        } => {
            p.reject_link(db, face_cluster_id, voice_cluster_id, actor)
                .await
        }
        A::RenamePerson { person_id, name } => p.rename_person(db, person_id, &name, actor).await,
        A::MergePeople { keep, other } => p.merge_people(db, keep, other, actor).await,
        A::EnrolOperator {
            voice_cluster_id,
            name,
        } => p.enrol_operator(db, voice_cluster_id, &name, actor).await,
        A::Undo { audit_id } => p.undo(db, audit_id, actor).await,
    }
}

/// Re-render missing face crops of these faces' clips (`frames/` is purgeable).
async fn ensure_crops<'a>(svc: &Service, faces: impl Iterator<Item = &'a FaceRef>) {
    let mut clips: Vec<i64> = Vec::new();
    for f in faces {
        let missing = f.thumb.as_deref().is_none_or(|t| {
            svc.library()
                .join_relative(t)
                .map(|p| !p.is_file())
                .unwrap_or(true)
        });
        if missing && !clips.contains(&f.clip_id) {
            clips.push(f.clip_id);
        }
    }
    for c in clips {
        if let Err(e) = svc.ensure_face_thumbs(c).await {
            tracing::warn!(clip = c, error = %e, "face crops not rendered");
        }
    }
}

pub async fn overview(svc: &Service) -> anyhow::Result<PeopleOverview> {
    let o = svc.people().overview(svc.db()).await?;
    let faces = o
        .face_clusters
        .iter()
        .flat_map(|c| c.faces.iter())
        .chain(o.people.iter().filter_map(|p| p.cover.as_ref()));
    let before = faces.clone().filter(|f| f.thumb.is_none()).count();
    ensure_crops(svc, faces).await;
    // Crops that were just made have their paths now.
    if before > 0 {
        return svc.people().overview(svc.db()).await;
    }
    Ok(o)
}

pub async fn person(svc: &Service, id: i64) -> anyhow::Result<Option<PersonPage>> {
    let Some(p) = svc.people().person(svc.db(), id).await? else {
        return Ok(None);
    };
    let faces = p
        .faces
        .iter()
        .chain(p.maybe_faces.iter())
        .chain(p.appearances.iter().filter_map(|a| a.face.as_ref()));
    let before = faces.clone().filter(|f| f.thumb.is_none()).count();
    ensure_crops(svc, faces).await;
    if before > 0 {
        return svc.people().person(svc.db(), id).await;
    }
    Ok(Some(p))
}

/// Every face of a cluster, crops made sure to exist.
pub async fn face_cluster(svc: &Service, id: i64) -> anyhow::Result<Vec<FaceRef>> {
    let v = svc.people().faces.cluster_members(svc.db(), id).await?;
    if v.iter().any(|f| f.thumb.is_none()) {
        ensure_crops(svc, v.iter()).await;
        return svc.people().faces.cluster_members(svc.db(), id).await;
    }
    Ok(v)
}

pub async fn clip_people(svc: &Service, clip: i64) -> anyhow::Result<Vec<ClipPerson>> {
    let v = svc.people().clip_people(svc.db(), clip).await?;
    if v.iter()
        .filter_map(|p| p.face.as_ref())
        .any(|f| f.thumb.is_none())
    {
        let _ = svc.ensure_face_thumbs(clip).await;
        return svc.people().clip_people(svc.db(), clip).await;
    }
    Ok(v)
}

/// "Forget this person" (P6-T5); afterwards the next library backup no longer has them.
/// With `purge_backups`, older snapshots that still do are deleted right away.
pub async fn forget(
    svc: &Service,
    person: i64,
    purge_backups: bool,
) -> anyhow::Result<ForgetReport> {
    let r = svc
        .people()
        .forget_person(svc.db(), svc.library(), person, Actor::Ui)
        .await?;
    if purge_backups {
        svc.backup().purge_old_snapshots().await?;
    } else {
        svc.backup().kick_library();
    }
    Ok(r)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The app sends one face (`track_id`) or a multi-select (`track_ids`); both reach the
    /// action as exactly those ids.
    #[test]
    fn face_actions_take_one_or_many_track_ids() {
        let one: PeopleAction =
            serde_json::from_str(r#"{"kind":"confirm_face","track_id":7,"person_id":1}"#).unwrap();
        let PeopleAction::ConfirmFace {
            track_id,
            track_ids,
            ..
        } = one
        else {
            panic!("{one:?}")
        };
        assert_eq!(face_ids(track_id, track_ids), [7]);
        let many: PeopleAction =
            serde_json::from_str(r#"{"kind":"reject_face","track_ids":[4,9,2],"person_id":1}"#)
                .unwrap();
        let PeopleAction::RejectFace {
            track_id,
            track_ids,
            ..
        } = many
        else {
            panic!("{many:?}")
        };
        assert_eq!(face_ids(track_id, track_ids), [4, 9, 2]);
    }
}
