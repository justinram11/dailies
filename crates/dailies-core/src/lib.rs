//! Domain types, DB schema and migrations, library layout, config and sidecar management.

pub mod audit;
pub mod config;
pub mod curation;
pub mod db;
pub mod fsutil;
pub mod layout;
pub mod mcp_client;
pub mod models;
pub mod sequences;
pub mod sidecar;
pub mod trash;

use std::path::Path;

pub use config::Config;
pub use db::Db;
pub use layout::{ClipId, Library};

/// First-run (and every-run) setup: load or write the config in `config_dir`, then create
/// the library tree it points at.
pub fn bootstrap(config_dir: &Path) -> anyhow::Result<(Config, Library)> {
    std::fs::create_dir_all(config_dir)?;
    let config = Config::load_or_init(config_dir)?;
    let library = Library::new(&config.library_root);
    library.create_tree()?;
    Ok((config, library))
}

#[cfg(test)]
mod tests {
    #[test]
    fn bootstrap_writes_config_and_tree() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_dir = dir.path().join("cfg");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        let lib_root = dir.path().join("lib");
        let toml = format!("library_root = {:?}\n", lib_root.to_str().unwrap());
        std::fs::write(cfg_dir.join(crate::config::CONFIG_FILE), toml).unwrap();
        let (cfg, lib) = super::bootstrap(&cfg_dir).unwrap();
        assert_eq!(cfg.library_root, lib_root);
        assert!(lib.root().join("originals").is_dir());
        assert!(lib.root().join("proxies").is_dir());

        // Fresh config dir: defaults get written.
        let fresh = dir.path().join("fresh");
        let cfg = crate::Config::load_or_init({
            std::fs::create_dir_all(&fresh).unwrap();
            &fresh
        })
        .unwrap();
        assert!(fresh.join(crate::config::CONFIG_FILE).exists());
        assert!(cfg.library_root.ends_with("DailiesLibrary"));
    }
}

/// Stage ids shared by the stages (dailies-media) and the code that invalidates or
/// restores their outputs (ingest colour override, P9 restore).
pub mod stage_names {
    pub const TELEMETRY: &str = "telemetry";
    pub const PROXY: &str = "proxy";
    pub const THUMBS: &str = "thumbs";
    pub const AUDIO: &str = "audio";
    pub const TRANSCRIBE: &str = "transcribe";
    pub const DIARIZE: &str = "diarize";
    /// Scenes (P5-T1), keyframes (P5-T2), captions (P5-T3), embeddings (P5-T4), events
    /// and the day summary (P5-T5).
    pub const SEGMENT: &str = "segment";
    pub const KEYFRAMES: &str = "keyframes";
    pub const CAPTION: &str = "caption";
    pub const EMBED: &str = "embed";
    pub const DAY: &str = "day";
    /// Cross-clip voice clusters and voice → person links (P4-T4).
    pub const VOICES: &str = "voices";
    /// Face detection, tracking and embeddings (P6-T1/T2), then face clusters, face →
    /// person links and face–voice evidence (P6-T2/T3).
    pub const FACES: &str = "faces";
    pub const PEOPLE: &str = "people";
    /// Stages whose files are not backed up (D12): their outputs are dropped on restore so
    /// the reconciler regenerates them from the restored proxies.
    pub const REGENERATED_ON_RESTORE: &[&str] = &[THUMBS];
}
