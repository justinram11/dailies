//! 3D LUTs in `luts/` (P3-T2/T3, D16): validation, content hashes, and which LUT a
//! profile's look resolves to.
//!
//! LUTs are referenced by **content hash** (xxh3-128 of the file), so renaming a file
//! changes nothing and a newer DJI version dropped into `luts/` can be pinned in config.
//! Without a pin, a look resolves to the newest matching DJI LUT by file name:
//! `D-Log to Rec.709 V<x>` for `dlog`, `D-Log2 to Rec.709 V<x>` for `dlog2`, with
//! `vivid` in the name for the vivid look; the larger grid wins a tie (65 over 33).

use std::io::Read;
use std::path::{Path, PathBuf};

use dailies_core::config::LooksConfig;
use serde::Serialize;
use xxhash_rust::xxh3::Xxh3;

/// A validated `.cube` file.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LutFile {
    /// File name inside `luts/` (served at `/media/luts/<name>`).
    pub name: String,
    #[serde(skip)]
    pub path: PathBuf,
    /// xxh3-128, lowercase hex.
    pub hash: String,
    pub size: u32,
    pub title: Option<String>,
}

#[derive(Debug, thiserror::Error, PartialEq)]
pub enum CubeError {
    #[error("no LUT_3D_SIZE")]
    NoSize,
    #[error("LUT_3D_SIZE {0} out of range (2..=256)")]
    BadSize(u32),
    #[error("{found} data rows, expected {expected}")]
    WrongCount { found: usize, expected: usize },
    #[error("bad data row {0:?}")]
    BadRow(String),
    #[error("1D LUTs are not supported")]
    OneD,
}

/// Header + row count check of a `.cube` text (Resolve/Adobe format). Returns
/// `(size, title)`.
pub fn validate_cube(text: &str) -> Result<(u32, Option<String>), CubeError> {
    let mut size = None;
    let mut title = None;
    let mut rows = 0usize;
    for line in text.lines() {
        let l = line.trim();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        if let Some(rest) = l.strip_prefix("TITLE") {
            title = Some(rest.trim().trim_matches('"').to_owned());
        } else if let Some(rest) = l.strip_prefix("LUT_3D_SIZE") {
            let n: u32 = rest.trim().parse().map_err(|_| CubeError::NoSize)?;
            if !(2..=256).contains(&n) {
                return Err(CubeError::BadSize(n));
            }
            size = Some(n);
        } else if l.starts_with("LUT_1D_SIZE") {
            return Err(CubeError::OneD);
        } else if l.starts_with(|c: char| c.is_ascii_alphabetic()) {
            // DOMAIN_MIN / DOMAIN_MAX / LUT_3D_INPUT_RANGE and other keywords.
        } else {
            let ok = l.split_whitespace().count() == 3
                && l.split_whitespace().all(|v| v.parse::<f32>().is_ok());
            if !ok {
                return Err(CubeError::BadRow(l.chars().take(40).collect()));
            }
            rows += 1;
        }
    }
    let size = size.ok_or(CubeError::NoSize)?;
    let expected = (size as usize).pow(3);
    if rows != expected {
        return Err(CubeError::WrongCount {
            found: rows,
            expected,
        });
    }
    Ok((size, title))
}

/// xxh3-128 (hex) and the bytes of a LUT file (the hash pins a look, D37).
pub fn hash_file(path: &Path) -> std::io::Result<(String, Vec<u8>)> {
    let mut bytes = Vec::new();
    std::fs::File::open(path)?.read_to_end(&mut bytes)?;
    let mut h = Xxh3::new();
    h.update(&bytes);
    let hex = h
        .digest128()
        .to_be_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    Ok((hex, bytes))
}

