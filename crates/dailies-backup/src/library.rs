//! Full library backup (P9-T3, D12): everything needed to rebuild the library elsewhere,
//! except model weights (re-downloaded) and `frames/`/`thumbs/` (regenerated).
//!
//! | What | Remote path |
//! |---|---|
//! | Library DB snapshot | `library/db/library-<ts>.sqlite.zst` |
//! | Vector DB snapshot (weekly, keep 2) | `library/db/vectors-<ts>.sqlite.zst` |
//! | `config.toml`, rclone remote (minus token/secret), LUTs | `library/config/` |
//! | Proxies, kept audio | `library/proxies/`, `library/audio/` (additive copy, never sync) |
//! | Human-readable clip sidecars | `originals/.../<original name>.json` |
//! | Manifest | `library/manifest.json` |
//!
//! Snapshots use SQLite's `VACUUM INTO`, which reads one consistent snapshot through a WAL
//! read transaction: writers (ingest, jobs) carry on meanwhile. Each upload is verified by
//! MD5 like the originals; the manifest is written last, after everything it lists.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::{Datelike, NaiveDateTime, Utc};
use dailies_core::config::BackupConfig;
use dailies_core::db::now_ms;
use dailies_core::{Config, Db, Library};
use serde::Serialize;
use sqlx::Row;

use crate::manifest::{self, FileRef, LibraryCounts, Manifest, ModelRef, RemoteInfo};
use crate::rclone;
use crate::remote::{Remote, RemoteEntry};
use crate::upload::{BackupEvent, Ctx};
use crate::{md5_bytes, md5_file, state, verify};

pub const DB_DIR: &str = "library/db";
pub const CONFIG_DIR: &str = "library/config";
pub const SIDECAR_FORMAT: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotKind {
    Library,
    Vectors,
}

impl SnapshotKind {
    pub fn prefix(self) -> &'static str {
        match self {
            SnapshotKind::Library => "library",
            SnapshotKind::Vectors => "vectors",
        }
    }
    fn blob_kind(self) -> &'static str {
        match self {
            SnapshotKind::Library => "db_snapshot",
            SnapshotKind::Vectors => "vec_snapshot",
        }
    }
}

/// `library-20261124T194500123Z.sqlite.zst` → (Library, time).
pub fn parse_snapshot_name(name: &str) -> Option<(SnapshotKind, NaiveDateTime)> {
    let name = name.rsplit('/').next()?;
    let (kind, rest) = if let Some(r) = name.strip_prefix("library-") {
        (SnapshotKind::Library, r)
    } else {
        (SnapshotKind::Vectors, name.strip_prefix("vectors-")?)
    };
    let ts = rest.strip_suffix(".sqlite.zst")?;
    let t = NaiveDateTime::parse_from_str(ts, "%Y%m%dT%H%M%S%3fZ").ok()?;
    Some((kind, t))
}

pub fn snapshot_name(kind: SnapshotKind, at: chrono::DateTime<Utc>) -> String {
    format!(
        "{}-{}.sqlite.zst",
        kind.prefix(),
        at.format("%Y%m%dT%H%M%S%3fZ")
    )
}

/// Take a snapshot of the library DB (or the attached vectors DB) into `tmp/`, compressed.
/// Returns the `.sqlite.zst` path.
pub async fn snapshot_db(
    db: &Db,
    library: &Library,
    kind: SnapshotKind,
) -> anyhow::Result<PathBuf> {
    let name = snapshot_name(kind, Utc::now());
    std::fs::create_dir_all(library.tmp_dir())?;
    let raw = library.tmp_dir().join(name.trim_end_matches(".zst"));
    let _ = std::fs::remove_file(&raw);
    let sql = match kind {
        SnapshotKind::Library => "VACUUM main INTO ?1",
        SnapshotKind::Vectors => "VACUUM vec INTO ?1",
    };
    sqlx::query(sql)
        .bind(raw.to_string_lossy().into_owned())
        .execute(db.pool())
        .await?;
    let zst = library.tmp_dir().join(&name);
    let (r, z) = (raw.clone(), zst.clone());
    tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        let mut input = std::fs::File::open(&r)?;
        let output = std::fs::File::create(&z)?;
        let mut enc = zstd::stream::Encoder::new(output, 3)?;
        std::io::copy(&mut input, &mut enc)?;
        enc.finish()?.sync_all()?;
        Ok(())
    })
    .await??;
    let _ = std::fs::remove_file(&raw);
    Ok(zst)
}

