//! What an export reads of a recording: its rows in pages bounded by rows and by bytes, its
//! pauses, and the log losses that can concern a time range.
// module-tests: export_tests.rs

use std::collections::HashSet;

use rusqlite::{CachedStatement, Row, params};

use super::export::ExportRange;
use super::markers::Missing;
use super::read::{Gap, Reader, StoredEvent, StoredLine};
use super::store::{EventKind, GapReason, RecordingError, RecordingId, SampleRow};

/// The most one page holds. A stored text is at most 64 KiB, so a page stays near the bytes.
pub(super) const PAGE_ROWS: usize = 1024;
pub(super) const PAGE_BYTES: usize = 1024 * 1024;
/// Most losses of each kind named, those nearest the range.
pub(super) const MAX_NAMED: usize = 100;
/// Most streams looked at for a restart, and most rows each look reads. A stream not found to have
/// restarted counts as still losing lines.
const MAX_STREAMS: usize = 500;
const RESTART_ROWS: i64 = 1000;
/// Most loss markers looked at on each side of the range: one container can have any number.
const MAX_MARKERS: usize = 1_000_000;

pub(super) struct Page<T> {
    pub rows: Vec<T>,
    /// The page filled up: ask for the next.
    pub more: bool,
}

/// One kind of row, read page by page in the order of time and then of storing. It continues
/// after the last row read, so any number of rows may share a millisecond.
pub(super) struct Rows<T> {
    sql: &'static str,
    /// Reads a row, and says what its text weighs.
    read: fn(&Row<'_>) -> rusqlite::Result<(T, usize)>,
    /// The time and id of the last row read.
    last: Option<(i64, i64)>,
}

impl Rows<StoredLine> {
    pub(super) fn lines() -> Self {
        Rows {
            sql: "SELECT at_ms, id, pod, container, text, truncated FROM log_lines
                  WHERE recording_id = ?1 AND (at_ms, id) > (?2, ?3) AND at_ms < ?4
                  ORDER BY at_ms, id LIMIT ?5",
            read: |row| {
                let line = StoredLine {
                    at_ms: row.get(0)?,
                    pod: row.get(2)?,
                    container: row.get(3)?,
                    text: row.get(4)?,
                    truncated: row.get(5)?,
                };
                let bytes = line.pod.len() + line.container.len() + line.text.len();
                Ok((line, bytes))
            },
            last: None,
        }
    }
}

impl Rows<StoredEvent> {
    pub(super) fn events() -> Self {
        Rows {
            sql: "SELECT at_ms, id, kind, reason, object_kind, object_name, message, count
                  FROM events
                  WHERE recording_id = ?1 AND (at_ms, id) > (?2, ?3) AND at_ms < ?4
                  ORDER BY at_ms, id LIMIT ?5",
            read: |row| {
                let kind: String = row.get(2)?;
                let event = StoredEvent {
                    at_ms: row.get(0)?,
                    kind: if kind == EventKind::Warning.column() {
                        EventKind::Warning
                    } else {
                        EventKind::Normal
                    },
                    reason: row.get(3)?,
                    object_kind: row.get(4)?,
                    object_name: row.get(5)?,
                    message: row.get(6)?,
                    count: row.get(7)?,
                };
                let names = event.reason.len() + event.object_kind.len() + event.object_name.len();
                let bytes = names + event.message.len();
                Ok((event, bytes))
            },
            last: None,
        }
    }
}

impl Rows<SampleRow> {
    pub(super) fn samples() -> Self {
        Rows {
            sql: "SELECT at_ms, id, pod, cpu_millicores, memory_bytes FROM metric_samples
                  WHERE recording_id = ?1 AND (at_ms, id) > (?2, ?3) AND at_ms < ?4
                  ORDER BY at_ms, id LIMIT ?5",
            read: |row| {
                let sample = SampleRow {
                    at_ms: row.get(0)?,
                    pod: row.get(2)?,
                    cpu_millicores: row.get(3)?,
                    memory_bytes: row.get(4)?,
                };
                let bytes = sample.pod.len();
                Ok((sample, bytes))
            },
            last: None,
        }
    }
}

impl<T> Rows<T> {
    pub(super) fn next(
        &mut self,
        reader: &Reader,
        id: RecordingId,
        range: ExportRange,
    ) -> Result<Page<T>, RecordingError> {
        // Ids start at 1, so the first page takes everything at the range's first millisecond.
        let (at, after) = self.last.unwrap_or((range.from_ms, 0));
        let mut statement = reader.conn.prepare_cached(self.sql)?;
        let mut found = statement.query(params![id.0, at, after, range.to_ms, PAGE_ROWS as i64])?;
        let (mut rows, mut bytes) = (Vec::new(), 0);
        // A page over its bytes ends early, and the next goes on after its last row.
        while bytes < PAGE_BYTES
            && let Some(row) = found.next()?
        {
            let (read, weight) = (self.read)(row)?;
            self.last = Some((row.get(0)?, row.get(1)?));
            rows.push(read);
            bytes += weight;
        }
        drop(found);
        note_work(&statement);
        let more = rows.len() == PAGE_ROWS || bytes >= PAGE_BYTES;
        Ok(Page { rows, more })
    }
}

/// Whether a loss marker is of lines the full recording had no room for. Its stream was not
/// closed: it stores lines again as soon as there is room.
pub(super) fn is_full_marker(text: &str) -> bool {
    text.ends_with("while the recording was full")
}

/// A log stream that lost lines, and when that was noticed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct StreamLoss {
    pub pod: String,
    pub container: String,
    pub at_ms: i64,
}

