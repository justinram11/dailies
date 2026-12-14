//! Restore from Drive (P9-T7): rebuild a library on a new machine (or a second library
//! root) from the remote. **Reconcile against the remote, don't assume:**
//!
//! 1. Read the manifest; refuse a snapshot from a newer schema than this build.
//! 2. Download and decompress the chosen DB snapshot (default: newest) and the newest vector
//!    snapshot; opening the DB runs any newer migrations.
//! 3. Restore config (keeping this machine's library root, sidecars and Drive connection),
//!    LUTs, proxies and audio.
//! 4. List `originals/`. Every card file the DB knows is checked against the remote's MD5
//!    through the same gate as uploads ([`crate::verify::record_if_verified`]): only then is
//!    it `evicted` (= in Drive, not here) with a valid `backups` row. Anything missing or
//!    different is `missing` and reported as "not in Drive".
//! 5. Files in the remote the DB doesn't know (uploaded after the last snapshot) are
//!    downloaded and ingested normally, laid out as on the card using their `<clip>.json`
//!    sidecar where there is one.
//! 6. Originals are downloaded (newest clip first) while the disk allows, each re-verified
//!    by xxh3 against the catalogue before it is renamed into place.
//!
//! The job reconciler then regenerates whatever is missing when the service starts.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use dailies_core::db::now_ms;
use dailies_core::{Config, Db, Library};
use dailies_ingest::copy::{Faults, xxh3_file};
use dailies_ingest::source::DjiPocket4Pro;
use dailies_ingest::timing::Zone;
use dailies_ingest::{IngestSettings, Ingestor, Tools, VolumeInfo};
use serde::Serialize;
use sqlx::Row;

use crate::library::{self, DB_DIR, SnapshotKind, is_sidecar, parse_snapshot_name};
use crate::manifest::{self, Manifest};
use crate::remote::{Remote, RemoteEntry};
use crate::verify::{self, CARD_ROLES_SQL};
use dailies_core::stage_names;

#[derive(Debug, thiserror::Error)]
pub enum RestoreError {
    #[error("the library at {0} already has clips; restore only into an empty library")]
    NotEmpty(PathBuf),
    #[error(
        "no Dailies backup is visible in {remote}. With the drive.file scope, Drive only shows \
         files created by the same OAuth client: connect with the client ID that made the \
         backup{hint}."
    )]
    NothingInRemote { remote: String, hint: String },
    #[error(
        "snapshot {snapshot} has schema version {theirs}, newer than this app ({ours}); update Dailies first"
    )]
    TooNew {
        snapshot: String,
        theirs: i64,
        ours: i64,
    },
    #[error("snapshot {0} is not in the remote")]
    NoSuchSnapshot(String),
    #[error("snapshot {path} doesn't match its MD5 in the remote (got {got}, remote says {want})")]
    CorruptSnapshot {
        path: String,
        got: String,
        want: String,
    },
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

impl From<crate::remote::RemoteError> for RestoreError {
    fn from(e: crate::remote::RemoteError) -> Self {
        RestoreError::Other(e.into())
    }
}
impl From<std::io::Error> for RestoreError {
    fn from(e: std::io::Error) -> Self {
        RestoreError::Other(e.into())
    }
}
impl From<sqlx::Error> for RestoreError {
    fn from(e: sqlx::Error) -> Self {
        RestoreError::Other(e.into())
    }
}

#[derive(Debug, Clone)]
pub struct RestoreOptions {
    /// Remote path of the library snapshot to restore. `None` = newest.
    pub snapshot: Option<String>,
    /// Download originals now (newest first) while free space allows.
    pub download_originals: bool,
    /// Free space to leave on the library drive when downloading originals.
    pub reserve_bytes: u64,
}

