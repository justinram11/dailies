//! Volume detection (P2-T1).
//!
//! A [`VolumeWatcher`] lists the volumes currently mounted; [`VolumeTracker`] diffs
//! successive listings into arrivals and removals. Detection is by **content, never by
//! drive type**: over USB the Pocket 4 Pro's storage is a *Fixed* disk (D21), so every
//! new volume with a filesystem is looked at and [`crate::source::detect`] decides.
//!
//! - [`SystemVolumes`]: Windows drive letters (`GetLogicalDrives` +
//!   `GetVolumeInformationW`), `/Volumes/*` on macOS, polled every couple of seconds.
//!   Polling is the documented fallback for `WM_DEVICECHANGE`; it needs no window and
//!   meets the 5 s budget.
//! - [`FolderVolumes`]: each subdirectory of a watched folder counts as a volume. This is
//!   the test hook (and the `ingest.watch_folders` setting) since a real card can't be
//!   plugged in by CI.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VolumeInfo {
    pub root: PathBuf,
    pub label: Option<String>,
    /// Volume serial (Windows, 8 hex digits) or another stable id. Identifies the card
    /// together with the label; the Pocket's USB serial is a placeholder (P2-T1).
    pub serial: Option<String>,
    pub filesystem: Option<String>,
}

impl VolumeInfo {
    /// A plain folder (manual import): no serial; the label is the folder name.
    pub fn folder(root: &Path) -> Self {
        Self {
            root: root.to_owned(),
            label: root.file_name().map(|n| n.to_string_lossy().into_owned()),
            serial: None,
            filesystem: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VolumeEvent {
    Arrived(VolumeInfo),
    Removed(PathBuf),
}

/// Lists mounted volumes. Volumes without a filesystem (the Pocket's empty second LUN)
/// must not be listed.
pub trait VolumeWatcher: Send {
    fn list(&mut self) -> Vec<VolumeInfo>;
}

/// Turns listings into events. The first listing reports everything as arrived, so a
/// camera that was plugged in before the app started is still picked up.
#[derive(Default)]
pub struct VolumeTracker {
    known: BTreeMap<PathBuf, VolumeInfo>,
}

impl VolumeTracker {
    pub fn update(&mut self, now: Vec<VolumeInfo>) -> Vec<VolumeEvent> {
        let mut events = Vec::new();
        let now: BTreeMap<PathBuf, VolumeInfo> =
            now.into_iter().map(|v| (v.root.clone(), v)).collect();
        for root in self.known.keys() {
            if !now.contains_key(root) {
                events.push(VolumeEvent::Removed(root.clone()));
            }
        }
        for (root, v) in &now {
            match self.known.get(root) {
                // Same letter, different card (swapped between polls): treat as new.
                Some(old) if old.serial == v.serial && old.label == v.label => {}
                Some(_) => {
                    events.push(VolumeEvent::Removed(root.clone()));
                    events.push(VolumeEvent::Arrived(v.clone()));
                }
                None => events.push(VolumeEvent::Arrived(v.clone())),
            }
        }
        self.known = now;
        events
    }
}

/// Subdirectories of `parent` as simulated volumes.
pub struct FolderVolumes {
    pub parent: PathBuf,
}

impl VolumeWatcher for FolderVolumes {
    fn list(&mut self) -> Vec<VolumeInfo> {
        let Ok(rd) = std::fs::read_dir(&self.parent) else {
            return Vec::new();
        };
        rd.flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .map(|e| {
                let mut v = VolumeInfo::folder(&e.path());
                v.serial = Some(format!("folder:{}", e.file_name().to_string_lossy()));
                v
            })
            .collect()
    }
}

/// The OS's mounted volumes.
#[derive(Default)]
pub struct SystemVolumes;

impl VolumeWatcher for SystemVolumes {
    fn list(&mut self) -> Vec<VolumeInfo> {
        system_volumes()
    }
}

#[cfg(windows)]
fn system_volumes() -> Vec<VolumeInfo> {
    use windows_sys::Win32::Storage::FileSystem::{
        GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW,
    };
    use windows_sys::Win32::System::Diagnostics::Debug::{
        SEM_FAILCRITICALERRORS, SEM_NOOPENFILEERRORBOX, SetThreadErrorMode,
    };
    const DRIVE_REMOTE: u32 = 4;
    // Never let probing an empty reader slot pop up a "no disk" dialog.
    let mut old_mode = 0u32;
    // SAFETY: plain flag call; the previous mode is written to a valid u32.
    unsafe {
        SetThreadErrorMode(
            SEM_FAILCRITICALERRORS | SEM_NOOPENFILEERRORBOX,
            &mut old_mode,
        )
    };
    // SAFETY: no arguments; returns a bitmask of drive letters.
    let mask = unsafe { GetLogicalDrives() };
    let mut out = Vec::new();
    for i in 0..26u32 {
        if mask & (1 << i) == 0 {
            continue;
        }
        let letter = (b'A' + i as u8) as char;
        // A: and B: are floppy letters; probing an empty one can stall.
        if letter == 'A' || letter == 'B' {
            continue;
        }
        let root = format!("{letter}:\\");
        let wroot: Vec<u16> = root.encode_utf16().chain(std::iter::once(0)).collect();
        // Network shares are never cards (and can be slow to probe). Drive *type* is not
        // otherwise used: the Pocket over USB is a Fixed disk (D21).
        // SAFETY: NUL-terminated wide string.
        if unsafe { GetDriveTypeW(wroot.as_ptr()) } == DRIVE_REMOTE {
            continue;
        }
        let mut label = [0u16; 261];
        let mut fs = [0u16; 261];
        let mut serial: u32 = 0;
        // SAFETY: buffers are valid for the lengths passed; unused out-params are null.
        let ok = unsafe {
            GetVolumeInformationW(
                wroot.as_ptr(),
                label.as_mut_ptr(),
                label.len() as u32,
                &mut serial,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                fs.as_mut_ptr(),
                fs.len() as u32,
            )
        };
        if ok == 0 {
            // No filesystem (e.g. the Pocket's empty second storage slot) or no media.
            continue;
        }
        let s = |b: &[u16]| {
            let n = b.iter().position(|&c| c == 0).unwrap_or(b.len());
            let s = String::from_utf16_lossy(&b[..n]);
            (!s.is_empty()).then_some(s)
        };
        out.push(VolumeInfo {
            root: PathBuf::from(root),
            label: s(&label),
            serial: Some(format!("{serial:08X}")),
            filesystem: s(&fs),
        });
    }
    // SAFETY: restores the previous mode.
    unsafe { SetThreadErrorMode(old_mode, std::ptr::null_mut()) };
    out
}

#[cfg(not(windows))]
fn system_volumes() -> Vec<VolumeInfo> {
    // macOS mounts every volume under /Volumes (FSEvents would avoid the poll; P10-T2).
    // The boot volume appears there as a symlink to `/`, which is skipped.
    let Ok(rd) = std::fs::read_dir("/Volumes") else {
        return Vec::new();
    };
    rd.flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| VolumeInfo {
            root: e.path(),
            label: Some(e.file_name().to_string_lossy().into_owned()),
            serial: None,
            filesystem: None,
        })
        .collect()
}

/// Resolve a path the user handed us (folder import, drag-and-drop) to a [`VolumeInfo`]:
/// a drive root gets its real label and serial, anything else is a plain folder.
pub fn describe(path: &Path) -> VolumeInfo {
    #[cfg(windows)]
    {
        let s = path.to_string_lossy();
        let is_root = s.len() <= 3 && s.as_bytes().get(1) == Some(&b':');
        if is_root {
            let letter = s.as_bytes()[0].to_ascii_uppercase();
            if let Some(v) = system_volumes()
                .into_iter()
                .find(|v| v.root.to_string_lossy().as_bytes()[0] == letter)
            {
                return v;
            }
        }
    }
    VolumeInfo::folder(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(root: &str, serial: &str) -> VolumeInfo {
        VolumeInfo {
            root: root.into(),
            label: Some("L".into()),
            serial: Some(serial.into()),
            filesystem: None,
        }
    }

    #[test]
    fn tracker_reports_arrivals_and_removals() {
        let mut t = VolumeTracker::default();
        assert_eq!(
            t.update(vec![v("C:\\", "1")]),
            vec![VolumeEvent::Arrived(v("C:\\", "1"))]
        );
        assert!(t.update(vec![v("C:\\", "1")]).is_empty());
        assert_eq!(
            t.update(vec![v("C:\\", "1"), v("F:\\", "2")]),
            vec![VolumeEvent::Arrived(v("F:\\", "2"))]
        );
        // Card swapped on the same letter between two polls.
        assert_eq!(
            t.update(vec![v("C:\\", "1"), v("F:\\", "3")]),
            vec![
                VolumeEvent::Removed("F:\\".into()),
                VolumeEvent::Arrived(v("F:\\", "3"))
            ]
        );
        assert_eq!(
            t.update(vec![v("C:\\", "1")]),
            vec![VolumeEvent::Removed("F:\\".into())]
        );
    }

    #[test]
    fn system_volumes_lists_something() {
        // The machine running the tests has at least its system drive.
        #[cfg(windows)]
        assert!(!SystemVolumes.list().is_empty());
    }
}
