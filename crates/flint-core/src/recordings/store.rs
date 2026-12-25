//! `recordings.sqlite`: what is recorded, under which budget, and for how long.
// module-tests: store_tests.rs

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs::{File, OpenOptions, TryLockError};
use std::ops::Range;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use ring::rand::{SecureRandom as _, SystemRandom};
use rusqlite::{
    Connection, ErrorCode, OpenFlags, OptionalExtension as _, TransactionBehavior, params,
};

use super::identity::ConnectionIdentity;
use super::schema::{self, ROW_TABLES};
use super::scrub::{CUT_MARKER, LogSource, gap_text, scrub};
use super::uncaptured::{CheckReads, Missed, note_evicted, save_reads};

/// The database, in Flint's data directory.
pub const DATABASE_FILE: &str = "recordings.sqlite";

const OWNER_ONLY: u32 = 0o600;
/// The folder of writers' lock files, next to the database, and its mode.
pub(super) const OWNERS_DIR: &str = "recordings-owners";
const OWNER_ONLY_DIR: u32 = 0o700;

/// What a row costs beyond its text, for the per-recording budget.
const ROW_OVERHEAD: u64 = 64;
/// The longest stored line or event message. A longer one is stored as a cut marker only.
const MAX_TEXT_BYTES: usize = crate::logs::MAX_LINE_BYTES;
/// The longest stored name or reason.
pub(super) const MAX_NAME_BYTES: usize = 1024;
/// What a small write may add to the write-ahead log, in frames.
const SMALL_WRITE_FRAMES: u64 = 32;
/// What SQLite adds to each page in the write-ahead log.
const WAL_FRAME_HEADER: u64 = 24;
/// Held while creating the database and until SQLite has it open. Closing any descriptor of a
/// file drops every POSIX lock this process holds on it, SQLite's included.
pub(super) static OPEN_LOCK: Mutex<()> = Mutex::new(());
/// The most one eviction transaction frees, and how many rows one retention transaction deletes:
/// small commits let the write-ahead log checkpoint instead of growing.
const MAX_EVICT_TX_BYTES: u64 = 1024 * 1024;
const RETENTION_CHUNK: i64 = 1024;
/// How many rows of one table eviction reads and deletes in one statement.
const EVICT_CHUNK: i64 = 256;
/// The least one eviction pass frees.
const MIN_EVICT_BYTES: u64 = 64 * 1024;
/// The most of the total budget kept for the write-ahead log.
const MAX_WAL_BYTES: u64 = 16 * 1024 * 1024;
/// The smallest budgets a store runs with: the schema itself has to fit.
const MIN_TOTAL_BYTES: u64 = 1024 * 1024;
const MIN_RECORDING_BYTES: u64 = 16 * 1024;
/// What a gap counts for against its recording's budget, and the most one recording keeps. Past
/// that its oldest closed gaps go. At most half a recording's budget goes to gaps.
const GAP_COST: u64 = ROW_OVERHEAD;
const MAX_GAPS: u64 = 1024;
/// What of its budget a recording's rows leave free, for the markers that say where a starred one
/// stopped storing: [`FULL_TEXT`] always, then its streams' own as far as they fit.
const MARKER_RESERVE: u64 = 1024;
/// The line that ends a full starred recording, once for all its streams.
pub(super) const FULL_TEXT: &str = "[flint] The recording reached its size limit here: nothing \
                                    after this is kept from any container, nor events or usage";
/// How long SQLite waits for a lock, and how many times a write tries before giving up.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);
const WRITE_ATTEMPTS: u32 = 3;
/// How many recordings can have a dropped-row count waiting to be saved.
const MAX_DEFERRED_COUNTS: usize = 4096;
/// How many checks that could not be noted wait, for each recording.
const MAX_DEFERRED_CHECKS: usize = 1024;

/// How long recorded data is kept, and how much of it. Starred recordings are exempt from age and
/// are never evicted: once they hold the whole budget, new rows are dropped and counted. A starred
/// recording that reaches its own budget stores nothing more until it is unstarred.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Retention {
    pub max_age: Duration,
    pub max_recording_bytes: u64,
    pub max_total_bytes: u64,
}

impl Default for Retention {
    fn default() -> Self {
        Retention {
            max_age: Duration::from_secs(7 * 24 * 60 * 60),
            max_recording_bytes: 500 * 1000 * 1000,
            max_total_bytes: 2000 * 1000 * 1000,
        }
    }
}

/// A recording's row id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RecordingId(pub i64);

/// What a recording follows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordingTarget {
    Workload { kind: String, name: String },
    Pod { name: String },
    Selector { selector: String },
}

impl RecordingTarget {
    fn columns(&self) -> (&'static str, &str, &str) {
        match self {
            RecordingTarget::Workload { kind, name } => ("workload", kind, name),
            RecordingTarget::Pod { name } => ("pod", "", name),
            RecordingTarget::Selector { selector } => ("selector", "", selector),
        }
    }
}

/// A log line to record, made by [`LogSource::row`]. Holds raw text, so it has no `Debug`.
pub struct LogRow {
    pub at_ms: i64,
    pub text: String,
    pub truncated: bool,
    pub(super) source: LogSource,
    /// Its place in its stream.
    pub(super) seq: u64,
}

/// A Kubernetes event's type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventKind {
    Normal,
    Warning,
}

impl EventKind {
    pub(super) fn column(self) -> &'static str {
        match self {
            EventKind::Normal => "normal",
            EventKind::Warning => "warning",
        }
    }
}

/// A Kubernetes event to record. Holds raw text, so it has no `Debug`.
pub struct EventRow {
    pub at_ms: i64,
    pub kind: EventKind,
    pub reason: String,
    pub object_kind: String,
    pub object_name: String,
    pub message: String,
    pub count: i64,
}

/// One pod's CPU and memory at a moment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SampleRow {
    pub at_ms: i64,
    pub pod: String,
    pub cpu_millicores: i64,
    pub memory_bytes: i64,
}

/// Rows to add to one recording.
#[derive(Default)]
pub struct Batch {
    pub lines: Vec<LogRow>,
    pub events: Vec<EventRow>,
    pub samples: Vec<SampleRow>,
}

impl Batch {
    pub(super) fn rows(&self) -> u64 {
        (self.lines.len() + self.events.len() + self.samples.len()) as u64
    }

    /// What this batch holds in memory while queued: the capacity of everything it owns.
    pub(super) fn queued_bytes(&self) -> u64 {
        let lines: usize = self.lines.iter().map(|l| l.text.capacity()).sum();
        let events: usize = self
            .events
            .iter()
            .map(|e| {
                e.reason.capacity()
                    + e.object_kind.capacity()
                    + e.object_name.capacity()
                    + e.message.capacity()
            })
            .sum();
        let samples: usize = self.samples.iter().map(|s| s.pod.capacity()).sum();
        let slots = self.lines.capacity() * size_of::<LogRow>()
            + self.events.capacity() * size_of::<EventRow>()
            + self.samples.capacity() * size_of::<SampleRow>();
        (lines + events + samples + slots) as u64
    }
}

/// A run of one batch's rows, written in one transaction.
#[derive(Clone, Copy, Default)]
struct Part<'a> {
    lines: &'a [LogRow],
    events: &'a [EventRow],
    samples: &'a [SampleRow],
    /// How the check these rows are of went, for a check's part.
    reads: Option<&'a CheckReads>,
}

impl Part<'_> {
    fn rows(&self) -> u64 {
        (self.lines.len() + self.events.len() + self.samples.len()) as u64
    }
}

/// `batch` in runs that each cost at most `max`, or one row if that alone costs more.
fn parts(batch: &Batch, max: u64) -> Vec<Part<'_>> {
    let lines = runs(&batch.lines, max, line_cost);
    let events = runs(&batch.events, max, event_cost);
    let samples = runs(&batch.samples, max, sample_cost);
    let lines = lines.into_iter().map(|r| Part {
        lines: &batch.lines[r],
        ..Part::default()
    });
    let events = events.into_iter().map(|r| Part {
        events: &batch.events[r],
        ..Part::default()
    });
    let samples = samples.into_iter().map(|r| Part {
        samples: &batch.samples[r],
        ..Part::default()
    });
    lines.chain(events).chain(samples).collect()
}

fn runs<T>(items: &[T], max: u64, cost: impl Fn(&T) -> u64) -> Vec<Range<usize>> {
    let (mut out, mut start, mut sum) = (Vec::new(), 0, 0u64);
    for (at, item) in items.iter().enumerate() {
        let item = cost(item);
        if at > start && sum + item > max {
            out.push(start..at);
            (start, sum) = (at, 0);
        }
        sum += item;
    }
    if start < items.len() {
        out.push(start..items.len());
    }
    out
}

/// Why a recording has a hole.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GapReason {
    SignInNeeded,
    Disconnected,
}

impl GapReason {
    pub(super) fn column(self) -> &'static str {
        match self {
            GapReason::SignInNeeded => "sign_in_needed",
            GapReason::Disconnected => "disconnected",
        }
    }

    pub(super) fn of_column(reason: &str) -> Self {
        if reason == GapReason::SignInNeeded.column() {
            GapReason::SignInNeeded
        } else {
            GapReason::Disconnected
        }
    }
}

/// How an append went.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Appended {
    pub stored: u64,
    /// Rows the budget had no room for, or withheld after a loss in their log stream.
    pub dropped: u64,
    /// Rows the database could not take.
    pub unsaved: u64,
}