impl Default for RestoreOptions {
    fn default() -> Self {
        Self {
            snapshot: None,
            download_originals: true,
            reserve_bytes: dailies_core::config::GB,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreReport {
    pub snapshot: String,
    pub vector_snapshot: Option<String>,
    pub manifest_found: bool,
    /// OAuth client the backup was written with (from the manifest).
    pub client_id: String,
    pub snapshot_schema: i64,
    pub schema_now: i64,
    pub clips: i64,
    pub files_known: usize,
    pub files_in_drive: usize,
    /// Catalogued card files that are not (intact) in the remote.
    pub not_in_drive: Vec<String>,
    /// Remote files the snapshot didn't know, downloaded and ingested.
    pub unknown_ingested: Vec<String>,
    pub unknown_skipped: Vec<String>,
    pub clips_added: usize,
    pub originals_downloaded: usize,
    pub bytes_downloaded: u64,
    /// Verified in Drive but not downloaded (no room, or downloads off): `evicted`.
    pub originals_left_in_drive: usize,
    pub download_failures: Vec<String>,
    /// Proxies/audio the snapshot knew but the backup didn't hold: re-made from originals.
    pub derived_missing: Vec<String>,
    /// Stage outputs dropped so they are regenerated locally (thumbnails, D12).
    pub regenerate: usize,
    pub luts: usize,
    pub models_to_download: Vec<String>,
    pub warnings: Vec<String>,
    pub elapsed_s: f64,
}

/// Highest migration this build knows.
pub fn schema_now() -> i64 {
    dailies_core::db::MIGRATOR
        .iter()
        .map(|m| m.version)
        .max()
        .unwrap_or(0)
}

/// Fail unless the library has no clips (a fresh library is fine). Leaves it closed.
async fn ensure_empty(library: &Library) -> Result<(), RestoreError> {
    if !library.db_path().exists() {
        return Ok(());
    }
    let db = Db::open(library).await?;
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM clips")
        .fetch_one(db.pool())
        .await?;
    db.close().await;
    if n > 0 {
        return Err(RestoreError::NotEmpty(library.root().to_owned()));
    }
    Ok(())
}

fn remove_db_files(p: &Path) {
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let mut s = p.as_os_str().to_owned();
        s.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(s));
    }
}

/// Download a snapshot, check its MD5 against the remote's, decompress to `dest`.
async fn fetch_snapshot(
    remote: &dyn Remote,
    library: &Library,
    entry: &RemoteEntry,
    dest: &Path,
    warnings: &mut Vec<String>,
) -> Result<(), RestoreError> {
    let name = entry.path.rsplit('/').next().unwrap_or("snapshot");
    let tmp = library.tmp_dir().join(format!("restore-{name}"));
    remote.download(&entry.path, &tmp, &|_| {}).await?;
    let got = {
        let t = tmp.clone();
        tokio::task::spawn_blocking(move || crate::md5_file(&t))
            .await
            .map_err(anyhow::Error::from)??
    };
    match &entry.md5 {
        Some(want) if *want != got => {
            let _ = std::fs::remove_file(&tmp);
            return Err(RestoreError::CorruptSnapshot {
                path: entry.path.clone(),
                got,
                want: want.clone(),
            });
        }
        Some(_) => {}
        None => warnings.push(format!(
            "{}: the remote reports no MD5; not verified",
            entry.path
        )),
    }
    remove_db_files(dest);
    let (t, d) = (tmp.clone(), dest.to_owned());
    tokio::task::spawn_blocking(move || library::decompress(&t, &d))
        .await
        .map_err(anyhow::Error::from)??;
    let _ = std::fs::remove_file(&tmp);
    Ok(())
}

/// Restore into `library` (empty) using `config_dir` (holds this machine's connection).
/// `tools` are needed only to ingest files the snapshot doesn't know.
pub async fn restore(
    config_dir: &Path,
    library: &Library,
    remote: &dyn Remote,
    tools: Option<Tools>,
    opts: &RestoreOptions,
) -> Result<RestoreReport, RestoreError> {
    let t0 = Instant::now();
    let mut rep = RestoreReport {
        schema_now: schema_now(),
        ..Default::default()
    };
    library.create_tree()?;
    ensure_empty(library).await?;
    let remote_id = remote.id().to_owned();

    // 1. Manifest and snapshot choice.
    let manifest: Option<Manifest> = manifest::fetch(remote, &library.tmp_dir()).await?;
    let db_listing = remote.list(DB_DIR).await?;
    let mut libs: Vec<(&RemoteEntry, chrono::NaiveDateTime)> = Vec::new();
    let mut vecs: Vec<(&RemoteEntry, chrono::NaiveDateTime)> = Vec::new();
    for e in &db_listing {
        match parse_snapshot_name(&e.path) {
            Some((SnapshotKind::Library, t)) => libs.push((e, t)),
            Some((SnapshotKind::Vectors, t)) => vecs.push((e, t)),
            None => {}
        }
    }
    libs.sort_by_key(|a| std::cmp::Reverse(a.1));
    vecs.sort_by_key(|a| std::cmp::Reverse(a.1));
    if libs.is_empty() {
        let hint = manifest
            .as_ref()
            .map(|m| format!(" ({})", m.remote.client_id))
            .unwrap_or_default();
        return Err(RestoreError::NothingInRemote {
            remote: remote_id,
            hint,
        });
    }
    let chosen = match &opts.snapshot {
        Some(p) => libs
            .iter()
            .find(|(e, _)| e.path == *p || e.path.ends_with(&format!("/{p}")))
            .map(|(e, _)| *e)
            .ok_or_else(|| RestoreError::NoSuchSnapshot(p.clone()))?,
        None => libs[0].0,
    };
    rep.snapshot = chosen.path.clone();
    if let Some(m) = &manifest {
        rep.manifest_found = true;
        rep.client_id = m.remote.client_id.clone();
        rep.snapshot_schema = m.schema_version;
        rep.models_to_download = m.models.iter().map(|m| m.name.clone()).collect();
        // The manifest describes the newest snapshot; an older one can't be newer.
        if m.schema_version > rep.schema_now && chosen.path == libs[0].0.path {
            return Err(RestoreError::TooNew {
                snapshot: chosen.path.clone(),
                theirs: m.schema_version,
                ours: rep.schema_now,
            });
        }
    } else {
        rep.warnings
            .push("no manifest in the remote; restoring from the snapshot listing".into());
    }

    // 2. DB snapshots.
    fetch_snapshot(
        remote,
        library,
        chosen,
        &library.db_path(),
        &mut rep.warnings,
    )
    .await?;
    if let Some((v, _)) = vecs.first() {
        fetch_snapshot(
            remote,
            library,
            v,
            &library.vectors_path(),
            &mut rep.warnings,
        )
        .await?;
        rep.vector_snapshot = Some(v.path.clone());
    } else {
        remove_db_files(&library.vectors_path());
    }
    // The snapshot's own schema version, read before migrations run.
    {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                sqlx::sqlite::SqliteConnectOptions::new()
                    .filename(library.db_path())
                    .busy_timeout(std::time::Duration::from_secs(10)),
            )
            .await?;
        let v: Option<i64> =
            sqlx::query_scalar("SELECT max(version) FROM _sqlx_migrations WHERE success")
                .fetch_one(&pool)
                .await
                .ok()
                .flatten();
        pool.close().await;
        rep.snapshot_schema = v.unwrap_or(0);
    }
    if rep.snapshot_schema > rep.schema_now {
        return Err(RestoreError::TooNew {
            snapshot: chosen.path.clone(),
            theirs: rep.snapshot_schema,
            ours: rep.schema_now,
        });
    }
    // A snapshot from a newer build has migrations this build lacks: sqlx refuses it.
    let db = match Db::open(library).await {
        Ok(db) => db,
        Err(e) if format!("{e:#}").contains("previously applied but is missing") => {
            return Err(RestoreError::TooNew {
                snapshot: chosen.path.clone(),
                theirs: rep.snapshot_schema.max(rep.schema_now + 1),
                ours: rep.schema_now,
            });
        }
        Err(e) => return Err(e.into()),
    };
    let r = restore_into(config_dir, library, &db, remote, tools, opts, &mut rep).await;
    db.close().await;
    r?;
    rep.elapsed_s = t0.elapsed().as_secs_f64();
    Ok(rep)
}

