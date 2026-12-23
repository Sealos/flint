//! Recordings (ADR-0018): a workload's logs, events and metric samples, kept in SQLite.
//!
//! This is the storage core. [`Store`] owns `recordings.sqlite`: typed tables, owner-only files,
//! a byte budget and retention. [`Recorder`] runs a store on a thread of its own, so a caller on
//! the UI or the core's event loop only ever queues a batch, and a full queue drops it.
//!
//! Recording is off for every cluster until it is turned on for that cluster's
//! [`ConnectionIdentity`], which covers the whole connection definition. A context that is
//! re-pointed has a new identity, so it is off again and can never add to the old recording.
//!
//! Credentials are replaced before a row is written, in [`Store::append`], the one way in. After
//! any loss in a log stream, that [`LogSource`] stores only a gap marker until the stream restarts.

pub(crate) mod capture;
mod export;
mod export_read;
mod identity;
mod markers;
mod read;
mod schema;
mod scrub;
mod store;
#[cfg(test)]
mod store_tests;
pub(crate) mod trigger;
mod uncaptured;
mod writer;

pub use export::{ExportError, ExportRange, Exported, export, remove_abandoned_drafts};
pub use identity::{ConnectionIdentity, IdentityMaterial};
pub use read::{
    Answer, Contents, Gap, MAX_LISTED, MAX_READ_ROWS, MAX_USAGE_SLOTS, Query, Reader,
    RecordingSummary, StoredEvent, StoredLine, UsageSlot,
};
pub use scrub::LogSource;
pub use store::{
    Appended, Batch, DATABASE_FILE, EventKind, EventRow, GapReason, LogRow, RecordingError,
    RecordingId, RecordingInfo, RecordingTarget, Retention, SampleRow, Store,
};
pub use trigger::{
    AutoRecordings, MAX_AUTO_FOR, MAX_AUTO_JOBS, MAX_AUTO_PODS, MAX_AUTO_RECORDINGS, NotRecorded,
    Unrecorded,
};
pub use uncaptured::{Missed, ReadWhole, TrackReads, Uncaptured};
pub use writer::{FlushError, Recorder, RecorderError, Submitted};

/// What recordings did not capture, as it changes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecordingLosses {
    /// Counts up whenever it has changed: rows lost, a starred recording full, pods left out.
    pub changes: u64,
    /// The recordings not ended that are starred and at their size limit: they store nothing more.
    pub full: std::sync::Arc<[RecordingId]>,
}

/// A recording this Flint runs now, as [`crate::CoreHandle::running_recordings`] publishes it:
/// what it records, and the server it reads from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningRecording {
    pub id: RecordingId,
    /// The kubeconfig context.
    pub context: String,
    pub server: String,
    pub namespace: String,
    pub target: RecordingTarget,
    /// The uid of the object it is bound to, when its start knew it: another object of the
    /// same name is not the one recorded. `None` for one that follows a name.
    pub object: Option<String>,
    /// Since when and why it is paused now: nothing is recorded meanwhile.
    pub paused: Option<Gap>,
}
