//! Pod and workload logs (UP-40, UP-42, UP-45): sessions that stream one container's log, or
//! every container of a workload's pods merged into one stream, into a bounded ring buffer, and
//! the models a log view needs on top of it: severity, search, and line selection.
//!
//! A front end opens a session with [`crate::CoreHandle::open_logs`] and reads coalesced
//! [`LogSnapshot`]s from the returned [`crate::LogSession`]; dropping it stops the session.
//! Sessions do not depend on which cluster is active, so they keep running across cluster
//! switches until closed.

mod budget;
mod buffer;
mod filter;
mod level;
mod line;
mod order;
mod pattern;
mod pods;
mod range;
mod search;
mod selection;
mod session;
mod source;
mod stop;
mod stream;
mod workload;

pub use budget::LogBudget;
pub use buffer::{BLOCKS_PER_BUDGET, CHUNK_LINES, LogBuffer, LogLines, LogRetention};
pub use filter::{FilterSpec, LevelChoice, LogFilter, MAX_CONTEXT};
pub use line::{
    LineFormat, LineId, LineSource, LogLine, MAX_LINE_BYTES, Severity, classify, strip_controls,
};
pub use order::{LineKey, LogOrder, RowEdit, diff_rows};
pub use pattern::{
    GUARD_SCAN_BYTES, GUARD_SCAN_LINES, HIGHLIGHT_BYTES, LineRanges, MAX_PATTERN_BYTES,
    PatternError, ScanCancel,
};
pub use pods::{
    Freshness, JOB_UID_LABELS, LatestJob, PodSet, WorkloadKind, WorkloadPod, WorkloadTarget,
};
pub use range::LogRange;
pub use search::{LogSearch, SearchMatcher, SearchQuery};
pub use selection::LineSelection;
pub use session::{
    ContainerWait, FailedHop, LogOptions, LogSince, LogSnapshot, LogState, LogSubject, LogTarget,
    MAX_STREAMS, NETWORK_FAILURES, PREVIOUS_NOT_AVAILABLE,
};
pub use workload::{PodSetStatus, Reading, StreamStatus};

pub(crate) use pods::{KubePodSource, latest_cronjob_job, list_workload_pods};
#[cfg(test)]
pub(crate) use session::Output;
pub(crate) use session::{Budgeted, Feed, PodPin, SessionConfig, SessionRead, Tap, feed, run};
pub(crate) use source::{ClientLookup, KubeLogSource, LogError};
pub(crate) use stop::until_stopped;
pub(crate) use stream::RESUME_GAP_NOTICE;
pub(crate) use workload::{RetryReceiver, StreamRetry};