async fn restore_into(
    config_dir: &Path,
    library: &Library,
    db: &Db,
    remote: &dyn Remote,
    tools: Option<Tools>,
    opts: &RestoreOptions,
    rep: &mut RestoreReport,
) -> Result<(), RestoreError> {
    let remote_id = remote.id().to_owned();

    // Machine-specific state from the old machine means nothing here.
    sqlx::query("DELETE FROM backup_attempts")
        .execute(db.pool())
        .await?;
    sqlx::query("DELETE FROM backup_alerts")
        .execute(db.pool())
        .await?;
    sqlx::query("DELETE FROM backup_state")
        .execute(db.pool())
        .await?;
    sqlx::query(
        "UPDATE ingests SET state = 'interrupted' WHERE state IN ('running', 'paused_space')",
    )
    .execute(db.pool())
    .await?;

    // 3. Config (keep this machine's root, sidecars and connection), LUTs, proxies, audio.
    let zone = restore_config(config_dir, library, remote, rep).await?;
    remote
        .copy_dir_down("library/proxies", &library.root().join("proxies"))
        .await?;
    remote
        .copy_dir_down("library/audio", &library.root().join("audio"))
        .await?;

    // 4. Reconcile every card file the DB knows against the remote listing.
    let listing = remote.list("originals").await?;
    let by_path: HashMap<&str, &RemoteEntry> =
        listing.iter().map(|e| (e.path.as_str(), e)).collect();
    let rows = sqlx::query(&format!(
        "SELECT id, path FROM clip_files WHERE role IN {CARD_ROLES_SQL} ORDER BY id"
    ))
    .fetch_all(db.pool())
    .await?;
    let mut known: HashSet<String> = HashSet::new();
    for r in &rows {
        let id: i64 = r.get("id");
        let path: String = r.get("path");
        known.insert(path.clone());
        rep.files_known += 1;
        let v = verify::record_if_verified(
            db,
            id,
            &remote_id,
            by_path.get(path.as_str()).copied(),
            false,
        )
        .await?;
        let state = if v.is_verified() {
            rep.files_in_drive += 1;
            "evicted"
        } else {
            rep.not_in_drive.push(path.clone());
            "missing"
        };
        sqlx::query("UPDATE clip_files SET local_state = ?1 WHERE id = ?2")
            .bind(state)
            .bind(id)
            .execute(db.pool())
            .await?;
    }
    // Rows for other remotes describe another backup; don't let them count here.
    sqlx::query("DELETE FROM backups WHERE remote != ?1")
        .bind(&remote_id)
        .execute(db.pool())
        .await?;
    // Derived files (proxy/audio rows, from Phase 3 on): present if restored, else missing,
    // and then their stage output is dropped so the reconciler regenerates them.
    let derived = sqlx::query(
        "SELECT id, clip_id, role, path, size FROM clip_files WHERE role IN ('proxy', 'audio')",
    )
    .fetch_all(db.pool())
    .await?;
    for r in derived {
        let path: String = r.get("path");
        let size: i64 = r.get("size");
        let here = library
            .join_relative(&path)
            .ok()
            .and_then(|p| std::fs::metadata(p).ok())
            .is_some_and(|m| m.is_file() && m.len() as i64 == size);
        sqlx::query("UPDATE clip_files SET local_state = ?1 WHERE id = ?2")
            .bind(if here { "present" } else { "missing" })
            .bind(r.get::<i64, _>("id"))
            .execute(db.pool())
            .await?;
        if !here {
            let role: String = r.get("role");
            let stage = if role == "proxy" {
                stage_names::PROXY
            } else {
                stage_names::AUDIO
            };
            rep.derived_missing.push(path.clone());
            // Output and its finished job row, so the reconciler derives a fresh job.
            for sql in [
                "DELETE FROM stage_outputs WHERE clip_id = ?1 AND stage = ?2",
                "DELETE FROM jobs WHERE clip_id = ?1 AND kind = ?2",
            ] {
                sqlx::query(sql)
                    .bind(r.get::<Option<i64>, _>("clip_id"))
                    .bind(stage)
                    .execute(db.pool())
                    .await?;
            }
        }
    }
    // Files that are never uploaded (thumbnails, D12) are regenerated from the proxies.
    for stage in stage_names::REGENERATED_ON_RESTORE {
        let r = sqlx::query("DELETE FROM stage_outputs WHERE stage = ?1")
            .bind(stage)
            .execute(db.pool())
            .await?;
        rep.regenerate += r.rows_affected() as usize;
        sqlx::query("DELETE FROM jobs WHERE kind = ?1")
            .bind(stage)
            .execute(db.pool())
            .await?;
    }

    // 5. Files uploaded after the snapshot.
    let unknown: Vec<&RemoteEntry> = listing
        .iter()
        .filter(|e| !is_sidecar(&e.path) && !known.contains(&e.path))
        .collect();
    if !unknown.is_empty() {
        ingest_unknown(library, db, remote, tools, zone, &unknown, &by_path, rep).await?;
    }

    // 6. Originals, newest clip first, while there is room.
    download_originals(library, db, &remote_id, remote, opts, rep).await?;
    rep.clips = sqlx::query_scalar("SELECT count(*) FROM clips WHERE source_profile != 'demo'")
        .fetch_one(db.pool())
        .await?;
    Ok(())
}

