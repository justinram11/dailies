//! Local AI stages and their runtimes.
//!
//! Phase 4 (M3): [`sherpa`] (sherpa-onnx C API: Silero VAD, speaker segmentation and
//! embeddings), [`whisper`] (a supervised `whisper-server` sidecar), the `transcribe`
//! stage ([`transcribe`], P4-T2) and the `diarize` stage ([`diarize`], P4-T3). The `audio`
//! stage (P4-T1) lives in `dailies-media` next to the ffmpeg wrapper.
//!
//! Phase 5 (M4): [`llm`] (the VLM / LLM and the text embedder behind llama-server), the
//! `caption` stage ([`caption`], P5-T3), image and text embeddings and the `embed` stage
//! ([`embed`], P5-T4), events and day summaries and the `day` stage ([`days`], P5-T5).
//! Scene segmentation and keyframes (P5-T1/T2) live in `dailies-media`.
//!
//! M5: cross-clip voice clusters and voice → person links, the `voices` stage and the
//! service API Phase 6 builds on ([`voices`], P4-T4). Faces, face clusters, joint face +
//! voice identity, the People facade and the labelled test set, with the `faces` and
//! `people` stages ([`faces`], Phase 6).

pub mod caption;
pub mod days;
pub mod diarize;
pub mod embed;
pub mod faces;
#[doc(hidden)]
pub mod fake;
pub mod llm;
pub mod sherpa;
pub mod transcribe;
pub mod voices;
pub mod whisper;

pub use caption::{CaptionStage, SharedLlm};
pub use days::DayStage;
pub use diarize::DiarizeStage;
pub use embed::{EmbedModels, EmbedStage};
pub use faces::{FaceModels, Faces, FacesStage, People, PeopleStage, SharedFaces};
pub use transcribe::TranscribeStage;
pub use voices::{SharedVoices, Voices, VoicesStage};
