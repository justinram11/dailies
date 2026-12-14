//! Drive backup and restore (Phase 9, D8, D12, D18).
//!
//! - [`rclone`]: the supervised `rclone rcd` (allowlisted rc calls only) and the
//!   non-interactive `rclone config` / `rclone authorize` used by setup.
//! - [`remote`]: the [`remote::Remote`] trait the backup logic talks to, and its rclone
//!   implementation.
//! - [`setup`]: connect Google Drive with the user's own OAuth client (P9-T1).
//! - [`verify`]: the **only** code that marks a file backed up (rule 3; DB triggers back it).
//! - [`upload`]: the per-file upload worker and the audit (P9-T2).
//! - [`library`]: DB snapshots, config, LUTs, proxies, audio, sidecars, manifest (P9-T3).
//! - [`restore`]: rebuild a library from the remote (P9-T7).
//! - [`purge`]: deleting a clip's footage from this computer (D78; tombstone kept,
//!   nothing remote touched).
//! - [`storage`]: the storage manager (eviction, off by default; P9-T4) and rehydrate
//!   (P9-T5).
//!
//! Safety rules (docs/plan/phase-9-backup.md): only [`storage::evict_clip`] (after a fresh
//! remote re-check per file, D63) and the user's own delete ([`purge::purge_clip`], D78)
//! delete local originals; remote deletes are limited to snapshot retention and an explicit,
//! capped proxy prune; every file is verified on its own against the MD5 taken from the
//! card at ingest.

pub mod card_cleanup;
pub mod library;
pub mod manifest;
pub mod purge;
pub mod rclone;
pub mod remote;
pub mod restore;
pub mod setup;
pub mod state;
pub mod storage;
pub mod upload;
pub mod verify;

pub use remote::{RcloneRemote, Remote, RemoteEntry, RemoteError};
pub use upload::{BackupEvent, CycleReport, UploadOptions};

/// MD5 of a local file, lowercase hex.
pub fn md5_file(path: &std::path::Path) -> std::io::Result<String> {
    use md5::{Digest, Md5};
    use std::io::Read;
    let mut f = std::fs::File::open(path)?;
    let mut h = Md5::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(dailies_ingest::copy::hex(&h.finalize()))
}

pub fn md5_bytes(bytes: &[u8]) -> String {
    use md5::{Digest, Md5};
    dailies_ingest::copy::hex(&Md5::digest(bytes))
}
