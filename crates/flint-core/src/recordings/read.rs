//! Reading a recording back: its rows in time order, as a timeline or an export takes them.
// module-tests: store_tests.rs

use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags, OptionalExtension as _, params};

use super::identity::ConnectionIdentity;
use super::schema;
use super::store::{
    DATABASE_FILE, EventKind, GapReason, OWNERS_DIR, Probe, RecordingError, RecordingId,
    RecordingTarget, SampleRow, Store, abandoned,
};
use super::uncaptured::{ReadWhole, Uncaptured, read_whole, uncaptured};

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
    /// The server it was made on, when that is certain: it runs in this app, or its context is
    /// connected now with exactly what it was recorded with. Never stored, so a recording listed
    /// from the file alone has none.
    pub server: Option<String>,
    /// While it runs in this app, the uid of the object it is bound to, once known. Never
    /// stored. `None` for a recording that follows a name rather than one object.
    pub object: Option<String>,
    /// Interrupted: the Flint that recorded it went (it crashed or was force-quit) without
    /// ending it. Still open in the file until a writer opens, which ends it at the last it
    /// stored and keeps it marked. Nothing records it any more, and it may be deleted. False
    /// whenever that can't be told, as on a store an older build wrote.
    pub abandoned: bool,
    /// What it did not capture.
    pub uncaptured: Uncaptured,
}

impl RecordingSummary {
    /// Whether it records now: still open, and its Flint still running.
    pub fn running(&self) -> bool {
        self.ended_ms.is_none() && !self.abandoned
    }

    /// Whether it still runs but stores nothing more: starred, and at its size limit.
    pub fn full(&self) -> bool {
        self.running() && self.uncaptured.full_ms.is_some()
    }
}

impl Store {
    /// Every recording, newest first, at most [`MAX_LISTED`]. Reads only.
    pub fn recordings(&self) -> Result<Vec<RecordingSummary>, RecordingError> {
        let mut listed = recordings(&self.conn, Some(&self.owners_dir), schema::VERSION, None)?;
        self.add_deferred_drops(&mut listed);
        Ok(listed)
    }

    /// At most `limit` rows (and never more than [`MAX_READ_ROWS`]) of each kind of `id`, from
    /// `from_ms` up to but not including `to_ms`, oldest first, and the gaps that overlap that time.
    pub fn contents(
        &self,
        id: RecordingId,
        from_ms: i64,
        to_ms: i64,
        limit: usize,
    ) -> Result<Contents, RecordingError> {
        contents(&self.conn, id, from_ms, to_ms, limit)
    }

    /// Answers a [`Query`]. Reads only.
    pub fn query(&self, query: Query) -> Result<Answer, RecordingError> {
        let live = match query {
            Query::ReadWhole { id, .. } => self.knows_checks(id)?,
            _ => false,
        };
        let owners = Some(self.owners_dir.as_path());
        let mut found = answer(&self.conn, query, owners, schema::VERSION, live)?;
        if let Answer::List(listed) = &mut found {
            self.add_deferred_drops(listed);
        }
        Ok(found)
    }

    /// Names, in `answer`'s list, the server of every recording made on one of `connections`.
    pub(crate) fn name_servers(
        &self,
        answer: &mut Answer,
        connections: &[(ConnectionIdentity, String)],
    ) -> Result<(), RecordingError> {
        name_servers(&self.conn, answer, connections)
    }
}

/// A read-only connection to [`DATABASE_FILE`], for a process that does not own the store: it
/// never writes, so it never ends or changes what another process records.
pub struct Reader {
    pub(super) conn: Connection,
    /// The writers' lock files, when the store names its recordings' writers: a list tells
    /// which a gone Flint left open, looking only.
    owners: Option<PathBuf>,
    /// The store's schema version: an older one says less of its recordings.
    pub(super) version: i64,
}

impl Reader {
    /// Opens the store in `dir` for reading. `None` when there is none yet, or it was never set
    /// up; a store of another schema is refused.
    pub fn open(dir: &Path) -> Result<Option<Self>, RecordingError> {
        // The directory resolved as the writer resolves it: the file itself is never followed.
        let dir = match std::fs::canonicalize(dir) {
            Ok(dir) => dir,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let path = dir.join(DATABASE_FILE);
        match std::fs::symlink_metadata(&path) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        }
        let conn = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        conn.busy_timeout(READ_BUSY_TIMEOUT)?;
        let version: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        match version {
            0 => Ok(None),
            // An older version reads the same: later steps add only what writers keep, and the
            // first writer to open it brings it up to date.
            v if (1..=schema::VERSION).contains(&v) => Ok(Some(Reader {
                conn,
                owners: (v >= schema::OWNERS_VERSION).then(|| dir.join(OWNERS_DIR)),
                version: v,
            })),
            v => Err(RecordingError::UnknownSchema(v)),
        }
    }

