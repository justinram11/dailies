//! Sidecar binaries (P1-T6): locate, version-check and supervise ffmpeg, ffprobe, exiftool,
//! rclone, llama-server and whisper.
//!
//! - [`locate`] finds a binary: config override, then bundled `sidecars/` next to the app,
//!   then the dev tools dir (`$DAILIES_TOOLS_DIR`, default `~/dailies-tools`), then `PATH`,
//!   then (Windows) the standard per-user install locations of winget and the ExifTool
//!   installer, so a process started with a stale `PATH` still finds them.
//! - [`probe_version`] runs its version command and checks a minimum version.
//! - [`Supervisor`] runs a long-lived HTTP server sidecar (llama-server): started lazily,
//!   health-checked, restarted when it dies, stopped after an idle timeout.
//! - [`exiftool::ExifTool`] keeps one `exiftool -stay_open` process for all calls.

pub mod exiftool;
mod supervisor;

pub use supervisor::{ArgsFn, Supervisor, SupervisorConfig, SupervisorError};

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::Config;

/// The sidecars Dailies knows about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sidecar {
    Ffmpeg,
    Ffprobe,
    ExifTool,
    Rclone,
    LlamaServer,
    WhisperCli,
    /// whisper.cpp's HTTP server, kept running by the transcribe stage (P4-T2).
    WhisperServer,
}

impl Sidecar {
    pub const ALL: [Sidecar; 7] = [
        Sidecar::Ffmpeg,
        Sidecar::Ffprobe,
        Sidecar::ExifTool,
        Sidecar::Rclone,
        Sidecar::LlamaServer,
        Sidecar::WhisperCli,
        Sidecar::WhisperServer,
    ];

    /// Config key and base executable name.
    pub fn name(self) -> &'static str {
        match self {
            Sidecar::Ffmpeg => "ffmpeg",
            Sidecar::Ffprobe => "ffprobe",
            Sidecar::ExifTool => "exiftool",
            Sidecar::Rclone => "rclone",
            Sidecar::LlamaServer => "llama-server",
            Sidecar::WhisperCli => "whisper-cli",
            Sidecar::WhisperServer => "whisper-server",
        }
    }

    fn exe_name(self) -> String {
        format!("{}{}", self.name(), std::env::consts::EXE_SUFFIX)
    }

    /// Arguments that print a version.
    fn version_args(self) -> &'static [&'static str] {
        match self {
            Sidecar::Ffmpeg | Sidecar::Ffprobe => &["-version"],
            Sidecar::ExifTool => &["-ver"],
            Sidecar::Rclone => &["version"],
            Sidecar::LlamaServer => &["--version"],
            Sidecar::WhisperCli | Sidecar::WhisperServer => &["--help"],
        }
    }

    /// Oldest version known to work (P0-T1 versions are newer). `None` = presence only.
    pub fn min_version(self) -> Option<&'static [u64]> {
        match self {
            Sidecar::Ffmpeg | Sidecar::Ffprobe => Some(&[6, 0]),
            Sidecar::ExifTool => Some(&[12, 70]),
            Sidecar::Rclone => Some(&[1, 65]),
            // llama.cpp reports its build number; 12686 was benchmarked (D23).
            Sidecar::LlamaServer => Some(&[12000]),
            Sidecar::WhisperCli | Sidecar::WhisperServer => None,
        }
    }

    /// Pull the version numbers out of the version command's output.
    pub fn parse_version(self, out: &str) -> Option<Vec<u64>> {
        let after = |needle: &str| out.find(needle).map(|i| &out[i + needle.len()..]);
        let text = match self {
            Sidecar::Ffmpeg => after("ffmpeg version ")?,
            Sidecar::Ffprobe => after("ffprobe version ")?,
            Sidecar::ExifTool => out.trim_start(),
            Sidecar::Rclone => after("rclone v")?,
            Sidecar::LlamaServer => after("(build ")?,
            Sidecar::WhisperCli | Sidecar::WhisperServer => {
                return out.contains("usage").then(Vec::new);
            }
        };
        let v: Vec<u64> = text
            .split(|c: char| !c.is_ascii_digit() && c != '.')
            .next()?
            .split('.')
            .filter_map(|p| p.parse().ok())
            .collect();
        (!v.is_empty()).then_some(v)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SidecarError {
    #[error("{0} not found (set [sidecars] {0} = \"path\" in config.toml)")]
    NotFound(&'static str),
    #[error("{name} at {path} failed to run: {source}")]
    Run {
        name: &'static str,
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("{name} at {path}: could not read a version from its output")]
    NoVersion { name: &'static str, path: PathBuf },
    #[error("{name} {found} is older than the minimum {min}")]
    TooOld {
        name: &'static str,
        found: String,
        min: String,
    },
    #[error("{name} timed out")]
    Timeout { name: &'static str },
}

/// Directory with dev tool builds (`~/dailies-tools` on the dev box, P0-T1).
pub fn dev_tools_dir() -> Option<PathBuf> {
    if let Some(d) = std::env::var_os("DAILIES_TOOLS_DIR").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(d));
    }
    directories::UserDirs::new().map(|d| d.home_dir().join("dailies-tools"))
}

/// Where the installer puts sidecars relative to the app (P10-T1): `<exe dir>/sidecars/`
/// on Windows, `Contents/Resources/sidecars/` next to `Contents/MacOS/` in a macOS bundle
/// (P10-T2). Runtimes that ship their own `ggml.dll` / `onnxruntime.dll` get a subfolder
/// each, because Windows reuses an already loaded DLL by name (llama.cpp and whisper.cpp
/// ship different ggml builds).
pub fn bundled_dirs(subdir: Option<&str>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let mut roots = vec![dir.join("sidecars")];
        if cfg!(target_os = "macos") {
            roots.push(dir.join("../Resources/sidecars"));
        }
        for r in roots {
            if let Some(s) = subdir {
                dirs.push(r.join(s));
            }
            dirs.push(r);
        }
        dirs.push(dir.to_owned());
    }
    dirs
}

/// The `sidecars/` subfolder a bundled sidecar lives in, if any.
fn bundled_subdir(sidecar: Sidecar) -> Option<&'static str> {
    match sidecar {
        Sidecar::LlamaServer => Some("llama"),
        Sidecar::WhisperCli | Sidecar::WhisperServer => Some("whisper"),
        _ => None,
    }
}

