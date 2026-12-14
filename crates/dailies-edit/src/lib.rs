//! Agent editing (Phase 11, M8): turn sequences of clip ranges into edits.
//!
//! - [`timeline`]: a sequence resolved to originals, exact frame rates, camera timecode and
//!   colour profiles (P11-T1/T2);
//! - [`fcpxml`], [`otio`], [`edl`]: interchange exports referencing the original media
//!   (P11-T2), driven by [`editor::Editor`], which rehydrates evicted originals first (P9-T5);
//! - [`resolve`]: the DaVinci Resolve bridge (P11-T3);
//! - [`render`]: the ffmpeg quick render (P11-T4);
//! - [`signals`]: shot quality, speech boundaries, laughter / applause, notable scenes,
//!   near duplicates and cut-point suggestions (P11-T5).

pub mod editor;
pub mod edl;
pub mod fcpxml;
pub mod otio;
pub mod rate;
pub mod render;
pub mod resolve;
pub mod signals;
pub mod timeline;

pub use editor::{
    Editor, ExportRequest, Format, Output, Rehydrate, RehydrateSummary, TimelineSource,
};
pub use rate::{Rate, TcFormat};
pub use render::{RenderRequest, Source, VideoCodec};
pub use resolve::{ColorMode, ResolveRequest};
pub use timeline::{ClipRange, Timeline, TimelineOptions};
