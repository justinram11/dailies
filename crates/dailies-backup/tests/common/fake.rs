//! A pure-Rust remote for the storage-manager tests (P9-T4/T5): files in a temp folder,
//! with the MD5 recorded **at upload** (like Drive's `md5Checksum`), a trash that hides
//! files from `stat`/`list` (like rclone's drive backend, which skips trashed files), and
//! hooks to change things while the eviction is looking. Needs no rclone, no network.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use async_trait::async_trait;
use dailies_backup::remote::{About, ErrorKind, ProgressFn, deletable};
use dailies_backup::storage::DiskProbe;
use dailies_backup::{Remote, RemoteEntry, RemoteError};

pub type Hook = Box<dyn Fn(String) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

pub struct FakeRemote {
    pub id: String,
    pub root: PathBuf,
    /// path → (size, md5 recorded at upload)
    files: Mutex<BTreeMap<String, (u64, String)>>,
    trash: Mutex<BTreeMap<String, (u64, String)>>,
    pub auth_broken: AtomicBool,
    pub transient: AtomicBool,
    /// Downloads deliver one flipped byte.
    pub corrupt_download: AtomicBool,
    /// Called (and awaited) at the start of every `stat`, with the path.
    pub on_stat: Mutex<Option<std::sync::Arc<Hook>>>,
    pub stats: AtomicU64,
}

impl FakeRemote {
    pub fn new(root: &Path) -> Self {
        std::fs::create_dir_all(root).unwrap();
        Self {
            id: "fake:Dailies".into(),
            root: root.to_owned(),
            files: Mutex::new(BTreeMap::new()),
            trash: Mutex::new(BTreeMap::new()),
            auth_broken: AtomicBool::new(false),
            transient: AtomicBool::new(false),
            corrupt_download: AtomicBool::new(false),
            on_stat: Mutex::new(None),
            stats: AtomicU64::new(0),
        }
    }

    fn check(&self) -> Result<(), RemoteError> {
        if self.auth_broken.load(Ordering::SeqCst) {
            return Err(RemoteError::new(
                ErrorKind::Auth,
                "invalid_grant: Token has been expired or revoked (simulated)",
            ));
        }
        if self.transient.load(Ordering::SeqCst) {
            return Err(RemoteError::new(
                ErrorKind::Transient,
                "connection reset (simulated)",
            ));
        }
        Ok(())
    }

    pub fn has(&self, rel: &str) -> bool {
        self.files.lock().unwrap().contains_key(rel)
    }
    /// The user moves a file to the Drive trash.
    pub fn trash(&self, rel: &str) {
        let e = self.files.lock().unwrap().remove(rel).expect("on remote");
        self.trash.lock().unwrap().insert(rel.to_owned(), e);
    }
    /// The file disappears from the remote.
    pub fn forget(&self, rel: &str) {
        self.files.lock().unwrap().remove(rel).expect("on remote");
        let _ = std::fs::remove_file(self.root.join(rel));
    }
    /// Someone replaces the remote file with other bytes of the same size.
    pub fn replace_same_size(&self, rel: &str) {
        let p = self.root.join(rel);
        let mut b = std::fs::read(&p).unwrap();
        let mid = b.len() / 2;
        b[mid] ^= 0xff;
        std::fs::write(&p, &b).unwrap();
        let md5 = dailies_backup::md5_bytes(&b);
        self.files
            .lock()
            .unwrap()
            .insert(rel.to_owned(), (b.len() as u64, md5));
    }
    pub fn set_on_stat(&self, h: Option<Hook>) {
        *self.on_stat.lock().unwrap() = h.map(std::sync::Arc::new);
    }
}

fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for e in std::fs::read_dir(from)?.flatten() {
        let p = e.path();
        let d = to.join(e.file_name());
        if p.is_dir() {
            copy_tree(&p, &d)?;
        } else {
            std::fs::copy(&p, &d)?;
        }
    }
    Ok(())
}

fn io(e: std::io::Error) -> RemoteError {
    RemoteError::new(ErrorKind::Other, e.to_string())
}