    /// One recording, however many newer ones there are.
    pub(super) fn recording(&self, id: RecordingId) -> Result<RecordingSummary, RecordingError> {
        recordings(&self.conn, self.owners.as_deref(), self.version, Some(id))?
            .pop()
            .ok_or(RecordingError::UnknownRecording)
    }

    /// Answers a [`Query`].
    pub fn query(&self, query: Query) -> Result<Answer, RecordingError> {
        // Of a recording another process runs, how its last checks went is not known here.
        answer(
            &self.conn,
            query,
            self.owners.as_deref(),
            self.version,
            false,
        )
    }

    /// [`Store::name_servers`].
    pub(crate) fn name_servers(
        &self,
        answer: &mut Answer,
        connections: &[(ConnectionIdentity, String)],
    ) -> Result<(), RecordingError> {
        name_servers(&self.conn, answer, connections)
    }
}

/// A question a timeline or a list asks of the store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Query {
    /// [`Store::recordings`].
    List,
    /// [`Store::contents`].
    Contents {
        id: RecordingId,
        from_ms: i64,
        to_ms: i64,
        limit: usize,
    },
    /// Events and gaps for a timeline. Usage comes separately, as summed slots.
    Timeline {
        id: RecordingId,
        from_ms: i64,
        to_ms: i64,
        include_lines: bool,
    },
    /// Newest lines inserted after the last row id, returned in timestamp order.
    Tail {
        id: RecordingId,
        from_ms: i64,
        to_ms: i64,
        after: Option<i64>,
    },
    /// The newest `limit` lines from `from_ms` up to but not including `before_ms`, returned
    /// oldest first: the lines leading up to a moment.
    LinesBefore {
        id: RecordingId,
        from_ms: i64,
        before_ms: i64,
        limit: usize,
    },
    /// The pods' usage summed per slot of `slot_ms` from `from_ms` up to `to_ms`, each pod
    /// counted with its highest sample in the slot.
    Usage {
        id: RecordingId,
        from_ms: i64,
        to_ms: i64,
        slot_ms: i64,
    },
    /// The first and last time anything of the recording was stored, a pause's ends included:
    /// what an interrupted recording's timeline spans.
    Bounds { id: RecordingId },
    /// Whether events and usage were read over the whole time from `from_ms` to `to_ms`: only
    /// then does finding none mean there were none.
    ReadWhole {
        id: RecordingId,
        from_ms: i64,
        to_ms: i64,
    },
}

/// What a [`Query`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    List(Vec<RecordingSummary>),
    Contents(Contents),
    Lines(Vec<StoredLine>),
    Tail {
        lines: Vec<StoredLine>,
        last: Option<i64>,
    },
    Usage(Vec<UsageSlot>),
    Bounds(Option<(i64, i64)>),
    ReadWhole(ReadWhole),
}

impl Answer {
    /// What a query finds in a store that was never made: no recordings, and none to read.
    pub fn without_store(query: &Query) -> Result<Answer, RecordingError> {
        match query {
            Query::List => Ok(Answer::List(Vec::new())),
            _ => Err(RecordingError::UnknownRecording),
        }
    }
}

/// The summed usage of one slot: `slot` counts slots from the query's start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsageSlot {
    pub slot: i64,
    pub cpu_millicores: i64,
    pub memory_bytes: i64,
}

/// Most slots one usage read returns.
pub const MAX_USAGE_SLOTS: usize = 10_000;