/// Write the backed-up config with this machine's library root, sidecars and connection.
async fn restore_config(
    config_dir: &Path,
    library: &Library,
    remote: &dyn Remote,
    rep: &mut RestoreReport,
) -> Result<Zone, RestoreError> {
    let current = Config::load_or_init(config_dir).map_err(anyhow::Error::from)?;
    let mut cfg = current.clone();
    let rel = format!("{}/config.toml", library::CONFIG_DIR);
    if remote.stat(&rel).await?.is_some() {
        let tmp = library.tmp_dir().join("restore-config.toml");
        remote.download(&rel, &tmp, &|_| {}).await?;
        let text = std::fs::read_to_string(&tmp)?;
        let _ = std::fs::remove_file(&tmp);
        match toml::from_str::<Config>(&text) {
            Ok(mut old) => {
                old.library_root = library.root().to_owned();
                old.sidecars = current.sidecars.clone();
                old.models.dir = current.models.dir.clone();
                // The connection made on this machine wins; tuning (bwlimit, intervals) is kept.
                old.backup.rclone_remote = current.backup.rclone_remote.clone();
                old.backup.remote_type = current.backup.remote_type.clone();
                old.backup.client_id = current.backup.client_id.clone();
                old.backup.scope = current.backup.scope.clone();
                cfg = old;
            }
            Err(e) => rep.warnings.push(format!(
                "backed-up config.toml not usable ({e}); kept the current one"
            )),
        }
    }
    cfg.library_root = library.root().to_owned();
    cfg.save(config_dir).map_err(anyhow::Error::from)?;
    // LUTs.
    for e in remote
        .list(&format!("{}/luts", library::CONFIG_DIR))
        .await?
    {
        let name = e.path.rsplit('/').next().unwrap_or("");
        if dailies_core::layout::safe_file_name(name).is_ok() {
            remote
                .download(&e.path, &library.luts_dir().join(name), &|_| {})
                .await?;
            rep.luts += 1;
        }
    }
    Ok(Zone::parse(&cfg.timezone).unwrap_or(Zone::Local))
}

