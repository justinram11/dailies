//! TOML config in the OS app-config dir (P1-T2).
//!
//! Location: `$DAILIES_CONFIG_DIR` if set (tests, portable setups), else
//! `%APPDATA%\Dailies` on Windows, `~/Library/Application Support/Dailies` on macOS,
//! `$XDG_CONFIG_HOME/Dailies` elsewhere. First run writes a default `config.toml`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::fsutil;

pub const CONFIG_FILE: &str = "config.toml";
pub const API_TOKEN_FILE: &str = "api-token";
pub const CONFIG_DIR_ENV: &str = "DAILIES_CONFIG_DIR";

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("no home/config directory could be determined for this user")]
    NoConfigDir,
    #[error("config I/O at {path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("invalid config {path}: {source}")]
    Parse {
        path: PathBuf,
        source: Box<toml::de::Error>,
    },
    #[error("invalid config: {0}")]
    Invalid(String),
}

fn io_err(path: &Path) -> impl FnOnce(std::io::Error) -> ConfigError + '_ {
    move |source| ConfigError::Io {
        path: path.to_owned(),
        source,
    }
}

/// The whole user config. Every field has a default, so a partial file is fine.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Library root (D7). Default `~/DailiesLibrary`.
    pub library_root: PathBuf,
    /// Display/ingest timezone default: `"auto"` (system local) or an IANA name (P2-T5).
    pub timezone: String,
    pub models: ModelsConfig,
    pub eviction: EvictionConfig,
    pub backup: BackupConfig,
    pub service: ServiceConfig,
    pub jobs: JobsConfig,
    pub ingest: IngestConfig,
    pub proxy: ProxyConfig,
    pub looks: LooksConfig,
    pub audio: AudioConfig,
    pub voices: VoicesConfig,
    pub faces: FacesConfig,
    pub vision: VisionConfig,
    /// Agent editing: exports, quick renders, the Resolve bridge (Phase 11).
    pub edit: EditConfig,
    /// Phone video import from watched folders (P11-T6, D14). Off by default.
    pub phone: PhoneConfig,
    /// The phone app over Tailscale (Phase 12, D79). Off by default.
    pub mobile: MobileConfig,
    /// Explicit sidecar binary paths by name (`ffmpeg`, `ffprobe`, `exiftool`, `rclone`,
    /// `llama-server`, `whisper-cli`, `whisper-server`, and `sherpa-onnx` = the path of
    /// `sherpa-onnx-c-api.dll`/`.so`/`.dylib`). Unset ones are searched for (P1-T6).
    pub sidecars: BTreeMap<String, PathBuf>,
    /// Reprocess generation per stage ("Reprocess library with new model", P10-T3): a
    /// stage at generation `n > 0` runs again on every clip, at background priority.
    pub reprocess: BTreeMap<String, u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct ModelsConfig {
    /// Where model weights live. Default `<library>/models`.
    pub dir: Option<PathBuf>,
    /// Per-model overrides: logical name (`vlm`, `stt`, ...) -> path and/or download URL.
    pub entries: BTreeMap<String, ModelEntry>,
    /// Use an already-running OpenAI-compatible server instead of the bundled llama-server.
    pub llm_base_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct ModelEntry {
    pub path: Option<PathBuf>,
    pub url: Option<String>,
    pub sha256: Option<String>,
}

/// D22: eviction is opt-in and off by default.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EvictionConfig {
    pub enabled: bool,
    /// Evict when free space drops below this percentage of the volume...
    pub min_free_percent: f64,
    /// ...or below this many bytes, whichever threshold is larger.
    pub min_free_bytes: u64,
    /// Never evict clips rated at least this many stars ("starred", D63). 0 = ratings
    /// don't protect. Pinned clips (`clips.pinned`, "Keep original on this computer") are
    /// never evicted either way.
    pub protect_min_rating: i64,
    /// Never evict clips that are in a collection or a sequence (picks for an edit need the
    /// original; sequences since P11-T1).
    pub protect_collections: bool,
}