const READ_BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// `owners` is the writers' lock files, to tell which open recordings a gone Flint left; `None`
/// where they can't be told. `version` is the store's schema version, and `live` whether the asker
/// knows how the last checks of the running recording asked about went.
fn answer(
    conn: &Connection,
    query: Query,
    owners: Option<&Path>,
    version: i64,
    live: bool,
) -> Result<Answer, RecordingError> {
    Ok(match query {
        Query::List => Answer::List(recordings(conn, owners, version, None)?),
        Query::Contents {
            id,
            from_ms,
            to_ms,
            limit,
        } => Answer::Contents(contents(conn, id, from_ms, to_ms, limit)?),
        Query::Timeline {
            id,
            from_ms,
            to_ms,
            include_lines,
        } => Answer::Contents(read_contents(
            conn,
            id,
            from_ms,
            to_ms,
            MAX_READ_ROWS,
            ReadKind::Timeline { include_lines },
        )?),
        Query::Tail {
            id,
            from_ms,
            to_ms,
            after,
        } => tail(conn, id, from_ms, to_ms, after)?,
        Query::LinesBefore {
            id,
            from_ms,
            before_ms,
            limit,
        } => Answer::Lines(lines_before(conn, id, from_ms, before_ms, limit)?),
        Query::Usage {
            id,
            from_ms,
            to_ms,
            slot_ms,
        } => Answer::Usage(usage(conn, id, from_ms, to_ms, slot_ms)?),
        Query::Bounds { id } => Answer::Bounds(bounds(conn, id)?),
        Query::ReadWhole { id, .. } if version < schema::UNCAPTURED_VERSION => {
            known(conn, id)?;
            Answer::ReadWhole(ReadWhole::default())
        }
        Query::ReadWhole { id, from_ms, to_ms } => {
            known(conn, id)?;
            Answer::ReadWhole(read_whole(conn, id, (from_ms, to_ms), live)?)
        }
    })
}

/// Refuses a recording the store does not hold.
fn known(conn: &Connection, id: RecordingId) -> Result<(), RecordingError> {
    let found: bool = conn
        .prepare_cached("SELECT EXISTS (SELECT 1 FROM recordings WHERE id = ?1)")?
        .query_row([id.0], |row| row.get(0))?;
    if found {
        Ok(())
    } else {
        Err(RecordingError::UnknownRecording)
    }
}

fn tail(
    conn: &Connection,
    id: RecordingId,
    from_ms: i64,
    to_ms: i64,
    after: Option<i64>,
) -> Result<Answer, RecordingError> {
    known(conn, id)?;
    let Some(after) = after else {
        // The first read: the newest lines of the window, but only those stored before the
        // first line at or beyond `to_ms`, so `last` never passes a line the window has not
        // reached (the same rule as a delta). The subquery is a short range on the time index.
        let mut statement = conn.prepare_cached(
            "SELECT at_ms, pod, container, text, truncated, id FROM log_lines
             WHERE recording_id = ?1 AND at_ms >= ?2 AND at_ms < ?3
               AND id < COALESCE((SELECT MIN(id) FROM log_lines
                                  WHERE recording_id = ?1 AND at_ms >= ?3), 9223372036854775807)
             ORDER BY at_ms DESC, id DESC LIMIT ?4",
        )?;
        let mut rows = statement.query(params![id.0, from_ms, to_ms, MAX_READ_ROWS as i64])?;
        let mut lines = Vec::new();
        let mut last = None;
        while let Some(row) = rows.next()? {
            last = last.max(Some(row.get::<_, i64>(5)?));
            lines.push(stored_line(row)?);
        }
        lines.reverse();
        return Ok(Answer::Tail { lines, last });
    };
    // A delta seeks by INTEGER PRIMARY KEY, so it never scans the recording, and walks
    // insertion order. It stops at the first line at or beyond `to_ms`: `last` then never
    // passes a line the window has not reached, and a later read returns it exactly once.
    let mut statement = conn.prepare_cached(
        "SELECT at_ms, pod, container, text, truncated, id FROM log_lines NOT INDEXED
         WHERE recording_id = ?1 AND at_ms >= ?2 AND id > ?3
         ORDER BY id ASC LIMIT ?4",
    )?;
    let mut rows = statement.query(params![id.0, from_ms, after, MAX_READ_ROWS as i64])?;
    let mut lines = Vec::new();
    let mut last = None;
    while let Some(row) = rows.next()? {
        if row.get::<_, i64>(0)? >= to_ms {
            break;
        }
        last = Some(row.get::<_, i64>(5)?);
        lines.push(stored_line(row)?);
    }
    lines.sort_by_key(|line| line.at_ms);
    Ok(Answer::Tail { lines, last })
}

fn stored_line(row: &rusqlite::Row<'_>) -> rusqlite::Result<StoredLine> {
    Ok(StoredLine {
        at_ms: row.get(0)?,
        pod: row.get(1)?,
        container: row.get(2)?,
        text: row.get(3)?,
        truncated: row.get(4)?,
    })
}

