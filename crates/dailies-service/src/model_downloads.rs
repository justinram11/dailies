//! Model downloads in the background (P10-T1): one file at a time, resumable, verified
//! ([`dailies_core::models`]). The first-run wizard, Settings → Models and a restore's
//! `modelsToDownload` all queue through here. Stages pick new models up on the next
//! service start (D41), which the app does when the wizard finishes.

use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use dailies_core::models::{self, DownloadError, FileStatus, ModelGroup};
use serde::Serialize;
use tokio::sync::broadcast;

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DownloadState {
    /// `queued`, `downloading`, `verifying`, `done`, `failed`, `cancelled`.
    pub state: String,
    pub done: u64,
    pub total: Option<u64>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelFileView {
    #[serde(flatten)]
    pub file: FileStatus,
    pub download: Option<DownloadState>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelsView {
    pub dir: PathBuf,
    pub groups: &'static [ModelGroup],
    pub files: Vec<ModelFileView>,
    pub busy: bool,
    /// Free bytes on the models volume.
    pub free_bytes: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase", tag = "type")]
pub enum ModelEvent {
    Progress { id: String, state: DownloadState },
    Idle,
}

struct Inner {
    dir: PathBuf,
    states: Mutex<BTreeMap<String, DownloadState>>,
    queue: Mutex<VecDeque<&'static str>>,
    running: AtomicBool,
    cancel: AtomicBool,
    events: broadcast::Sender<ModelEvent>,
}

#[derive(Clone)]
pub struct ModelDownloads {
    inner: Arc<Inner>,
}

impl ModelDownloads {
    pub fn new(models_dir: PathBuf) -> Self {
        let (events, _) = broadcast::channel(256);
        Self {
            inner: Arc::new(Inner {
                dir: models_dir,
                states: Mutex::new(BTreeMap::new()),
                queue: Mutex::new(VecDeque::new()),
                running: AtomicBool::new(false),
                cancel: AtomicBool::new(false),
                events,
            }),
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<ModelEvent> {
        self.inner.events.subscribe()
    }

    pub fn view(&self) -> ModelsView {
        let states = self.inner.states.lock().unwrap().clone();
        ModelsView {
            dir: self.inner.dir.clone(),
            groups: models::GROUPS,
            files: models::status(&self.inner.dir)
                .into_iter()
                .map(|f| ModelFileView {
                    download: states.get(f.id).cloned(),
                    file: f,
                })
                .collect(),
            busy: self.inner.running.load(Ordering::SeqCst),
            free_bytes: free_bytes(&self.inner.dir),
        }
    }

    /// Queue catalogue files by id (unknown ids are an error; present ones finish fast).
    pub fn start(&self, ids: &[String]) -> anyhow::Result<usize> {
        let mut q = self.inner.queue.lock().unwrap();
        let mut n = 0;
        for id in ids {
            let f = models::file(id).ok_or_else(|| anyhow::anyhow!("unknown model {id:?}"))?;
            if !q.contains(&f.id) {
                q.push_back(f.id);
                self.set(f.id, "queued", 0, Some(f.bytes), None);
                n += 1;
            }
        }
        self.inner.cancel.store(false, Ordering::SeqCst);
        // Under the queue lock, so the worker can't finish between the push and this check.
        if !self.inner.running.swap(true, Ordering::SeqCst) {
            let me = self.clone();
            tokio::spawn(async move { me.run().await });
        }
        drop(q);
        Ok(n)
    }

    /// Stop after the current chunk; the partial file is kept and resumes next time.
    pub fn cancel(&self) {
        self.inner.cancel.store(true, Ordering::SeqCst);
        let drained: Vec<&str> = self.inner.queue.lock().unwrap().drain(..).collect();
        for id in drained {
            self.set(id, "cancelled", 0, None, None);
        }
    }

    fn set(&self, id: &str, state: &str, done: u64, total: Option<u64>, error: Option<String>) {
        let s = DownloadState {
            state: state.into(),
            done,
            total,
            error,
        };
        self.inner
            .states
            .lock()
            .unwrap()
            .insert(id.to_owned(), s.clone());
        let _ = self.inner.events.send(ModelEvent::Progress {
            id: id.to_owned(),
            state: s,
        });
    }

    async fn run(&self) {
        let client = models::client();
        loop {
            let next = {
                let mut q = self.inner.queue.lock().unwrap();
                let n = q.pop_front();
                if n.is_none() {
                    self.inner.running.store(false, Ordering::SeqCst);
                }
                n
            };
            let Some(id) = next else { break };
            let f = models::file(id).expect("queued ids are catalogue ids");
            self.set(id, "downloading", 0, Some(f.bytes), None);
            let me = self.clone();
            let progress = move |p: models::Progress| {
                me.set(id, "downloading", p.done, p.total, None);
            };
            let r =
                models::download(&client, &self.inner.dir, f, &progress, &self.inner.cancel).await;
            match r {
                Ok(_) => self.set(id, "done", f.bytes, Some(f.bytes), None),
                Err(DownloadError::Cancelled) => {
                    self.set(id, "cancelled", 0, None, None);
                }
                Err(e) => {
                    tracing::warn!(model = id, error = %e, "model download failed");
                    self.set(id, "failed", 0, None, Some(e.to_string()));
                }
            }
        }
        models::clean_archives(&self.inner.dir);
        let _ = self.inner.events.send(ModelEvent::Idle);
    }
}

fn free_bytes(dir: &std::path::Path) -> Option<u64> {
    let mut d = dir.to_owned();
    loop {
        if d.exists() {
            return dailies_ingest::copy::disk_space(&d).ok().map(|(f, _)| f);
        }
        if !d.pop() {
            return None;
        }
    }
}