/// Drive backup (Phase 9). Written by the "Connect Google Drive" flow (P9-T1); the token
/// itself lives in rclone's own config (`<config dir>/rclone/rclone.conf`), never here.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BackupConfig {
    /// rclone remote and base path, e.g. `dailies-gdrive:Dailies`. Empty = backup not set up.
    pub rclone_remote: String,
    /// rclone backend type of the remote (`drive`; `alias`/`local` for tests).
    pub remote_type: String,
    /// The OAuth client ID the remote was connected with (D18). `rclone-default` = rclone's
    /// shared client. Recorded in the manifest; switching it while a backup exists is refused.
    pub client_id: String,
    /// Drive scope (`drive.file` by default, D18; `drive` only after an explicit switch).
    pub scope: String,
    /// rclone `--bwlimit` value, including its timetable syntax, e.g.
    /// `"08:00,4M 23:00,off"` (4 MiB/s by day, full speed at night). Empty = unlimited.
    pub bwlimit: String,
    /// Minutes between upload cycles (an ingest also starts one at once).
    pub interval_minutes: u64,
    /// Hours between audits that ask the remote again for every verified file's MD5.
    pub audit_hours: u64,
    /// Upload the library (DB snapshot, config, LUTs, proxies, audio, manifest; P9-T3).
    pub library: bool,
    /// Days between vector DB snapshots (P9-T3: weekly, keep 2).
    pub vector_snapshot_days: u64,
}

impl Default for BackupConfig {
    fn default() -> Self {
        Self {
            rclone_remote: String::new(),
            remote_type: String::new(),
            client_id: String::new(),
            scope: String::new(),
            bwlimit: String::new(),
            interval_minutes: 15,
            audit_hours: 24,
            library: true,
            vector_snapshot_days: 7,
        }
    }
}

impl BackupConfig {
    pub fn is_configured(&self) -> bool {
        !self.rclone_remote.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ServiceConfig {
    /// Local HTTP port on 127.0.0.1 (MCP + media). 0 = pick a free port each run.
    pub http_port: u16,
    pub start_on_login: bool,
    /// The first-run wizard was finished or skipped (P10-T1). A library that already has
    /// clips never shows it.
    pub setup_done: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct JobsConfig {
    pub only_when_idle: bool,
    pub only_on_ac_power: bool,
    /// Minutes without input before the machine counts as idle.
    pub idle_minutes: u32,
    /// Stop llama-server after this many idle seconds to free memory (P1-T6).
    pub llm_idle_timeout_secs: u64,
}

/// Card / camera ingest (Phase 2).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct IngestConfig {
    /// Watch for new volumes (drive letters, `/Volumes`) and look at their content.
    pub auto_detect: bool,
    /// Start importing as soon as a camera volume is detected (else just notify).
    pub auto_import: bool,
    /// Also import volumes with a `DCIM` folder that no camera profile recognises
    /// (every file copied as unclassified). Off: non-DJI drives are ignored.
    pub import_other_volumes: bool,
    /// Folders whose subdirectories are treated as volumes (a simulated card slot, or a
    /// sync folder another device drops cards into).
    pub watch_folders: Vec<PathBuf>,
    /// How often to look for new volumes.
    pub poll_secs: u64,
    /// Free space to keep on the library drive after an import when eviction is off.
    pub reserve_bytes: u64,
    /// Offer to clear a card once every clip on it is verified here and in the backup
    /// (P10-T6). Off by default; even when on, clearing needs two confirmations.
    pub offer_card_cleanup: bool,
}

impl Default for IngestConfig {
    fn default() -> Self {
        Self {
            auto_detect: true,
            auto_import: true,
            import_other_volumes: false,
            watch_folders: Vec::new(),
            poll_secs: 2,
            reserve_bytes: GB,
            offer_card_cleanup: false,
        }
    }
}

/// Proxy encoding (P3-T1, D24).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProxyConfig {
    /// `hevc` (HEVC Main10, the default) or `h264` (8-bit fallback for a webview that can't
    /// decode HEVC; the UI switches this when `canPlayType` says no). Changing it re-encodes
    /// every proxy on the next start.
    pub codec: String,
    /// `auto` (hardware first: AMF / VideoToolbox, then software) or `software`.
    pub encoder: String,
}

impl Default for ProxyConfig {
    fn default() -> Self {
        Self {
            codec: "hevc".into(),
            encoder: "auto".into(),
        }
    }
}

/// Looks per colour profile (P3-T2/T3, D16). A look is `standard`, `vivid` or `off`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LooksConfig {
    /// Look for D-Log clips: thumbnails, AI keyframes and the viewer's Rec.709 view.
    pub dlog: String,
    /// Look for D-Log2 clips.
    pub dlog2: String,
    /// Pinned LUTs by content hash (xxh3-128 of the `.cube` file in `luts/`), keyed
    /// `"<profile>.<look>"`, e.g. `"dlog.standard"`. Unpinned looks use the newest matching
    /// DJI LUT found in `luts/` (D16: D-Log V2.0, D-Log2 V1.0 65-point, and their vivid
    /// versions).
    pub luts: BTreeMap<String, String>,
    /// The viewer opens log clips in Rec.709 (LUT on). `L` toggles per session.
    pub viewer_rec709: bool,
}