#[allow(clippy::too_many_arguments)]
async fn ingest_unknown(
    library: &Library,
    db: &Db,
    remote: &dyn Remote,
    tools: Option<Tools>,
    zone: Zone,
    unknown: &[&RemoteEntry],
    by_path: &HashMap<&str, &RemoteEntry>,
    rep: &mut RestoreReport,
) -> Result<(), RestoreError> {
    let Some(tools) = tools else {
        rep.unknown_skipped = unknown.iter().map(|e| e.path.clone()).collect();
        rep.warnings.push(format!(
            "{} file(s) in Drive are newer than the snapshot but ExifTool/ffprobe are missing; not ingested",
            unknown.len()
        ));
        return Ok(());
    };
    let staging = library.tmp_dir().join("restore-staging");
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir_all(&staging)?;
    let unknown_paths: HashSet<&str> = unknown.iter().map(|e| e.path.as_str()).collect();
    // Layout from sidecars: remote path → (card-relative source path, mtime), plus the card.
    let mut layout: HashMap<String, (String, Option<i64>)> = HashMap::new();
    let mut cards: BTreeMap<(Option<String>, Option<String>), usize> = BTreeMap::new();
    for e in unknown {
        let side = format!("{}.json", e.path);
        if !by_path.contains_key(side.as_str()) {
            continue;
        }
        let tmp = library.tmp_dir().join("restore-sidecar.json");
        if remote.download(&side, &tmp, &|_| {}).await.is_err() {
            continue;
        }
        let doc: Option<serde_json::Value> = std::fs::read(&tmp)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok());
        let _ = std::fs::remove_file(&tmp);
        let Some(doc) = doc else { continue };
        let card = (
            doc["card"]["volumeLabel"].as_str().map(str::to_owned),
            doc["card"]["serial"].as_str().map(str::to_owned),
        );
        for f in doc["files"].as_array().into_iter().flatten() {
            let (Some(path), Some(src)) = (f["path"].as_str(), f["sourcePath"].as_str()) else {
                continue;
            };
            if unknown_paths.contains(path) {
                layout.insert(path.to_owned(), (src.to_owned(), f["mtime"].as_i64()));
                *cards.entry(card.clone()).or_default() += 1;
            }
        }
    }
    let mut staged: Vec<(&RemoteEntry, PathBuf)> = Vec::new();
    for e in unknown {
        let name = e.path.rsplit('/').next().unwrap_or("");
        let rel = match layout.get(&e.path) {
            Some((src, _)) => src.clone(),
            None => format!("DCIM/DJI_001/{name}"),
        };
        let Ok(dest) = Library::new(&staging).join_relative(&rel) else {
            rep.unknown_skipped.push(e.path.clone());
            continue;
        };
        if remote.download(&e.path, &dest, &|_| {}).await.is_err() {
            rep.unknown_skipped.push(e.path.clone());
            continue;
        }
        if let Some((_, Some(mtime))) = layout.get(&e.path)
            && let Ok(f) = std::fs::File::options().write(true).open(&dest)
        {
            let t = std::time::UNIX_EPOCH + std::time::Duration::from_millis(*mtime as u64);
            let _ = f.set_modified(t);
        }
        staged.push((e, dest));
    }
    if staged.is_empty() {
        return Ok(());
    }
    // The card the sidecars name (so the clips land on their card again).
    let (label, serial) = cards
        .iter()
        .max_by_key(|(_, n)| **n)
        .map(|(k, _)| k.clone())
        .unwrap_or((Some("Restored from Drive".into()), None));
    let volume = VolumeInfo {
        root: staging.clone(),
        label,
        serial,
        filesystem: None,
    };
    let (events, _) = tokio::sync::broadcast::channel(1024);
    let ing = Ingestor {
        db: db.clone(),
        library: library.clone(),
        tools,
        settings: IngestSettings {
            zone,
            ..Default::default()
        },
        faults: Arc::new(Faults::default()),
        events,
    };
    let summary = ing
        .ingest(&volume, &DjiPocket4Pro, &|_| {})
        .await
        .map_err(|e| anyhow::anyhow!("ingesting files newer than the snapshot: {e}"))?;
    rep.clips_added = summary.clips_new;
    rep.warnings.extend(summary.warnings.iter().cloned());
    // The new files are the same bytes as in the remote: verify them through the gate.
    for (e, _) in &staged {
        let id: Option<i64> = sqlx::query_scalar("SELECT id FROM clip_files WHERE path = ?1")
            .bind(&e.path)
            .fetch_optional(db.pool())
            .await?;
        match id {
            Some(id) => {
                verify::record_if_verified(db, id, remote.id(), Some(e), false).await?;
                rep.unknown_ingested.push(e.path.clone());
            }
            None => {
                rep.warnings.push(format!(
                    "{} was ingested under another path; it will be uploaded again",
                    e.path
                ));
                rep.unknown_ingested.push(e.path.clone());
            }
        }
    }
    let _ = std::fs::remove_dir_all(&staging);
    Ok(())
}

