//! Source profiles (D14): everything camera-specific about *finding* media on a volume.
//! [`DjiPocket4Pro`] is the only one for v1; phone import is a later profile.

use std::path::{Path, PathBuf};

use serde::Serialize;

/// What a file is to its clip.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FileRole {
    Original,
    Lrf,
    Aac,
    Thm,
    Scr,
    Other,
}

impl FileRole {
    pub fn as_str(self) -> &'static str {
        match self {
            FileRole::Original => "original",
            FileRole::Lrf => "lrf",
            FileRole::Aac => "aac",
            FileRole::Thm => "thm",
            FileRole::Scr => "scr",
            FileRole::Other => "other",
        }
    }
}

/// One file found on the source.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CardFile {
    /// Path relative to the scanned root, `/`-separated.
    pub rel: String,
    #[serde(skip)]
    pub abs: PathBuf,
    pub name: String,
    pub size: u64,
    /// Modification time, unix ms.
    pub mtime_ms: i64,
}

/// A recording: its original plus every sidecar that belongs to it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ClipGroup {
    /// The shared stem (`DJI_20261125075231_0002_D`).
    pub stem: String,
    pub original: CardFile,
    pub sidecars: Vec<(FileRole, CardFile)>,
}

impl ClipGroup {
    pub fn sidecar(&self, role: FileRole) -> Option<&CardFile> {
        self.sidecars
            .iter()
            .find(|(r, _)| *r == role)
            .map(|(_, f)| f)
    }
    pub fn files(&self) -> impl Iterator<Item = (FileRole, &CardFile)> {
        std::iter::once((FileRole::Original, &self.original))
            .chain(self.sidecars.iter().map(|(r, f)| (*r, f)))
    }
    pub fn bytes(&self) -> u64 {
        self.files().map(|(_, f)| f.size).sum()
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct CardScan {
    pub profile: &'static str,
    pub clips: Vec<ClipGroup>,
    /// Copied and verified, but no clip is created (unknown DCIM files, orphan LRF/AAC).
    pub unclassified: Vec<(FileRole, CardFile)>,
    /// Not copied, with the reason (system/junk folders, the camera's own index, orphan
    /// thumbnails). Reported so nothing is skipped silently.
    pub ignored: Vec<(String, &'static str)>,
}

impl CardScan {
    pub fn total_bytes(&self) -> u64 {
        self.clips.iter().map(ClipGroup::bytes).sum::<u64>()
            + self.unclassified.iter().map(|(_, f)| f.size).sum::<u64>()
    }
    pub fn total_files(&self) -> usize {
        self.clips
            .iter()
            .map(|c| 1 + c.sidecars.len())
            .sum::<usize>()
            + self.unclassified.len()
    }
}

/// Camera-specific rules for recognising and grouping media.
pub trait SourceProfile: Send + Sync {
    /// Stable id, stored in `clips.source_profile`.
    fn id(&self) -> &'static str;
    /// Human name for notifications ("Pocket 4 Pro").
    fn display_name(&self) -> &'static str;
    /// Does `root` (a volume root or an imported folder) hold this source's media?
    fn detect(&self, root: &Path) -> bool;
    /// Find and group everything to import under `root`.
    fn scan(&self, root: &Path) -> std::io::Result<CardScan>;
}

/// Directory names that are never media, on any source.
const SYSTEM_DIRS: &[&str] = &[
    ".Trashes",
    ".fseventsd",
    ".Spotlight-V100",
    ".TemporaryItems",
    "System Volume Information",
    "$RECYCLE.BIN",
];

fn is_system_dir(name: &str) -> bool {
    SYSTEM_DIRS.iter().any(|d| d.eq_ignore_ascii_case(name))
}

/// macOS metadata files (`._x`, `.DS_Store`): never media.
fn is_junk_file(name: &str) -> bool {
    name.starts_with("._") || name.eq_ignore_ascii_case(".DS_Store")
}

fn card_file(root: &Path, path: &Path, meta: &std::fs::Metadata) -> Option<CardFile> {
    let rel = path.strip_prefix(root).ok()?;
    let rel = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/");
    let mtime_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    Some(CardFile {
        rel,
        abs: path.to_owned(),
        name: path.file_name()?.to_string_lossy().into_owned(),
        size: meta.len(),
        mtime_ms,
    })
}

/// Recursively list regular files under `dir`, skipping system folders and junk files
/// (recorded in `ignored`). Symlinks are not followed.
pub(crate) fn walk(
    root: &Path,
    dir: &Path,
    out: &mut Vec<CardFile>,
    ignored: &mut Vec<(String, &'static str)>,
) -> std::io::Result<()> {
    let mut entries: Vec<_> = std::fs::read_dir(dir)?.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let name = e.file_name().to_string_lossy().into_owned();
        let path = e.path();
        let Ok(ft) = e.file_type() else { continue };
        let rel = || {
            path.strip_prefix(root)
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .unwrap_or_else(|_| name.clone())
        };
        if ft.is_dir() {
            if is_system_dir(&name) {
                ignored.push((rel(), "system folder"));
                continue;
            }
            walk(root, &path, out, ignored)?;
        } else if ft.is_file() {
            if is_junk_file(&name) {
                ignored.push((rel(), "macOS metadata"));
                continue;
            }
            if let Ok(meta) = e.metadata()
                && let Some(f) = card_file(root, &path, &meta)
            {
                out.push(f);
            }
        }
    }
    Ok(())
}

/// Find a child directory case-insensitively (FAT/exFAT volumes keep case, macOS folders
/// may not).
fn child_dir(dir: &Path, name: &str) -> Option<PathBuf> {
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .find(|e| {
            e.file_name().to_string_lossy().eq_ignore_ascii_case(name)
                && e.file_type().is_ok_and(|t| t.is_dir())
        })
        .map(|e| e.path())
}

/// The DJI Osmo Pocket 4 Pro (PP-041). Card layout in docs/findings/footage.md:
///
/// ```text
/// DCIM/DJI_<nnn>/DJI_<YYYYMMDDhhmmss>_<NNNN>_D.MP4|.LRF|.AAC
/// MISC/THM/DJI_<nnn>/DJI_..._D.THM|.SCR
/// MISC/PP-041.db, MISC/IDX/      (camera's index: ignored)
/// ```
#[derive(Debug, Default, Clone, Copy)]
pub struct DjiPocket4Pro;

pub const DJI_POCKET4P: &str = "dji_pocket4p";

/// Parsed DJI file name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DjiName {
    pub stem: String,
    /// `YYYYMMDDhhmmss` in the camera's own zone.
    pub timestamp: String,
    pub counter: u32,
    pub ext: String,
}

/// `DJI_<14 digits>_<4 digits>_D.<ext>`, case-insensitive.
pub fn parse_dji_name(name: &str) -> Option<DjiName> {
    let (stem, ext) = name.rsplit_once('.')?;
    let upper = stem.to_ascii_uppercase();
    let rest = upper.strip_prefix("DJI_")?;
    let rest = rest.strip_suffix("_D")?;
    let (ts, n) = rest.split_once('_')?;
    if ts.len() != 14 || !ts.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if n.len() != 4 || !n.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(DjiName {
        stem: stem.to_owned(),
        timestamp: ts.to_owned(),
        counter: n.parse().ok()?,
        ext: ext.to_ascii_uppercase(),
    })
}

fn is_dji_folder(name: &str) -> bool {
    let u = name.to_ascii_uppercase();
    u.strip_prefix("DJI_")
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

impl DjiPocket4Pro {
    /// Media directories and the thumbnail directory for `root`: a card root (`DCIM/` and
    /// `MISC/THM/`), or a plain folder of DJI files (imported by hand).
    fn layout(root: &Path) -> (Vec<PathBuf>, Option<PathBuf>, bool) {
        match child_dir(root, "DCIM") {
            Some(dcim) => {
                let thm = child_dir(root, "MISC").and_then(|m| child_dir(&m, "THM"));
                (vec![dcim], thm, true)
            }
            None => (vec![root.to_owned()], None, false),
        }
    }
}

impl SourceProfile for DjiPocket4Pro {
    fn id(&self) -> &'static str {
        DJI_POCKET4P
    }

    fn display_name(&self) -> &'static str {
        "Pocket 4 Pro"
    }

    /// A DJI MP4 under `DCIM/DJI_*` (card) or directly in the folder / one level down
    /// (manual import of a copied folder).
    fn detect(&self, root: &Path) -> bool {
        let has_dji_mp4 = |dir: &Path| {
            std::fs::read_dir(dir).ok().is_some_and(|rd| {
                rd.flatten().any(|e| {
                    let n = e.file_name().to_string_lossy().into_owned();
                    parse_dji_name(&n).is_some_and(|d| d.ext == "MP4")
                })
            })
        };
        let subdirs = |dir: &Path| -> Vec<PathBuf> {
            std::fs::read_dir(dir)
                .map(|rd| {
                    rd.flatten()
                        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                        .map(|e| e.path())
                        .collect()
                })
                .unwrap_or_default()
        };
        if let Some(dcim) = child_dir(root, "DCIM") {
            return subdirs(&dcim).iter().any(|d| {
                d.file_name()
                    .is_some_and(|n| is_dji_folder(&n.to_string_lossy()))
                    && has_dji_mp4(d)
            });
        }
        has_dji_mp4(root) || subdirs(root).iter().any(|d| has_dji_mp4(d))
    }

    fn scan(&self, root: &Path) -> std::io::Result<CardScan> {
        let (media_dirs, thm_dir, is_card) = Self::layout(root);
        let mut scan = CardScan {
            profile: DJI_POCKET4P,
            ..Default::default()
        };
        let mut files = Vec::new();
        for d in &media_dirs {
            walk(root, d, &mut files, &mut scan.ignored)?;
        }
        if is_card {
            // Everything at the card root besides DCIM and MISC is not ours; say so.
            for e in std::fs::read_dir(root)?.flatten() {
                let n = e.file_name().to_string_lossy().into_owned();
                if !n.eq_ignore_ascii_case("DCIM") && !n.eq_ignore_ascii_case("MISC") {
                    let why = if is_system_dir(&n) {
                        "system folder"
                    } else {
                        "outside DCIM"
                    };
                    scan.ignored.push((n, why));
                }
            }
        }
        let mut thumbs = Vec::new();
        if let Some(t) = &thm_dir {
            walk(root, t, &mut thumbs, &mut scan.ignored)?;
        }
        if is_card && let Some(misc) = child_dir(root, "MISC") {
            for e in std::fs::read_dir(&misc)?.flatten() {
                let n = e.file_name().to_string_lossy().into_owned();
                if !n.eq_ignore_ascii_case("THM") {
                    scan.ignored.push((format!("MISC/{n}"), "camera index"));
                }
            }
        }

        // Group by (folder, stem). The original is the MP4; LRF/AAC hang off it.
        use std::collections::BTreeMap;
        let mut originals: BTreeMap<String, CardFile> = BTreeMap::new();
        let mut side: Vec<(String, FileRole, CardFile)> = Vec::new();
        for f in files {
            match parse_dji_name(&f.name) {
                Some(d) if d.ext == "MP4" => {
                    originals.insert(d.stem.to_ascii_uppercase(), f);
                }
                Some(d) if d.ext == "LRF" => {
                    side.push((d.stem.to_ascii_uppercase(), FileRole::Lrf, f))
                }
                Some(d) if d.ext == "AAC" => {
                    side.push((d.stem.to_ascii_uppercase(), FileRole::Aac, f))
                }
                Some(d) if d.ext == "THM" || d.ext == "SCR" => {
                    // Thumbnails next to the media (manual folder imports).
                    let role = if d.ext == "THM" {
                        FileRole::Thm
                    } else {
                        FileRole::Scr
                    };
                    side.push((d.stem.to_ascii_uppercase(), role, f));
                }
                _ => scan.unclassified.push((FileRole::Other, f)),
            }
        }
        for f in thumbs {
            match parse_dji_name(&f.name) {
                Some(d) if d.ext == "THM" || d.ext == "SCR" => {
                    let role = if d.ext == "THM" {
                        FileRole::Thm
                    } else {
                        FileRole::Scr
                    };
                    side.push((d.stem.to_ascii_uppercase(), role, f));
                }
                _ => scan
                    .ignored
                    .push((f.rel.clone(), "unknown file in MISC/THM")),
            }
        }
        let mut groups: BTreeMap<String, ClipGroup> = originals
            .into_iter()
            .map(|(k, f)| {
                let stem = f
                    .name
                    .rsplit_once('.')
                    .map(|(s, _)| s)
                    .unwrap_or(&f.name)
                    .to_owned();
                (
                    k,
                    ClipGroup {
                        stem,
                        original: f,
                        sidecars: Vec::new(),
                    },
                )
            })
            .collect();
        for (stem, role, f) in side {
            match groups.get_mut(&stem) {
                Some(g) if g.sidecar(role).is_none() => g.sidecars.push((role, f)),
                Some(_) => scan.unclassified.push((role, f)), // a duplicate sidecar: keep it
                None if matches!(role, FileRole::Thm | FileRole::Scr) => {
                    // Thumbnails of deleted clips: derived, not worth a copy.
                    scan.ignored.push((f.rel.clone(), "orphan thumbnail"));
                }
                // Orphan LRF/AAC (the clip was deleted): copied, but no phantom clip.
                None => scan.unclassified.push((role, f)),
            }
        }
        scan.clips = groups.into_values().collect();
        scan.clips
            .sort_by(|a, b| a.original.name.cmp(&b.original.name));
        Ok(scan)
    }
}

/// Any volume with a `DCIM` folder that no camera profile claims. Only used when the user
/// opts in (`ingest.import_other_volumes`): every file under `DCIM/` is copied and
/// verified as an unclassified file; no clips are created.
#[derive(Debug, Default, Clone, Copy)]
pub struct GenericDcim;

pub const GENERIC_DCIM: &str = "generic_dcim";

impl SourceProfile for GenericDcim {
    fn id(&self) -> &'static str {
        GENERIC_DCIM
    }
    fn display_name(&self) -> &'static str {
        "camera card"
    }
    fn detect(&self, root: &Path) -> bool {
        child_dir(root, "DCIM").is_some()
    }
    fn scan(&self, root: &Path) -> std::io::Result<CardScan> {
        let mut scan = CardScan {
            profile: GENERIC_DCIM,
            ..Default::default()
        };
        if let Some(dcim) = child_dir(root, "DCIM") {
            let mut files = Vec::new();
            walk(root, &dcim, &mut files, &mut scan.ignored)?;
            scan.unclassified = files.into_iter().map(|f| (FileRole::Other, f)).collect();
        }
        Ok(scan)
    }
}