impl Default for LooksConfig {
    fn default() -> Self {
        Self {
            dlog: "standard".into(),
            dlog2: "standard".into(),
            luts: BTreeMap::new(),
            viewer_rec709: true,
        }
    }
}

impl LooksConfig {
    pub const LOOKS: [&'static str; 3] = ["standard", "vivid", "off"];

    /// The selected look for a profile (`dlog`, `dlog2`); other profiles have none.
    pub fn look_for(&self, profile: &str) -> Option<&str> {
        match profile {
            "dlog" => Some(self.dlog.as_str()),
            "dlog2" => Some(self.dlog2.as_str()),
            _ => None,
        }
    }
}

/// Audio, transcription and speakers (Phase 4). Model paths are relative to the models
/// dir (`[models] dir`, default `<library>/models`) unless absolute.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AudioConfig {
    /// Spoken language: `auto` (detected per chunk) or a Whisper code such as `en`, `zh`.
    pub language: String,
    /// Whisper ggml model (P0-T4, D23: large-v3-turbo).
    pub whisper_model: PathBuf,
    /// Run Whisper on the GPU (Vulkan / Metal). Off = CPU.
    pub whisper_gpu: bool,
    /// Stop the whisper server after this many idle seconds to free ~1.6 GB of GPU memory.
    pub whisper_idle_timeout_secs: u64,
    /// Silero VAD (ONNX, run through sherpa-onnx): speech probability threshold.
    pub vad_threshold: f32,
    /// Speech padding added on both sides of every VAD region (P0-T4: ≥ 300 ms, or Whisper
    /// loses the first and last words).
    pub vad_pad_ms: u32,
    /// Drop Whisper segments whose mean token log-probability is below this.
    pub min_avg_logprob: f32,
    /// Drop Whisper segments whose no-speech probability is above this.
    pub max_no_speech_prob: f32,
    /// Two-mic clips: a channel is muted where the other one is this much louder (it only
    /// carries the other speaker's bleed there; P4-T1).
    pub two_mic_gate_db: f32,
    /// Speaker segmentation model (pyannote 3.0 ONNX, sherpa-onnx export).
    pub segmentation_model: PathBuf,
    /// Speaker embedding model: 3D-Speaker ERes2Net (default) or WeSpeaker ResNet34
    /// (P0-T4 keeps both; pick by DER once a conversation clip exists).
    pub embedding_model: PathBuf,
    /// Silero VAD ONNX model (sherpa-onnx).
    pub vad_model: PathBuf,
    /// Agglomerative clustering distance threshold (sherpa-onnx fast clustering).
    pub cluster_threshold: f32,
    /// Two speaker tracks (e.g. one per mic channel) with a cosine similarity at least this
    /// high are merged into one.
    pub merge_similarity: f32,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            language: "auto".into(),
            whisper_model: PathBuf::from("whisper/ggml-large-v3-turbo.bin"),
            whisper_gpu: true,
            whisper_idle_timeout_secs: 300,
            vad_threshold: 0.2,
            vad_pad_ms: 400,
            min_avg_logprob: -0.8,
            max_no_speech_prob: 0.6,
            two_mic_gate_db: 6.0,
            segmentation_model: PathBuf::from(
                "sherpa/sherpa-onnx-pyannote-segmentation-3-0/model.onnx",
            ),
            embedding_model: PathBuf::from(
                "sherpa/3dspeaker_speech_eres2net_base_sv_zh-cn_3dspeaker_16k.onnx",
            ),
            vad_model: PathBuf::from("sherpa/silero_vad.onnx"),
            cluster_threshold: 0.5,
            merge_similarity: 0.7,
        }
    }
}