async fn download_originals(
    library: &Library,
    db: &Db,
    remote_id: &str,
    remote: &dyn Remote,
    opts: &RestoreOptions,
    rep: &mut RestoreReport,
) -> Result<(), RestoreError> {
    let rows = sqlx::query(&format!(
        "SELECT f.id, f.path, f.size, f.xxh3, f.mtime FROM clip_files f
         LEFT JOIN clips c ON c.id = f.clip_id
         JOIN backups b ON b.file_id = f.id AND b.remote = ?1 AND b.verified_at IS NOT NULL
         WHERE f.local_state = 'evicted' AND f.role IN {CARD_ROLES_SQL}
           AND c.deleted_state IS NOT 'purged'
         ORDER BY c.start_utc IS NULL, c.start_utc DESC, f.id"
    ))
    .bind(remote_id)
    .fetch_all(db.pool())
    .await?;
    for r in rows {
        let id: i64 = r.get("id");
        let path: String = r.get("path");
        let size = r.get::<i64, _>("size") as u64;
        if !opts.download_originals {
            rep.originals_left_in_drive += 1;
            continue;
        }
        let free = dailies_ingest::copy::disk_space(library.root())
            .map(|(f, _)| f)
            .unwrap_or(0);
        if free < size.saturating_add(opts.reserve_bytes) {
            rep.originals_left_in_drive += 1;
            continue;
        }
        match download_one(library, remote, &path, size, r.get("xxh3"), r.get("mtime")).await {
            Ok(()) => {
                sqlx::query("UPDATE clip_files SET local_state = 'present' WHERE id = ?1")
                    .bind(id)
                    .execute(db.pool())
                    .await?;
                rep.originals_downloaded += 1;
                rep.bytes_downloaded += size;
            }
            Err(e) => {
                rep.download_failures.push(format!("{path}: {e:#}"));
                rep.originals_left_in_drive += 1;
            }
        }
    }
    Ok(())
}

