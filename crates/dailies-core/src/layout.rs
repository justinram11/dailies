//! Library layout on disk (overview section 4) with path-safety checks (P1-T2).
//!
//! ```text
//! <root>/library.sqlite, vectors.sqlite
//!        originals/YYYY/YYYY-MM-DD/<original name>
//!        proxies/<clip_id>.mp4   audio/<clip_id>.flac   thumbs/<clip_id>.webp
//!        frames/<clip_id>/...    luts/  models/  logs/  tmp/
//! ```
//!
//! Every name that comes from outside (a card, a URL, the user) goes through
//! [`safe_file_name`] or [`Library::resolve_media`] before it touches the filesystem.

use std::path::{Component, Path, PathBuf};

use chrono::{Datelike, NaiveDate};

pub type ClipId = i64;

pub const DB_FILE: &str = "library.sqlite";
pub const VECTORS_FILE: &str = "vectors.sqlite";
pub const LOCK_FILE: &str = ".dailies.lock";

/// Top-level directories created on first run.
pub const TREE: &[&str] = &[
    "originals",
    "proxies",
    "audio",
    "thumbs",
    "frames",
    "luts",
    "models",
    "logs",
    "tmp",
];

/// Directories the media endpoint may serve from (never `originals`, never the DB).
pub const MEDIA_KINDS: &[&str] = &["proxies", "audio", "thumbs", "luts"];

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum PathError {
    #[error("unsafe file name {0:?}")]
    UnsafeName(String),
    #[error("path escapes the library: {0:?}")]
    Escapes(String),
    #[error("unknown media kind {0:?}")]
    UnknownKind(String),
}

/// A library rooted at a directory. Cheap to clone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Library {
    root: PathBuf,
}

impl Library {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Create the directory tree (idempotent).
    pub fn create_tree(&self) -> std::io::Result<()> {
        for d in TREE {
            std::fs::create_dir_all(self.root.join(d))?;
        }
        Ok(())
    }

    pub fn db_path(&self) -> PathBuf {
        self.root.join(DB_FILE)
    }
    pub fn vectors_path(&self) -> PathBuf {
        self.root.join(VECTORS_FILE)
    }
    pub fn lock_path(&self) -> PathBuf {
        self.root.join(LOCK_FILE)
    }
    pub fn logs_dir(&self) -> PathBuf {
        self.root.join("logs")
    }
    pub fn luts_dir(&self) -> PathBuf {
        self.root.join("luts")
    }
    pub fn models_dir(&self) -> PathBuf {
        self.root.join("models")
    }
    /// Scratch space on the same volume, so temp-then-rename is atomic.
    pub fn tmp_dir(&self) -> PathBuf {
        self.root.join("tmp")
    }

    /// `originals/YYYY/YYYY-MM-DD` (the folder date is fixed at ingest).
    pub fn originals_dir(&self, date: NaiveDate) -> PathBuf {
        self.root
            .join("originals")
            .join(format!("{:04}", date.year()))
            .join(date.format("%Y-%m-%d").to_string())
    }

    /// Where an original keeps its camera file name.
    pub fn original_path(&self, date: NaiveDate, name: &str) -> Result<PathBuf, PathError> {
        Ok(self.originals_dir(date).join(safe_file_name(name)?))
    }

    pub fn proxy_path(&self, clip: ClipId) -> PathBuf {
        self.root.join("proxies").join(format!("{clip}.mp4"))
    }
    pub fn audio_path(&self, clip: ClipId) -> PathBuf {
        self.root.join("audio").join(format!("{clip}.flac"))
    }
    pub fn thumb_path(&self, clip: ClipId) -> PathBuf {
        self.root.join("thumbs").join(format!("{clip}.webp"))
    }
    pub fn frames_dir(&self, clip: ClipId) -> PathBuf {
        self.root.join("frames").join(clip.to_string())
    }

    /// Resolve `<kind>/<name>` from a media URL to a file under the library, or refuse.
    /// Only [`MEDIA_KINDS`] are servable and `name` must be a single safe file name.
    pub fn resolve_media(&self, kind: &str, name: &str) -> Result<PathBuf, PathError> {
        if !MEDIA_KINDS.contains(&kind) {
            return Err(PathError::UnknownKind(kind.to_owned()));
        }
        Ok(self.root.join(kind).join(safe_file_name(name)?))
    }

