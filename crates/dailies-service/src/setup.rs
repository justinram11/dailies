//! First-run wizard and Settings helpers (P10-T1): library location, LUT import, the
//! wizard's state. Model downloads are [`crate::model_downloads`]; Drive is the P9-T1
//! connect flow (the user signs in in their own browser); start-on-login is the app's
//! autostart plugin.

use std::path::{Path, PathBuf};

use dailies_core::Config;
use serde::Serialize;

use crate::Service;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SetupState {
    /// Show the wizard: setup not finished and the library has no clips yet.
    pub show_wizard: bool,
    pub setup_done: bool,
    pub clips: i64,
    pub library_root: PathBuf,
    pub default_library_root: PathBuf,
    pub config_dir: PathBuf,
    pub models_dir: PathBuf,
    pub logs_dir: PathBuf,
    pub luts: usize,
    /// Profiles with a LUT for the standard look (`dlog`, `dlog2`).
    pub profiles_with_lut: Vec<String>,
    pub backup_configured: bool,
    pub offer_card_cleanup: bool,
}

pub async fn state(svc: &Service) -> anyhow::Result<SetupState> {
    let cfg = Config::load_or_init(svc.config_dir())?;
    let clips: i64 = sqlx::query_scalar("SELECT count(*) FROM clips")
        .fetch_one(svc.db().pool())
        .await?;
    let luts = dailies_media::lut::scan(&svc.library().luts_dir());
    let looks = svc.looks();
    let profiles_with_lut = ["dlog", "dlog2"]
        .iter()
        .filter(|p| dailies_media::lut::resolve(&luts, &looks, p, "standard").is_some())
        .map(|p| (*p).to_owned())
        .collect();
    Ok(SetupState {
        show_wizard: !cfg.service.setup_done && clips == 0,
        setup_done: cfg.service.setup_done,
        clips,
        library_root: svc.library().root().to_owned(),
        default_library_root: dailies_core::config::default_library_root(),
        config_dir: svc.config_dir().to_owned(),
        models_dir: cfg.models_dir(),
        logs_dir: svc.library().logs_dir(),
        luts: luts.len(),
        profiles_with_lut,
        backup_configured: cfg.backup.is_configured(),
        offer_card_cleanup: cfg.ingest.offer_card_cleanup,
    })
}

/// Mark the wizard done (or skipped). The app restarts the service afterwards so stages
/// pick up newly downloaded models (D41).
pub fn finish(config_dir: &Path) -> anyhow::Result<()> {
    let mut cfg = Config::load_or_init(config_dir)?;
    cfg.service.setup_done = true;
    cfg.save(config_dir)?;
    Ok(())
}