fn lines_before(
    conn: &Connection,
    id: RecordingId,
    from_ms: i64,
    before_ms: i64,
    limit: usize,
) -> Result<Vec<StoredLine>, RecordingError> {
    known(conn, id)?;
    let limit = i64::try_from(limit.min(MAX_READ_ROWS)).unwrap_or(0);
    let mut lines: Vec<StoredLine> = conn
        .prepare_cached(
            "SELECT at_ms, pod, container, text, truncated FROM log_lines
             WHERE recording_id = ?1 AND at_ms >= ?2 AND at_ms < ?3
             ORDER BY at_ms DESC, id DESC LIMIT ?4",
        )?
        .query_map(params![id.0, from_ms, before_ms, limit], stored_line)?
        .collect::<Result<_, _>>()?;
    lines.reverse();
    Ok(lines)
}

fn usage(
    conn: &Connection,
    id: RecordingId,
    from_ms: i64,
    to_ms: i64,
    slot_ms: i64,
) -> Result<Vec<UsageSlot>, RecordingError> {
    known(conn, id)?;
    let slot_ms = slot_ms.max(1);
    let slots = conn
        .prepare_cached(
            "SELECT slot, SUM(cpu), SUM(memory) FROM (
                 SELECT (at_ms - ?2) / ?4 AS slot, pod,
                        MAX(cpu_millicores) AS cpu, MAX(memory_bytes) AS memory
                 FROM metric_samples
                 WHERE recording_id = ?1 AND at_ms >= ?2 AND at_ms < ?3
                 GROUP BY slot, pod)
             GROUP BY slot ORDER BY slot LIMIT ?5",
        )?
        .query_map(
            params![id.0, from_ms, to_ms, slot_ms, MAX_USAGE_SLOTS as i64],
            |row| {
                Ok(UsageSlot {
                    slot: row.get(0)?,
                    cpu_millicores: row.get(1)?,
                    memory_bytes: row.get(2)?,
                })
            },
        )?
        .collect::<Result<_, _>>()?;
    Ok(slots)
}

// SQLite can seek to an index endpoint for a single MIN or MAX per SELECT.
// Gap ends have no time index, but the writer caps each recording at MAX_GAPS.
const BOUNDS: &str = "SELECT MIN(endpoint), MAX(endpoint) FROM (
    SELECT MIN(at_ms) AS endpoint FROM log_lines WHERE recording_id = ?1
    UNION ALL SELECT MAX(at_ms) FROM log_lines WHERE recording_id = ?1
    UNION ALL SELECT MIN(at_ms) FROM events WHERE recording_id = ?1
    UNION ALL SELECT MAX(at_ms) FROM events WHERE recording_id = ?1
    UNION ALL SELECT MIN(at_ms) FROM metric_samples WHERE recording_id = ?1
    UNION ALL SELECT MAX(at_ms) FROM metric_samples WHERE recording_id = ?1
    UNION ALL SELECT MIN(from_ms) FROM gaps WHERE recording_id = ?1
    UNION ALL SELECT MAX(from_ms) FROM gaps WHERE recording_id = ?1
    UNION ALL SELECT MIN(to_ms) FROM gaps WHERE recording_id = ?1
    UNION ALL SELECT MAX(to_ms) FROM gaps WHERE recording_id = ?1)";

fn bounds(conn: &Connection, id: RecordingId) -> Result<Option<(i64, i64)>, RecordingError> {
    known(conn, id)?;
    let (first, last): (Option<i64>, Option<i64>) = conn
        .prepare_cached(BOUNDS)?
        .query_row([id.0], |row| Ok((row.get(0)?, row.get(1)?)))?;
    Ok(first.zip(last))
}

/// Names, in `answer`'s list, the server of every recording made on one of `connections`: an
/// identity covers the whole definition, its server included. Any other is left unnamed.
fn name_servers(
    conn: &Connection,
    answer: &mut Answer,
    connections: &[(ConnectionIdentity, String)],
) -> Result<(), RecordingError> {
    let Answer::List(listed) = answer else {
        return Ok(());
    };
    for (identity, server) in connections {
        let cluster: Option<i64> = conn
            .prepare_cached("SELECT id FROM clusters WHERE identity = ?1")?
            .query_row([identity.as_bytes()], |row| row.get(0))
            .optional()?;
        for summary in listed.iter_mut().filter(|s| Some(s.cluster) == cluster) {
            summary.server = Some(server.clone());
        }
    }
    Ok(())
}

