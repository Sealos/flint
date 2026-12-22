//! The recordings database's tables. Every value has a typed column.

use rusqlite::{Connection, TransactionBehavior};

use super::store::RecordingError;

/// `PRAGMA user_version` of this schema: how many of [`MIGRATIONS`] a database has had.
pub(super) const VERSION: i64 = MIGRATIONS.len() as i64;

/// Each schema change, in order. Version `n` is the database after the first `n`. Only ever
/// append: a database already at some version has had every step up to it.
const MIGRATIONS: &[&str] = &[TABLES, OWNERS, INTERRUPTED, UNCAPTURED, LOSSES];

/// The first version whose recordings name their writer ([`OWNERS`]).
pub(super) const OWNERS_VERSION: i64 = 2;

/// The first version that marks recordings a gone writer left open ([`INTERRUPTED`]).
pub(super) const INTERRUPTED_VERSION: i64 = 3;

/// The first version that says what a recording did not capture ([`UNCAPTURED`]).
pub(super) const UNCAPTURED_VERSION: i64 = 4;

/// The first version that says which logs are missing ([`LOSSES`]).
pub(super) const LOSSES_VERSION: i64 = 5;

/// The tables holding a recording's rows, each with `id`, `recording_id`, `at_ms` and `bytes`.
pub(super) const ROW_TABLES: [&str; 3] = ["log_lines", "events", "metric_samples"];

const TABLES: &str = "
CREATE TABLE clusters (
    id INTEGER PRIMARY KEY,
    identity BLOB NOT NULL UNIQUE CHECK (length(identity) = 32),
    context TEXT NOT NULL,
    enabled INTEGER NOT NULL DEFAULT 0 CHECK (enabled IN (0, 1))
) STRICT;

CREATE TABLE recordings (
    id INTEGER PRIMARY KEY AUTOINCREMENT, -- never reused: a stale stream's id matches nothing

    cluster_id INTEGER NOT NULL REFERENCES clusters (id) ON DELETE CASCADE,
    namespace TEXT NOT NULL,
    target_kind TEXT NOT NULL CHECK (target_kind IN ('workload', 'pod', 'selector')),
    workload_kind TEXT NOT NULL DEFAULT '',
    target TEXT NOT NULL,
    started_ms INTEGER NOT NULL,
    ended_ms INTEGER,
    starred INTEGER NOT NULL DEFAULT 0 CHECK (starred IN (0, 1)),
    bytes INTEGER NOT NULL DEFAULT 0 CHECK (bytes >= 0),
    dropped_rows INTEGER NOT NULL DEFAULT 0 CHECK (dropped_rows >= 0)
) STRICT;
CREATE UNIQUE INDEX recordings_running
    ON recordings (cluster_id, namespace, target_kind, workload_kind, target)
    WHERE ended_ms IS NULL;

CREATE TABLE log_lines (
    id INTEGER PRIMARY KEY,
    recording_id INTEGER NOT NULL REFERENCES recordings (id) ON DELETE CASCADE,
    at_ms INTEGER NOT NULL,
    pod TEXT NOT NULL,
    container TEXT NOT NULL,
    text TEXT NOT NULL,
    truncated INTEGER NOT NULL CHECK (truncated IN (0, 1)),
    bytes INTEGER NOT NULL
) STRICT;
CREATE INDEX log_lines_by_time ON log_lines (recording_id, at_ms);

CREATE TABLE events (
    id INTEGER PRIMARY KEY,
    recording_id INTEGER NOT NULL REFERENCES recordings (id) ON DELETE CASCADE,
    at_ms INTEGER NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('normal', 'warning')),
    reason TEXT NOT NULL,
    object_kind TEXT NOT NULL,
    object_name TEXT NOT NULL,
    message TEXT NOT NULL,
    count INTEGER NOT NULL,
    bytes INTEGER NOT NULL
) STRICT;
CREATE INDEX events_by_time ON events (recording_id, at_ms);

CREATE TABLE metric_samples (
    id INTEGER PRIMARY KEY,
    recording_id INTEGER NOT NULL REFERENCES recordings (id) ON DELETE CASCADE,
    at_ms INTEGER NOT NULL,
    pod TEXT NOT NULL,
    cpu_millicores INTEGER NOT NULL,
    memory_bytes INTEGER NOT NULL,
    bytes INTEGER NOT NULL
) STRICT;
CREATE INDEX metric_samples_by_time ON metric_samples (recording_id, at_ms);

