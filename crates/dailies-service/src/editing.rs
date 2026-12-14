//! Agent editing in the service (Phase 11): the [`dailies_edit::Editor`] the app and MCP
//! share, wired to the backup's rehydrate (P9-T5), and the Sequences page's actions over
//! [`dailies_core::sequences`] (audited, undoable through [`crate::Service::undo`]).

use std::path::PathBuf;

use async_trait::async_trait;
use dailies_core::audit::Actor;
use dailies_core::sequences::{self, NewItem};
use dailies_edit::{RehydrateSummary, editor::Output};
use serde::{Deserialize, Serialize};

use crate::{BackupHandle, Service};

/// Rehydrate through the backup worker (download, xxh3 re-check, `present`).
pub struct BackupRehydrate(pub BackupHandle);

#[async_trait]
impl dailies_edit::Rehydrate for BackupRehydrate {
    async fn rehydrate(&self, clips: &[i64]) -> anyhow::Result<RehydrateSummary> {
        let r = self.0.rehydrate(clips).await?;
        Ok(RehydrateSummary {
            clips: r.clips,
            files: r.files_downloaded,
            bytes: r.bytes_downloaded,
            failures: r.failures,
        })
    }
}

/// What the Sequences page asks for (snake_case, `kind`-tagged, like curation).
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SequenceAction {
    Create {
        title: String,
    },
    Rename {
        sequence_id: i64,
        title: String,
    },
    /// Add a clip (or a range of it) at the end.
    Add {
        sequence_id: i64,
        clip_id: i64,
        #[serde(default)]
        t0: Option<f64>,
        #[serde(default)]
        t1: Option<f64>,
    },
    /// Add whole clips at the end, in the order given (grid multi-select, D78): one
    /// audit row.
    AddMany {
        sequence_id: i64,
        clip_ids: Vec<i64>,
    },
    Remove {
        sequence_id: i64,
        item_id: i64,
    },
    /// Move one item to a new 0-based index.
    Move {
        sequence_id: i64,
        item_id: i64,
        to: usize,
    },
    Trim {
        item_id: i64,
        #[serde(default)]
        t0: Option<f64>,
        #[serde(default)]
        t1: Option<f64>,
        #[serde(default)]
        note: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct SequenceOutcome {
    pub audit_id: i64,
    pub changed: usize,
    /// The sequence created (for `create`).
    pub sequence_id: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SequenceView {
    pub info: sequences::SequenceInfo,
    pub items: Vec<sequences::SequenceItem>,
    pub outputs: Vec<Output>,
}

pub async fn list(svc: &Service) -> anyhow::Result<Vec<sequences::SequenceInfo>> {
    sequences::list_sequences(svc.db()).await
}

pub async fn view(svc: &Service, id: i64) -> anyhow::Result<Option<SequenceView>> {
    let Some((info, items)) = sequences::sequence(svc.db(), id).await? else {
        return Ok(None);
    };
    Ok(Some(SequenceView {
        info,
        items,
        outputs: svc.editor().outputs(Some(id), 10).await?,
    }))
}

pub async fn act(
    svc: &Service,
    a: SequenceAction,
    actor: Actor,
) -> anyhow::Result<SequenceOutcome> {
    let db = svc.db();
    let out = |c: dailies_core::curation::Change, s: Option<i64>| SequenceOutcome {
        audit_id: c.audit_id,
        changed: c.changed,
        sequence_id: s,
    };
    Ok(match a {
        SequenceAction::Create { title } => {
            let (sid, c) = sequences::create_sequence(db, &title, None, actor).await?;
            out(c, Some(sid))
        }
        SequenceAction::Rename { sequence_id, title } => out(
            sequences::rename_sequence(db, sequence_id, &title, actor).await?,
            None,
        ),
        SequenceAction::Add {
            sequence_id,
            clip_id,
            t0,
            t1,
        } => {
            let (_, c) = sequences::add_items(
                db,
                sequence_id,
                &[NewItem {
                    clip_id,
                    t0,
                    t1,
                    note: None,
                }],
                None,
                actor,
            )
            .await?;
            out(c, Some(sequence_id))
        }
        SequenceAction::AddMany {
            sequence_id,
            clip_ids,
        } => {
            let items: Vec<NewItem> = clip_ids
                .iter()
                .map(|&clip_id| NewItem {
                    clip_id,
                    t0: None,
                    t1: None,
                    note: None,
                })
                .collect();
            let (_, c) = sequences::add_items(db, sequence_id, &items, None, actor).await?;
            out(c, Some(sequence_id))
        }
        SequenceAction::Remove {
            sequence_id,
            item_id,
        } => out(
            sequences::remove_items(db, sequence_id, &[item_id], actor).await?,
            Some(sequence_id),
        ),
        SequenceAction::Move {
            sequence_id,
            item_id,
            to,
        } => {
            let (_, items) = sequences::sequence(db, sequence_id)
                .await?
                .ok_or_else(|| anyhow::anyhow!("no sequence {sequence_id}"))?;
            let mut ids: Vec<i64> = items.iter().map(|i| i.item_id).collect();
            let from = ids
                .iter()
                .position(|i| *i == item_id)
                .ok_or_else(|| anyhow::anyhow!("no item {item_id} in sequence {sequence_id}"))?;
            let id = ids.remove(from);
            ids.insert(to.min(ids.len()), id);
            out(
                sequences::reorder(db, sequence_id, &ids, actor).await?,
                Some(sequence_id),
            )
        }
        SequenceAction::Trim {
            item_id,
            t0,
            t1,
            note,
        } => out(
            sequences::update_item(db, item_id, t0, t1, note.as_deref(), actor).await?,
            None,
        ),
    })
}

/// An export / render / Resolve request from the Sequences page.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OutputRequest {
    Export {
        sequence_id: i64,
        format: String,
        #[serde(default)]
        out_dir: Option<PathBuf>,
    },
    Render {
        sequence_id: i64,
        #[serde(default)]
        draft: bool,
        #[serde(default)]
        out_dir: Option<PathBuf>,
        #[serde(default)]
        crossfade_s: Option<f64>,
        #[serde(default)]
        captions: bool,
        #[serde(default)]
        music: Option<PathBuf>,
    },
    Resolve {
        sequence_id: i64,
        #[serde(default)]
        color: Option<String>,
    },
}

/// Start an output; returns its id (follow with [`dailies_edit::Editor::output`]).
pub async fn start(svc: &Service, r: OutputRequest) -> anyhow::Result<i64> {
    let ed = svc.editor();
    match r {
        OutputRequest::Export {
            sequence_id,
            format,
            out_dir,
        } => {
            let f = dailies_edit::Format::parse(&format)
                .ok_or_else(|| anyhow::anyhow!("unknown format {format}"))?;
            let mut req = dailies_edit::ExportRequest::new(sequence_id, f);
            req.out_dir = out_dir.filter(|p| !p.as_os_str().is_empty());
            ed.start_export(req).await
        }
        OutputRequest::Render {
            sequence_id,
            draft,
            out_dir,
            crossfade_s,
            captions,
            music,
        } => {
            let mut req = dailies_edit::RenderRequest::new(sequence_id);
            req.source = if draft {
                dailies_edit::Source::Draft
            } else {
                dailies_edit::Source::Originals
            };
            req.out_dir = out_dir.filter(|p| !p.as_os_str().is_empty());
            req.crossfade_s = crossfade_s.unwrap_or(0.0).clamp(0.0, 2.0);
            req.captions = captions;
            req.music = music.filter(|p| !p.as_os_str().is_empty());
            ed.start_render(req).await
        }
        OutputRequest::Resolve { sequence_id, color } => {
            let color = color
                .as_deref()
                .map(|c| {
                    dailies_edit::ColorMode::parse(c)
                        .ok_or_else(|| anyhow::anyhow!("unknown colour mode {c}"))
                })
                .transpose()?
                .unwrap_or(dailies_edit::ColorMode::Lut);
            ed.start_resolve(dailies_edit::ResolveRequest {
                sequence_id,
                project_name: None,
                color,
                cleanup: false,
            })
            .await
        }
    }
}