/// Every valid `.cube` in `dir`, sorted by name. Invalid files are logged and skipped.
pub fn scan(dir: &Path) -> Vec<LutFile> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(dir) else {
        return out;
    };
    for e in rd.flatten() {
        let path = e.path();
        let is_cube = path
            .extension()
            .and_then(|x| x.to_str())
            .is_some_and(|x| x.eq_ignore_ascii_case("cube"));
        let Some(name) = path.file_name().and_then(|n| n.to_str()).map(str::to_owned) else {
            continue;
        };
        if !is_cube || dailies_core::layout::safe_file_name(&name).is_err() {
            continue;
        }
        match hash_file(&path) {
            Ok((hash, bytes)) => match validate_cube(&String::from_utf8_lossy(&bytes)) {
                Ok((size, title)) => out.push(LutFile {
                    name,
                    path,
                    hash,
                    size,
                    title,
                }),
                Err(e) => tracing::warn!(file = %path.display(), error = %e, "invalid LUT skipped"),
            },
            Err(e) => tracing::warn!(file = %path.display(), error = %e, "unreadable LUT"),
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// `(major, minor)` from a `V2.0`-style token in a file name.
fn version_of(name: &str) -> (u32, u32) {
    let lower = name.to_ascii_lowercase();
    let mut best = (0, 0);
    for (i, _) in lower.match_indices('v') {
        let rest = &lower[i + 1..];
        let num: String = rest
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '.')
            .collect();
        let mut parts = num.split('.').filter_map(|p| p.parse::<u32>().ok());
        if let Some(major) = parts.next() {
            best = best.max((major, parts.next().unwrap_or(0)));
        }
    }
    best
}

/// Whether a LUT file name is DJI's `<profile>` → Rec.709 LUT for this look.
fn name_matches(name: &str, profile: &str, look: &str) -> bool {
    let n = name.to_ascii_lowercase().replace(['_', '-'], " ");
    let base = match profile {
        "dlog" => "d log to rec.709",
        "dlog2" => "d log2 to rec.709",
        _ => return false,
    };
    n.contains(base) && (look == "vivid") == n.contains("vivid")
}

/// The LUT for `profile` + `look` (`standard` | `vivid`), or `None` for `off`, for
/// profiles without a LUT (`hlg`, `rec709`, `unknown`) and when no file matches.
pub fn resolve<'a>(
    luts: &'a [LutFile],
    looks: &LooksConfig,
    profile: &str,
    look: &str,
) -> Option<&'a LutFile> {
    if look == "off" || !["dlog", "dlog2"].contains(&profile) {
        return None;
    }
    if let Some(hash) = looks.luts.get(&format!("{profile}.{look}")) {
        if let Some(l) = luts.iter().find(|l| &l.hash == hash) {
            return Some(l);
        }
        tracing::warn!(profile, look, %hash, "pinned LUT not found in luts/; using the default");
    }
    luts.iter()
        .filter(|l| name_matches(&l.name, profile, look))
        .max_by_key(|l| (version_of(&l.name), l.size))
}