/// Cross-clip voice clusters and voice → person links (P4-T4, M5). Cosine similarities of
/// the diarization embeddings (`audio.embedding_model`, 3D-Speaker ERes2Net by default);
/// the defaults are tuned on synthetic voices and the fixture card and are provisional
/// until a labelled real set exists (P6-T6, docs/findings/models.md).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct VoicesConfig {
    /// Off = no voice clusters or voice-based person links are made (existing ones stay).
    pub enabled: bool,
    /// A track joins the most similar cluster when its cosine to the centroid is at least
    /// this; otherwise it starts a new cluster.
    pub join_similarity: f32,
    /// Tracks with less speech than `min_speech_s` (a noisier embedding) only join a
    /// cluster at this similarity, and never start one.
    pub join_short_similarity: f32,
    /// Two clusters whose centroids are at least this similar, and that never occur in the
    /// same clip, are merged (the merge pass after each clip).
    pub merge_similarity: f32,
    /// A track is assigned to a person when its score against that person's voice refs is
    /// at least this (and `margin` ahead of the next person). Never below.
    pub assign_similarity: f32,
    /// People scoring at least this are kept as candidates (the question P6 shows).
    pub candidate_similarity: f32,
    /// The best person must be this far ahead of the second to be assigned.
    pub margin: f32,
    /// Speech a track needs to start a cluster or become a voice ref.
    pub min_speech_s: f64,
    /// Re-cluster everything (per embedding model) once the track count has grown by this
    /// factor since the last full run; incremental assignment otherwise.
    pub recluster_growth: f64,
}

impl Default for VoicesConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            join_similarity: 0.55,
            join_short_similarity: 0.65,
            merge_similarity: 0.65,
            assign_similarity: 0.6,
            candidate_similarity: 0.4,
            margin: 0.05,
            min_speech_s: 2.0,
            recluster_growth: 1.5,
        }
    }
}

/// Faces (Phase 6, M5): detection, tracking and embeddings on the proxy (`faces` stage),
/// face clusters and face → person links (`people` stage and the People UI). Cosine
/// similarities of ArcFace embeddings. The InsightFace weights (SCRFD det_10g, ArcFace
/// w600k_r50 from buffalo_l) are for non-commercial research use only (fine for a personal
/// library; replace them before distributing Dailies). Defaults tuned on the fixture card
/// and synthetic clips; provisional until the labelled set grows (P6-T6).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FacesConfig {
    /// Off = no faces are detected or matched (existing ones stay).
    pub enabled: bool,
    /// SCRFD face detector (ONNX), relative to the models dir.
    pub detector_model: PathBuf,
    /// ArcFace recogniser (ONNX, 112×112 aligned crops → 512-d).
    pub recognizer_model: PathBuf,
    /// Proxy frames per second looked at.
    pub sample_fps: f64,
    /// Long side of the detector input in pixels (the proxy frame is scaled to it; a
    /// multiple of 32). 960 keeps a 32 px proxy face at 16 px, which SCRFD still finds.
    pub detect_size: u32,
    /// Detector confidence a face needs.
    pub min_score: f32,
    /// Faces narrower than this (proxy pixels) are tracked but never embedded, clustered
    /// or named (P0-T4: ~32 px is the smallest face that matches reliably).
    pub min_face_px: f64,
    /// A track joins the most similar cluster at this cosine to its centroid, else it
    /// starts a new one.
    pub join_similarity: f32,
    /// Clusters this similar that never show two faces at the same time are merged.
    pub merge_similarity: f32,
    /// A track is assigned to a person at this score against their face exemplars (and
    /// `margin` ahead of the next person); never below.
    pub assign_similarity: f32,
    /// People scoring at least this are kept as candidates (the "is this Nora?" question).
    pub candidate_similarity: f32,
    pub margin: f32,
    /// Tracks of at least this quality (0..1) can become exemplars and start clusters.
    pub exemplar_quality: f32,
    /// Tracks below this quality need `assign_similarity + low_quality_extra` to be named.
    pub low_quality: f32,
    pub low_quality_extra: f32,
    /// Re-cluster everything once the track count has grown by this factor.
    pub recluster_growth: f64,
}