/// Every recording, or `only` one, newest first, at most [`MAX_LISTED`]: running and starred ones
/// before any other. Reads only.
fn recordings(
    conn: &Connection,
    owners: Option<&Path>,
    version: i64,
    only: Option<RecordingId>,
) -> Result<Vec<RecordingSummary>, RecordingError> {
    let interrupted = if version >= schema::INTERRUPTED_VERSION {
        "r.interrupted"
    } else {
        "0"
    };
    let mut listed: Vec<RecordingSummary> = conn
        .prepare_cached(&format!(
            "SELECT r.id, c.context, r.namespace, r.target_kind, r.workload_kind, r.target,
                    r.started_ms, r.ended_ms, r.starred, r.bytes,
                    EXISTS (SELECT 1 FROM gaps g WHERE g.recording_id = r.id AND g.to_ms IS NULL),
                    r.cluster_id, {interrupted}
             FROM recordings r JOIN clusters c ON c.id = r.cluster_id
             WHERE ?2 IS NULL OR r.id = ?2
             ORDER BY r.ended_ms IS NULL DESC, r.starred DESC, r.started_ms DESC, r.id DESC
             LIMIT ?1"
        ))?
        .query_map(params![MAX_LISTED as i64, only.map(|id| id.0)], |row| {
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
                server: None,
                object: None,
                abandoned: row.get(12)?,
                uncaptured: Uncaptured::default(),
            })
        })?
        .collect::<Result<_, _>>()?;
    // Past the limit it is ended, unstarred ones that are left out; those listed are by time.
    listed.sort_by_key(|s| std::cmp::Reverse((s.started_ms, s.id)));
    for summary in &mut listed {
        summary.uncaptured = uncaptured(conn, summary.id, version)?;
    }
    // Looking only: a list never removes a gone writer's file. One that can't be read leaves
    // every recording as it is listed, never deletable.
    let abandoned = match owners {
        Some(owners) if listed.iter().any(|s| s.ended_ms.is_none()) => {
            abandoned(conn, owners, Probe::Look).unwrap_or_else(|error| {
                tracing::debug!(%error, "which recordings a gone Flint left could not be told");
                Default::default()
            })
        }
        _ => Default::default(),
    };
    for summary in &mut listed {
        summary.abandoned |= summary.ended_ms.is_none() && abandoned.contains(&summary.id.0);
    }
    Ok(listed)
}

/// At most `limit` rows (and never more than [`MAX_READ_ROWS`]) of each kind of `id`, from `from_ms` up to but not including
/// `to_ms`, oldest first, and the gaps that overlap that time.
fn contents(
    conn: &Connection,
    id: RecordingId,
    from_ms: i64,
    to_ms: i64,
    limit: usize,
) -> Result<Contents, RecordingError> {
    read_contents(conn, id, from_ms, to_ms, limit, ReadKind::All)
}

enum ReadKind {
    All,
    Timeline { include_lines: bool },
}