/// The look a profile is shown in by default (its configured look), resolved to a file.
pub fn resolve_selected<'a>(
    luts: &'a [LutFile],
    looks: &LooksConfig,
    profile: &str,
) -> (String, Option<&'a LutFile>) {
    match looks.look_for(profile) {
        Some(look) => (look.to_owned(), resolve(luts, looks, profile, look)),
        None => ("none".to_owned(), None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cube(n: u32) -> String {
        let mut s = format!("TITLE \"t\"\nLUT_3D_SIZE {n}\nDOMAIN_MIN 0 0 0\nDOMAIN_MAX 1 1 1\n");
        for _ in 0..n * n * n {
            s.push_str("0.1 0.2 0.3\n");
        }
        s
    }

    #[test]
    fn validates_cube_files() {
        assert_eq!(validate_cube(&cube(2)), Ok((2, Some("t".into()))));
        let short = cube(3).replacen("0.1 0.2 0.3\n", "", 1);
        assert!(matches!(
            validate_cube(&short),
            Err(CubeError::WrongCount { .. })
        ));
        assert_eq!(validate_cube("LUT_1D_SIZE 4\n"), Err(CubeError::OneD));
        assert!(matches!(
            validate_cube("LUT_3D_SIZE 2\n0.1 0.2\n"),
            Err(CubeError::BadRow(_))
        ));
        assert_eq!(validate_cube("0 0 0\n"), Err(CubeError::NoSize));
    }

    fn file(name: &str, size: u32, hash: &str) -> LutFile {
        LutFile {
            name: name.into(),
            path: PathBuf::from(name),
            hash: hash.into(),
            size,
            title: None,
        }
    }

    #[test]
    fn resolves_d16_defaults_from_dji_names() {
        let luts = vec![
            file(
                "DJI OSMO Pocket 4P D-Log to Rec.709 V1.0 size33.cube",
                33,
                "a",
            ),
            file(
                "DJI OSMO Pocket 4P D-Log to Rec.709 V2.0 size33.cube",
                33,
                "b",
            ),
            file(
                "DJI OSMO Pocket 4P D-Log to Rec.709 vivid V1.0 size33.cube",
                33,
                "c",
            ),
            file(
                "DJI OSMO Pocket 4P D-Log to Rec.709 vivid V2.0 size33.cube",
                33,
                "d",
            ),
            file(
                "DJI OSMO Pocket 4P D-Log2 to Rec.709 V1.0 size33.cube",
                33,
                "e",
            ),
            file(
                "DJI OSMO Pocket 4P D-Log2 to Rec.709 V1.0 size65.cube",
                65,
                "f",
            ),
            file(
                "DJI OSMO Pocket 4P D-Log2 to Rec.709 vivid V1.0 size33.cube",
                33,
                "g",
            ),
            file(
                "DJI OSMO Pocket 4P D-Log2 to Rec.709 vivid V1.0 size65.cube",
                65,
                "h",
            ),
        ];
        let looks = LooksConfig::default();
        let h = |p, l| resolve(&luts, &looks, p, l).map(|f| f.hash.as_str());
        assert_eq!(h("dlog", "standard"), Some("b"));
        assert_eq!(h("dlog", "vivid"), Some("d"));
        assert_eq!(h("dlog2", "standard"), Some("f"));
        assert_eq!(h("dlog2", "vivid"), Some("h"));
        assert_eq!(h("dlog", "off"), None);
        assert_eq!(h("hlg", "standard"), None);
        assert_eq!(h("rec709", "standard"), None);
        // A pin by content hash wins; a stale pin falls back to the default.
        let mut pinned = looks.clone();
        pinned.luts.insert("dlog.standard".into(), "a".into());
        assert_eq!(
            resolve(&luts, &pinned, "dlog", "standard").map(|f| f.hash.as_str()),
            Some("a")
        );
        pinned.luts.insert("dlog.standard".into(), "zzz".into());
        assert_eq!(
            resolve(&luts, &pinned, "dlog", "standard").map(|f| f.hash.as_str()),
            Some("b")
        );
        // A future V3 is picked up by name.
        let mut more = luts.clone();
        more.push(file("DJI D-Log to Rec.709 V3.0 size65.cube", 65, "v3"));
        assert_eq!(
            resolve(&more, &looks, "dlog", "standard").map(|f| f.hash.as_str()),
            Some("v3")
        );
        let (look, f) = resolve_selected(&luts, &looks, "dlog2");
        assert_eq!(
            (look.as_str(), f.map(|f| f.hash.as_str())),
            ("standard", Some("f"))
        );
        assert_eq!(resolve_selected(&luts, &looks, "hlg").0, "none");
    }

    #[test]
    fn scans_a_folder() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("D-Log to Rec.709 V2.0.cube"), cube(2)).unwrap();
        std::fs::write(d.path().join("broken.cube"), "LUT_3D_SIZE 9\n0 0 0\n").unwrap();
        std::fs::write(d.path().join("notes.txt"), "x").unwrap();
        let found = scan(d.path());
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].size, 2);
        assert_eq!(found[0].hash.len(), 32);
    }
}