impl Default for FacesConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            detector_model: PathBuf::from("insightface/buffalo_l/det_10g.onnx"),
            recognizer_model: PathBuf::from("insightface/buffalo_l/w600k_r50.onnx"),
            sample_fps: 2.0,
            detect_size: 960,
            min_score: 0.5,
            min_face_px: 32.0,
            join_similarity: 0.42,
            merge_similarity: 0.5,
            assign_similarity: 0.45,
            candidate_similarity: 0.3,
            margin: 0.08,
            exemplar_quality: 0.35,
            low_quality: 0.2,
            low_quality_extra: 0.1,
            recluster_growth: 1.5,
        }
    }
}

/// Visual understanding (Phase 5): scenes, keyframes, captions, embeddings, events and day
/// summaries. Model paths are relative to the models dir unless absolute.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct VisionConfig {
    /// Off = no scenes, captions, embeddings or summaries are made (existing ones stay).
    pub enabled: bool,
    /// A scene is never longer than this (P5-T1); long takes are cut into sub-scenes.
    pub segment_max_s: f64,
    /// Sub-scenes are at least this long (a hard cut can still make a shorter shot).
    pub segment_min_s: f64,
    /// Frames per second the scene detector looks at.
    pub segment_sample_fps: f64,
    /// Content-change score (0..2) above which a shot is cut even when it is shorter than
    /// `segment_max_s`.
    pub segment_change: f32,
    /// Keyframes per scene, at most (P5-T2): 1 under 8 s, 2 under 16 s, else 3.
    pub max_keyframes: u32,
    /// Long side of a keyframe in pixels (what the VLM sees).
    pub keyframe_px: u32,
    /// The VLM / LLM (one model for captions, event names and summaries, D23).
    pub vlm_model: PathBuf,
    /// Its vision projector.
    pub vlm_mmproj: PathBuf,
    /// `segment`: one request per scene with all its keyframes (default);
    /// `keyframe`: one request per keyframe, the scene keeps the middle one's caption.
    pub caption_mode: String,
    /// Context size of the llama-server running the VLM.
    pub vlm_context: u32,
    /// Image embedding model folder (SigLIP 2, ONNX: `onnx/vision_model.onnx`,
    /// `onnx/text_model.onnx`, `tokenizer.json`).
    pub image_model: PathBuf,
    /// Text embedding model (GGUF, llama-server `--embedding`).
    pub text_model: PathBuf,
    /// Use an already-running OpenAI-compatible embeddings server instead of starting one.
    pub embed_base_url: Option<String>,
    /// Clips further apart than this start a new event (P5-T5).
    pub event_gap_minutes: f64,
    /// Clips closer than `event_gap_minutes` but at least this far apart start a new event
    /// when their captions are dissimilar (cosine below `event_similarity`).
    pub event_soft_gap_minutes: f64,
    pub event_similarity: f32,
}

impl Default for VisionConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            segment_max_s: 20.0,
            segment_min_s: 4.0,
            segment_sample_fps: 4.0,
            segment_change: 0.3,
            max_keyframes: 3,
            keyframe_px: 768,
            vlm_model: PathBuf::from("vlm/Qwen3.6-35B-A3B/Qwen3.6-35B-A3B-Q4_K_M.gguf"),
            vlm_mmproj: PathBuf::from("vlm/Qwen3.6-35B-A3B/mmproj-Q8_0.gguf"),
            caption_mode: "segment".into(),
            vlm_context: 16384,
            image_model: PathBuf::from("siglip2-base-patch16-224"),
            text_model: PathBuf::from("embed/Qwen3-Embedding-0.6B-Q8_0.gguf"),
            embed_base_url: None,
            event_gap_minutes: 45.0,
            event_soft_gap_minutes: 10.0,
            event_similarity: 0.5,
        }
    }
}