/// Point the config at another library folder (new or existing). Nothing is moved or
/// copied; the caller restarts the service on it. Refuses a relative path, a file, and a
/// folder that can't be written.
pub fn set_library_root(config_dir: &Path, root: &Path) -> anyhow::Result<PathBuf> {
    anyhow::ensure!(
        root.is_absolute(),
        "use a full path, e.g. D:\\DailiesLibrary"
    );
    anyhow::ensure!(!root.is_file(), "{} is a file", root.display());
    std::fs::create_dir_all(root)
        .map_err(|e| anyhow::anyhow!("can't create {}: {e}", root.display()))?;
    let probe = root.join(format!(".dailies-write-test-{}", std::process::id()));
    std::fs::write(&probe, b"ok")
        .map_err(|e| anyhow::anyhow!("can't write to {}: {e}", root.display()))?;
    let _ = std::fs::remove_file(&probe);
    let mut cfg = Config::load_or_init(config_dir)?;
    cfg.library_root = root.to_owned();
    cfg.save(config_dir)?;
    Ok(root.to_owned())
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LutImport {
    pub imported: Vec<String>,
    /// Already in the library (same content).
    pub already: Vec<String>,
    /// (file, why it was skipped)
    pub skipped: Vec<(String, String)>,
}

/// Copy every valid 3D `.cube` under `src` (a folder or one file; DJI's downloads unzip
/// into nested folders) into the library's `luts/`. Never overwrites: a different file
/// with the same name gets a `~2` suffix.
pub fn import_luts(luts_dir: &Path, src: &Path) -> anyhow::Result<LutImport> {
    let mut found = Vec::new();
    if src.is_file() {
        found.push(src.to_owned());
    } else {
        anyhow::ensure!(src.is_dir(), "{} not found", src.display());
        collect_cubes(src, &mut found, 0);
    }
    std::fs::create_dir_all(luts_dir)?;
    let existing: Vec<String> = dailies_media::lut::scan(luts_dir)
        .into_iter()
        .map(|l| l.hash)
        .collect();
    let mut rep = LutImport::default();
    for p in found {
        let name = p
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let (hash, bytes) = match dailies_media::lut::hash_file(&p) {
            Ok(x) => x,
            Err(e) => {
                rep.skipped.push((name, e.to_string()));
                continue;
            }
        };
        if let Err(e) = dailies_media::lut::validate_cube(&String::from_utf8_lossy(&bytes)) {
            rep.skipped.push((name, e.to_string()));
            continue;
        }
        if existing.contains(&hash) {
            rep.already.push(name);
            continue;
        }
        let mut dest = luts_dir.join(&name);
        let mut n = 2;
        while dest.exists() {
            let stem = Path::new(&name)
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            dest = luts_dir.join(format!("{stem}~{n}.cube"));
            n += 1;
        }
        std::fs::copy(&p, &dest)?;
        rep.imported.push(
            dest.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or(name),
        );
    }
    Ok(rep)
}

fn collect_cubes(dir: &Path, out: &mut Vec<PathBuf>, depth: usize) {
    if depth > 6 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            collect_cubes(&p, out, depth + 1);
        } else if p
            .extension()
            .and_then(|x| x.to_str())
            .is_some_and(|x| x.eq_ignore_ascii_case("cube"))
        {
            out.push(p);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cube(n: u32, title: &str) -> String {
        let mut s = format!("TITLE \"{title}\"\nLUT_3D_SIZE {n}\n");
        for i in 0..n * n * n {
            let v = (i % n) as f32 / (n - 1) as f32;
            s.push_str(&format!("{v} {v} {v}\n"));
        }
        s
    }

    #[test]
    fn imports_valid_cubes_once_and_never_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("download/DJI LUTs/V2");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("DJI_D-Log_to_Rec.709_V2.0.cube"), cube(5, "a")).unwrap();
        std::fs::write(src.join("broken.cube"), "LUT_3D_SIZE 4\n0 0 0\n").unwrap();
        std::fs::write(src.join("readme.txt"), "x").unwrap();
        let luts = dir.path().join("luts");
        let r = import_luts(&luts, &dir.path().join("download")).unwrap();
        assert_eq!(r.imported, ["DJI_D-Log_to_Rec.709_V2.0.cube"]);
        assert_eq!(r.skipped.len(), 1);
        let again = import_luts(&luts, &dir.path().join("download")).unwrap();
        assert!(again.imported.is_empty());
        assert_eq!(again.already.len(), 1);
        // Same name, other content: kept side by side.
        std::fs::write(src.join("DJI_D-Log_to_Rec.709_V2.0.cube"), cube(5, "b")).unwrap();
        let r = import_luts(&luts, &src).unwrap();
        assert_eq!(r.imported, ["DJI_D-Log_to_Rec.709_V2.0~2.cube"]);
    }

    #[test]
    fn library_root_must_be_absolute_and_writable() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("cfg");
        std::fs::create_dir_all(&cfg).unwrap();
        assert!(set_library_root(&cfg, Path::new("relative/lib")).is_err());
        let file = dir.path().join("f");
        std::fs::write(&file, "x").unwrap();
        assert!(set_library_root(&cfg, &file).is_err());
        let lib = dir.path().join("New Library");
        assert_eq!(set_library_root(&cfg, &lib).unwrap(), lib);
        assert_eq!(Config::load_or_init(&cfg).unwrap().library_root, lib);
        assert!(
            std::fs::read_dir(&lib).unwrap().next().is_none(),
            "probe removed"
        );
    }
}