CREATE TABLE gaps (
    id INTEGER PRIMARY KEY,
    recording_id INTEGER NOT NULL REFERENCES recordings (id) ON DELETE CASCADE,
    from_ms INTEGER NOT NULL,
    to_ms INTEGER,
    reason TEXT NOT NULL CHECK (reason IN ('sign_in_needed', 'disconnected'))
) STRICT;
CREATE UNIQUE INDEX gaps_open ON gaps (recording_id) WHERE to_ms IS NULL;
CREATE INDEX gaps_by_time ON gaps (recording_id, from_ms);
";

/// Which writer runs a recording: the token of the store that started it. Empty on rows from
/// before owners, which no writer runs.
const OWNERS: &str = "ALTER TABLE recordings ADD COLUMN owner TEXT NOT NULL DEFAULT '';";

/// Whether a recording was ended for a writer that had gone (crashed or force-quit) rather
/// than by its own: it then ends at the last it stored, and still lists as interrupted.
const INTERRUPTED: &str = "ALTER TABLE recordings
    ADD COLUMN interrupted INTEGER NOT NULL DEFAULT 0 CHECK (interrupted IN (0, 1));";

/// What a recording did not capture, besides its dropped rows and its gaps:
///
/// - `full_ms`: when a starred recording reached its size limit and stopped storing.
/// - `pods_left_out`: the most pods left out at once at an automatic recording's pod limit.
/// - `events_evicted_ms`, `usage_evicted_ms`: rows up to here made room for newer ones or passed
///   their age, so nothing can be said of that time any more.
/// - `events_to_end`, `usage_to_end`: the recording was stopped while its checks still read the
///   track, so what the last one had not reached yet is only the time since. Never set by a crash.
/// - `read_spans`: the times over which every check read a track whole.
/// - `track_reads`: how reading its events and its usage went, check by check. A recording from
///   before this has no row: how its reads went is not known.
const UNCAPTURED: &str = "
ALTER TABLE recordings ADD COLUMN full_ms INTEGER;
ALTER TABLE recordings
    ADD COLUMN pods_left_out INTEGER NOT NULL DEFAULT 0 CHECK (pods_left_out >= 0);

ALTER TABLE recordings ADD COLUMN events_evicted_ms INTEGER;
ALTER TABLE recordings ADD COLUMN usage_evicted_ms INTEGER;
ALTER TABLE recordings
    ADD COLUMN events_to_end INTEGER NOT NULL DEFAULT 0 CHECK (events_to_end IN (0, 1));
ALTER TABLE recordings
    ADD COLUMN usage_to_end INTEGER NOT NULL DEFAULT 0 CHECK (usage_to_end IN (0, 1));

CREATE TABLE read_spans (
    id INTEGER PRIMARY KEY,
    recording_id INTEGER NOT NULL REFERENCES recordings (id) ON DELETE CASCADE,
    track TEXT NOT NULL CHECK (track IN ('events', 'usage')),
    from_ms INTEGER NOT NULL,
    to_ms INTEGER NOT NULL
) STRICT;
CREATE INDEX read_spans_by_time ON read_spans (recording_id, track, from_ms);

CREATE TABLE track_reads (
    recording_id INTEGER NOT NULL REFERENCES recordings (id) ON DELETE CASCADE,
    track TEXT NOT NULL CHECK (track IN ('events', 'usage')),
    read_checks INTEGER NOT NULL CHECK (read_checks >= 0),
    missed_checks INTEGER NOT NULL CHECK (missed_checks >= 0),
    -- Of the last check that missed: why, and when.
    missed_why TEXT CHECK (missed_why IN
        ('denied', 'failed', 'not_installed', 'too_many', 'pods_denied', 'pods_failed',
         'workload_denied', 'workload_failed')),
    missed_ms INTEGER,
    -- When the checks missing now began to; NULL once one reads again.
    missing_since_ms INTEGER,
    -- When the last check that did not read all of the track was, missed or not.
    unread_ms INTEGER,
    PRIMARY KEY (recording_id, track)
) STRICT, WITHOUT ROWID;
";

/// What tells which logs are missing:
///
/// - `logs_evicted_ms`: lines up to here made room for newer ones or passed their age.
/// - indexes that find the marks of lost logs without reading a whole recording: the gap markers,
///   the only lines stored as truncated, and the events that say a failed container's log could
///   not be read.
const LOSSES: &str = "
ALTER TABLE recordings ADD COLUMN logs_evicted_ms INTEGER;
CREATE INDEX log_lines_lost ON log_lines (recording_id, at_ms) WHERE truncated = 1;
CREATE INDEX events_lost ON events (recording_id, at_ms) WHERE reason = 'FailedLogsMissing';
";

