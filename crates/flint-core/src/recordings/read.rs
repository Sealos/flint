//! Reading a recording back: its rows in time order, as a timeline or an export takes them.
// module-tests: store_tests.rs

use rusqlite::params;

use super::store::{EventKind, GapReason, RecordingError, RecordingId, SampleRow, Store};

/// A stored log line. Its text is stored redacted, or is a gap marker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredLine {
    pub at_ms: i64,
    pub pod: String,
    pub container: String,
    pub text: String,
    pub truncated: bool,
}

/// A stored Kubernetes event. Its message is stored redacted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredEvent {
    pub at_ms: i64,
    pub kind: EventKind,
    pub reason: String,
    pub object_kind: String,
    pub object_name: String,
    pub message: String,
    pub count: i64,
}

/// A time a recording has no data for. `to_ms` is `None` while it is still open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Gap {
    pub from_ms: i64,
    pub to_ms: Option<i64>,
    pub reason: GapReason,
}

/// What a recording holds between two times, oldest first.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Contents {
    pub lines: Vec<StoredLine>,
    pub events: Vec<StoredEvent>,
    pub samples: Vec<SampleRow>,
    pub gaps: Vec<Gap>,
}

/// Most rows of each kind one read returns.
pub const MAX_READ_ROWS: usize = 5_000;

impl Store {
    /// At most `limit` rows (and never more than [`MAX_READ_ROWS`]) of each kind of `id`, from `from_ms` up to but not including
    /// `to_ms`, oldest first, and the gaps that overlap that time.
    pub fn contents(
        &self,
        id: RecordingId,
        from_ms: i64,
        to_ms: i64,
        limit: usize,
    ) -> Result<Contents, RecordingError> {
        self.info(id)?;
        let limit = i64::try_from(limit.min(MAX_READ_ROWS)).unwrap_or(0);
        let range = params![id.0, from_ms, to_ms, limit];
        let lines = self
            .conn
            .prepare_cached(
                "SELECT at_ms, pod, container, text, truncated FROM log_lines
                 WHERE recording_id = ?1 AND at_ms >= ?2 AND at_ms < ?3
                 ORDER BY at_ms, id LIMIT ?4",
            )?
            .query_map(range, |row| {
                Ok(StoredLine {
                    at_ms: row.get(0)?,
                    pod: row.get(1)?,
                    container: row.get(2)?,
                    text: row.get(3)?,
                    truncated: row.get(4)?,
                })
            })?
            .collect::<Result<_, _>>()?;
        let events = self
            .conn
            .prepare_cached(
                "SELECT at_ms, kind, reason, object_kind, object_name, message, count FROM events
                 WHERE recording_id = ?1 AND at_ms >= ?2 AND at_ms < ?3
                 ORDER BY at_ms, id LIMIT ?4",
            )?
            .query_map(range, |row| {
                let kind: String = row.get(1)?;
                Ok(StoredEvent {
                    at_ms: row.get(0)?,
                    kind: if kind == EventKind::Warning.column() {
                        EventKind::Warning
                    } else {
                        EventKind::Normal
                    },
                    reason: row.get(2)?,
                    object_kind: row.get(3)?,
                    object_name: row.get(4)?,
                    message: row.get(5)?,
                    count: row.get(6)?,
                })
            })?
            .collect::<Result<_, _>>()?;
        let samples = self
            .conn
            .prepare_cached(
                "SELECT at_ms, pod, cpu_millicores, memory_bytes FROM metric_samples
                 WHERE recording_id = ?1 AND at_ms >= ?2 AND at_ms < ?3
                 ORDER BY at_ms, id LIMIT ?4",
            )?
            .query_map(range, |row| {
                Ok(SampleRow {
                    at_ms: row.get(0)?,
                    pod: row.get(1)?,
                    cpu_millicores: row.get(2)?,
                    memory_bytes: row.get(3)?,
                })
            })?
            .collect::<Result<_, _>>()?;
        let gaps = self
            .conn
            .prepare_cached(
                "SELECT from_ms, to_ms, reason FROM gaps
                 WHERE recording_id = ?1 AND from_ms < ?3 AND (to_ms IS NULL OR to_ms >= ?2)
                 ORDER BY from_ms, id LIMIT ?4",
            )?
            .query_map(range, |row| {
                let reason: String = row.get(2)?;
                Ok(Gap {
                    from_ms: row.get(0)?,
                    to_ms: row.get(1)?,
                    reason: if reason == GapReason::SignInNeeded.column() {
                        GapReason::SignInNeeded
                    } else {
                        GapReason::Disconnected
                    },
                })
            })?
            .collect::<Result<_, _>>()?;
        Ok(Contents {
            lines,
            events,
            samples,
            gaps,
        })
    }
}