/// A recording's state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordingInfo {
    pub id: RecordingId,
    pub started_ms: i64,
    pub ended_ms: Option<i64>,
    pub starred: bool,
    pub paused: bool,
    pub bytes: u64,
    pub dropped_rows: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum RecordingError {
    #[error("recording is off for this cluster")]
    Disabled,
    #[error("this cluster's connection changed since the recording started")]
    ConnectionChanged,
    #[error("no such recording")]
    UnknownRecording,
    #[error("the recording has ended")]
    Ended,
    #[error("the recording is paused")]
    Paused,
    #[error("the recordings database has unknown schema version {0}")]
    UnknownSchema(i64),
    #[error("a recordings file is a link or not of its kind")]
    NotAFile,
    #[error("another Flint is recording this target")]
    RecordedElsewhere,
    #[error("it is still recording: stop it before deleting it")]
    StillRecording,
    #[error("the recordings write-ahead log is full")]
    LogFull,
    #[error("a batch with lines cannot be written whole")]
    HasLines,
    #[error("recordings database error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("recordings file error: {0}")]
    Io(#[from] std::io::Error),
}

impl RecordingError {
    /// The database failed, as opposed to refusing the rows.
    pub(super) fn is_storage(&self) -> bool {
        matches!(
            self,
            RecordingError::Sqlite(_) | RecordingError::Io(_) | RecordingError::LogFull
        )
    }
}

fn line_cost(line: &LogRow) -> u64 {
    stored_cost(line.source.pod().len() + line.source.container().len() + line.text.len())
}

fn event_cost(event: &EventRow) -> u64 {
    let names = event.reason.len() + event.object_kind.len() + event.object_name.len();
    stored_cost(names + event.message.len())
}

fn sample_cost(sample: &SampleRow) -> u64 {
    stored_cost(sample.pod.len())
}

/// `path` with `suffix` added to its name, keeping its exact bytes.
pub(super) fn side_file(path: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(path);
    name.push(suffix);
    PathBuf::from(name)
}

/// What a stored row counts for against the per-recording budget: its text plus what pages and
/// indexes add, rounded up so a recording's real size stays within its budget.
fn stored_cost(text_bytes: usize) -> u64 {
    let text = text_bytes as u64;
    ROW_OVERHEAD + text + text / 3
}

/// The part of the total budget kept for the write-ahead log.
fn wal_reserve(total: u64) -> u64 {
    (total / 8).min(MAX_WAL_BYTES)
}

pub(super) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// Another connection holds the lock: trying again can work.
fn is_busy(error: &RecordingError) -> bool {
    matches!(
        error,
        RecordingError::Sqlite(rusqlite::Error::SqliteFailure(e, _))
            if matches!(e.code, ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
    )
}

fn is_full(error: &RecordingError) -> bool {
    matches!(
        error,
        RecordingError::Sqlite(rusqlite::Error::SqliteFailure(e, _))
            if e.code == ErrorCode::DiskFull
    )
}

/// The recordings database. Use it from one thread: [`super::Recorder`] gives it one.
///
/// Each store owns the recordings it starts, and holds a lock that proves it is open. Opening a
/// store ends only recordings whose owner no longer holds its lock: another Flint's live ones go on.
pub struct Store {
    pub(super) conn: Connection,
    retention: Retention,
    page_size: u64,
    /// The total budget less the write-ahead log's part: what the main file may use.
    file_budget: u64,
    wal_path: PathBuf,
    /// The write-ahead log's part of the total budget.
    wal_limit: u64,
    busy_timeout: Duration,
    /// Dropped rows not yet saved on their recordings, because the database took no writes.
    deferred_drops: BTreeMap<i64, u64>,
    /// Dropped rows there was no room to keep a count for.
    lost_counts: u64,
    /// Checks nothing of which is stored, not noted yet because the database took no writes: the
    /// newest [`MAX_DEFERRED_CHECKS`] of each recording.
    deferred_checks: BTreeMap<i64, Vec<CheckReads>>,
    /// Counts the changes to what its recordings did not capture, to tell those who show it.
    losses: u64,
    /// What the running eviction pass still has to free. A pass runs in steps of one small
    /// transaction each, so the writer answers what is queued between them.
    evict_left: u64,
    /// The newest row of each [`EVICTABLE`] table when the running pass started: rows written
    /// since are never its to evict.
    evict_floor: Floor,
    pub(super) owners_dir: PathBuf,
    /// Last, so the database closes before the lock goes.
    owner: Owner,
}

/// A store's claim on the recordings it starts: a random token, and an exclusive lock on the
/// token's file in [`OWNERS_DIR`], held while the store is open.
struct Owner {
    token: String,
    path: PathBuf,
    _lock: File,
}

impl Owner {
    /// Locks a new token's file. The file gets its name only once locked, so a file under a
    /// token's name that anyone can lock belongs to a writer that is gone.
    fn claim(owners_dir: &Path) -> Result<Self, RecordingError> {
        let rng = SystemRandom::new();
        let mut bytes = [0u8; 16];
        rng.fill(&mut bytes)
            .map_err(|_| std::io::Error::other("no random bytes from the system"))?;
        let token = format!("{:032x}", u128::from_ne_bytes(bytes));
        let draft = owners_dir.join(format!(".{token}.draft"));
        let lock = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(OWNER_ONLY)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&draft)?;
        let path = lock_file(owners_dir, &token);
        let placed = lock
            .try_lock()
            .map_err(std::io::Error::from)
            .and_then(|()| std::fs::rename(&draft, &path));
        if let Err(e) = placed {
            let _ = std::fs::remove_file(&draft);
            return Err(e.into());
        }
        Ok(Owner {
            token,
            path,
            _lock: lock,
        })
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn lock_file(owners_dir: &Path, token: &str) -> PathBuf {
    owners_dir.join(format!("{token}.lock"))
}

fn is_token(name: &str) -> bool {
    name.len() == 32 && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// What a look at a writer's lock file may do to it once its writer is gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Probe {
    /// Remove the file: what a writer does.
    Tidy,
    /// Leave it: a list only looks, and changes nothing another Flint keeps.
    Look,
}

/// Whether the writer with this token is still open. With [`Probe::Tidy`], a gone writer's file
/// is removed.
fn owner_alive(owners_dir: &Path, token: &str, probe: Probe) -> Result<bool, RecordingError> {
    if !is_token(token) {
        return Ok(false);
    }
    let path = lock_file(owners_dir, token);
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    match file.try_lock() {
        Ok(()) => {
            // Removed while locked: no one else can take it for live meanwhile.
            if probe == Probe::Tidy {
                let _ = std::fs::remove_file(&path);
            }
            Ok(false)
        }
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(e)) => Err(e.into()),
    }
}

/// The tokens of writers still open. With [`Probe::Tidy`], removes the files of those gone, rows
/// or not.
fn live_owners(owners_dir: &Path, probe: Probe) -> Result<BTreeSet<String>, RecordingError> {
    let mut live = BTreeSet::new();
    for entry in std::fs::read_dir(owners_dir)? {
        let name = entry?.file_name();
        let Some(token) = name.to_str().and_then(|n| n.strip_suffix(".lock")) else {
            continue;
        };
        if owner_alive(owners_dir, token, probe)? {
            live.insert(token.to_owned());
        }
    }
    Ok(live)
}

/// The recordings still open whose writer is gone: a Flint that crashed or was force-quit left
/// them, and nothing records them any more. What opening a store ends, what Stop on one ends,
/// and what a list shows as such. The rows are read first: a writer locks its file before it
/// starts a recording, so an owner not live after these were read is gone for good.
pub(super) fn abandoned(
    conn: &Connection,
    owners_dir: &Path,
    probe: Probe,
) -> Result<BTreeSet<i64>, RecordingError> {
    let running: Vec<(i64, String)> = conn
        .prepare_cached("SELECT id, owner FROM recordings WHERE ended_ms IS NULL")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?;
    // A writer tidies gone writers' files even when no recording is open; a list need not look.
    if running.is_empty() && probe == Probe::Look {
        return Ok(BTreeSet::new());
    }
    let live = live_owners(owners_dir, probe)?;
    Ok(running
        .into_iter()
        .filter(|(_, owner)| !live.contains(owner))
        .map(|(id, _)| id)
        .collect())
}

/// Makes the owners folder, owner-only. A link or anything else that is not a folder is refused.
fn prepare_owners_dir(dir: &Path) -> Result<PathBuf, RecordingError> {
    let owners = dir.join(OWNERS_DIR);
    match std::fs::DirBuilder::new()
        .mode(OWNER_ONLY_DIR)
        .create(&owners)
    {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e.into()),
    }
    let meta = std::fs::symlink_metadata(&owners)?;
    if !meta.file_type().is_dir() {
        return Err(RecordingError::NotAFile);
    }
    if meta.permissions().mode() & 0o777 != OWNER_ONLY_DIR {
        std::fs::set_permissions(&owners, std::fs::Permissions::from_mode(OWNER_ONLY_DIR))?;
    }
    Ok(owners)
}

/// Ends these recordings a gone writer left open, and closes their open gaps, at the last each
/// stored (a row, or a pause's start or end), never before it started: nothing was recorded
/// after, however much later this runs. They stay marked interrupted.
fn end_interrupted(tx: &rusqlite::Transaction<'_>, ids: &[i64]) -> Result<(), RecordingError> {
    for id in ids {
        let last: i64 = tx.query_row(
            "SELECT MAX(r.started_ms, COALESCE((SELECT MAX(at_ms) FROM (
                 SELECT at_ms FROM log_lines WHERE recording_id = ?1
                 UNION ALL SELECT at_ms FROM events WHERE recording_id = ?1
                 UNION ALL SELECT at_ms FROM metric_samples WHERE recording_id = ?1
                 UNION ALL SELECT from_ms FROM gaps WHERE recording_id = ?1
                 UNION ALL SELECT to_ms FROM gaps
                     WHERE recording_id = ?1 AND to_ms IS NOT NULL)), r.started_ms))
             FROM recordings r WHERE r.id = ?1",
            [id],
            |row| row.get(0),
        )?;
        tx.execute(
            "UPDATE gaps SET to_ms = MAX(from_ms, ?2) WHERE recording_id = ?1 AND to_ms IS NULL",
            params![id, last],
        )?;
        tx.execute(
            "UPDATE recordings SET ended_ms = ?2, interrupted = 1
             WHERE id = ?1 AND ended_ms IS NULL",
            params![id, last],
        )?;
    }
    Ok(())
}