/// Decompress a `.sqlite.zst` snapshot to `dest`.
pub fn decompress(src: &Path, dest: &Path) -> std::io::Result<()> {
    let input = std::fs::File::open(src)?;
    let mut out = std::fs::File::create(dest)?;
    zstd::stream::copy_decode(input, &mut out)?;
    out.sync_all()
}

/// Upload a generated file and verify it by MD5, skipping the upload if the remote
/// already has the same bytes. Records it in `backup_blobs`.
pub async fn upload_verified(
    ctx: &Ctx<'_>,
    local: &Path,
    rel: &str,
    kind: &str,
    known: Option<&RemoteEntry>,
) -> anyhow::Result<(FileRef, bool)> {
    let md5 = {
        let p = local.to_owned();
        tokio::task::spawn_blocking(move || md5_file(&p)).await??
    };
    let size = std::fs::metadata(local)?.len();
    let same = |e: &RemoteEntry| e.size == size && e.md5.as_deref() == Some(md5.as_str());
    let mut uploaded = false;
    let already = match known {
        Some(e) => same(e),
        None => ctx.remote.stat(rel).await?.as_ref().is_some_and(same),
    };
    if !already {
        ctx.remote.upload(local, rel, &|_| {}).await?;
        uploaded = true;
        let after = ctx.remote.stat(rel).await?;
        match after {
            Some(e) if same(&e) => {}
            Some(e) if e.md5.is_none() => {
                anyhow::bail!("{rel}: the remote reports no MD5, so the upload can't be verified")
            }
            Some(e) => anyhow::bail!(
                "{rel}: remote has MD5 {:?} / {} bytes after upload, expected {md5} / {size}",
                e.md5,
                e.size
            ),
            None => anyhow::bail!("{rel}: not on the remote after upload"),
        }
    }
    let now = now_ms();
    sqlx::query(
        "INSERT INTO backup_blobs (remote, remote_path, kind, md5, size, uploaded_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT (remote, remote_path) DO UPDATE SET kind = excluded.kind,
             md5 = excluded.md5, size = excluded.size, uploaded_at = excluded.uploaded_at",
    )
    .bind(ctx.remote.id())
    .bind(rel)
    .bind(kind)
    .bind(&md5)
    .bind(size as i64)
    .bind(now)
    .execute(ctx.db.pool())
    .await?;
    Ok((
        FileRef {
            path: rel.to_owned(),
            kind: kind.to_owned(),
            size,
            md5,
            created_at: now,
        },
        uploaded,
    ))
}