/// Candidate directories, most specific first.
fn search_dirs(sidecar: Sidecar) -> Vec<PathBuf> {
    let mut dirs = bundled_dirs(bundled_subdir(sidecar));
    if let Some(tools) = dev_tools_dir() {
        let prefix = match sidecar {
            Sidecar::LlamaServer => Some("llama.cpp-"),
            Sidecar::WhisperCli | Sidecar::WhisperServer => Some("whisper.cpp-"),
            _ => None,
        };
        if let Some(prefix) = prefix {
            dirs.extend(tool_dirs(&tools, prefix));
        }
    }
    if let Some(path) = std::env::var_os("PATH") {
        dirs.extend(std::env::split_paths(&path));
    }
    if cfg!(windows)
        && let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty())
    {
        dirs.extend(windows_install_dirs(sidecar, Path::new(&local)));
    }
    dirs
}

/// `<tools>/<prefix>*` directories, newest version name first, each with its `Release`,
/// `bin` and `lib` subfolders. Vulkan builds sort before CPU builds of the same version
/// (`…-vulkan` > `…-cpu`), so the GPU build wins when both are installed.
fn tool_dirs(tools: &Path, prefix: &str) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(rd) = std::fs::read_dir(tools) {
        let mut found: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_dir()
                    && p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with(prefix))
            })
            .collect();
        found.sort();
        found.reverse(); // newest version name first
        for d in found {
            dirs.push(d.join("Release"));
            dirs.push(d.join("bin"));
            dirs.push(d.join("lib"));
            dirs.push(d);
        }
    }
    dirs
}

/// File name of the sherpa-onnx C API shared library on this OS.
pub fn sherpa_onnx_lib_name() -> &'static str {
    if cfg!(windows) {
        "sherpa-onnx-c-api.dll"
    } else if cfg!(target_os = "macos") {
        "libsherpa-onnx-c-api.dylib"
    } else {
        "libsherpa-onnx-c-api.so"
    }
}

/// Find the sherpa-onnx C API library (P4-T3): `[sidecars] sherpa-onnx` (the library file),
/// then `sidecars/` next to the app, then `<tools>/sherpa-onnx-*/lib`, then `PATH`. It is
/// loaded in-process (speaker segmentation, embeddings, VAD); `onnxruntime` must sit next
/// to it.
pub fn locate_sherpa_onnx(config: &Config) -> Result<PathBuf, SidecarError> {
    const NAME: &str = "sherpa-onnx";
    if let Some(p) = config.sidecars.get(NAME) {
        return if p.is_file() {
            Ok(p.clone())
        } else {
            Err(SidecarError::NotFound(NAME))
        };
    }
    let mut dirs = bundled_dirs(Some("sherpa"));
    if let Some(tools) = dev_tools_dir() {
        dirs.extend(tool_dirs(&tools, "sherpa-onnx-"));
    }
    if let Some(path) = std::env::var_os("PATH") {
        dirs.extend(std::env::split_paths(&path));
    }
    dirs.into_iter()
        .map(|d| d.join(sherpa_onnx_lib_name()))
        .find(|p| p.is_file())
        .ok_or(SidecarError::NotFound(NAME))
}