/// Download one original to a `.part`, check xxh3 and size against the catalogue, set the
/// card's mtime, rename into place. P9-T5 (rehydrate) builds on this.
pub async fn download_one(
    library: &Library,
    remote: &dyn Remote,
    path: &str,
    size: u64,
    xxh3: Option<String>,
    mtime: Option<i64>,
) -> anyhow::Result<()> {
    download_verified(library, remote, path, size, xxh3, mtime, &|_| {}).await
}

/// [`download_one`] with download progress (P9-T5 rehydrate).
pub async fn download_verified(
    library: &Library,
    remote: &dyn Remote,
    path: &str,
    size: u64,
    xxh3: Option<String>,
    mtime: Option<i64>,
    progress: crate::remote::ProgressFn<'_>,
) -> anyhow::Result<()> {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dest = library.join_relative(path)?;
    std::fs::create_dir_all(library.tmp_dir())?;
    let part = library.tmp_dir().join(format!(
        "restore-{}-{}.part",
        now_ms(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    if let Err(e) = remote.download(path, &part, progress).await {
        let _ = std::fs::remove_file(&part);
        return Err(e.into());
    }
    let p = part.clone();
    let (got, n) = tokio::task::spawn_blocking(move || xxh3_file(&p)).await??;
    if n != size || xxh3.as_deref() != Some(got.as_str()) {
        let _ = std::fs::remove_file(&part);
        anyhow::bail!(
            "downloaded copy doesn't match the catalogue (xxh3 {got}, {n} bytes; want {:?}, {size} bytes)",
            xxh3
        );
    }
    if let Some(ms) = mtime
        && let Ok(f) = std::fs::File::options().write(true).open(&part)
    {
        let _ = f.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_millis(ms as u64));
    }
    if let Some(dir) = dest.parent() {
        std::fs::create_dir_all(dir)?;
    }
    anyhow::ensure!(!dest.exists(), "{} already exists locally", dest.display());
    std::fs::rename(&part, &dest)?;
    Ok(())
}