/// Snapshot retention: keep the newest snapshot of each of the last `daily` days and of
/// each of the last `weekly` ISO weeks (and always the newest). Returns what to delete.
pub fn retention(
    snapshots: &[(String, NaiveDateTime)],
    daily: usize,
    weekly: usize,
) -> Vec<String> {
    let mut sorted: Vec<&(String, NaiveDateTime)> = snapshots.iter().collect();
    sorted.sort_by_key(|a| std::cmp::Reverse(a.1));
    let mut keep: std::collections::HashSet<&str> = Default::default();
    let mut days: Vec<chrono::NaiveDate> = Vec::new();
    let mut weeks: Vec<(i32, u32)> = Vec::new();
    for (name, t) in &sorted {
        let d = t.date();
        if !days.contains(&d) && days.len() < daily {
            days.push(d);
            keep.insert(name);
        }
        let w = (d.iso_week().year(), d.iso_week().week());
        if !weeks.contains(&w) && weeks.len() < weekly {
            weeks.push(w);
            keep.insert(name);
        }
    }
    if let Some((n, _)) = sorted.first() {
        keep.insert(n);
    }
    sorted
        .iter()
        .filter(|(n, _)| !keep.contains(n.as_str()))
        .map(|(n, _)| n.clone())
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VectorPolicy {
    /// When the last vectors snapshot is older than `vector_every` (weekly by default).
    Auto,
    /// Now (after a reprocess).
    Force,
    Skip,
}

#[derive(Debug, Clone)]
pub struct LibraryBackupOptions {
    pub config_dir: PathBuf,
    pub vectors: VectorPolicy,
    pub vector_every: Duration,
    pub keep_daily: usize,
    pub keep_weekly: usize,
    pub keep_vectors: usize,
    /// "Purge now" (P6-T5): keep only the snapshot made by this run, so data deleted
    /// locally (a forgotten person) is gone from the backup too, not only after retention.
    pub purge_old: bool,
}

impl LibraryBackupOptions {
    pub fn new(config_dir: impl Into<PathBuf>) -> Self {
        Self {
            config_dir: config_dir.into(),
            vectors: VectorPolicy::Auto,
            vector_every: Duration::from_secs(7 * 24 * 3600),
            keep_daily: 14,
            keep_weekly: 8,
            keep_vectors: 2,
            purge_old: false,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LibraryBackupReport {
    pub snapshot: FileRef,
    pub vector_snapshot: Option<FileRef>,
    pub config_uploaded: usize,
    pub sidecars_uploaded: usize,
    pub sidecars_unchanged: usize,
    pub pruned: Vec<String>,
    pub manifest: Manifest,
    pub elapsed_s: f64,
}

/// Highest applied migration version.
pub async fn schema_version(db: &Db) -> anyhow::Result<i64> {
    Ok(
        sqlx::query_scalar("SELECT coalesce(max(version), 0) FROM _sqlx_migrations WHERE success")
            .fetch_one(db.pool())
            .await?,
    )
}

/// The human-readable sidecar of a clip: metadata, files with hashes, raw metadata, the
/// card, and (M3) the transcript. Later milestones add captions. `None` if the clip has no
/// original.
pub async fn clip_sidecar(db: &Db, clip_id: i64) -> anyhow::Result<Option<(String, Vec<u8>)>> {
    let clip: Option<String> = sqlx::query_scalar(
        "SELECT json_object(
            'id', id, 'originalName', original_name, 'sourceProfile', source_profile,
            'cameraMake', camera_make, 'cameraModel', camera_model, 'serial', serial,
            'startUtc', start_utc, 'tzOffsetMin', tz_offset_min, 'timeSource', time_source,
            'localDate', local_date, 'durationS', duration_s, 'fps', fps,
            'captureFps', capture_fps, 'slowmoFactor', slowmo_factor, 'width', width,
            'height', height, 'codec', codec, 'bitDepth', bit_depth,
            'colorProfile', color_profile, 'colorProfileSource', color_profile_source,
            'colorProfileRaw', color_profile_raw, 'iso', iso, 'shutter', shutter, 'wb', wb,
            'lens', lens, 'zoom', zoom, 'audioSetup', audio_setup, 'rating', rating,
            'pinned', pinned, 'timeFlag', time_flag, 'creationTimeRaw', creation_time_raw,
            'filenameTimeRaw', filename_time_raw, 'ingestedAt', ingested_at)
         FROM clips WHERE id = ?1",
    )
    .bind(clip_id)
    .fetch_optional(db.pool())
    .await?;
    let Some(clip) = clip else { return Ok(None) };
    let files = sqlx::query(&format!(
        "SELECT role, name, source_path, path, size, mtime, xxh3, md5 FROM clip_files
         WHERE clip_id = ?1 AND role IN {} ORDER BY id",
        verify::CARD_ROLES_SQL
    ))
    .bind(clip_id)
    .fetch_all(db.pool())
    .await?;
    let Some(original) = files
        .iter()
        .find(|r| r.get::<String, _>("role") == "original")
        .map(|r| r.get::<String, _>("path"))
    else {
        return Ok(None);
    };
    let files_json: Vec<serde_json::Value> = files
        .iter()
        .map(|r| {
            serde_json::json!({
                "role": r.get::<String, _>("role"),
                "name": r.get::<Option<String>, _>("name"),
                "sourcePath": r.get::<Option<String>, _>("source_path"),
                "path": r.get::<String, _>("path"),
                "size": r.get::<i64, _>("size"),
                "mtime": r.get::<Option<i64>, _>("mtime"),
                "xxh3": r.get::<Option<String>, _>("xxh3"),
                "md5": r.get::<Option<String>, _>("md5"),
            })
        })
        .collect();
    let card = sqlx::query(
        "SELECT k.volume_label, k.serial FROM cards k JOIN clips c ON c.card_id = k.id WHERE c.id = ?1",
    )
    .bind(clip_id)
    .fetch_optional(db.pool())
    .await?
    .map(|r| {
        serde_json::json!({
            "volumeLabel": r.get::<Option<String>, _>("volume_label"),
            "serial": r.get::<Option<String>, _>("serial"),
        })
    });
    let raw: Option<String> =
        sqlx::query_scalar("SELECT json FROM clip_raw_metadata WHERE clip_id = ?1")
            .bind(clip_id)
            .fetch_optional(db.pool())
            .await?;
    // M3: the transcript, readable without Dailies (speaker labels, video-time seconds).
    let transcript: Vec<serde_json::Value> = sqlx::query(
        "SELECT l.t0, l.t1, l.text, s.local_label FROM transcript_lines l
         LEFT JOIN speaker_tracks s ON s.id = l.speaker_track_id
         WHERE l.clip_id = ?1 ORDER BY l.t0, l.id",
    )
    .bind(clip_id)
    .fetch_all(db.pool())
    .await?
    .iter()
    .map(|r| {
        serde_json::json!({
            "t0": r.get::<f64, _>("t0"),
            "t1": r.get::<f64, _>("t1"),
            "speaker": r.get::<Option<String>, _>("local_label"),
            "text": r.get::<String, _>("text"),
        })
    })
    .collect();
    let doc = serde_json::json!({
        "dailiesSidecar": SIDECAR_FORMAT,
        "clip": serde_json::from_str::<serde_json::Value>(&clip)?,
        "card": card,
        "files": files_json,
        "rawMetadata": raw.and_then(|r| serde_json::from_str::<serde_json::Value>(&r).ok()),
        "transcript": transcript,
    });
    Ok(Some((
        format!("{original}.json"),
        serde_json::to_vec_pretty(&doc)?,
    )))
}

/// Upload one clip's sidecar if the remote doesn't have this exact content yet.
/// Returns whether it was uploaded.
pub async fn upload_clip_sidecar(ctx: &Ctx<'_>, clip_id: i64) -> anyhow::Result<bool> {
    let Some((rel, bytes)) = clip_sidecar(ctx.db, clip_id).await? else {
        return Ok(false);
    };
    let known = ctx.remote.stat(&rel).await?;
    if known.as_ref().and_then(|e| e.md5.as_deref()) == Some(md5_bytes(&bytes).as_str()) {
        return Ok(false);
    }
    std::fs::create_dir_all(ctx.library.tmp_dir())?;
    let p = ctx
        .library
        .tmp_dir()
        .join(format!("sidecar-{clip_id}.json"));
    std::fs::write(&p, &bytes)?;
    let r = upload_verified(ctx, &p, &rel, "sidecar", known.as_ref()).await;
    let _ = std::fs::remove_file(&p);
    r.map(|(_, up)| up)
}

/// Is a remote path one of our clip sidecars (`<original>.json` next to its original)?
pub fn is_sidecar(path: &str) -> bool {
    path.starts_with("originals/") && path.ends_with(".json")
}

/// Run the whole library backup once.
pub async fn run_library_backup(
    ctx: &Ctx<'_>,
    opts: &LibraryBackupOptions,
) -> anyhow::Result<LibraryBackupReport> {
    let t0 = Instant::now();
    let cfg = Config::load_or_init(&opts.config_dir)?;
    let remote_id = ctx.remote.id().to_owned();

    // 1. Library DB snapshot.
    let snap = snapshot_db(ctx.db, ctx.library, SnapshotKind::Library).await?;
    let snap_rel = format!("{DB_DIR}/{}", snap.file_name().unwrap().to_string_lossy());
    let (snapshot, _) = upload_verified(ctx, &snap, &snap_rel, "db_snapshot", None).await?;
    let _ = std::fs::remove_file(&snap);
    state::set(
        ctx.db,
        &format!("last_snapshot_at:{remote_id}"),
        &now_ms().to_string(),
    )
    .await?;

    // 2. Vector DB snapshot, weekly (or forced after a reprocess).
    let last_vec: Option<i64> = state::get(ctx.db, &format!("last_vec_snapshot_at:{remote_id}"))
        .await?
        .and_then(|s| s.parse().ok());
    let vec_due = match opts.vectors {
        VectorPolicy::Force => true,
        VectorPolicy::Skip => false,
        VectorPolicy::Auto => {
            last_vec.is_none_or(|t| now_ms() - t >= opts.vector_every.as_millis() as i64)
        }
    };
    let vector_snapshot = if vec_due {
        let v = snapshot_db(ctx.db, ctx.library, SnapshotKind::Vectors).await?;
        let rel = format!("{DB_DIR}/{}", v.file_name().unwrap().to_string_lossy());
        let (r, _) = upload_verified(ctx, &v, &rel, "vec_snapshot", None).await?;
        let _ = std::fs::remove_file(&v);
        state::set(
            ctx.db,
            &format!("last_vec_snapshot_at:{remote_id}"),
            &now_ms().to_string(),
        )
        .await?;
        Some(r)
    } else {
        None
    };

    // 3. Config, the rclone remote definition minus secrets, LUTs.
    let cfg_listing: HashMap<String, RemoteEntry> = ctx
        .remote
        .list(CONFIG_DIR)
        .await?
        .into_iter()
        .map(|e| (e.path.clone(), e))
        .collect();
    let mut config_uploaded = 0;
    let mut config_files: Vec<FileRef> = Vec::new();
    let mut put = async |local: &Path, rel: String, kind: &str| -> anyhow::Result<()> {
        let (r, up) = upload_verified(ctx, local, &rel, kind, cfg_listing.get(&rel)).await?;
        config_uploaded += up as usize;
        config_files.push(r);
        Ok(())
    };
    put(
        &opts.config_dir.join(dailies_core::config::CONFIG_FILE),
        format!("{CONFIG_DIR}/config.toml"),
        "config",
    )
    .await?;
    let rclone_conf = rclone::config_path(&opts.config_dir);
    let remote_name = remote_id.split(':').next().unwrap_or("");
    if let Some(def) = std::fs::read_to_string(&rclone_conf)
        .ok()
        .and_then(|t| rclone::remote_definition_without_secrets(&t, remote_name))
    {
        let p = ctx.library.tmp_dir().join("rclone-remote.conf");
        std::fs::write(&p, def)?;
        put(&p, format!("{CONFIG_DIR}/rclone-remote.conf"), "config").await?;
        let _ = std::fs::remove_file(&p);
    }
    if let Ok(rd) = std::fs::read_dir(ctx.library.luts_dir()) {
        let mut luts: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_file())
            .collect();
        luts.sort();
        for p in luts {
            let name = p.file_name().unwrap().to_string_lossy().into_owned();
            if dailies_core::layout::safe_file_name(&name).is_ok() {
                put(&p, format!("{CONFIG_DIR}/luts/{name}"), "lut").await?;
            }
        }
    }

    // 4. Proxies and kept audio: additive copy. A clip deleted locally (or an emptied
    //    folder) leaves the remote untouched; only `prune_proxies` removes remote proxies.
    ctx.remote
        .copy_dir_up(&ctx.library.root().join("proxies"), "library/proxies")
        .await?;
    ctx.remote
        .copy_dir_up(&ctx.library.root().join("audio"), "library/audio")
        .await?;

    // 5. Human-readable sidecars next to the originals.
    let originals: HashMap<String, RemoteEntry> = ctx
        .remote
        .list("originals")
        .await?
        .into_iter()
        .filter(|e| is_sidecar(&e.path))
        .map(|e| (e.path.clone(), e))
        .collect();
    let clip_ids: Vec<i64> =
        sqlx::query_scalar("SELECT id FROM clips WHERE source_profile != 'demo' ORDER BY id")
            .fetch_all(ctx.db.pool())
            .await?;
    let (mut sidecars_uploaded, mut sidecars_unchanged) = (0, 0);
    for id in clip_ids {
        let Some((rel, bytes)) = clip_sidecar(ctx.db, id).await? else {
            continue;
        };
        let md5 = md5_bytes(&bytes);
        if originals
            .get(&rel)
            .is_some_and(|e| e.md5.as_deref() == Some(md5.as_str()))
        {
            sidecars_unchanged += 1;
            continue;
        }
        let p = ctx.library.tmp_dir().join(format!("sidecar-{id}.json"));
        std::fs::write(&p, &bytes)?;
        let r = upload_verified(ctx, &p, &rel, "sidecar", originals.get(&rel)).await;
        let _ = std::fs::remove_file(&p);
        r?;
        sidecars_uploaded += 1;
    }

    // 6. Snapshot retention (only `library/db/` files can be deleted at all).
    let db_listing = ctx.remote.list(DB_DIR).await?;
    let mut lib_snaps = Vec::new();
    let mut vec_snaps = Vec::new();
    for e in &db_listing {
        match parse_snapshot_name(&e.path) {
            Some((SnapshotKind::Library, t)) => lib_snaps.push((e.path.clone(), t)),
            Some((SnapshotKind::Vectors, t)) => vec_snaps.push((e.path.clone(), t)),
            None => {}
        }
    }
    let mut pruned = if opts.purge_old {
        // Everything but this run's snapshot.
        lib_snaps
            .iter()
            .filter(|(n, _)| *n != snap_rel)
            .map(|(n, _)| n.clone())
            .collect()
    } else {
        retention(&lib_snaps, opts.keep_daily, opts.keep_weekly)
    };
    vec_snaps.sort_by_key(|a| std::cmp::Reverse(a.1));
    pruned.extend(
        vec_snaps
            .iter()
            .skip(opts.keep_vectors.max(1))
            .map(|(n, _)| n.clone()),
    );
    for p in &pruned {
        ctx.remote.delete_file(p).await?;
        sqlx::query("DELETE FROM backup_blobs WHERE remote = ?1 AND remote_path = ?2")
            .bind(&remote_id)
            .bind(p)
            .execute(ctx.db.pool())
            .await?;
    }

    // 7. The manifest, last.
    let mut snapshots: Vec<FileRef> = ctx
        .remote
        .list(DB_DIR)
        .await?
        .into_iter()
        .filter_map(|e| {
            let (kind, t) = parse_snapshot_name(&e.path)?;
            Some(FileRef {
                kind: kind.blob_kind().into(),
                size: e.size,
                md5: e.md5.clone().unwrap_or_default(),
                created_at: t.and_utc().timestamp_millis(),
                path: e.path,
            })
        })
        .collect();
    snapshots.sort_by_key(|a| std::cmp::Reverse(a.created_at));
    let counts = verify::counts(ctx.db, &remote_id).await?;
    let manifest = Manifest {
        format: manifest::FORMAT,
        app_version: env!("CARGO_PKG_VERSION").into(),
        schema_version: schema_version(ctx.db).await?,
        created_at: now_ms(),
        remote: remote_info(&cfg.backup),
        library: LibraryCounts {
            clips: counts.clips_total,
            files: counts.files_total,
            bytes: counts.bytes_total,
            files_verified: counts.files_verified,
        },
        snapshots,
        config_files,
        models: models_of(&cfg, ctx.library),
    };
    let mp = ctx.library.tmp_dir().join("manifest.json");
    std::fs::write(&mp, serde_json::to_vec_pretty(&manifest)?)?;
    let r = upload_verified(ctx, &mp, manifest::MANIFEST_PATH, "manifest", None).await;
    let _ = std::fs::remove_file(&mp);
    r?;
    ctx.emit(BackupEvent::LibraryBackedUp {
        snapshot: snapshot.path.clone(),
    });
    Ok(LibraryBackupReport {
        snapshot,
        vector_snapshot,
        config_uploaded,
        sidecars_uploaded,
        sidecars_unchanged,
        pruned,
        manifest,
        elapsed_s: t0.elapsed().as_secs_f64(),
    })
}

pub fn remote_info(b: &BackupConfig) -> RemoteInfo {
    RemoteInfo {
        r#type: b.remote_type.clone(),
        client_id: b.client_id.clone(),
        scope: b.scope.clone(),
    }
}

/// Models to re-download on restore: the configured entries, plus weight files found in
/// the models dir (by name).
fn models_of(cfg: &Config, library: &Library) -> Vec<ModelRef> {
    let mut out: BTreeMap<String, ModelRef> = cfg
        .models
        .entries
        .iter()
        .map(|(k, v)| {
            (
                k.clone(),
                ModelRef {
                    name: k.clone(),
                    url: v.url.clone(),
                    sha256: v.sha256.clone(),
                },
            )
        })
        .collect();
    let dir = cfg
        .models
        .dir
        .clone()
        .unwrap_or_else(|| library.models_dir());
    // Catalogue models present on disk (P10-T1): restore re-downloads them by id, from
    // the pinned official source, verified by SHA-256.
    for f in dailies_core::models::catalog() {
        if dir.join(f.path).is_file() && !out.contains_key(f.id) {
            out.insert(
                f.id.to_owned(),
                ModelRef {
                    name: f.id.to_owned(),
                    url: Some(f.url.to_owned()),
                    sha256: Some(f.sha256.to_owned()),
                },
            );
        }
    }
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            if e.path().is_file() && !out.contains_key(&n) {
                out.insert(
                    n.clone(),
                    ModelRef {
                        name: n,
                        url: None,
                        sha256: None,
                    },
                );
            }
        }
    }
    out.into_values().collect()
}