/// Standard per-user Windows install locations under `%LOCALAPPDATA%` (`local`), checked
/// after `PATH`: `Programs/ExifTool` (the ExifTool installer, also used by winget's
/// `OliverBetz.ExifTool`), `Microsoft/WinGet/Links` (winget's shim folder) and the unpacked
/// winget package folders (`Microsoft/WinGet/Packages/Rclone.Rclone_*/rclone-v*/`,
/// `Gyan.FFmpeg_*/ffmpeg-*/bin/`). A shell or service started before the install, or
/// launched from Explorer with an old environment, has none of these on `PATH`.
pub fn windows_install_dirs(sidecar: Sidecar, local: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if sidecar == Sidecar::ExifTool {
        dirs.push(local.join("Programs").join("ExifTool"));
    }
    let winget = local.join("Microsoft").join("WinGet");
    dirs.push(winget.join("Links"));
    let package = match sidecar {
        Sidecar::Rclone => Some("Rclone.Rclone_"),
        Sidecar::Ffmpeg | Sidecar::Ffprobe => Some("Gyan.FFmpeg_"),
        Sidecar::ExifTool => Some("OliverBetz.ExifTool_"),
        _ => None,
    };
    let subdirs = |d: &Path| -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> = std::fs::read_dir(d)
            .map(|rd| {
                rd.flatten()
                    .map(|e| e.path())
                    .filter(|p| p.is_dir())
                    .collect()
            })
            .unwrap_or_default();
        v.sort();
        v.reverse(); // newest version name first
        v
    };
    if let Some(prefix) = package {
        for pkg in subdirs(&winget.join("Packages")) {
            let matches = pkg
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(prefix));
            if !matches {
                continue;
            }
            dirs.push(pkg.clone());
            for inner in subdirs(&pkg) {
                dirs.push(inner.join("bin"));
                dirs.push(inner);
            }
        }
    }
    dirs
}