    /// Join a library-relative path (as stored in `clip_files.path`) onto the root,
    /// refusing absolute paths, `..`, drive prefixes and unsafe components.
    pub fn join_relative(&self, rel: &str) -> Result<PathBuf, PathError> {
        let p = Path::new(rel);
        let mut out = self.root.clone();
        let mut any = false;
        for c in p.components() {
            match c {
                Component::Normal(s) => {
                    let s = s
                        .to_str()
                        .ok_or_else(|| PathError::Escapes(rel.to_owned()))?;
                    out.push(safe_file_name(s).map_err(|_| PathError::Escapes(rel.to_owned()))?);
                    any = true;
                }
                Component::CurDir => {}
                _ => return Err(PathError::Escapes(rel.to_owned())),
            }
        }
        if !any {
            return Err(PathError::Escapes(rel.to_owned()));
        }
        Ok(out)
    }
}

const WINDOWS_RESERVED: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Accept `name` only if it is one portable file name: no separators, no `..`, no
/// control characters, no characters Windows forbids, no reserved device names, no
/// trailing dot or space, at most 255 bytes. Applied on every OS so a library made on
/// macOS still works on Windows.
pub fn safe_file_name(name: &str) -> Result<&str, PathError> {
    let bad = || PathError::UnsafeName(name.to_owned());
    if name.is_empty() || name.len() > 255 || name == "." || name == ".." {
        return Err(bad());
    }
    if name
        .chars()
        .any(|c| c.is_control() || r#"<>:"/\|?*"#.contains(c))
    {
        return Err(bad());
    }
    if name.ends_with('.') || name.ends_with(' ') || name.starts_with(' ') {
        return Err(bad());
    }
    let stem = name.split('.').next().unwrap_or("").to_ascii_uppercase();
    if WINDOWS_RESERVED.contains(&stem.as_str()) {
        return Err(bad());
    }
    Ok(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lib() -> Library {
        Library::new(PathBuf::from("L"))
    }

    #[test]
    fn builds_paths() {
        let l = lib();
        let d = NaiveDate::from_ymd_opt(2026, 11, 24).unwrap();
        assert_eq!(
            l.original_path(d, "DJI_20261124153012_0001_D.MP4").unwrap(),
            Path::new("L/originals/2026/2026-11-24/DJI_20261124153012_0001_D.MP4")
        );
        assert_eq!(l.proxy_path(42), Path::new("L/proxies/42.mp4"));
        assert_eq!(l.audio_path(42), Path::new("L/audio/42.flac"));
        assert_eq!(l.thumb_path(42), Path::new("L/thumbs/42.webp"));
        assert_eq!(l.frames_dir(42), Path::new("L/frames/42"));
        assert_eq!(l.db_path(), Path::new("L/library.sqlite"));
        assert_eq!(l.vectors_path(), Path::new("L/vectors.sqlite"));
    }

    #[test]
    fn rejects_unsafe_names() {
        for n in [
            "", ".", "..", "../x", "a/b", "a\\b", "C:x", "x\0", "nul", "NUL.txt", "com1.mp4",
            "trail.", "trail ", " lead", "a?b", "a*b", "a\"b", "a|b", "a<b",
        ] {
            assert!(safe_file_name(n).is_err(), "{n:?} should be rejected");
        }
        let long = "a".repeat(256);
        assert!(safe_file_name(&long).is_err());
        for n in [
            "DJI_0001.MP4",
            "42.mp4",
            "con-cert.txt",
            ".hidden",
            "été.flac",
        ] {
            assert!(safe_file_name(n).is_ok(), "{n:?} should be accepted");
        }
    }

    #[test]
    fn media_resolution_is_confined() {
        let l = lib();
        assert_eq!(
            l.resolve_media("proxies", "1.mp4").unwrap(),
            Path::new("L/proxies/1.mp4")
        );
        assert!(matches!(
            l.resolve_media("originals", "x.MP4"),
            Err(PathError::UnknownKind(_))
        ));
        assert!(matches!(
            l.resolve_media("..", "library.sqlite"),
            Err(PathError::UnknownKind(_))
        ));
        assert!(l.resolve_media("proxies", "../library.sqlite").is_err());
        assert!(l.resolve_media("proxies", "..").is_err());
    }

    #[test]
    fn relative_join_refuses_escapes() {
        let l = lib();
        assert_eq!(
            l.join_relative("originals/2026/2026-11-24/a.MP4").unwrap(),
            Path::new("L/originals/2026/2026-11-24/a.MP4")
        );
        for bad in [
            "",
            "..",
            "../x",
            "a/../../x",
            "/etc/passwd",
            "C:\\x",
            "C:x",
            "\\\\srv\\s\\x",
        ] {
            assert!(l.join_relative(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn creates_tree() {
        let dir = tempfile::tempdir().unwrap();
        let l = Library::new(dir.path().join("lib"));
        l.create_tree().unwrap();
        l.create_tree().unwrap();
        for d in TREE {
            assert!(l.root().join(d).is_dir(), "{d}");
        }
    }
}