/// Remote proxies whose clip no longer exists in the library (input to the explicit prune).
pub async fn plan_proxy_prune(db: &Db, remote: &dyn Remote) -> anyhow::Result<Vec<String>> {
    let ids: std::collections::HashSet<i64> = sqlx::query_scalar("SELECT id FROM clips")
        .fetch_all(db.pool())
        .await?
        .into_iter()
        .collect();
    Ok(remote
        .list("library/proxies")
        .await?
        .into_iter()
        .filter(|e| {
            let stem = e
                .path
                .rsplit('/')
                .next()
                .unwrap_or("")
                .split('.')
                .next()
                .unwrap_or("");
            stem.parse::<i64>()
                .map(|id| !ids.contains(&id))
                .unwrap_or(false)
        })
        .map(|e| e.path)
        .collect())
}

/// Delete exactly the listed remote proxies, refusing more than `max_delete` (Drive's trash
/// keeps them for 30 days). Never called implicitly.
pub async fn prune_proxies(
    remote: &dyn Remote,
    plan: &[String],
    max_delete: usize,
) -> anyhow::Result<usize> {
    anyhow::ensure!(
        plan.len() <= max_delete,
        "prune would delete {} proxies, more than the cap of {max_delete}",
        plan.len()
    );
    for p in plan {
        anyhow::ensure!(p.starts_with("library/proxies/"), "refusing to prune {p}");
        remote.delete_file(p).await?;
    }
    Ok(plan.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    fn at(y: i32, m: u32, d: u32, h: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(y, m, d)
            .unwrap()
            .and_hms_opt(h, 0, 0)
            .unwrap()
    }

    #[test]
    fn snapshot_names_roundtrip() {
        let t = chrono::DateTime::parse_from_rfc3339("2026-11-24T19:45:00.123Z")
            .unwrap()
            .with_timezone(&Utc);
        let n = snapshot_name(SnapshotKind::Library, t);
        assert_eq!(n, "library-20261124T194500123Z.sqlite.zst");
        let (k, p) = parse_snapshot_name(&format!("library/db/{n}")).unwrap();
        assert_eq!(k, SnapshotKind::Library);
        assert_eq!(p, t.naive_utc());
        assert!(parse_snapshot_name("library/db/notes.txt").is_none());
    }

    #[test]
    fn retention_keeps_14_daily_and_8_weekly() {
        // Three snapshots a day for 120 days.
        let mut snaps = Vec::new();
        let start = NaiveDate::from_ymd_opt(2026, 7, 1).unwrap();
        for d in 0..120 {
            for h in [3, 12, 20] {
                let t = (start + chrono::Days::new(d)).and_hms_opt(h, 0, 0).unwrap();
                snaps.push((format!("s-{d}-{h}"), t));
            }
        }
        let del = retention(&snaps, 14, 8);
        let kept: Vec<_> = snaps.iter().filter(|(n, _)| !del.contains(n)).collect();
        // 14 days (newest of each) + weekly ones beyond those 14 days (8 weeks total, the
        // first two of which are already covered by the daily ones).
        assert!(kept.len() >= 14 && kept.len() <= 22, "{}", kept.len());
        assert!(kept.iter().any(|(n, _)| n == "s-119-20"), "newest kept");
        assert!(
            !kept.iter().any(|(n, _)| n == "s-119-3"),
            "older same-day dropped"
        );
        let oldest_kept = kept.iter().map(|(_, t)| *t).min().unwrap();
        assert!(oldest_kept >= at(2026, 8, 30, 0), "{oldest_kept}");
        assert!(retention(&snaps[..1], 14, 8).is_empty());
    }
}