/// Find a sidecar binary.
pub fn locate(sidecar: Sidecar, config: &Config) -> Result<PathBuf, SidecarError> {
    if let Some(p) = config.sidecars.get(sidecar.name()) {
        return if p.is_file() {
            Ok(p.clone())
        } else {
            Err(SidecarError::NotFound(sidecar.name()))
        };
    }
    let exe = sidecar.exe_name();
    search_dirs(sidecar)
        .into_iter()
        .map(|d| d.join(&exe))
        .find(|p| p.is_file())
        .ok_or(SidecarError::NotFound(sidecar.name()))
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct SidecarInfo {
    pub name: &'static str,
    pub path: PathBuf,
    /// Dotted version, or empty if the tool prints none (whisper-cli).
    pub version: String,
}

/// Run the version command (10 s timeout) and enforce [`Sidecar::min_version`].
pub async fn probe_version(sidecar: Sidecar, path: &Path) -> Result<SidecarInfo, SidecarError> {
    let name = sidecar.name();
    let mut cmd = tokio::process::Command::new(path);
    cmd.args(sidecar.version_args())
        .kill_on_drop(true)
        .stdin(std::process::Stdio::null());
    no_console_window(&mut cmd);
    let out = tokio::time::timeout(Duration::from_secs(10), cmd.output())
        .await
        .map_err(|_| SidecarError::Timeout { name })?
        .map_err(|source| SidecarError::Run {
            name,
            path: path.to_owned(),
            source,
        })?;
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let v = sidecar
        .parse_version(&text)
        .ok_or_else(|| SidecarError::NoVersion {
            name,
            path: path.to_owned(),
        })?;
    let dotted = |v: &[u64]| v.iter().map(u64::to_string).collect::<Vec<_>>().join(".");
    if let Some(min) = sidecar.min_version()
        && v.as_slice() < min
    {
        return Err(SidecarError::TooOld {
            name,
            found: dotted(&v),
            min: dotted(min),
        });
    }
    Ok(SidecarInfo {
        name,
        path: path.to_owned(),
        version: dotted(&v),
    })
}

/// Locate and version-check every sidecar; one result per sidecar.
pub async fn check_all(config: &Config) -> Vec<(Sidecar, Result<SidecarInfo, SidecarError>)> {
    let mut out = Vec::new();
    for s in Sidecar::ALL {
        let r = match locate(s, config) {
            Ok(p) => probe_version(s, &p).await,
            Err(e) => Err(e),
        };
        out.push((s, r));
    }
    out
}

/// Don't flash a console window for every sidecar call from the GUI app on Windows.
pub fn no_console_window(cmd: &mut tokio::process::Command) {
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    let _ = cmd;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_versions() {
        let cases: &[(Sidecar, &str, &[u64])] = &[
            (
                Sidecar::Ffmpeg,
                "ffmpeg version 9.0.2-full_build-www.gyan.dev Copyright",
                &[9, 0, 2],
            ),
            (
                Sidecar::Ffprobe,
                "ffprobe version 9.0.2-full_build",
                &[9, 0, 2],
            ),
            (Sidecar::ExifTool, "13.64\r\n", &[13, 64]),
            (
                Sidecar::Rclone,
                "rclone v1.76.0\n- os/version: windows",
                &[1, 76, 0],
            ),
            (
                Sidecar::LlamaServer,
                "version: 1.0.0-dev (build 12686, commit 82dd970)",
                &[12686],
            ),
            (
                Sidecar::WhisperCli,
                "\nusage: whisper-cli.exe [options] file0",
                &[],
            ),
        ];
        for (s, text, want) in cases {
            assert_eq!(s.parse_version(text).as_deref(), Some(*want), "{s:?}");
        }
        assert_eq!(Sidecar::Rclone.parse_version("garbage"), None);
    }

    #[test]
    fn version_ordering() {
        assert!([9u64, 0, 2].as_slice() >= Sidecar::Ffmpeg.min_version().unwrap());
        assert!([5u64, 1].as_slice() < Sidecar::Ffmpeg.min_version().unwrap());
        assert!([12686u64].as_slice() >= Sidecar::LlamaServer.min_version().unwrap());
    }

    #[test]
    fn finds_standard_windows_install_locations() {
        let local = tempfile::tempdir().unwrap();
        let l = local.path();
        let touch = |p: PathBuf| {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, b"").unwrap();
            p
        };
        let exif = touch(l.join("Programs/ExifTool/ExifTool.exe"));
        let pkgs = l.join("Microsoft/WinGet/Packages");
        let rclone = touch(pkgs.join(
            "Rclone.Rclone_Microsoft.Winget.Source_8wekyb3d8bbwe/rclone-v1.76.0-windows-amd64/rclone.exe",
        ));
        touch(pkgs.join("Other.Tool_x/rclone-v9/rclone.exe")); // wrong package: ignored
        let ffprobe = touch(pkgs.join(
            "Gyan.FFmpeg_Microsoft.Winget.Source_8wekyb3d8bbwe/ffmpeg-9.0.2-full_build/bin/ffprobe.exe",
        ));
        let linked = touch(l.join("Microsoft/WinGet/Links/whisper-cli.exe"));

        let find = |s: Sidecar, exe: &str| {
            windows_install_dirs(s, l)
                .into_iter()
                .map(|d| d.join(exe))
                .find(|p| p.is_file())
        };
        // Windows file names are case-insensitive: compare the files the paths resolve to.
        let same = |a: Option<PathBuf>, b: &Path| {
            a.and_then(|a| std::fs::canonicalize(a).ok()) == std::fs::canonicalize(b).ok()
        };
        if cfg!(windows) {
            assert!(same(find(Sidecar::ExifTool, "exiftool.exe"), &exif));
        } else {
            assert!(same(find(Sidecar::ExifTool, "ExifTool.exe"), &exif));
        }
        assert_eq!(find(Sidecar::Rclone, "rclone.exe"), Some(rclone));
        assert_eq!(find(Sidecar::Ffprobe, "ffprobe.exe"), Some(ffprobe));
        assert_eq!(find(Sidecar::WhisperCli, "whisper-cli.exe"), Some(linked));
        assert_eq!(find(Sidecar::LlamaServer, "llama-server.exe"), None);
        // Nothing under a missing LOCALAPPDATA tree.
        let empty = tempfile::tempdir().unwrap();
        assert!(
            windows_install_dirs(Sidecar::Rclone, empty.path())
                .iter()
                .all(|d| !d.join("rclone.exe").exists())
        );
    }

    #[test]
    fn config_override_wins_and_must_exist() {
        let mut cfg = Config::default();
        cfg.sidecars.insert(
            "rclone".into(),
            PathBuf::from("Z:/definitely/missing/rclone.exe"),
        );
        assert!(matches!(
            locate(Sidecar::Rclone, &cfg),
            Err(SidecarError::NotFound("rclone"))
        ));
        let exe = std::env::current_exe().unwrap();
        cfg.sidecars.insert("rclone".into(), exe.clone());
        assert_eq!(locate(Sidecar::Rclone, &cfg).unwrap(), exe);
    }
}
