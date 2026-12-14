//! Phone videos (P11-T6, D14): the second [`SourceProfile`], for a folder the user picks
//! (a Google Photos / iCloud export, a phone-sync folder). Same ingest and pipeline as
//! the camera; what differs lives here:
//!
//! - **Finding media:** every video file (`.mov`, `.mp4`, `.m4v`, `.3gp`) at any depth.
//!   Photos and other files are listed as ignored, not copied (a photo library export is
//!   mostly photos). A `.MOV` that shares its name with a `.HEIC`/`.JPG` is the motion part
//!   of a Live Photo and is skipped. Files changed in the last `settle` seconds are left for
//!   the next look, so a sync still writing one is never copied half-way.
//! - **Metadata** (ExifTool, QuickTime keys): make/model (`Keys:Make`/`Keys:Model` on
//!   iPhone, `Keys:AndroidMake`/`Keys:AndroidModel` on Android), capture time (the
//!   container's UTC `creation_time`; Apple's `Keys:CreationDate` adds the phone's own UTC
//!   offset, kept in the raw dump), GPS (`Keys:GPSCoordinates` / `UserData:GPSCoordinates`,
//!   read through ExifTool's `Composite:GPS*`), rotation (portrait phones store landscape
//!   frames plus a rotation, so width/height are swapped to what is shown). Colour from the
//!   stream: HLG (iPhone HDR) → `hlg`, PQ → `unknown` (flagged), else `rec709`.
//! - **GPS** is stored in the raw metadata dump only (`clip_raw_metadata.json.phone.gps`)
//!   and shown by `get_clip`; there is no place column, geocoding or map (D13, D72).
//! - **Dedupe:** besides the byte-level dedupe every source gets (same xxh3 + size), a
//!   phone video whose capture time (±1 s), duration (±0.25 s) and model match a phone clip
//!   already in the library is the same recording exported twice (Google Photos and iCloud
//!   re-mux files, so the bytes differ) and is not imported again.

use std::path::Path;

use serde_json::{Value, json};

use crate::meta::ClipMeta;
use crate::source::{CardFile, CardScan, ClipGroup, SourceProfile};

pub const PHONE: &str = "phone";

const VIDEO_EXT: &[&str] = &["mov", "mp4", "m4v", "3gp"];
const PHOTO_EXT: &[&str] = &["heic", "heif", "jpg", "jpeg", "png", "dng", "gif", "webp"];
/// Folders that hold thumbnails, trash or NAS metadata, not media.
const SKIP_DIRS: &[&str] = &[".thumbnails", "@eaDir", ".trashed", ".Trash", "#recycle"];

#[derive(Debug, Clone, Copy)]
pub struct PhoneVideos {
    /// Files modified more recently than this are left for the next look.
    pub settle_ms: i64,
}

impl Default for PhoneVideos {
    fn default() -> Self {
        Self { settle_ms: 30_000 }
    }
}

fn ext(name: &str) -> String {
    name.rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default()
}

fn stem(name: &str) -> &str {
    name.rsplit_once('.').map_or(name, |(s, _)| s)
}

fn is_video(name: &str) -> bool {
    VIDEO_EXT.contains(&ext(name).as_str())
}

impl SourceProfile for PhoneVideos {
    fn id(&self) -> &'static str {
        PHONE
    }
    fn display_name(&self) -> &'static str {
        "phone"
    }
    /// Any folder with a video file in it (looked for up to 4 levels down).
    fn detect(&self, root: &Path) -> bool {
        fn any_video(d: &Path, depth: u32) -> bool {
            let Ok(rd) = std::fs::read_dir(d) else {
                return false;
            };
            for e in rd.flatten() {
                let n = e.file_name().to_string_lossy().into_owned();
                match e.file_type() {
                    Ok(t) if t.is_file() && is_video(&n) => return true,
                    Ok(t)
                        if t.is_dir()
                            && depth > 0
                            && !n.starts_with('.')
                            && any_video(&e.path(), depth - 1) =>
                    {
                        return true;
                    }
                    _ => {}
                }
            }
            false
        }
        any_video(root, 4)
    }

    fn scan(&self, root: &Path) -> std::io::Result<CardScan> {
        let mut scan = CardScan {
            profile: PHONE,
            ..Default::default()
        };
        let mut files: Vec<CardFile> = Vec::new();
        crate::source::walk(root, root, &mut files, &mut scan.ignored)?;
        let now = chrono::Utc::now().timestamp_millis();
        // Stems of photos per folder, for Live Photo detection.
        let photos: std::collections::BTreeSet<(String, String)> = files
            .iter()
            .filter(|f| PHOTO_EXT.contains(&ext(&f.name).as_str()))
            .map(|f| (folder(&f.rel), stem(&f.name).to_ascii_lowercase()))
            .collect();
        for f in files {
            if f.rel
                .split('/')
                .any(|p| SKIP_DIRS.iter().any(|s| s.eq_ignore_ascii_case(p)))
            {
                scan.ignored.push((f.rel, "thumbnail / trash folder"));
                continue;
            }
            if !is_video(&f.name) {
                scan.ignored.push((
                    f.rel,
                    if PHOTO_EXT.contains(&ext(&f.name).as_str()) {
                        "photo (only videos are imported from phones)"
                    } else {
                        "not a video"
                    },
                ));
                continue;
            }
            if ext(&f.name) == "mov"
                && photos.contains(&(folder(&f.rel), stem(&f.name).to_ascii_lowercase()))
            {
                scan.ignored.push((f.rel, "Live Photo motion"));
                continue;
            }
            if now - f.mtime_ms < self.settle_ms {
                scan.ignored
                    .push((f.rel, "still being written (next look)"));
                continue;
            }
            scan.clips.push(ClipGroup {
                stem: stem(&f.name).to_owned(),
                original: f,
                sidecars: Vec::new(),
            });
        }
        Ok(scan)
    }
}

