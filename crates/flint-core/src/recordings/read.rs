//! Reading a recording back: its rows in time order, as a timeline or an export takes them.
// module-tests: store_tests.rs

use rusqlite::params;

use super::store::{
    EventKind, GapReason, RecordingError, RecordingId, RecordingTarget, SampleRow, Store,
};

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

/// Most recordings one listing returns.
pub const MAX_LISTED: usize = 1_000;

/// A recording as a list shows it: what it follows, where, and when.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordingSummary {
    pub id: RecordingId,
    /// The stored connection it was made on: a context re-pointed elsewhere is another one.
    pub cluster: i64,
    /// The kubeconfig context it was started on, as last enabled.
    pub context: String,
    pub namespace: String,
    pub target: RecordingTarget,
    pub started_ms: i64,
    /// `None` while it is still recording.
    pub ended_ms: Option<i64>,
    pub starred: bool,
    /// Waiting on a sign-in or a connection: it has an open gap.
    pub paused: bool,
    pub bytes: u64,
}

impl Store {
    /// Every recording, newest first, at most [`MAX_LISTED`]. Reads only.
    pub fn recordings(&self) -> Result<Vec<RecordingSummary>, RecordingError> {
        let listed = self
            .conn
            .prepare_cached(
                "SELECT r.id, c.context, r.namespace, r.target_kind, r.workload_kind, r.target,
                        r.started_ms, r.ended_ms, r.starred, r.bytes,
                        EXISTS (SELECT 1 FROM gaps g WHERE g.recording_id = r.id AND g.to_ms IS NULL),
                        r.cluster_id
                 FROM recordings r JOIN clusters c ON c.id = r.cluster_id
                 ORDER BY r.started_ms DESC, r.id DESC LIMIT ?1",
            )?
            .query_map([MAX_LISTED as i64], |row| {
                let kind: String = row.get(3)?;
                let workload_kind: String = row.get(4)?;
                let name: String = row.get(5)?;
                let target = match kind.as_str() {
                    "workload" => RecordingTarget::Workload {
                        kind: workload_kind,
                        name,
                    },
                    "selector" => RecordingTarget::Selector { selector: name },
                    _ => RecordingTarget::Pod { name },
                };
                Ok(RecordingSummary {
                    id: RecordingId(row.get(0)?),
                    cluster: row.get(11)?,
                    context: row.get(1)?,
                    namespace: row.get(2)?,
                    target,
                    started_ms: row.get(6)?,
                    ended_ms: row.get(7)?,
                    starred: row.get(8)?,
                    bytes: row.get::<_, i64>(9)?.max(0) as u64,
                    paused: row.get(10)?,
                })
            })?
            .collect::<Result<_, _>>()?;
        Ok(listed)
    }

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

#[cfg(test)]
mod tests {
    use super::super::identity::ConnectionIdentity;
    use super::super::store::Retention;
    use super::*;

    #[test]
    fn recordings_lists_newest_first_with_their_targets() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path(), Retention::default()).unwrap();
        let identity = ConnectionIdentity::for_tests(1);
        assert!(store.recordings().unwrap().is_empty());
        store.set_enabled(&identity, "dev", true, 0).unwrap();
        let web = RecordingTarget::Workload {
            kind: "Deployment".into(),
            name: "web".into(),
        };
        let old = store.start(&identity, "shop", &web, 10).unwrap();
        store.stop(old, 20).unwrap();
        let selector = RecordingTarget::Selector {
            selector: "app=db".into(),
        };
        let new = store.start(&identity, "data", &selector, 30).unwrap();
        let listed = store.recordings().unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].id, new);
        assert_eq!(listed[0].target, selector);
        assert_eq!(listed[0].namespace, "data");
        assert_eq!(listed[0].ended_ms, None);
        assert_eq!(listed[1].id, old);
        assert_eq!(listed[1].context, "dev");
        assert_eq!(listed[1].target, web);
        assert_eq!((listed[1].started_ms, listed[1].ended_ms), (10, Some(20)));
        assert!(!listed[1].starred && !listed[1].paused);
        assert_eq!(listed[0].cluster, listed[1].cluster);
    }
}