pub const DEFAULT_HTTP_PORT: u16 = 47811;
pub const GB: u64 = 1_000_000_000;

impl Default for Config {
    fn default() -> Self {
        Self {
            library_root: default_library_root(),
            timezone: "auto".into(),
            models: ModelsConfig::default(),
            eviction: EvictionConfig::default(),
            backup: BackupConfig::default(),
            service: ServiceConfig::default(),
            jobs: JobsConfig::default(),
            ingest: IngestConfig::default(),
            proxy: ProxyConfig::default(),
            looks: LooksConfig::default(),
            audio: AudioConfig::default(),
            voices: VoicesConfig::default(),
            faces: FacesConfig::default(),
            vision: VisionConfig::default(),
            edit: EditConfig::default(),
            phone: PhoneConfig::default(),
            mobile: MobileConfig::default(),
            sidecars: BTreeMap::new(),
            reprocess: BTreeMap::new(),
        }
    }
}

/// Agent editing (Phase 11).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EditConfig {
    /// Where exports and renders go when no folder is given. Empty: `<library>/exports`.
    pub export_dir: Option<PathBuf>,
    /// Quick-render video encoder: `auto` (AMF / VideoToolbox when this ffmpeg has it,
    /// else libx264) or `software`.
    pub render_encoder: String,
    /// Python for the DaVinci Resolve bridge. Empty: Resolve's own `ResolvePython`, else
    /// `python` on PATH with Resolve's scripting module.
    pub resolve_python: Option<PathBuf>,
    /// Folder holding `DaVinciResolveScript.py` for that Python (default: Resolve's
    /// `Developer/Scripting/Modules`).
    pub resolve_modules: Option<PathBuf>,
}

impl Default for EditConfig {
    fn default() -> Self {
        Self {
            export_dir: None,
            render_encoder: "auto".into(),
            resolve_python: None,
            resolve_modules: None,
        }
    }
}

/// Phone videos (P11-T6): a second source profile fed from folders the user picks (a
/// Google Photos / iCloud export or a phone-sync folder). Off until a folder is added.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PhoneConfig {
    /// Watch `watch_folders` and import new phone videos as they appear.
    pub enabled: bool,
    /// Folders holding phone videos (any depth).
    pub watch_folders: Vec<PathBuf>,
    /// How often to look at the folders. (A file changed in the last 30 s is left for the
    /// next look, so a sync still writing it is never copied half-way.)
    pub poll_secs: u64,
}

impl Default for PhoneConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            watch_folders: Vec::new(),
            poll_secs: 60,
        }
    }
}

/// The phone app (Phase 12, D79): a second loopback listener that `tailscale serve`
/// forwards the tailnet's HTTPS name to. Requests must carry the `Tailscale-User-Login`
/// header that serve adds, naming one of `allowed_logins`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MobileConfig {
    pub enabled: bool,
    /// Loopback port of the phone listener (fixed: `tailscale serve` points at it).
    pub port: u16,
    /// The machine's MagicDNS name (`pc.tailnet.ts.net`), accepted as `Host`. Empty =
    /// asked from `tailscale status --json` at start.
    pub hostname: String,
    /// Tailnet logins allowed in (`you@example.com`, matched ignoring case). Empty = nobody.
    pub allowed_logins: Vec<String>,
    /// Phone exports older than this are deleted (D82).
    pub export_retention_days: u32,
}

impl Default for MobileConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            port: 8787,
            hostname: String::new(),
            allowed_logins: Vec::new(),
            export_retention_days: 7,
        }
    }
}

impl Config {
    /// Where exports and renders go by default (`[edit] export_dir`, else
    /// `<library>/exports`).
    pub fn export_dir(&self) -> PathBuf {
        self.edit
            .export_dir
            .clone()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| self.library_root.join("exports"))
    }
}

impl Default for EvictionConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            min_free_percent: 15.0,
            min_free_bytes: 200 * GB,
            protect_min_rating: 1,
            protect_collections: true,
        }
    }
}

impl Default for ServiceConfig {
    fn default() -> Self {
        Self {
            http_port: DEFAULT_HTTP_PORT,
            start_on_login: false,
            setup_done: false,
        }
    }
}