fn folder(rel: &str) -> String {
    rel.rsplit_once('/')
        .map(|(d, _)| d.to_ascii_lowercase())
        .unwrap_or_default()
}

fn s(v: &Value, k: &str) -> Option<String> {
    match v.get(k)? {
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_owned()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn n(v: &Value, k: &str) -> Option<f64> {
    match v.get(k)? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// Phone-specific facts for the clip row and the raw dump.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
pub struct PhoneFacts {
    pub make: Option<String>,
    pub model: Option<String>,
    pub software: Option<String>,
    /// `Keys:CreationDate` as written by the phone (local time with its UTC offset).
    pub creation_date_local: Option<String>,
    /// The phone's UTC offset at capture, minutes east (from `Keys:CreationDate`).
    pub utc_offset_min: Option<i64>,
    pub gps: Option<Value>,
}

/// Read make/model/GPS/local creation date from ExifTool's JSON (`-n` numbers).
pub fn facts(exif: &Value) -> PhoneFacts {
    let make = s(exif, "Keys:Make")
        .or_else(|| s(exif, "Keys:AndroidMake"))
        .or_else(|| s(exif, "UserData:Make"));
    let model = s(exif, "Keys:Model")
        .or_else(|| s(exif, "Keys:AndroidModel"))
        .or_else(|| s(exif, "UserData:Model"));
    let software = s(exif, "Keys:Software")
        .or_else(|| s(exif, "Keys:AndroidVersion").map(|v| format!("Android {v}")));
    let local = s(exif, "Keys:CreationDate");
    let utc_offset_min = local.as_deref().and_then(offset_of);
    let gps = match (
        n(exif, "Composite:GPSLatitude"),
        n(exif, "Composite:GPSLongitude"),
    ) {
        (Some(lat), Some(lon))
            if lat.abs() <= 90.0 && lon.abs() <= 180.0 && (lat, lon) != (0.0, 0.0) =>
        {
            let mut g = json!({"lat": lat, "lon": lon});
            if let Some(alt) = n(exif, "Composite:GPSAltitude") {
                let below = n(exif, "Composite:GPSAltitudeRef") == Some(1.0);
                g["alt_m"] = json!(if below { -alt } else { alt });
            }
            g["source"] = json!(if exif.get("Keys:GPSCoordinates").is_some() {
                "Keys:GPSCoordinates"
            } else {
                "UserData:GPSCoordinates"
            });
            Some(g)
        }
        _ => None,
    };
    PhoneFacts {
        make,
        model,
        software,
        creation_date_local: local,
        utc_offset_min,
        gps,
    }
}

/// `2026:11:21 10:15:30-08:00` → -480.
fn offset_of(s: &str) -> Option<i64> {
    let t = s.trim();
    if t.ends_with('Z') {
        return Some(0);
    }
    let tail = &t[t.len().checked_sub(6)?..];
    let sign = match tail.as_bytes()[0] {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let (h, m) = tail[1..].split_once(':')?;
    Some(sign * (h.parse::<i64>().ok()? * 60 + m.parse::<i64>().ok()?))
}

/// Apply phone facts to the mapped metadata: make/model, display orientation.
pub fn enrich(m: &mut ClipMeta, f: &PhoneFacts) {
    if f.make.is_some() {
        m.camera_make = f.make.clone();
    }
    if f.model.is_some() {
        m.camera_model = f.model.clone();
    }
    if matches!(m.rotation, Some(90) | Some(270) | Some(-90))
        && let (Some(w), Some(h)) = (m.width, m.height)
    {
        m.width = Some(h);
        m.height = Some(w);
    }
}

/// Colour from the stream for phones: HLG, PQ (flagged), else Rec.709.
pub fn color(transfer: Option<&str>) -> crate::color::ColorDecision {
    use crate::color::{ColorDecision, Profile, Source};
    match crate::color::from_metadata(None, transfer) {
        Some(d) => d,
        None => ColorDecision {
            profile: Profile::Rec709,
            source: Source::Metadata,
            raw: transfer.map(|t| format!("transfer={t}")),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_apple_and_android_tags() {
        let apple = json!({
            "Keys:Make": "Apple", "Keys:Model": "iPhone 15 Pro", "Keys:Software": 18.1,
            "Keys:CreationDate": "2026:11:21 10:15:30-08:00",
            "Keys:GPSCoordinates": "37.7749 -122.4194 12.5",
            "Composite:GPSLatitude": 37.7749, "Composite:GPSLongitude": -122.4194,
            "Composite:GPSAltitude": 12.5, "Composite:GPSAltitudeRef": 0,
        });
        let f = facts(&apple);
        assert_eq!(f.make.as_deref(), Some("Apple"));
        assert_eq!(f.model.as_deref(), Some("iPhone 15 Pro"));
        assert_eq!(f.utc_offset_min, Some(-480));
        assert_eq!(f.gps.as_ref().unwrap()["lat"], 37.7749);
        assert_eq!(f.gps.as_ref().unwrap()["alt_m"], 12.5);
        let android = json!({
            "Keys:AndroidMake": "Google", "Keys:AndroidModel": "Pixel 9", "Keys:AndroidVersion": 15,
            "UserData:GPSCoordinates": "48.8584 2.2945",
            "Composite:GPSLatitude": 48.8584, "Composite:GPSLongitude": 2.2945,
        });
        let f = facts(&android);
        assert_eq!(f.model.as_deref(), Some("Pixel 9"));
        assert_eq!(f.software.as_deref(), Some("Android 15"));
        assert_eq!(f.gps.as_ref().unwrap()["source"], "UserData:GPSCoordinates");
        assert_eq!(f.utc_offset_min, None);
        assert_eq!(
            facts(&json!({"Composite:GPSLatitude": 0, "Composite:GPSLongitude": 0})).gps,
            None
        );
        let mut m = ClipMeta {
            width: Some(1920),
            height: Some(1080),
            rotation: Some(90),
            ..Default::default()
        };
        enrich(&mut m, &facts(&apple));
        assert_eq!((m.width, m.height), (Some(1080), Some(1920)));
        assert_eq!(color(Some("arib-std-b67")).profile.as_str(), "hlg");
        assert_eq!(color(Some("bt709")).profile.as_str(), "rec709");
        assert_eq!(color(None).profile.as_str(), "rec709");
        assert_eq!(color(Some("smpte2084")).profile.as_str(), "unknown");
    }

    #[test]
    fn scans_videos_only() {
        let d = tempfile::tempdir().unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        let mk = |rel: &str| {
            let p = d.path().join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, rel.as_bytes()).unwrap();
            std::fs::File::options()
                .write(true)
                .open(&p)
                .unwrap()
                .set_modified(old)
                .unwrap();
        };
        mk("2026/11/IMG_0042.MOV");
        mk("2026/11/IMG_0043.HEIC");
        mk("2026/11/IMG_0043.MOV"); // Live Photo motion
        mk("Camera/PXL_20261122_090005123.mp4");
        mk("Camera/.thumbnails/x.mp4");
        mk("notes.txt");
        std::fs::write(d.path().join("fresh.mp4"), b"x").unwrap(); // still syncing
        let p = PhoneVideos::default();
        assert!(p.detect(d.path()));
        let s = p.scan(d.path()).unwrap();
        let names: Vec<&str> = s.clips.iter().map(|c| c.original.name.as_str()).collect();
        assert_eq!(names, ["IMG_0042.MOV", "PXL_20261122_090005123.mp4"]);
        let why = |n: &str| {
            s.ignored
                .iter()
                .find(|(r, _)| r.ends_with(n))
                .map(|(_, w)| *w)
        };
        assert_eq!(why("IMG_0043.MOV"), Some("Live Photo motion"));
        assert_eq!(
            why("IMG_0043.HEIC"),
            Some("photo (only videos are imported from phones)")
        );
        assert_eq!(why("fresh.mp4"), Some("still being written (next look)"));
        assert_eq!(why("x.mp4"), Some("thumbnail / trash folder"));
        assert!(!p.detect(&d.path().join("nothing")));
    }
}