/// Brings a database up to the newest version, each step in a savepoint of its own with its
/// version, so a step that fails leaves the database at the version before it. A database of a
/// newer version is refused and left as it is.
///
/// The version is read under the write lock, held until every step is done: two writers opening
/// one database at once take turns, and the second finds it current.
pub(super) fn ensure(conn: &mut Connection) -> Result<(), RecordingError> {
    migrate(conn, MIGRATIONS)
}

/// A database as a build of schema `version` left it: its first `version` steps only.
#[cfg(test)]
pub(super) fn ensure_up_to(conn: &mut Connection, version: usize) -> Result<(), RecordingError> {
    migrate(conn, &MIGRATIONS[..version])
}

fn migrate(conn: &mut Connection, steps: &[&str]) -> Result<(), RecordingError> {
    let mut tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let version: i64 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
    let Some(pending) = usize::try_from(version).ok().and_then(|v| steps.get(v..)) else {
        return Err(RecordingError::UnknownSchema(version));
    };
    let mut failed = None;
    for (at, step) in pending.iter().enumerate() {
        let step_tx = tx.savepoint()?;
        let done = step_tx
            .execute_batch(step)
            .and_then(|()| step_tx.pragma_update(None, "user_version", version + at as i64 + 1));
        match done {
            Ok(()) => step_tx.commit()?,
            Err(error) => {
                // Dropped, the savepoint rolls this step back; the steps before it are kept.
                failed = Some(error);
                break;
            }
        }
    }
    tx.commit()?;
    failed.map_or(Ok(()), |error| Err(error.into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn version(conn: &Connection) -> i64 {
        conn.pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap()
    }

    #[test]
    fn a_new_database_gets_every_step() {
        let mut conn = Connection::open_in_memory().unwrap();
        ensure(&mut conn).unwrap();
        assert_eq!(version(&conn), VERSION);
        ensure(&mut conn).unwrap();
        assert_eq!(
            version(&conn),
            VERSION,
            "a current database is left as it is"
        );
    }

    #[test]
    fn an_older_database_gets_only_the_steps_it_lacks() {
        let mut conn = Connection::open_in_memory().unwrap();
        let steps = [
            "CREATE TABLE a (x INTEGER) STRICT;",
            "ALTER TABLE a ADD y INTEGER;",
        ];
        migrate(&mut conn, &steps[..1]).unwrap();
        assert_eq!(version(&conn), 1);
        migrate(&mut conn, &steps).unwrap();
        assert_eq!(version(&conn), 2);
        conn.execute("INSERT INTO a (x, y) VALUES (1, 2)", [])
            .unwrap();
    }

    // Two writers opening one older database at once: the second waits for the first and finds
    // it current, rather than running its steps again.
    #[test]
    fn writers_opening_at_once_migrate_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.sqlite");
        let steps = [
            "CREATE TABLE a (x INTEGER) STRICT;",
            "ALTER TABLE a ADD y INTEGER;",
        ];
        let mut first = Connection::open(&path).unwrap();
        migrate(&mut first, &steps[..1]).unwrap();
        drop(first);
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(4));
        let writers: Vec<_> = (0..4)
            .map(|_| {
                let (path, barrier) = (path.clone(), barrier.clone());
                std::thread::spawn(move || {
                    let mut conn = Connection::open(&path).unwrap();
                    conn.busy_timeout(std::time::Duration::from_secs(10))
                        .unwrap();
                    barrier.wait();
                    migrate(&mut conn, &steps)
                })
            })
            .collect();
        for writer in writers {
            writer.join().unwrap().unwrap();
        }
        assert_eq!(version(&Connection::open(&path).unwrap()), 2);
    }

    #[test]
    fn a_failed_step_keeps_the_version_before_it() {
        let mut conn = Connection::open_in_memory().unwrap();
        let steps = [
            "CREATE TABLE a (x INTEGER) STRICT;",
            "ALTER TABLE missing ADD y;",
        ];
        assert!(migrate(&mut conn, &steps).is_err());
        assert_eq!(version(&conn), 1);
    }

    #[test]
    fn a_newer_database_is_refused() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "user_version", VERSION + 1)
            .unwrap();
        assert!(matches!(
            ensure(&mut conn),
            Err(RecordingError::UnknownSchema(v)) if v == VERSION + 1
        ));
    }
}
