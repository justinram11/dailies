//! Video derivatives (Phase 3): ffmpeg wrapper, proxies (P3-T1), thumbnails and filmstrips
//! (P3-T2), LUT handling (P3-T2/T3), kept audio and mic-setup detection (P4-T1), scene
//! segmentation (P5-T1) and keyframes (P5-T2).

pub mod audio;
pub mod ffmpeg;
pub mod hash;
pub mod keyframes;
pub mod lut;
pub mod proxy;
pub mod scene;
pub mod thumbs;

pub use audio::AudioStage;
pub use keyframes::KeyframesStage;
pub use proxy::ProxyStage;
pub use scene::SegmentStage;
pub use thumbs::{SharedLooks, ThumbsStage};