#[async_trait]
impl Remote for FakeRemote {
    fn id(&self) -> &str {
        &self.id
    }
    async fn upload(&self, local: &Path, rel: &str, _p: ProgressFn<'_>) -> Result<(), RemoteError> {
        self.check()?;
        let dst = self.root.join(rel);
        std::fs::create_dir_all(dst.parent().unwrap()).map_err(io)?;
        std::fs::copy(local, &dst).map_err(io)?;
        let md5 = dailies_backup::md5_file(&dst).map_err(io)?;
        let size = std::fs::metadata(&dst).map_err(io)?.len();
        self.files
            .lock()
            .unwrap()
            .insert(rel.to_owned(), (size, md5));
        Ok(())
    }
    async fn stat(&self, rel: &str) -> Result<Option<RemoteEntry>, RemoteError> {
        self.stats.fetch_add(1, Ordering::SeqCst);
        let hook = self.on_stat.lock().unwrap().clone();
        if let Some(h) = hook {
            h(rel.to_owned()).await;
        }
        self.check()?;
        Ok(self
            .files
            .lock()
            .unwrap()
            .get(rel)
            .map(|(size, md5)| RemoteEntry {
                path: rel.to_owned(),
                size: *size,
                md5: Some(md5.clone()),
            }))
    }
    async fn list(&self, dir: &str) -> Result<Vec<RemoteEntry>, RemoteError> {
        self.check()?;
        let prefix = format!("{}/", dir.trim_end_matches('/'));
        Ok(self
            .files
            .lock()
            .unwrap()
            .iter()
            .filter(|(p, _)| p.starts_with(&prefix))
            .map(|(p, (size, md5))| RemoteEntry {
                path: p.clone(),
                size: *size,
                md5: Some(md5.clone()),
            })
            .collect())
    }
    async fn download(&self, rel: &str, dest: &Path, p: ProgressFn<'_>) -> Result<(), RemoteError> {
        self.check()?;
        if !self.has(rel) {
            return Err(RemoteError::new(ErrorKind::NotFound, "object not found"));
        }
        std::fs::create_dir_all(dest.parent().unwrap()).map_err(io)?;
        let mut b = std::fs::read(self.root.join(rel)).map_err(io)?;
        if self.corrupt_download.load(Ordering::SeqCst) && !b.is_empty() {
            b[0] ^= 0xff;
        }
        std::fs::write(dest, &b).map_err(io)?;
        p(dailies_backup::rclone::Progress {
            bytes: b.len() as u64,
            total_bytes: b.len() as u64,
            speed: 0.0,
        });
        Ok(())
    }
    async fn copy_dir_up(&self, local: &Path, dir: &str) -> Result<(), RemoteError> {
        self.check()?;
        if local.is_dir() {
            copy_tree(local, &self.root.join(dir)).map_err(io)?;
        }
        Ok(())
    }
    async fn copy_dir_down(&self, dir: &str, local: &Path) -> Result<(), RemoteError> {
        self.check()?;
        let src = self.root.join(dir);
        if src.is_dir() {
            copy_tree(&src, local).map_err(io)?;
        }
        Ok(())
    }
    async fn delete_file(&self, rel: &str) -> Result<(), RemoteError> {
        self.check()?;
        if !deletable(rel) {
            return Err(RemoteError::new(
                ErrorKind::Refused,
                format!("refusing to delete {rel}"),
            ));
        }
        self.files.lock().unwrap().remove(rel);
        let _ = std::fs::remove_file(self.root.join(rel));
        Ok(())
    }
    async fn about(&self) -> Result<About, RemoteError> {
        self.check()?;
        Ok(About::default())
    }
}

/// A disk that reports whatever the test says.
pub struct FakeDisk {
    pub free: AtomicU64,
    pub total: u64,
}

impl FakeDisk {
    pub fn new(free: u64, total: u64) -> Self {
        Self {
            free: AtomicU64::new(free),
            total,
        }
    }
}

impl DiskProbe for FakeDisk {
    fn space(&self, _root: &Path) -> std::io::Result<(u64, u64)> {
        Ok((self.free.load(Ordering::SeqCst), self.total))
    }
}
