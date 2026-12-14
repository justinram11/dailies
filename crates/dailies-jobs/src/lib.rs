//! Job queue, reconciler and scheduler (P1-T4).
//!
//! Jobs are **derived, not enqueued once**: for every clip and every registered [`Stage`],
//! the reconciler asks whether an output exists at the stage's current pipeline version
//! (`stage_outputs`), and creates a `jobs` row for each missing one whose dependencies are
//! current. The same path covers new ingests, stages that ship later, reprocessing after a
//! model upgrade, and restore. One process owns the queue, so crash recovery is simply
//! "everything left `running` goes back to `queued`" at startup.

pub mod events;
pub mod power;
pub mod queue;
pub mod scheduler;
pub mod stage;

pub use events::JobEvent;
pub use scheduler::{Scheduler, SchedulerConfig};
pub use stage::{JobCtx, Registry, ResourceClass, Stage, priority};