impl Default for JobsConfig {
    fn default() -> Self {
        Self {
            only_when_idle: false,
            only_on_ac_power: false,
            idle_minutes: 5,
            llm_idle_timeout_secs: 600,
        }
    }
}

impl EvictionConfig {
    /// Free-space floor for a volume of `total_bytes`: the larger of the two thresholds (D22).
    pub fn free_floor_bytes(&self, total_bytes: u64) -> u64 {
        let pct = (total_bytes as f64 * self.min_free_percent / 100.0) as u64;
        pct.max(self.min_free_bytes)
    }
}

/// `~/DailiesLibrary` (D7), falling back to `./DailiesLibrary` if there is no home dir.
pub fn default_library_root() -> PathBuf {
    directories::UserDirs::new()
        .map(|d| d.home_dir().join("DailiesLibrary"))
        .unwrap_or_else(|| PathBuf::from("DailiesLibrary"))
}

/// The OS app-config dir for Dailies (or `$DAILIES_CONFIG_DIR`).
pub fn default_config_dir() -> Result<PathBuf, ConfigError> {
    if let Some(dir) = std::env::var_os(CONFIG_DIR_ENV).filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(dir));
    }
    directories::BaseDirs::new()
        .map(|d| d.config_dir().join("Dailies"))
        .ok_or(ConfigError::NoConfigDir)
}

impl Config {
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.library_root.as_os_str().is_empty() {
            return Err(ConfigError::Invalid("library_root is empty".into()));
        }
        if !(0.0..=100.0).contains(&self.eviction.min_free_percent) {
            return Err(ConfigError::Invalid(
                "eviction.min_free_percent must be 0..=100".into(),
            ));
        }
        if !["hevc", "h264"].contains(&self.proxy.codec.as_str()) {
            return Err(ConfigError::Invalid(
                "proxy.codec must be \"hevc\" or \"h264\"".into(),
            ));
        }
        if !(0.0..=1.0).contains(&self.audio.vad_threshold) {
            return Err(ConfigError::Invalid(
                "audio.vad_threshold must be 0..=1".into(),
            ));
        }
        let vo = &self.voices;
        if !(vo.candidate_similarity <= vo.assign_similarity
            && vo.assign_similarity <= 1.0
            && vo.join_similarity <= vo.join_short_similarity
            && vo.margin >= 0.0
            && vo.recluster_growth > 1.0)
        {
            return Err(ConfigError::Invalid(
                "voices: needs candidate ≤ assign ≤ 1, join ≤ join_short, margin ≥ 0, recluster_growth > 1".into(),
            ));
        }
        let fa = &self.faces;
        if !(fa.candidate_similarity <= fa.assign_similarity
            && fa.assign_similarity <= 1.0
            && fa.margin >= 0.0
            && fa.recluster_growth > 1.0
            && fa.sample_fps > 0.0
            && fa.detect_size >= 320
            && fa.detect_size.is_multiple_of(32))
        {
            return Err(ConfigError::Invalid(
                "faces: needs candidate ≤ assign ≤ 1, margin ≥ 0, recluster_growth > 1, sample_fps > 0, detect_size a multiple of 32 ≥ 320".into(),
            ));
        }
        let v = &self.vision;
        if !(v.segment_min_s > 0.0 && v.segment_max_s >= 2.0 * v.segment_min_s) {
            return Err(ConfigError::Invalid(
                "vision.segment_max_s must be at least twice vision.segment_min_s (> 0)".into(),
            ));
        }
        if v.segment_sample_fps <= 0.0 || !(1..=8).contains(&v.max_keyframes) {
            return Err(ConfigError::Invalid(
                "vision.segment_sample_fps must be > 0 and vision.max_keyframes 1..=8".into(),
            ));
        }
        if !["segment", "keyframe"].contains(&v.caption_mode.as_str()) {
            return Err(ConfigError::Invalid(
                "vision.caption_mode must be \"segment\" or \"keyframe\"".into(),
            ));
        }
        for look in [&self.looks.dlog, &self.looks.dlog2] {
            if !LooksConfig::LOOKS.contains(&look.as_str()) {
                return Err(ConfigError::Invalid(format!(
                    "unknown look {look:?} (standard, vivid, off)"
                )));
            }
        }
        Ok(())
    }

    pub fn models_dir(&self) -> PathBuf {
        self.models
            .dir
            .clone()
            .unwrap_or_else(|| self.library_root.join("models"))
    }

    /// A model path from the config: absolute as is, else under [`Config::models_dir`].
    pub fn model_path(&self, p: &Path) -> PathBuf {
        if p.is_absolute() {
            p.to_owned()
        } else {
            self.models_dir().join(p)
        }
    }

    pub fn to_toml(&self) -> String {
        let body = toml::to_string_pretty(self).expect("config serializes");
        format!(
            "# Dailies config. Edit while the app is closed; unknown keys are rejected.\n\n{body}"
        )
    }

    /// Load `<dir>/config.toml`; on first run write the defaults there.
    pub fn load_or_init(dir: &Path) -> Result<Self, ConfigError> {
        let path = dir.join(CONFIG_FILE);
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                let cfg: Config = toml::from_str(&text).map_err(|source| ConfigError::Parse {
                    path: path.clone(),
                    source: Box::new(source),
                })?;
                cfg.validate()?;
                Ok(cfg)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let cfg = Config::default();
                cfg.save(dir)?;
                tracing::info!(path = %path.display(), "wrote default config");
                Ok(cfg)
            }
            Err(e) => Err(io_err(&path)(e)),
        }
    }

    pub fn save(&self, dir: &Path) -> Result<(), ConfigError> {
        self.validate()?;
        let path = dir.join(CONFIG_FILE);
        fsutil::write_atomic(&path, self.to_toml().as_bytes()).map_err(io_err(&path))
    }
}

