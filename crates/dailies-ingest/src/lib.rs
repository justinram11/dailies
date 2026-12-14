//! Ingest (Phase 2): volume detection, verified copy, metadata, DJI parsers.
//!
//! - [`volume`]: watch for volumes and decide by content (P2-T1).
//! - [`source`]: `SourceProfile` + the Pocket 4 Pro card layout (P2-T1, D14).
//! - [`copy`]: streaming xxh3 + MD5 copy, verify, atomic rename (P2-T2).
//! - [`meta`], [`color`], [`timing`]: metadata mapping, colour profile, start time and
//!   day bucket (P2-T3..T5).
//! - [`ingest`]: the run that ties it together and catalogues clips.
//! - [`mp4`], [`protobuf`], [`djmd`], [`telemetry`]: the `djmd` decoder and stage (P2-T7).

pub mod color;
pub mod copy;
pub mod djmd;
pub mod ingest;
pub mod meta;
pub mod mp4;
pub mod phone;
pub mod protobuf;
pub mod source;
pub mod telemetry;
pub mod timing;
pub mod volume;

pub use ingest::{IngestEvent, IngestSettings, IngestSummary, Ingestor, Tools};
pub use volume::{VolumeEvent, VolumeInfo, VolumeTracker, VolumeWatcher};