/// Failed containers' logs that are not in the recording, and when that was noticed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct MissingLog {
    /// The pod of a log that could not be read, or what is recorded for those left out.
    pub object_kind: String,
    pub object_name: String,
    pub at_ms: i64,
    pub what: Missing,
}

/// Log losses that can have cost lines of a range though no marker in it says so. A loss is
/// marked when it is noticed, which can be long after the time of the lines it took.
#[derive(Debug, Default)]
pub(super) struct Losses {
    /// When lines were lost because the recording was full, once for all its streams: the latest
    /// before the range that no stored line of its stream followed, and the first after it.
    pub full_before: Option<i64>,
    pub full_after: Option<i64>,
    /// Streams that lost lines before the range and are not known to have restarted before it.
    pub before: Vec<StreamLoss>,
    /// The first loss of each stream noticed after the range.
    pub after: Vec<StreamLoss>,
    /// Failed containers' logs, noticed in the range or after it.
    pub unread: Vec<MissingLog>,
    /// Loss markers in the range by now, at most [`MAX_MARKERS`].
    pub inside: u64,
    /// There can be more than are here: more than [`MAX_NAMED`] of a kind, or more markers than
    /// are looked at.
    pub more: bool,
}

impl Reader {
    /// The pauses that overlap `range`, oldest first. The store keeps few per recording.
    pub(super) fn pauses(
        &self,
        id: RecordingId,
        range: ExportRange,
    ) -> Result<Vec<Gap>, RecordingError> {
        let pauses = self
            .conn
            .prepare_cached(
                "SELECT from_ms, to_ms, reason FROM gaps
                 WHERE recording_id = ?1 AND from_ms < ?3 AND (to_ms IS NULL OR to_ms > ?2)
                 ORDER BY from_ms, id",
            )?
            .query_map(params![id.0, range.from_ms, range.to_ms], |row| {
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
        Ok(pauses)
    }

    /// The losses that can concern `range` and are not marked in its own lines, or `None` once
    /// `cancelled`. Only for a store of [`super::schema::LOSSES_VERSION`] or later: without its indexes
    /// this would read the whole recording.
    pub(super) fn losses(
        &self,
        id: RecordingId,
        range: ExportRange,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Option<Losses>, RecordingError> {
        let mut losses = Losses::default();
        if !self.losses_before(id, range.from_ms, &mut losses, cancelled)?
            || !self.losses_after(id, range.to_ms, &mut losses, cancelled)?
        {
            return Ok(None);
        }
        let mut statement = self.conn.prepare_cached(
            "SELECT COUNT(*) FROM (SELECT 1 FROM log_lines
             WHERE recording_id = ?1 AND at_ms >= ?2 AND at_ms < ?3 AND truncated = 1 LIMIT ?4)",
        )?;
        let inside: i64 = statement.query_row(
            params![id.0, range.from_ms, range.to_ms, MAX_MARKERS as i64],
            |row| row.get(0),
        )?;
        note_work(&statement);
        losses.inside = inside.max(0) as u64;

        // Literal conditions, as the partial indexes have them (`schema::LOSSES`).
        let mut statement = self.conn.prepare_cached(
            "SELECT object_kind, object_name, at_ms, message FROM events
             WHERE recording_id = ?1 AND at_ms >= ?2 AND reason = 'FailedLogsMissing'
             ORDER BY at_ms, id LIMIT ?3",
        )?;
        losses.unread = statement
            .query_map(params![id.0, range.from_ms, MAX_NAMED as i64 + 1], |row| {
                Ok(MissingLog {
                    object_kind: row.get(0)?,
                    object_name: row.get(1)?,
                    at_ms: row.get(2)?,
                    what: Missing::read(&row.get::<_, String>(3)?),
                })
            })?
            .collect::<Result<_, _>>()?;
        note_work(&statement);
        losses.more |= losses.unread.len() > MAX_NAMED;
        losses.unread.truncate(MAX_NAMED);
        Ok(Some(losses))
    }

    fn losses_before(
        &self,
        id: RecordingId,
        from_ms: i64,
        losses: &mut Losses,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<bool, RecordingError> {
        let mut statement = self.conn.prepare_cached(
            "SELECT id, pod, container, at_ms, text FROM log_lines
             WHERE recording_id = ?1 AND at_ms < ?2 AND truncated = 1
             ORDER BY at_ms DESC, id DESC LIMIT ?3",
        )?;
        let mut rows = statement.query(params![id.0, from_ms, MAX_MARKERS as i64 + 1])?;
        // The latest of each stream: an earlier one was ended by the restart before it.
        let mut seen = HashSet::new();
        let mut looked_at = 0;
        while let Some(row) = rows.next()? {
            if cancelled() {
                return Ok(false);
            }
            looked_at += 1;
            if looked_at > MAX_MARKERS {
                losses.more = true;
                break;
            }
            let marker: i64 = row.get(0)?;
            let loss = StreamLoss {
                pod: row.get(1)?,
                container: row.get(2)?,
                at_ms: row.get(3)?,
            };
            if !seen.insert((loss.pod.clone(), loss.container.clone())) {
                continue;
            }
            let full = is_full_marker(&row.get::<_, String>(4)?);
            if (!full && losses.before.len() == MAX_NAMED) || seen.len() > MAX_STREAMS {
                losses.more = true;
                break;
            }
            if full && losses.full_before.is_some() {
                continue;
            }
            if !self.stored_again(id, &loss, marker, from_ms)? {
                if full {
                    losses.full_before = Some(loss.at_ms);
                } else {
                    losses.before.push(loss);
                }
            }
        }
        drop(rows);
        note_work(&statement);
        Ok(true)
    }

    /// Whether the stream of the loss marked by row `marker` stored a line again before
    /// `from_ms`: it restarted, or the recording had room again.
    fn stored_again(
        &self,
        id: RecordingId,
        loss: &StreamLoss,
        marker: i64,
        from_ms: i64,
    ) -> Result<bool, RecordingError> {
        let mut statement = self.conn.prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM
                 (SELECT id, pod, container, truncated FROM log_lines
                  WHERE recording_id = ?1 AND at_ms >= ?2 AND at_ms < ?3
                  ORDER BY at_ms, id LIMIT ?4)
             WHERE id > ?5 AND pod = ?6 AND container = ?7 AND truncated = 0)",
        )?;
        let found = statement.query_row(
            params![
                id.0,
                loss.at_ms,
                from_ms,
                RESTART_ROWS,
                marker,
                loss.pod,
                loss.container
            ],
            |row| row.get(0),
        )?;
        note_work(&statement);
        Ok(found)
    }

    fn losses_after(
        &self,
        id: RecordingId,
        to_ms: i64,
        losses: &mut Losses,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<bool, RecordingError> {
        let mut statement = self.conn.prepare_cached(
            "SELECT pod, container, at_ms, text FROM log_lines
             WHERE recording_id = ?1 AND at_ms >= ?2 AND truncated = 1
             ORDER BY at_ms, id LIMIT ?3",
        )?;
        let mut rows = statement.query(params![id.0, to_ms, MAX_MARKERS as i64 + 1])?;
        let mut seen = HashSet::new();
        let mut looked_at = 0;
        while let Some(row) = rows.next()? {
            if cancelled() {
                return Ok(false);
            }
            looked_at += 1;
            if looked_at > MAX_MARKERS {
                losses.more = true;
                break;
            }
            let loss = StreamLoss {
                pod: row.get(0)?,
                container: row.get(1)?,
                at_ms: row.get(2)?,
            };
            if is_full_marker(&row.get::<_, String>(3)?) {
                losses.full_after.get_or_insert(loss.at_ms);
                continue;
            }
            if !seen.insert((loss.pod.clone(), loss.container.clone())) {
                continue;
            }
            if losses.after.len() == MAX_NAMED {
                losses.more = true;
                break;
            }
            losses.after.push(loss);
        }
        drop(rows);
        note_work(&statement);
        Ok(true)
    }
}

/// Counts what a statement did, so a test can tell a read that grows with the recording.
#[cfg(not(test))]
fn note_work(_: &CachedStatement<'_>) {}

#[cfg(test)]
fn note_work(statement: &CachedStatement<'_>) {
    let steps = statement.reset_status(rusqlite::StatementStatus::VmStep);
    WORK.with(|work| work.set(work.get() + i64::from(steps)));
}

#[cfg(test)]
thread_local! {
    /// The virtual machine steps of the statements above, which grow with the rows they visit.
    pub(super) static WORK: std::cell::Cell<i64> = const { std::cell::Cell::new(0) };
}