/// The per-install bearer token for the local API (P1-T5), stored next to the config.
/// Created on first use; never logged.
pub fn load_or_create_api_token(dir: &Path) -> Result<String, ConfigError> {
    let path = dir.join(API_TOKEN_FILE);
    match std::fs::read_to_string(&path) {
        Ok(t) if t.trim().len() >= 32 => Ok(t.trim().to_owned()),
        Ok(_) | Err(_) => {
            let token = fsutil::random_token();
            fsutil::write_atomic(&path, token.as_bytes()).map_err(io_err(&path))?;
            // Owner-only on Unix, so other users of the machine can't read the token.
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
            }
            Ok(token)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_run_writes_defaults_and_roundtrips() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = Config::load_or_init(dir.path()).unwrap();
        assert!(dir.path().join(CONFIG_FILE).exists());
        assert!(!cfg.eviction.enabled, "eviction is off by default (D22)");
        assert_eq!(cfg.eviction.min_free_percent, 15.0);
        assert_eq!(cfg.eviction.min_free_bytes, 200 * GB);
        let again = Config::load_or_init(dir.path()).unwrap();
        assert_eq!(cfg, again);
    }

    #[test]
    fn partial_file_fills_defaults_and_unknown_keys_fail() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(CONFIG_FILE), "timezone = \"Asia/Taipei\"\n").unwrap();
        let cfg = Config::load_or_init(dir.path()).unwrap();
        assert_eq!(cfg.timezone, "Asia/Taipei");
        assert_eq!(cfg.service.http_port, DEFAULT_HTTP_PORT);

        std::fs::write(dir.path().join(CONFIG_FILE), "bogus = 1\n").unwrap();
        assert!(matches!(
            Config::load_or_init(dir.path()),
            Err(ConfigError::Parse { .. })
        ));
    }

    #[test]
    fn eviction_floor_is_larger_threshold() {
        let e = EvictionConfig::default();
        assert_eq!(e.free_floor_bytes(1000 * GB), 200 * GB); // 15% = 150 GB < 200 GB
        assert_eq!(e.free_floor_bytes(4000 * GB), 600 * GB); // 15% = 600 GB > 200 GB
    }

    #[test]
    fn api_token_is_stable() {
        let dir = tempfile::tempdir().unwrap();
        let a = load_or_create_api_token(dir.path()).unwrap();
        let b = load_or_create_api_token(dir.path()).unwrap();
        assert_eq!(a, b);
        assert_eq!(a.len(), 64);
    }
}