fn read_contents(
    conn: &Connection,
    id: RecordingId,
    from_ms: i64,
    to_ms: i64,
    limit: usize,
    kind: ReadKind,
) -> Result<Contents, RecordingError> {
    known(conn, id)?;
    let limit = i64::try_from(limit.min(MAX_READ_ROWS)).unwrap_or(0);
    let range = params![id.0, from_ms, to_ms, limit];
    let lines = if matches!(
        kind,
        ReadKind::Timeline {
            include_lines: false
        }
    ) {
        Vec::new()
    } else {
        conn.prepare_cached(
            "SELECT at_ms, pod, container, text, truncated FROM log_lines
             WHERE recording_id = ?1 AND at_ms >= ?2 AND at_ms < ?3
             ORDER BY at_ms, id LIMIT ?4",
        )?
        .query_map(range, stored_line)?
        .collect::<Result<_, _>>()?
    };
    let events = conn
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
    let samples = if matches!(kind, ReadKind::Timeline { .. }) {
        Vec::new()
    } else {
        conn.prepare_cached(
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
        .collect::<Result<_, _>>()?
    };
    let gaps = conn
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

#[cfg(test)]
mod tests {
    use super::super::identity::ConnectionIdentity;
    use super::super::scrub::LogSource;
    use super::super::store::{Batch, EventRow, Retention};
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

    // A list holds only so many: those that run or are starred are never the ones left out.
    #[test]
    fn running_and_starred_recordings_are_always_listed() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path(), Retention::default()).unwrap();
        let running = running(&mut store);
        store
            .conn
            .execute_batch(&format!(
                "WITH RECURSIVE n (i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i <= {MAX_LISTED})
                 INSERT INTO recordings
                     (cluster_id, namespace, target_kind, target, started_ms, ended_ms, starred)
                 SELECT 1, 'shop', 'pod', 'p' || i, i, i, i = 1 FROM n;"
            ))
            .unwrap();
        let listed = store.recordings().unwrap();
        assert_eq!(listed.len(), MAX_LISTED);
        assert!(listed.iter().any(|s| s.id == running));
        assert!(listed.iter().any(|s| s.starred));
        assert!(listed.is_sorted_by_key(|s| std::cmp::Reverse(s.started_ms)));
    }

    fn running(store: &mut Store) -> RecordingId {
        let identity = ConnectionIdentity::for_tests(1);
        store.set_enabled(&identity, "dev", true, 0).unwrap();
        let target = RecordingTarget::Pod { name: "p".into() };
        store.start(&identity, "shop", &target, 0).unwrap()
    }

    fn batch(lines: &[(i64, &str)], samples: &[(i64, &str, i64, i64)]) -> Batch {
        let source = LogSource::new("p", "c");
        Batch {
            lines: lines
                .iter()
                .map(|(at, text)| source.row(*at, (*text).into(), false))
                .collect(),
            events: vec![EventRow {
                at_ms: -500,
                kind: EventKind::Warning,
                reason: "OOMKilled".into(),
                object_kind: "Pod".into(),
                object_name: "p".into(),
                message: String::new(),
                count: 1,
            }],
            samples: samples
                .iter()
                .map(|(at, pod, cpu, memory)| SampleRow {
                    at_ms: *at,
                    pod: (*pod).into(),
                    cpu_millicores: *cpu,
                    memory_bytes: *memory,
                })
                .collect(),
        }
    }

    // A store an earlier build wrote, not opened by a writer since, is still read; a newer one
    // is not.
    #[test]
    fn a_reader_reads_an_older_store_and_refuses_a_newer_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(super::super::DATABASE_FILE);
        {
            // As a version-1 build made it: no owner column.
            let mut conn = Connection::open(&path).unwrap();
            schema::ensure_up_to(&mut conn, 1).unwrap();
            assert!(conn.prepare("SELECT owner FROM recordings").is_err());
            conn.execute_batch(
                "INSERT INTO clusters (id, identity, context, enabled)
                     VALUES (1, zeroblob(32), 'dev', 1);
                 INSERT INTO recordings (cluster_id, namespace, target_kind, target, started_ms)
                     VALUES (1, 'shop', 'pod', 'p', 5);",
            )
            .unwrap();
        }
        let reader = Reader::open(dir.path()).unwrap().expect("a store");
        let Answer::List(listed) = reader.query(Query::List).unwrap() else {
            panic!("the recordings");
        };
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].target, RecordingTarget::Pod { name: "p".into() });
        assert_eq!(
            (listed[0].context.as_str(), listed[0].started_ms),
            ("dev", 5)
        );
        drop(reader);
        let conn = Connection::open(&path).unwrap();
        conn.pragma_update(None, "user_version", schema::VERSION + 1)
            .unwrap();
        drop(conn);
        assert!(matches!(
            Reader::open(dir.path()),
            Err(RecordingError::UnknownSchema(_))
        ));
    }

    // A second process reads the store without ending what the first one records.
    #[test]
    fn a_reader_leaves_another_process_recording_running() {
        let dir = tempfile::tempdir().unwrap();
        assert!(Reader::open(dir.path()).unwrap().is_none());
        let mut store = Store::open(dir.path(), Retention::default()).unwrap();
        let id = running(&mut store);
        let reader = Reader::open(dir.path()).unwrap().unwrap();
        let Answer::List(listed) = reader.query(Query::List).unwrap() else {
            panic!("not a list");
        };
        assert_eq!(listed[0].ended_ms, None);
        let identity = ConnectionIdentity::for_tests(1);
        let appended = store
            .append(id, &identity, batch(&[(1, "after the reader")], &[]))
            .unwrap();
        assert_eq!(appended.stored, 2);
        assert_eq!(store.info(id).unwrap().ended_ms, None);
        let Answer::Contents(read) = reader
            .query(Query::Contents {
                id,
                from_ms: 0,
                to_ms: 10,
                limit: 10,
            })
            .unwrap()
        else {
            panic!("not contents");
        };
        assert_eq!(read.lines.len(), 1);
        assert!(matches!(
            reader.query(Query::Bounds {
                id: RecordingId(99)
            }),
            Err(RecordingError::UnknownRecording)
        ));
    }

    #[test]
    fn bounds_seek_both_ends_of_each_time_index() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path(), Retention::default()).unwrap();
        let id = running(&mut store);
        let plan = store
            .conn
            .prepare(&format!("EXPLAIN QUERY PLAN {BOUNDS}"))
            .unwrap()
            .query_map([id.0], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        for table in ["log_lines", "events", "metric_samples", "gaps"] {
            let search = format!("SEARCH {table} USING COVERING INDEX {table}_by_time");
            assert_eq!(
                plan.iter().filter(|step| step.contains(&search)).count(),
                2,
                "{plan:?}"
            );
        }
        // A range scan can also say SEARCH. Check the actual work on a long run.
        let lines: Vec<_> = (0..1000).map(|i| (i, "x")).collect();
        store
            .append(id, &ConnectionIdentity::for_tests(1), batch(&lines, &[]))
            .unwrap();
        let mut statement = store.conn.prepare(BOUNDS).unwrap();
        assert_eq!(
            statement
                .query_row([id.0], |row| row.get::<_, i64>(1))
                .unwrap(),
            999
        );
        assert!(statement.get_status(rusqlite::StatementStatus::VmStep) < 1000);
    }

    #[test]
    fn bounds_include_closed_gap_ends_and_ignore_missing_endpoints() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path(), Retention::default()).unwrap();
        let id = running(&mut store);
        assert_eq!(
            store.query(Query::Bounds { id }).unwrap(),
            Answer::Bounds(None)
        );
        store.pause(id, GapReason::Disconnected, 10).unwrap();
        store.resume(id, 50).unwrap();
        store.pause(id, GapReason::Disconnected, 30).unwrap();
        assert_eq!(
            store.query(Query::Bounds { id }).unwrap(),
            Answer::Bounds(Some((10, 50)))
        );
    }

    #[test]
    fn tail_resumes_by_insertion_order_even_for_identical_and_late_lines() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path(), Retention::default()).unwrap();
        let id = running(&mut store);
        let identity = ConnectionIdentity::for_tests(1);
        store
            .append(
                id,
                &identity,
                batch(&[(10, "same"), (10, "same")], &[(10, "pod", 1, 1)]),
            )
            .unwrap();
        let query = |after| Query::Tail {
            id,
            from_ms: 0,
            to_ms: 20,
            after,
        };
        let Answer::Tail { lines, last } = store.query(query(None)).unwrap() else {
            panic!("not tail")
        };
        assert_eq!(lines.len(), 2);
        store
            .append(
                id,
                &identity,
                batch(
                    &[(10, "same"), (11, "new"), (8, "late"), (20, "outside")],
                    &[],
                ),
            )
            .unwrap();
        let Answer::Tail { lines, last } = store.query(query(last)).unwrap() else {
            panic!("not tail")
        };
        assert_eq!(
            lines.iter().map(|l| l.at_ms).collect::<Vec<_>>(),
            [8, 10, 11]
        );
        assert_eq!(
            store.query(query(last)).unwrap(),
            Answer::Tail {
                lines: vec![],
                last: None
            }
        );
        let Answer::Contents(contents) = store
            .query(Query::Timeline {
                id,
                from_ms: -500,
                to_ms: 20,
                include_lines: false,
            })
            .unwrap()
        else {
            panic!("not contents")
        };
        assert!(!contents.events.is_empty());
        assert!(contents.lines.is_empty() && contents.samples.is_empty());
    }

    #[test]
    fn tail_never_skips_a_line_the_window_has_not_reached() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path(), Retention::default()).unwrap();
        let id = running(&mut store);
        let identity = ConnectionIdentity::for_tests(1);
        store
            .append(id, &identity, batch(&[(10, "first")], &[]))
            .unwrap();
        let tail = |store: &Store, to_ms, after| {
            let Answer::Tail { lines, last } = store
                .query(Query::Tail {
                    id,
                    from_ms: 0,
                    to_ms,
                    after,
                })
                .unwrap()
            else {
                panic!("not tail")
            };
            (lines.into_iter().map(|l| l.text).collect::<Vec<_>>(), last)
        };
        let (lines, last) = tail(&store, 20, None);
        assert_eq!(lines, ["first"]);
        // One batch: A is beyond the window, then B is a late line inside it.
        store
            .append(id, &identity, batch(&[(30, "A"), (15, "B")], &[]))
            .unwrap();
        let (lines, resume) = tail(&store, 20, last);
        assert!(lines.is_empty(), "B waits behind A: {lines:?}");
        assert_eq!(resume, None);
        let (lines, resume) = tail(&store, 31, last);
        assert_eq!(lines, ["B", "A"]);
        assert_eq!(tail(&store, 31, resume), (vec![], None));
    }

    #[test]
    fn first_tail_read_holds_back_lines_stored_after_one_the_window_has_not_reached() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path(), Retention::default()).unwrap();
        let id = running(&mut store);
        let identity = ConnectionIdentity::for_tests(1);
        store
            .append(id, &identity, batch(&[(5, "old"), (10, "older")], &[]))
            .unwrap();
        store
            .append(id, &identity, batch(&[(30, "A"), (15, "B")], &[]))
            .unwrap();
        let tail = |to_ms, after| {
            let Answer::Tail { lines, last } = store
                .query(Query::Tail {
                    id,
                    from_ms: 0,
                    to_ms,
                    after,
                })
                .unwrap()
            else {
                panic!("not tail")
            };
            (lines.into_iter().map(|l| l.text).collect::<Vec<_>>(), last)
        };
        // Older lines are still returned; B waits behind A.
        let (lines, last) = tail(20, None);
        assert_eq!(lines, ["old", "older"]);
        let (lines, last) = tail(31, last);
        assert_eq!(lines, ["B", "A"]);
        assert_eq!(tail(31, last), (vec![], None));
        // With nothing before A, the first read is empty and keeps no cursor.
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path(), Retention::default()).unwrap();
        let id = running(&mut store);
        store
            .append(id, &identity, batch(&[(30, "A"), (15, "B")], &[]))
            .unwrap();
        let read = |to_ms| {
            store
                .query(Query::Tail {
                    id,
                    from_ms: 0,
                    to_ms,
                    after: None,
                })
                .unwrap()
        };
        assert_eq!(
            read(20),
            Answer::Tail {
                lines: vec![],
                last: None
            }
        );
        let Answer::Tail { lines, .. } = read(31) else {
            panic!("not tail")
        };
        assert_eq!(
            lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>(),
            ["B", "A"]
        );
    }

    #[test]
    fn lines_before_a_moment_are_the_newest_ones_oldest_first() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path(), Retention::default()).unwrap();
        let id = running(&mut store);
        let identity = ConnectionIdentity::for_tests(1);
        let lines: Vec<(i64, &str)> = (0..10).map(|at| (at, "x")).collect();
        store.append(id, &identity, batch(&lines, &[])).unwrap();
        let Answer::Lines(before) = store
            .query(Query::LinesBefore {
                id,
                from_ms: 0,
                before_ms: 8,
                limit: 3,
            })
            .unwrap()
        else {
            panic!("not lines");
        };
        let times: Vec<i64> = before.iter().map(|l| l.at_ms).collect();
        assert_eq!(times, [5, 6, 7]);
    }

    #[test]
    fn usage_sums_each_pods_highest_sample_per_slot() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path(), Retention::default()).unwrap();
        let id = running(&mut store);
        let identity = ConnectionIdentity::for_tests(1);
        let samples = [
            (0, "a", 100, 10),
            (5, "a", 150, 5),
            (6, "b", 50, 20),
            (25, "a", 10, 1),
        ];
        store
            .append(id, &identity, batch(&[(3, "x")], &samples))
            .unwrap();
        let Answer::Usage(slots) = store
            .query(Query::Usage {
                id,
                from_ms: 0,
                to_ms: 30,
                slot_ms: 10,
            })
            .unwrap()
        else {
            panic!("not usage");
        };
        assert_eq!(
            slots,
            [
                UsageSlot {
                    slot: 0,
                    cpu_millicores: 200,
                    memory_bytes: 30
                },
                UsageSlot {
                    slot: 2,
                    cpu_millicores: 10,
                    memory_bytes: 1
                },
            ]
        );
        // The event was stored with the time Kubernetes gave it, before the start.
        assert_eq!(
            store.query(Query::Bounds { id }).unwrap(),
            Answer::Bounds(Some((-500, 25)))
        );
        // A pause after the last row, as a recording interrupted while paused leaves it.
        store.pause(id, GapReason::Disconnected, 40).unwrap();
        assert_eq!(
            store.query(Query::Bounds { id }).unwrap(),
            Answer::Bounds(Some((-500, 40)))
        );
        assert_eq!(
            Answer::without_store(&Query::List).unwrap(),
            Answer::List(Vec::new())
        );
    }
}