/// Camera profiles known to this build, most specific first. [`GenericDcim`] is not in
/// the list: it needs the user's opt-in.
pub fn profiles() -> Vec<Box<dyn SourceProfile>> {
    vec![Box::new(DjiPocket4Pro)]
}

pub fn profile_by_id(id: &str) -> Option<Box<dyn SourceProfile>> {
    match id {
        DJI_POCKET4P => Some(Box::new(DjiPocket4Pro)),
        GENERIC_DCIM => Some(Box::new(GenericDcim)),
        crate::phone::PHONE => Some(Box::new(crate::phone::PhoneVideos::default())),
        _ => None,
    }
}

/// The first profile that recognises `root`; with `allow_generic` (a manual import), any
/// `DCIM` volume, then any folder of videos as phone videos (P11-T6).
pub fn detect(root: &Path, allow_generic: bool) -> Option<Box<dyn SourceProfile>> {
    profiles()
        .into_iter()
        .find(|p| p.detect(root))
        .or_else(|| (allow_generic && GenericDcim.detect(root)).then(|| Box::new(GenericDcim) as _))
        .or_else(|| {
            let phone = crate::phone::PhoneVideos::default();
            (allow_generic && phone.detect(root)).then(|| Box::new(phone) as _)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_dji_names() {
        let d = parse_dji_name("DJI_20261125075231_0002_D.MP4").unwrap();
        assert_eq!(d.timestamp, "20261125075231");
        assert_eq!(d.counter, 2);
        assert_eq!(d.ext, "MP4");
        assert_eq!(d.stem, "DJI_20261125075231_0002_D");
        assert!(parse_dji_name("dji_20261125075231_0002_d.lrf").is_some());
        for bad in [
            "DJI_2026112507523_0002_D.MP4",
            "DJI_20261125075231_002_D.MP4",
            "DJI_20261125075231_0002.MP4",
            "IMG_0001.JPG",
            "DJI_20261125075231_0002_D",
        ] {
            assert!(parse_dji_name(bad).is_none(), "{bad}");
        }
    }
}
