//! Curation for the app (P8-T3): the clip detail panel's rating, tags and collections, over
//! the same [`dailies_core::curation`] functions the MCP write tools call. Every change is
//! audited (actor `ui`) and undoable with [`Service::undo`].

use dailies_core::audit::Actor;
use dailies_core::curation::{self, ItemRange};
use serde::{Deserialize, Serialize};

use crate::Service;

/// Something the clip detail panel asks for (snake_case, `kind`-tagged).
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CurateAction {
    Tag {
        clip_id: i64,
        name: String,
    },
    Untag {
        clip_id: i64,
        name: String,
    },
    Rate {
        clip_id: i64,
        rating: Option<i64>,
    },
    AddToCollection {
        clip_id: i64,
        collection_id: i64,
    },
    /// Create a collection and put the clip in it (two audit rows; the add is returned).
    NewCollection {
        clip_id: i64,
        name: String,
    },
    RemoveFromCollection {
        clip_id: i64,
        collection_id: i64,
    },
    /// Grid / search multi-select (D78): one audit row for the whole selection.
    TagMany {
        clip_ids: Vec<i64>,
        names: Vec<String>,
    },
    RateMany {
        clip_ids: Vec<i64>,
        rating: Option<i64>,
    },
    AddManyToCollection {
        clip_ids: Vec<i64>,
        collection_id: i64,
    },
    /// Create a collection and put the clips in it (two audit rows; the add is returned).
    NewCollectionWith {
        clip_ids: Vec<i64>,
        name: String,
    },
}

/// Every tag and collection (the selection bar's menus).
#[derive(Debug, Clone, Serialize)]
pub struct CurationLists {
    pub all_tags: Vec<curation::TagInfo>,
    pub all_collections: Vec<curation::CollectionInfo>,
}

pub async fn lists(svc: &Service) -> anyhow::Result<CurationLists> {
    Ok(CurationLists {
        all_tags: curation::list_tags(svc.db()).await?,
        all_collections: curation::list_collections(svc.db()).await?,
    })
}

#[derive(Debug, Clone, Serialize)]
pub struct CurateOutcome {
    pub audit_id: i64,
    pub changed: usize,
}

/// The panel's view: this clip's rating/tags/collections plus every tag and collection
/// (for suggestions and the "add to" menu).
#[derive(Debug, Clone, Serialize)]
pub struct CurationView {
    pub clip: curation::ClipCuration,
    pub all_tags: Vec<curation::TagInfo>,
    pub all_collections: Vec<curation::CollectionInfo>,
}

pub async fn view(svc: &Service, clip: i64) -> anyhow::Result<CurationView> {
    Ok(CurationView {
        clip: curation::clip_curation(svc.db(), clip).await?,
        all_tags: curation::list_tags(svc.db()).await?,
        all_collections: curation::list_collections(svc.db()).await?,
    })
}

pub async fn act(svc: &Service, a: CurateAction, actor: Actor) -> anyhow::Result<CurateOutcome> {
    let db = svc.db();
    let c = match a {
        CurateAction::Tag { clip_id, name } => {
            curation::tag_clips(db, &[clip_id], &[name], actor).await?
        }
        CurateAction::Untag { clip_id, name } => {
            curation::untag_clips(db, &[clip_id], &[name], actor).await?
        }
        CurateAction::Rate { clip_id, rating } => {
            curation::set_rating(db, &[clip_id], rating, actor).await?
        }
        CurateAction::AddToCollection {
            clip_id,
            collection_id,
        } => curation::add_to_collection(db, collection_id, &[whole(clip_id)], actor).await?,
        CurateAction::NewCollection { clip_id, name } => {
            let (cid, _) = curation::create_collection(db, &name, actor).await?;
            curation::add_to_collection(db, cid, &[whole(clip_id)], actor).await?
        }
        CurateAction::RemoveFromCollection {
            clip_id,
            collection_id,
        } => curation::remove_from_collection(db, collection_id, &[clip_id], actor).await?,
        CurateAction::TagMany { clip_ids, names } => {
            curation::tag_clips(db, &clip_ids, &names, actor).await?
        }
        CurateAction::RateMany { clip_ids, rating } => {
            curation::set_rating(db, &clip_ids, rating, actor).await?
        }
        CurateAction::AddManyToCollection {
            clip_ids,
            collection_id,
        } => {
            let items: Vec<ItemRange> = clip_ids.iter().map(|&c| whole(c)).collect();
            curation::add_to_collection(db, collection_id, &items, actor).await?
        }
        CurateAction::NewCollectionWith { clip_ids, name } => {
            let (cid, _) = curation::create_collection(db, &name, actor).await?;
            let items: Vec<ItemRange> = clip_ids.iter().map(|&c| whole(c)).collect();
            curation::add_to_collection(db, cid, &items, actor).await?
        }
    };
    Ok(CurateOutcome {
        audit_id: c.audit_id,
        changed: c.changed,
    })
}

fn whole(clip_id: i64) -> ItemRange {
    ItemRange {
        clip_id,
        t0: None,
        t1: None,
    }
}