impl Store {
    /// Opens or creates [`DATABASE_FILE`] in `dir`, owner-only, and brings it within `retention`'s
    /// total budget.
    pub fn open(dir: &Path, retention: Retention) -> Result<Self, RecordingError> {
        std::fs::create_dir_all(dir)?;
        // SQLite's no-follow flag refuses a link anywhere in the path, and a data directory may
        // legitimately sit under one (`/var` on macOS). The file itself still may not be a link.
        let dir = std::fs::canonicalize(dir)?;
        let owners_dir = prepare_owners_dir(&dir)?;
        let owner = Owner::claim(&owners_dir)?;
        let path = dir.join(DATABASE_FILE);
        let mut conn = {
            let _creating = OPEN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            prepare_files(&path)?;
            Connection::open_with_flags(
                &path,
                OpenFlags::SQLITE_OPEN_READ_WRITE
                    | OpenFlags::SQLITE_OPEN_NO_MUTEX
                    | OpenFlags::SQLITE_OPEN_NOFOLLOW,
            )?
        };
        conn.busy_timeout(BUSY_TIMEOUT)?;
        // Must come before the first table: it decides how the file gives pages back.
        conn.pragma_update(None, "auto_vacuum", "INCREMENTAL")?;
        conn.pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get::<_, String>(0))?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        schema::ensure(&mut conn)?;
        // Only by path: closing any descriptor of the open database would drop SQLite's locks.
        check_files(&path)?;
        let page_size: i64 = conn.pragma_query_value(None, "page_size", |row| row.get(0))?;
        let retention = Retention {
            max_total_bytes: retention.max_total_bytes.max(MIN_TOTAL_BYTES),
            max_recording_bytes: retention.max_recording_bytes.max(MIN_RECORDING_BYTES),
            ..retention
        };
        let reserve = wal_reserve(retention.max_total_bytes);
        conn.pragma_update(None, "journal_size_limit", reserve as i64)?;
        conn.pragma_update(
            None,
            "wal_autocheckpoint",
            (reserve / page_size as u64 / 2).max(16) as i64,
        )?;
        let mut store = Store {
            conn,
            retention,
            page_size: page_size as u64,
            file_budget: retention.max_total_bytes - reserve,
            wal_path: side_file(&path, "-wal"),
            wal_limit: reserve,
            busy_timeout: BUSY_TIMEOUT,
            deferred_drops: BTreeMap::new(),
            lost_counts: 0,
            deferred_checks: BTreeMap::new(),
            losses: 0,
            evict_left: 0,
            evict_floor: NO_FLOOR,
            owners_dir,
            owner,
        };
        store.end_running()?;
        while store.used_bytes()? > store.file_budget {
            let before = store.used_bytes()?;
            store.make_room()?;
            if store.used_bytes()? >= before {
                break;
            }
        }
        let max_pages = i64::try_from(store.file_budget / store.page_size)
            .unwrap_or(i64::MAX)
            .min(i64::from(u32::MAX - 1));
        store
            .conn
            .pragma_update_and_check(None, "max_page_count", max_pages, |row| {
                row.get::<_, i64>(0)
            })?;
        Ok(store)
    }

    /// Ends the recordings a writer that is gone left running, as opening does: one a Flint
    /// that crashed or was force-quit left open can then be deleted. Another Flint's live ones
    /// go on.
    pub fn end_abandoned(&mut self) -> Result<(), RecordingError> {
        self.end_running()
    }

    /// Ends recordings this writer ran whose end it could not store then (the file was full, or
    /// a write failed): at the last each stored, marked interrupted, as a gone writer's are.
    pub fn end_unstored(&mut self, ids: &[RecordingId]) -> Result<(), RecordingError> {
        if ids.is_empty() {
            return Ok(());
        }
        self.ensure_wal_room()?;
        let ids: Vec<i64> = ids.iter().map(|id| id.0).collect();
        let tx = self.conn.transaction()?;
        end_interrupted(&tx, &ids)?;
        tx.commit()?;
        Ok(())
    }

    /// Ends what a writer that is gone left running ([`abandoned`]). Its streams are gone, and
    /// so is what was known about them, so a stream must not continue the same recording
    /// mid-block. Recordings of writers still open, in this process or another, go on.
    fn end_running(&mut self) -> Result<(), RecordingError> {
        let gone: Vec<i64> = abandoned(&self.conn, &self.owners_dir, Probe::Tidy)?
            .into_iter()
            .collect();
        if gone.is_empty() {
            return Ok(());
        }
        self.ensure_wal_room()?;
        let tx = self.conn.transaction()?;
        end_interrupted(&tx, &gone)?;
        tx.commit()?;
        Ok(())
    }

    /// Turns recording on or off for one exact connection. Off ends its running recordings.
    pub fn set_enabled(
        &mut self,
        identity: &ConnectionIdentity,
        context: &str,
        enabled: bool,
        now_ms: i64,
    ) -> Result<(), RecordingError> {
        self.ensure_wal_room()?;
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO clusters (identity, context, enabled) VALUES (?1, ?2, ?3)
             ON CONFLICT (identity) DO UPDATE SET context = ?2, enabled = ?3",
            params![identity.as_bytes(), context, enabled],
        )?;
        if !enabled {
            let filter = "SELECT r.id FROM recordings r JOIN clusters c ON c.id = r.cluster_id
                          WHERE c.identity = ?2 AND r.ended_ms IS NULL";
            tx.execute(
                &format!(
                    "UPDATE gaps SET to_ms = ?1 WHERE to_ms IS NULL AND recording_id IN ({filter})"
                ),
                params![now_ms, identity.as_bytes()],
            )?;
            tx.execute(
                &format!("UPDATE recordings SET ended_ms = ?1 WHERE id IN ({filter})"),
                params![now_ms, identity.as_bytes()],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Whether recording is on for this connection. An identity never turned on is off.
    pub fn is_enabled(&self, identity: &ConnectionIdentity) -> Result<bool, RecordingError> {
        Ok(self
            .conn
            .query_row(
                "SELECT enabled FROM clusters WHERE identity = ?1",
                [identity.as_bytes()],
                |row| row.get::<_, bool>(0),
            )
            .optional()?
            .unwrap_or(false))
    }

    /// The running recording of `target` on this connection, started now if there is none.
    /// Another open store's recording of it is refused; a gone writer's is ended first.
    pub fn start(
        &mut self,
        identity: &ConnectionIdentity,
        namespace: &str,
        target: &RecordingTarget,
        now_ms: i64,
    ) -> Result<RecordingId, RecordingError> {
        let cluster: Option<(i64, bool)> = self
            .conn
            .query_row(
                "SELECT id, enabled FROM clusters WHERE identity = ?1",
                [identity.as_bytes()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((cluster, true)) = cluster else {
            return Err(RecordingError::Disabled);
        };
        self.ensure_wal_room()?;
        let (kind, workload_kind, name) = target.columns();
        let columns = params![cluster, namespace, kind, workload_kind, name];
        for _ in 0..2 {
            let id = self
                .conn
                .query_row(
                    "INSERT INTO recordings
                         (cluster_id, namespace, target_kind, workload_kind, target, started_ms, owner)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                     ON CONFLICT (cluster_id, namespace, target_kind, workload_kind, target)
                         WHERE ended_ms IS NULL
                     DO UPDATE SET target = excluded.target WHERE owner = excluded.owner
                     RETURNING id",
                    params![
                        cluster,
                        namespace,
                        kind,
                        workload_kind,
                        name,
                        now_ms,
                        self.owner.token
                    ],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(id) = id {
                return Ok(RecordingId(id));
            }
            // Another writer's recording runs: take it over only if that writer is gone.
            let other: Option<(i64, String)> = self
                .conn
                .query_row(
                    "SELECT id, owner FROM recordings
                     WHERE cluster_id = ?1 AND namespace = ?2 AND target_kind = ?3
                         AND workload_kind = ?4 AND target = ?5 AND ended_ms IS NULL",
                    columns,
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let Some((other, owner)) = other else {
                continue;
            };
            if owner_alive(&self.owners_dir, &owner, Probe::Tidy)? {
                return Err(RecordingError::RecordedElsewhere);
            }
            // Ended as a gone writer's always are: at the last it stored, still interrupted.
            let tx = self.conn.transaction()?;
            end_interrupted(&tx, &[other])?;
            tx.commit()?;
        }
        Err(RecordingError::RecordedElsewhere)
    }

    /// Ends a recording. It keeps its rows until retention removes them.
    pub fn stop(&mut self, id: RecordingId, now_ms: i64) -> Result<(), RecordingError> {
        self.ensure_wal_room()?;
        let tx = self.conn.transaction()?;
        tx.execute(
            "UPDATE gaps SET to_ms = ?2 WHERE recording_id = ?1 AND to_ms IS NULL",
            params![id.0, now_ms],
        )?;
        let changed = tx.execute(
            "UPDATE recordings SET ended_ms = ?2 WHERE id = ?1 AND ended_ms IS NULL",
            params![id.0, now_ms],
        )?;
        tx.commit()?;
        if changed == 0 {
            self.info(id)?;
        }
        Ok(())
    }

    /// Ends a recording as interrupted: at the last it stored, as one a gone writer left open.
    /// For a recording whose core went away without stopping it.
    pub fn interrupt(&mut self, id: RecordingId) -> Result<(), RecordingError> {
        self.ensure_wal_room()?;
        let tx = self.conn.transaction()?;
        end_interrupted(&tx, &[id.0])?;
        tx.commit()?;
        Ok(())
    }

    /// Opens a gap: appends are refused until [`Self::resume`]. A second pause changes nothing,
    /// unless it is for another reason: then the open gap ends where one with that reason begins,
    /// so what a list says of the pause stays true.
    pub fn pause(
        &mut self,
        id: RecordingId,
        reason: GapReason,
        now_ms: i64,
    ) -> Result<(), RecordingError> {
        if self.info(id)?.ended_ms.is_some() {
            return Err(RecordingError::Ended);
        }
        self.ensure_wal_room()?;
        let keep = (self.retention.max_recording_bytes / (2 * GAP_COST)).min(MAX_GAPS) as i64;
        let tx = self.conn.transaction()?;
        tx.execute(
            "UPDATE gaps SET to_ms = MAX(from_ms, ?2)
             WHERE recording_id = ?1 AND to_ms IS NULL AND reason <> ?3",
            params![id.0, now_ms, reason.column()],
        )?;
        let added = tx.execute(
            "INSERT INTO gaps (recording_id, from_ms, reason) VALUES (?1, ?2, ?3)
             ON CONFLICT (recording_id) WHERE to_ms IS NULL DO NOTHING",
            params![id.0, now_ms, reason.column()],
        )?;
        if added > 0 {
            let removed = tx.execute(
                "DELETE FROM gaps WHERE id IN
                 (SELECT id FROM gaps WHERE recording_id = ?1 AND to_ms IS NOT NULL
                  ORDER BY from_ms, id
                  LIMIT MAX((SELECT COUNT(*) FROM gaps WHERE recording_id = ?1) - ?2, 0))",
                params![id.0, keep],
            )?;
            let charge = (added as i64 - removed as i64) * GAP_COST as i64;
            tx.execute(
                "UPDATE recordings SET bytes = MAX(bytes + ?2, 0) WHERE id = ?1",
                params![id.0, charge],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Closes the open gap, if any.
    pub fn resume(&mut self, id: RecordingId, now_ms: i64) -> Result<(), RecordingError> {
        self.ensure_wal_room()?;
        self.conn.execute(
            "UPDATE gaps SET to_ms = ?2 WHERE recording_id = ?1 AND to_ms IS NULL",
            params![id.0, now_ms],
        )?;
        Ok(())
    }

    /// Stars a recording, keeping it past retention, or unstars it. One still running that had
    /// reached its size limit starred records again once unstarred, dropping its oldest rows.
    pub fn set_starred(&mut self, id: RecordingId, starred: bool) -> Result<(), RecordingError> {
        self.ensure_wal_room()?;
        let changed = self.conn.execute(
            "UPDATE recordings SET starred = ?2,
                 full_ms = CASE WHEN ?2 = 0 AND ended_ms IS NULL THEN NULL ELSE full_ms END
             WHERE id = ?1",
            params![id.0, starred],
        )?;
        if changed == 0 {
            return Err(RecordingError::UnknownRecording);
        }
        self.losses += 1;
        Ok(())
    }

    /// Deletes a recording and its rows.
    pub fn delete(&mut self, id: RecordingId) -> Result<(), RecordingError> {
        self.ensure_wal_room()?;
        // A recording still running, here or in another Flint, keeps its rows: only one whose
        // writer is gone (and is ended on the next open) may go.
        let running: Option<String> = self
            .conn
            .query_row(
                "SELECT owner FROM recordings WHERE id = ?1 AND ended_ms IS NULL",
                [id.0],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(owner) = running
            && (owner == self.owner.token || owner_alive(&self.owners_dir, &owner, Probe::Tidy)?)
        {
            return Err(RecordingError::StillRecording);
        }
        // In chunks: one cascade over a large recording would not fit the write-ahead log.
        for table in ROW_TABLES {
            loop {
                self.ensure_wal_room()?;
                if self.expire_chunk(table, id.0, i64::MAX)? < RETENTION_CHUNK {
                    break;
                }
            }
        }
        self.ensure_wal_room()?;
        self.conn
            .execute("DELETE FROM recordings WHERE id = ?1", [id.0])?;
        self.deferred_drops.remove(&id.0);
        self.deferred_checks.remove(&id.0);
        self.vacuum()
    }

    pub fn info(&self, id: RecordingId) -> Result<RecordingInfo, RecordingError> {
        let deferred = self.deferred_drops.get(&id.0).copied().unwrap_or(0);
        self.conn
            .query_row(
                "SELECT started_ms, ended_ms, starred, bytes, dropped_rows,
                        EXISTS (SELECT 1 FROM gaps g WHERE g.recording_id = r.id AND g.to_ms IS NULL)
                 FROM recordings r WHERE id = ?1",
                [id.0],
                |row| {
                    Ok(RecordingInfo {
                        id,
                        started_ms: row.get(0)?,
                        ended_ms: row.get(1)?,
                        starred: row.get(2)?,
                        bytes: row.get::<_, i64>(3)? as u64,
                        dropped_rows: row.get::<_, i64>(4)? as u64 + deferred,
                        paused: row.get(5)?,
                    })
                },
            )
            .optional()?
            .ok_or(RecordingError::UnknownRecording)
    }

    /// Adds `batch` to a recording, for the connection the caller is on now. Refused unless that
    /// is the recording's own connection, recording is on for it, and the recording is running.
    /// Text is redacted first. The recording's oldest rows make room for new ones, except in a
    /// starred recording, where what does not fit is dropped and counted.
    pub fn append(
        &mut self,
        id: RecordingId,
        current: &ConnectionIdentity,
        batch: Batch,
    ) -> Result<Appended, RecordingError> {
        match self.append_counted(id, current, batch)? {
            (appended, None) => Ok(appended),
            (_, Some(error)) => Err(error),
        }
    }

    /// [`Self::append`], which also says how far it got when a later part of the batch failed.
    pub(super) fn append_counted(
        &mut self,
        id: RecordingId,
        current: &ConnectionIdentity,
        batch: Batch,
    ) -> Result<(Appended, Option<RecordingError>), RecordingError> {
        let accepting = match check_on(&self.conn, id, current) {
            Ok(accepting) => accepting,
            Err(refused) => {
                // Rows that are not stored are a loss in their streams, whatever the reason.
                close_lines(&batch.lines);
                return Err(refused);
            }
        };
        self.flush_dropped_counts();
        // Each stream's first and last time in the batch: its markers go at its own lines.
        let mut times: BTreeMap<usize, (i64, i64)> = BTreeMap::new();
        for line in &batch.lines {
            let (first, last) = times
                .entry(line.source.key())
                .or_insert((line.at_ms, line.at_ms));
            (*first, *last) = ((*first).min(line.at_ms), (*last).max(line.at_ms));
        }
        let times_of = |source: &LogSource| times.get(&source.key()).copied().unwrap_or_default();
        let (clean, sources, withheld) = self.scrubbed(batch);
        if !accepting.full {
            // A stream that goes on after the recording was full says first what is missing.
            for source in sources.iter().filter(|source| !source.has_loss()) {
                self.write_marker(id, source, times_of(source).0);
                source.end_marker();
            }
        }
        let mut total = Appended {
            dropped: withheld,
            ..Appended::default()
        };
        if withheld > 0 {
            self.count_dropped(id, withheld);
        }
        let mut failure = None;
        // Small transactions, so the write-ahead log can be checked and checkpointed between them.
        let parts = parts(&clean, (self.wal_limit / 4).max(1));
        for (at, part) in parts.iter().enumerate() {
            if !self.wal_has_room(self.part_frames_bytes(part)) {
                close_lines(part.lines);
                self.count_dropped(id, part.rows());
                total.unsaved += part.rows();
                continue;
            }
            match self.write_part(id, current, *part) {
                Ok(done) => {
                    total.stored += done.stored;
                    total.dropped += done.dropped;
                }
                Err(error) => {
                    let rest = &parts[at..];
                    let lost: u64 = rest.iter().map(Part::rows).sum();
                    rest.iter().for_each(|part| close_lines(part.lines));
                    self.count_dropped(id, lost);
                    total.unsaved += lost;
                    failure = Some(error);
                    break;
                }
            }
        }
        for source in &sources {
            self.write_marker(id, source, times_of(source).1);
        }
        self.room_after_append();
        Ok((total, failure))
    }

    /// [`Self::append`] for a batch of events and samples, without lines, in one transaction:
    /// every row of it is stored, or none. A check's rows go this way, so a check that failed
    /// and is read again is never stored twice.
    pub fn append_whole(
        &mut self,
        id: RecordingId,
        current: &ConnectionIdentity,
        batch: Batch,
    ) -> Result<Appended, RecordingError> {
        self.append_check(id, current, batch, CheckReads::default())
    }

    /// [`Self::append_whole`] of one check's rows, with how its reads went. One the database
    /// could not take is noted as not read, now or once it takes writes again: its rows are the
    /// caller's to offer again.
    pub(crate) fn append_check(
        &mut self,
        id: RecordingId,
        current: &ConnectionIdentity,
        batch: Batch,
        reads: CheckReads,
    ) -> Result<Appended, RecordingError> {
        let stored = self.try_append_check(id, current, batch, reads);
        if stored.as_ref().is_err_and(RecordingError::is_storage) {
            self.defer_checks(id, &[CheckReads::missed(reads.at_ms, Missed::Failed)]);
        }
        stored
    }

    fn try_append_check(
        &mut self,
        id: RecordingId,
        current: &ConnectionIdentity,
        batch: Batch,
        reads: CheckReads,
    ) -> Result<Appended, RecordingError> {
        if !batch.lines.is_empty() {
            return Err(RecordingError::HasLines);
        }
        self.check(id, current)?;
        self.flush_dropped_counts();
        let (clean, _, _) = self.scrubbed(batch);
        let part = Part {
            lines: &[],
            events: &clean.events,
            samples: &clean.samples,
            reads: Some(&reads),
        };
        if !self.wal_has_room(self.part_frames_bytes(&part)) {
            return Err(RecordingError::LogFull);
        }
        let done = self.write_part(id, current, part)?;
        self.room_after_append();
        Ok(done)
    }

    /// After rows were stored: when the file is over its budget, starts an eviction pass and
    /// runs its first step. The writer runs the rest between what it has queued. The rows are
    /// stored, so a failure here is not a failure of the append.
    fn room_after_append(&mut self) {
        if self.wal_has_room(self.small_write_bytes())
            && self.used_bytes().is_ok_and(|used| used > self.file_budget)
            && let Err(error) = self.start_eviction().and_then(|()| self.evict_step())
        {
            tracing::warn!(%error, "cannot make room in the recordings database");
        }
    }

    /// Writes one part, making room if the file is full and trying again while another connection
    /// holds the lock.
    fn write_part(
        &mut self,
        id: RecordingId,
        current: &ConnectionIdentity,
        part: Part<'_>,
    ) -> Result<Appended, RecordingError> {
        let mut attempt = 1;
        loop {
            let result = match self.write(id, current, part) {
                Err(e) if is_full(&e) => {
                    self.free_for(self.part_frames_bytes(&part))?;
                    match self.write(id, current, part) {
                        // A check is offered again: not stored, and not lost.
                        Err(e) if is_full(&e) && part.reads.is_none() => {
                            close_lines(part.lines);
                            self.count_dropped(id, part.rows());
                            Ok(Appended {
                                dropped: part.rows(),
                                ..Appended::default()
                            })
                        }
                        other => other,
                    }
                }
                other => other,
            };
            match result {
                Err(e) if is_busy(&e) && attempt < WRITE_ATTEMPTS => attempt += 1,
                other => return other,
            }
        }
    }

    /// What a small write can add to the write-ahead log.
    fn small_write_bytes(&self) -> u64 {
        SMALL_WRITE_FRAMES * (self.page_size + WAL_FRAME_HEADER)
    }

    /// What writing `part` can add to the write-ahead log: its data, about twice over for its
    /// index and overflow pages, and the pages any write touches.
    fn part_frames_bytes(&self, part: &Part<'_>) -> u64 {
        let lines: u64 = part.lines.iter().map(line_cost).sum();
        let events: u64 = part.events.iter().map(event_cost).sum();
        let samples: u64 = part.samples.iter().map(sample_cost).sum();
        2 * (lines + events + samples) + self.small_write_bytes()
    }

    /// [`Self::wal_has_room`] for a small write, as an error.
    fn ensure_wal_room(&mut self) -> Result<(), RecordingError> {
        if self.wal_has_room(self.small_write_bytes()) {
            Ok(())
        } else {
            Err(RecordingError::LogFull)
        }
    }

    /// Whether the write-ahead log can take `needed` more bytes and stay within its limit. If not
    /// it is checkpointed without waiting; while a reader keeps that from reclaiming it, writes
    /// are suspended. A write bigger than the whole limit needs an empty log.
    fn wal_has_room(&mut self, needed: u64) -> bool {
        let needed = needed.min(self.wal_limit);
        if self.wal_bytes() + needed <= self.wal_limit {
            return true;
        }
        if self.conn.busy_timeout(Duration::ZERO).is_err() {
            return false;
        }
        let blocked = self
            .conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                row.get::<_, i64>(0)
            });
        if let Err(error) = self.conn.busy_timeout(self.busy_timeout) {
            tracing::warn!(%error, "cannot restore the recordings lock timeout");
        }
        matches!(blocked, Ok(0)) && self.wal_bytes() + needed <= self.wal_limit
    }

    fn wal_bytes(&self) -> u64 {
        std::fs::metadata(&self.wal_path).map_or(0, |meta| meta.len())
    }

    /// Adds to a recording's count of rows that were never stored, now or once the database takes
    /// writes again.
    pub(super) fn count_dropped(&mut self, id: RecordingId, rows: u64) {
        if rows == 0 {
            return;
        }
        self.losses += 1;
        if !self.wal_has_room(self.small_write_bytes()) || self.save_dropped(id.0, rows).is_err() {
            self.defer_dropped(id.0, rows);
        }
    }

    /// Notes checks none of whose rows could be kept, now or once the database takes writes.
    pub(crate) fn note_checks(&mut self, id: RecordingId, checks: &[CheckReads]) {
        self.defer_checks(id, checks);
        self.flush_checks();
    }

    fn defer_checks(&mut self, id: RecordingId, checks: &[CheckReads]) {
        let waiting = self.deferred_checks.entry(id.0).or_default();
        waiting.extend_from_slice(checks);
        waiting.drain(..waiting.len().saturating_sub(MAX_DEFERRED_CHECKS));
    }

    /// Notes the checks that had to wait, if the database takes writes.
    fn flush_checks(&mut self) {
        for (id, checks) in std::mem::take(&mut self.deferred_checks) {
            if let Err(error) = self.save_checks(RecordingId(id), &checks) {
                tracing::debug!(%error, "a recording's missed checks are not noted yet");
                self.defer_checks(RecordingId(id), &checks);
            }
        }
    }

    /// Says a recording just stopped was read up to its end, for each track.
    pub(crate) fn read_to_end(&mut self, id: RecordingId, events: bool, usage: bool) {
        self.flush_checks();
        if self.deferred_checks.contains_key(&id.0) {
            return;
        }
        // Not said is safe: its end then reads as not known.
        if let Err(error) = self.conn.execute(
            "UPDATE recordings SET events_to_end = ?2, usage_to_end = ?3 WHERE id = ?1",
            params![id.0, events, usage],
        ) {
            tracing::debug!(%error, "a recording's end is not noted as read");
        }
    }

    /// Whether this store knows how the last checks of running recording `id` went: it runs here,
    /// and none waits to be noted.
    pub(super) fn knows_checks(&self, id: RecordingId) -> Result<bool, RecordingError> {
        let owner: Option<String> = self
            .conn
            .query_row(
                "SELECT owner FROM recordings WHERE id = ?1",
                [id.0],
                |row| row.get(0),
            )
            .optional()?;
        Ok(owner.as_ref() == Some(&self.owner.token) && !self.deferred_checks.contains_key(&id.0))
    }

    fn save_checks(
        &mut self,
        id: RecordingId,
        checks: &[CheckReads],
    ) -> Result<(), RecordingError> {
        self.ensure_wal_room()?;
        let tx = self.conn.transaction()?;
        for reads in checks {
            save_reads(&tx, id, reads, true)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// The recordings not ended that reached their size limit starred, oldest first.
    pub(super) fn full(&self) -> Result<Vec<RecordingId>, RecordingError> {
        let mut query = self.conn.prepare_cached(
            "SELECT id FROM recordings WHERE ended_ms IS NULL AND full_ms IS NOT NULL ORDER BY id",
        )?;
        let ids = query.query_map([], |row| row.get(0).map(RecordingId))?;
        Ok(ids.collect::<Result<_, _>>()?)
    }

    /// How often what the recordings did not capture has changed.
    pub(super) fn losses(&self) -> u64 {
        self.losses
    }

    /// Adds the dropped rows not saved yet to a list of recordings.
    pub(super) fn add_deferred_drops(&self, listed: &mut [super::RecordingSummary]) {
        for summary in listed {
            let deferred = self.deferred_drops.get(&summary.id.0).copied();
            summary.uncaptured.dropped_rows += deferred.unwrap_or(0);
        }
    }

    /// Dropped rows that are in no saved count.
    pub(super) fn uncounted_drops(&self) -> u64 {
        self.lost_counts + self.deferred_drops.values().sum::<u64>()
    }

    fn save_dropped(&self, id: i64, rows: u64) -> Result<(), RecordingError> {
        self.conn.execute(
            "UPDATE recordings SET dropped_rows = dropped_rows + ?2 WHERE id = ?1",
            params![id, rows as i64],
        )?;
        Ok(())
    }

    fn defer_dropped(&mut self, id: i64, rows: u64) {
        if self.deferred_drops.len() >= MAX_DEFERRED_COUNTS
            && !self.deferred_drops.contains_key(&id)
        {
            tracing::warn!(rows, "cannot keep count of dropped recording rows");
            self.lost_counts += rows;
            return;
        }
        *self.deferred_drops.entry(id).or_default() += rows;
    }

    /// Saves the dropped-row counts that had to wait, if the database takes writes.
    pub(super) fn flush_dropped_counts(&mut self) {
        self.flush_checks();
        if self.deferred_drops.is_empty() || !self.wal_has_room(self.small_write_bytes()) {
            return;
        }
        for (id, rows) in std::mem::take(&mut self.deferred_drops) {
            if self.save_dropped(id, rows).is_err() {
                self.defer_dropped(id, rows);
            }
        }
    }

    /// Counts `rows` whose recording is not known on every running one, since any of them may be
    /// the one that lost them.
    pub(super) fn count_on_running(&mut self, rows: u64) -> Result<(), RecordingError> {
        let ids: Vec<i64> = self
            .conn
            .prepare("SELECT id FROM recordings WHERE ended_ms IS NULL AND owner = ?1")?
            .query_map([&self.owner.token], |row| row.get(0))?
            .collect::<Result<_, _>>()?;
        for id in ids {
            self.count_dropped(RecordingId(id), rows);
        }
        Ok(())
    }

    /// `rows` of `id` were lost before reaching the store, from these already closed sources.
    pub(super) fn record_loss(&mut self, id: RecordingId, rows: u64, sources: &[LogSource]) {
        if rows > 0 {
            self.count_dropped(id, rows);
        }
        for source in sources {
            self.write_marker(id, source, now_ms());
        }
    }

    /// Writes what a closed source has lost so far on its one gap marker. A marker that cannot be
    /// written keeps its count for the next try: the rows are in `dropped_rows` either way.
    fn write_marker(&mut self, id: RecordingId, source: &LogSource, at_ms: i64) {
        let Some((row, total, pending)) = source.take_for_marker() else {
            return;
        };
        if !self.wal_has_room(self.small_write_bytes()) {
            source.marker_failed(pending);
            return;
        }
        match self.save_marker(id, source, row, total, at_ms) {
            Ok(Some(row)) => source.marker_written(row, total),
            Ok(None) => source.marker_failed(pending),
            Err(error) => {
                tracing::debug!(%error, "cannot write a recording gap marker");
                source.marker_failed(pending);
            }
        }
    }

    /// Updates the marker at `row`, or adds one if it was evicted and the budget has room.
    fn save_marker(
        &mut self,
        id: RecordingId,
        source: &LogSource,
        row: Option<i64>,
        total: u64,
        at_ms: i64,
    ) -> Result<Option<i64>, RecordingError> {
        let text = gap_text(total, source.has_loss());
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(row) = row {
            let updated = tx.execute(
                "UPDATE log_lines SET text = ?3 WHERE id = ?1 AND recording_id = ?2",
                params![row, id.0, text],
            )?;
            if updated > 0 {
                tx.commit()?;
                return Ok(Some(row));
            }
        }
        let cost = stored_cost(source.pod().len() + source.container().len() + text.len());
        let (bytes, starred): (i64, bool) = tx.query_row(
            "SELECT bytes, starred FROM recordings WHERE id = ?1",
            [id.0],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if starred && bytes as u64 + cost > self.retention.max_recording_bytes {
            return Ok(None);
        }
        let row = tx.query_row(
            "INSERT INTO log_lines (recording_id, at_ms, pod, container, text, truncated, bytes)
             VALUES (?1, ?2, ?3, ?4, ?5, 1, ?6) RETURNING id",
            params![
                id.0,
                at_ms,
                source.pod(),
                source.container(),
                text,
                cost as i64
            ],
            |r| r.get(0),
        )?;
        tx.execute(
            "UPDATE recordings SET bytes = bytes + ?2 WHERE id = ?1",
            params![id.0, cost as i64],
        )?;
        tx.commit()?;
        Ok(Some(row))
    }

    /// Removes what is past its age, then whatever is over the total budget.
    pub fn apply_retention(&mut self, now_ms: i64) -> Result<(), RecordingError> {
        let small = self.small_write_bytes();
        if !self.wal_has_room(small) {
            return Ok(());
        }
        let age = i64::try_from(self.retention.max_age.as_millis()).unwrap_or(i64::MAX);
        let cutoff = now_ms.saturating_sub(age);
        let ids: Vec<i64> = self
            .conn
            .prepare("SELECT id FROM recordings WHERE starred = 0")?
            .query_map([], |row| row.get(0))?
            .collect::<Result<_, _>>()?;
        for id in ids {
            for table in ROW_TABLES {
                while self.wal_has_room(small)
                    && self.expire_chunk(table, id, cutoff)? == RETENTION_CHUNK
                {}
            }
            while self.wal_has_room(small) && self.expire_gaps(id, cutoff)? == RETENTION_CHUNK {}
        }
        if !self.wal_has_room(small) {
            return Ok(());
        }
        self.conn.execute(
            "DELETE FROM recordings WHERE starred = 0 AND ended_ms IS NOT NULL AND ended_ms < ?1
             AND NOT EXISTS (SELECT 1 FROM log_lines l WHERE l.recording_id = recordings.id)
             AND NOT EXISTS (SELECT 1 FROM events e WHERE e.recording_id = recordings.id)
             AND NOT EXISTS (SELECT 1 FROM metric_samples m WHERE m.recording_id = recordings.id)",
            [cutoff],
        )?;
        self.vacuum()?;
        if self.used_bytes()? > self.file_budget {
            self.start_eviction()?;
            self.evict_step()?;
        }
        Ok(())
    }

    /// Deletes up to [`RETENTION_CHUNK`] expired rows in one transaction; how many it deleted.
    fn expire_chunk(&mut self, table: &str, id: i64, cutoff: i64) -> Result<i64, RecordingError> {
        let tx = self.conn.transaction()?;
        let (mut deleted, mut freed) = (0i64, 0i64);
        {
            let mut delete = tx.prepare_cached(&format!(
                "DELETE FROM {table} WHERE id IN
                 (SELECT id FROM {table} WHERE recording_id = ?1 AND at_ms < ?2
                  ORDER BY at_ms, id LIMIT ?3)
                 RETURNING bytes"
            ))?;
            let mut rows = delete.query(params![id, cutoff, RETENTION_CHUNK])?;
            while let Some(row) = rows.next()? {
                deleted += 1;
                freed += row.get::<_, i64>(0)?;
            }
        }
        tx.execute(
            "UPDATE recordings SET bytes = MAX(bytes - ?2, 0) WHERE id = ?1",
            params![id, freed],
        )?;
        if deleted > 0 {
            note_evicted(&tx, id, table, cutoff.saturating_sub(1))?;
        }
        tx.commit()?;
        Ok(deleted)
    }

    /// Deletes up to [`RETENTION_CHUNK`] closed gaps that ended before `cutoff`; how many.
    fn expire_gaps(&mut self, id: i64, cutoff: i64) -> Result<i64, RecordingError> {
        let tx = self.conn.transaction()?;
        let removed = tx.execute(
            "DELETE FROM gaps WHERE id IN
             (SELECT id FROM gaps WHERE recording_id = ?1 AND to_ms IS NOT NULL AND to_ms < ?2
              ORDER BY from_ms, id LIMIT ?3)",
            params![id, cutoff, RETENTION_CHUNK],
        )? as i64;
        tx.execute(
            "UPDATE recordings SET bytes = MAX(bytes - ?2, 0) WHERE id = ?1",
            params![id, removed * GAP_COST as i64],
        )?;
        tx.commit()?;
        Ok(removed)
    }

    /// The bytes of the file in use, free pages aside.
    pub fn used_bytes(&self) -> Result<u64, RecordingError> {
        let pages: i64 = self
            .conn
            .pragma_query_value(None, "page_count", |row| row.get(0))?;
        let free: i64 = self
            .conn
            .pragma_query_value(None, "freelist_count", |row| row.get(0))?;
        Ok((pages - free).max(0) as u64 * self.page_size)
    }

    fn check(&self, id: RecordingId, current: &ConnectionIdentity) -> Result<(), RecordingError> {
        check_on(&self.conn, id, current).map(|_| ())
    }

    /// The batch as it may be stored, the log sources it touched, and how many lines were
    /// withheld because their stream had a loss.
    fn scrubbed(&mut self, batch: Batch) -> (Batch, Vec<LogSource>, u64) {
        let Batch {
            lines,
            events,
            samples,
        } = batch;
        let mut sources: Vec<LogSource> = Vec::new();
        let mut withheld = 0;
        let lines = lines
            .into_iter()
            .filter_map(|line| {
                sources.push(line.source.clone());
                let Some(text) = line.source.admit(&line, MAX_TEXT_BYTES) else {
                    withheld += 1;
                    return None;
                };
                Some(LogRow { text, ..line })
            })
            .collect();
        sources.sort_unstable_by_key(LogSource::key);
        sources.dedup_by_key(|source| source.key());
        let events = events
            .into_iter()
            .map(|event| EventRow {
                at_ms: event.at_ms,
                kind: event.kind,
                reason: whole_or_cut(scrub(&event.reason), MAX_NAME_BYTES),
                object_kind: clipped(event.object_kind, MAX_NAME_BYTES).0,
                object_name: clipped(event.object_name, MAX_NAME_BYTES).0,
                message: whole_or_cut(scrub(&event.message), MAX_TEXT_BYTES),
                count: event.count,
            })
            .collect();
        let samples = samples
            .into_iter()
            .map(|sample| SampleRow {
                pod: clipped(sample.pod, MAX_NAME_BYTES).0,
                ..sample
            })
            .collect();
        let clean = Batch {
            lines,
            events,
            samples,
        };
        (clean, sources, withheld)
    }

    fn write(
        &mut self,
        id: RecordingId,
        current: &ConnectionIdentity,
        batch: Part<'_>,
    ) -> Result<Appended, RecordingError> {
        let budget = self.retention.max_recording_bytes - MARKER_RESERVE;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Accepting {
            starred,
            bytes: before,
            full,
        } = check_on(&tx, id, current)?;
        // A starred recording keeps what it has, so its budget limits what comes in. Once a row
        // did not fit nothing more goes in, however small: it says it stopped there.
        let mut room = if starred && full {
            0
        } else if starred {
            budget.saturating_sub(before)
        } else {
            budget
        };
        let mut added = 0u64;
        let mut outcome = Appended::default();
        let mut refused: Vec<&LogSource> = Vec::new();
        // Where a starred recording ran out of room: the first line refused, if it was one.
        let mut out_of_room = false;
        let mut ended_at: Option<(i64, &LogSource)> = None;
        let mut admit = |cost: u64| {
            if cost > room {
                if starred {
                    // From here on nothing fits, so what is kept has no hole before its end.
                    room = 0;
                    out_of_room = true;
                }
                outcome.dropped += 1;
                return false;
            }
            if starred {
                room -= cost;
            }
            added += cost;
            outcome.stored += 1;
            true
        };
        {
            let mut insert = tx.prepare_cached(
                "INSERT INTO log_lines (recording_id, at_ms, pod, container, text, truncated, bytes)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )?;
            for l in batch.lines {
                let cost = line_cost(l);
                // A row refused here closes its stream, so nothing after it may be stored.
                if !l.source.is_closed_at(l.seq) && admit(cost) {
                    insert.execute(params![
                        id.0,
                        l.at_ms,
                        l.source.pod(),
                        l.source.container(),
                        l.text,
                        l.truncated,
                        cost as i64
                    ])?;
                } else {
                    // A line with no room in a starred recording was still redacted in its
                    // place, so its stream can store text again once there is room.
                    if !starred || l.source.is_closed_at(l.seq) {
                        l.source.close_at(l.seq);
                    } else if !full {
                        ended_at.get_or_insert((l.at_ms, &l.source));
                    }
                    refused.push(&l.source);
                }
            }
            let mut insert = tx.prepare_cached(
                "INSERT INTO events
                 (recording_id, at_ms, kind, reason, object_kind, object_name, message, count, bytes)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            )?;
            for e in batch.events {
                let cost = event_cost(e);
                if admit(cost) {
                    insert.execute(params![
                        id.0,
                        e.at_ms,
                        e.kind.column(),
                        e.reason,
                        e.object_kind,
                        e.object_name,
                        e.message,
                        e.count,
                        cost as i64
                    ])?;
                }
            }
            let mut insert = tx.prepare_cached(
                "INSERT INTO metric_samples
                 (recording_id, at_ms, pod, cpu_millicores, memory_bytes, bytes)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?;
            for s in batch.samples {
                let cost = sample_cost(s);
                if admit(cost) {
                    insert.execute(params![
                        id.0,
                        s.at_ms,
                        s.pod,
                        s.cpu_millicores,
                        s.memory_bytes,
                        cost as i64
                    ])?;
                }
            }
        }
        let mut total = before + added;
        if !starred && total > budget {
            total = total.saturating_sub(evict_oldest(&tx, id.0, total - budget, &NO_FLOOR)?);
        }
        // Lines skipped for an earlier refusal in this part are dropped rows too.
        let dropped = outcome.stored + outcome.dropped;
        outcome.dropped += batch.rows().saturating_sub(dropped);
        let mut told = outcome.dropped > 0;
        if out_of_room && !full {
            tx.execute(
                "UPDATE recordings SET full_ms = ?2 WHERE id = ?1",
                params![id.0, now_ms()],
            )?;
            let (at_ms, pod, container) = ended_at.map_or_else(
                || (now_ms(), "recording", "flint"),
                |(at_ms, source)| (at_ms, source.pod(), source.container()),
            );
            let cost = stored_cost(pod.len() + container.len() + FULL_TEXT.len());
            tx.execute(
                "INSERT INTO log_lines (recording_id, at_ms, pod, container, text, truncated, bytes)
                 VALUES (?1, ?2, ?3, ?4, ?5, 0, ?6)",
                params![id.0, at_ms, pod, container, FULL_TEXT, cost as i64],
            )?;
            total += cost;
        }
        if let Some(reads) = batch.reads {
            // Rows of the check that did not fit leave its time unread.
            told |= save_reads(&tx, id, reads, outcome.dropped == 0 && !(starred && full))?;
        }
        tx.execute(
            "UPDATE recordings SET bytes = ?2, dropped_rows = dropped_rows + ?3 WHERE id = ?1",
            params![id.0, total as i64, outcome.dropped as i64],
        )?;
        tx.commit()?;
        refused.iter().for_each(|source| source.count_lost(1));
        self.losses += u64::from(told);
        Ok(outcome)
    }

    /// Evicts the oldest rows of the oldest unstarred recordings, toward 90% of the file budget,
    /// in one go: for opening, when nothing else waits on the writer.
    fn make_room(&mut self) -> Result<(), RecordingError> {
        self.start_eviction()?;
        while self.evict_step()? {}
        Ok(())
    }

    /// Evicts the oldest rows, oldest recording first, until pages of at least `bytes` (and at
    /// least one page) are free, or nothing is left to evict: for a write the full file refused.
    /// Rows deleted free a page only once all of its rows are gone, so it goes by the pages
    /// freed, not by the rows' bytes.
    pub(super) fn free_for(&mut self, bytes: u64) -> Result<(), RecordingError> {
        let before = self.used_bytes()?;
        let need = bytes.max(self.page_size);
        let step = self.evict_step_bytes();
        while before.saturating_sub(self.used_bytes()?) < need && self.wal_has_room(2 * step) {
            if self.evict_from_oldest(step, &NO_FLOOR)?.is_none() {
                break;
            }
        }
        Ok(())
    }

    /// Starts an eviction pass when the file is past 90% of its budget and none is running.
    /// One pass frees at most a tenth of the budget: starred data can keep the file above that
    /// mark for good, and must not cost the unstarred recordings everything they hold.
    pub(super) fn start_eviction(&mut self) -> Result<(), RecordingError> {
        if self.evict_left > 0 {
            return Ok(());
        }
        let target = self.file_budget / 10 * 9;
        let used = self.used_bytes()?;
        if used > target {
            let mut floor = NO_FLOOR;
            for (newest, e) in floor.iter_mut().zip(EVICTABLE.iter()) {
                *newest = self
                    .conn
                    .query_row(&format!("SELECT MAX(id) FROM {}", e.table), [], |row| {
                        row.get::<_, Option<i64>>(0)
                    })?
                    .unwrap_or(0);
            }
            self.evict_floor = floor;
            self.evict_left = (used - target).clamp(MIN_EVICT_BYTES, self.file_budget / 10);
        }
        Ok(())
    }

    /// Whether an eviction pass is running.
    pub(super) fn evicting(&self) -> bool {
        self.evict_left > 0
    }

    /// The most one eviction step frees.
    fn evict_step_bytes(&self) -> u64 {
        MAX_EVICT_TX_BYTES.min((self.wal_limit / 4).max(1))
    }

    /// One step of the running eviction pass: one transaction that frees at most
    /// [`Self::evict_step_bytes`]. Says whether the pass goes on. A pass with nothing left to
    /// free, or no room in the write-ahead log, ends and gives its free pages back.
    pub(super) fn evict_step(&mut self) -> Result<bool, RecordingError> {
        if self.evict_left == 0 {
            return Ok(false);
        }
        let stepped = self.evict_one_step();
        if !matches!(stepped, Ok(true)) {
            // A failed step ends the pass: the next append or retention starts a new one.
            self.evict_left = 0;
            self.evict_floor = NO_FLOOR;
            self.vacuum()?;
        }
        stepped
    }

    /// One step: ends the pass once the file is back under 90% of its budget, or when no
    /// recording has rows older than the pass left.
    fn evict_one_step(&mut self) -> Result<bool, RecordingError> {
        let step = self.evict_step_bytes();
        if !self.wal_has_room(2 * step) || self.used_bytes()? <= self.file_budget / 10 * 9 {
            return Ok(false);
        }
        let floor = self.evict_floor;
        let Some(freed) = self.evict_from_oldest(self.evict_left.min(step), &floor)? else {
            return Ok(false);
        };
        self.evict_left = self.evict_left.saturating_sub(freed);
        Ok(self.evict_left > 0)
    }

    /// Evicts up to `want` bytes of rows at or below `floor` from the oldest unstarred recording
    /// that has any, in one transaction. The bytes freed, or `None` when no recording has any.
    fn evict_from_oldest(
        &mut self,
        want: u64,
        floor: &Floor,
    ) -> Result<Option<u64>, RecordingError> {
        let ids: Vec<i64> = self
            .conn
            .prepare_cached(
                "SELECT id FROM recordings WHERE starred = 0 AND bytes > 0
                 ORDER BY started_ms, id",
            )?
            .query_map([], |row| row.get(0))?
            .collect::<Result<_, _>>()?;
        for id in ids {
            let tx = self.conn.transaction()?;
            let freed = evict_oldest(&tx, id, want, floor)?;
            if freed > 0 {
                tx.execute(
                    "UPDATE recordings SET bytes = MAX(bytes - ?2, 0) WHERE id = ?1",
                    params![id, freed as i64],
                )?;
                tx.commit()?;
                return Ok(Some(freed));
            }
            // No rows at all means the count was off: it must not be picked again. Rows newer
            // than `floor` only, it keeps.
            if !has_rows(&tx, id)? {
                tx.execute("UPDATE recordings SET bytes = 0 WHERE id = ?1", [id])?;
            }
            tx.commit()?;
        }
        Ok(None)
    }

    /// Gives free pages back to the file system, as many as the write-ahead log has room to move.
    fn vacuum(&mut self) -> Result<(), RecordingError> {
        let step = (self.wal_limit / 4).max(self.page_size);
        if !self.wal_has_room(step) {
            return Ok(());
        }
        let pages = step / (self.page_size + WAL_FRAME_HEADER);
        let mut statement = self
            .conn
            .prepare(&format!("PRAGMA incremental_vacuum({})", pages.max(1)))?;
        let mut rows = statement.query([])?;
        while rows.next()?.is_some() {}
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn set_busy_timeout(&mut self, timeout: Duration) {
        self.busy_timeout = timeout;
        self.conn.busy_timeout(timeout).unwrap();
    }

    #[cfg(test)]
    pub(super) fn connection(&self) -> &Connection {
        &self.conn
    }
}

/// What a recording that may take rows holds.
struct Accepting {
    starred: bool,
    bytes: u64,
    /// Starred, it reached its size limit.
    full: bool,
}

/// Whether `id` may take rows from `current` now, and what it holds if so.
fn check_on(
    conn: &Connection,
    id: RecordingId,
    current: &ConnectionIdentity,
) -> Result<Accepting, RecordingError> {
    type Row = (Vec<u8>, bool, Option<i64>, bool, i64, bool, bool);
    let row: Option<Row> = conn
        .query_row(
            "SELECT c.identity, c.enabled, r.ended_ms, r.starred, r.bytes,
                    EXISTS (SELECT 1 FROM gaps g WHERE g.recording_id = r.id AND g.to_ms IS NULL),
                    r.full_ms IS NOT NULL
             FROM recordings r JOIN clusters c ON c.id = r.cluster_id WHERE r.id = ?1",
            [id.0],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            },
        )
        .optional()?;
    let Some((identity, enabled, ended, starred, bytes, paused, full)) = row else {
        return Err(RecordingError::UnknownRecording);
    };
    if identity != current.as_bytes() {
        return Err(RecordingError::ConnectionChanged);
    }
    if !enabled {
        return Err(RecordingError::Disabled);
    }
    if ended.is_some() {
        return Err(RecordingError::Ended);
    }
    if paused {
        return Err(RecordingError::Paused);
    }
    Ok(Accepting {
        starred,
        bytes: bytes as u64,
        full,
    })
}

/// Where a recording's rows to evict are, oldest first across all of them: the row tables, then
/// its closed gaps.
struct Evictable {
    table: &'static str,
    /// The column rows are ordered by.
    time: &'static str,
    /// What one row frees.
    bytes: &'static str,
    /// Which of the table's rows may go.
    only: &'static str,
}

const GAP_COST_SQL: &str = "64";
const _: () = assert!(GAP_COST == 64, "GAP_COST_SQL must say GAP_COST");

/// The newest row id of each [`EVICTABLE`] table that may be evicted.
type Floor = [i64; EVICTABLE.len()];
const NO_FLOOR: Floor = [i64::MAX; EVICTABLE.len()];

const EVICTABLE: [Evictable; 4] = [
    Evictable {
        table: ROW_TABLES[0],
        time: "at_ms",
        bytes: "bytes",
        only: "",
    },
    Evictable {
        table: ROW_TABLES[1],
        time: "at_ms",
        bytes: "bytes",
        only: "",
    },
    Evictable {
        table: ROW_TABLES[2],
        time: "at_ms",
        bytes: "bytes",
        only: "",
    },
    Evictable {
        table: "gaps",
        time: "from_ms",
        bytes: GAP_COST_SQL,
        only: "AND to_ms IS NOT NULL",
    },
];

/// Deletes a recording's oldest rows and closed gaps, oldest first across all tables, until
/// `want` bytes are gone or it has none left, and returns the bytes freed. The caller updates the
/// recording's byte count.
///
/// Rows go in runs: the oldest rows of one table up to the oldest row of any other, at most
/// [`EVICT_CHUNK`] at a time, each run one read and one delete.
///
/// Only rows whose id is at or below their table's `floor` go.
fn evict_oldest(
    conn: &Connection,
    recording: i64,
    want: u64,
    floor: &Floor,
) -> Result<u64, RecordingError> {
    let mut freed = 0u64;
    while freed < want {
        // Each table's oldest row, as (time, table).
        let mut heads = Vec::with_capacity(EVICTABLE.len());
        for (index, e) in EVICTABLE.iter().enumerate() {
            let head: Option<i64> = conn
                .prepare_cached(&format!(
                    "SELECT {time} FROM {table} WHERE recording_id = ?1 {only} AND id <= ?2
                     ORDER BY {time}, id LIMIT 1",
                    time = e.time,
                    table = e.table,
                    only = e.only,
                ))?
                .query_row(params![recording, floor[index]], |row| row.get(0))
                .optional()?;
            heads.extend(head.map(|time| (time, index)));
        }
        heads.sort_unstable();
        let Some(&(_, index)) = heads.first() else {
            break;
        };
        // This table's rows go up to the next table's oldest; on the same time, the earlier
        // table's rows go first.
        let until = match heads.get(1) {
            Some(&(time, next)) if index < next => time,
            Some(&(time, _)) => time.saturating_sub(1),
            None => i64::MAX,
        };
        let e = &EVICTABLE[index];
        let below = floor[index];
        let mut last = None;
        {
            let mut select = conn.prepare_cached(&format!(
                "SELECT {time}, id, {bytes} FROM {table} WHERE recording_id = ?1 {only}
                 AND {time} <= ?2 AND id <= ?4 ORDER BY {time}, id LIMIT ?3",
                time = e.time,
                bytes = e.bytes,
                table = e.table,
                only = e.only,
            ))?;
            let mut rows = select.query(params![recording, until, EVICT_CHUNK, below])?;
            while freed < want
                && let Some(row) = rows.next()?
            {
                last = Some((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?));
                freed += row.get::<_, i64>(2)?.max(0) as u64;
            }
        }
        let Some((time, id)) = last else {
            break;
        };
        conn.prepare_cached(&format!(
            "DELETE FROM {table} WHERE recording_id = ?1 {only} AND id <= ?4
             AND ({time} < ?2 OR ({time} = ?2 AND id <= ?3))",
            time = e.time,
            table = e.table,
            only = e.only,
        ))?
        .execute(params![recording, time, id, below])?;
        note_evicted(conn, recording, e.table, time)?;
    }
    Ok(freed)
}

/// Whether `recording` has any row or closed gap eviction could take.
fn has_rows(conn: &Connection, recording: i64) -> Result<bool, RecordingError> {
    for e in &EVICTABLE {
        let found = conn
            .prepare_cached(&format!(
                "SELECT 1 FROM {table} WHERE recording_id = ?1 {only} LIMIT 1",
                table = e.table,
                only = e.only,
            ))?
            .query_row([recording], |_| Ok(()))
            .optional()?;
        if found.is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Marks each line's stream as having lost it.
fn close_lines(lines: &[LogRow]) {
    for line in lines {
        line.source.close_at(line.seq);
        line.source.count_lost(1);
    }
}

/// `text` if it fits in `max` bytes, or only the cut marker: part of a value is still a secret.
fn whole_or_cut(text: String, max: usize) -> String {
    if text.len() <= max {
        text
    } else {
        CUT_MARKER.to_owned()
    }
}

/// `text` cut to at most `max` bytes at a character boundary, and whether it was cut. For names
/// only: log and event text goes through [`whole_or_cut`].
pub(super) fn clipped(mut text: String, max: usize) -> (String, bool) {
    if text.len() <= max {
        return (text, false);
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    (text, true)
}

/// Makes the database and its side files owner-only before SQLite opens them, creating the
/// database if needed. SQLite gives new side files the database's mode. Never call it once SQLite
/// has the file open: use [`check_files`].
fn prepare_files(path: &Path) -> Result<(), RecordingError> {
    check_files(path)?;
    let created = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(OWNER_ONLY)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path);
    match created {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Keeps the database and its side files owner-only, by path alone. A link or anything else that
/// is not a regular file is refused.
fn check_files(path: &Path) -> Result<(), RecordingError> {
    for suffix in ["", "-wal", "-shm"] {
        let file = side_file(path, suffix);
        match std::fs::symlink_metadata(&file) {
            Ok(meta) if !meta.file_type().is_file() => return Err(RecordingError::NotAFile),
            Ok(meta) if meta.permissions().mode() & 0o777 != OWNER_ONLY => {
                std::fs::set_permissions(&file, std::fs::Permissions::from_mode(OWNER_ONLY))?;
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}
