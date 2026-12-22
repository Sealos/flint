//! What a recording did not capture, besides its gaps: rows lost, a starred recording that reached
//! its size limit, pods left out at a pod limit, and checks that could not read its events or its
//! usage. A reader must be able to tell "nothing happened" from "Flint could not see it".

use rusqlite::{Connection, OptionalExtension as _, params};

use super::store::{RecordingError, RecordingId};
use crate::api_error::{ApiError, ApiErrorKind};
use crate::metrics::MetricsError;

/// Why a check did not read a track, or not all of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Missed {
    /// The cluster refused the read.
    Denied,
    /// It failed or took too long.
    Failed,
    /// The cluster has no metrics-server.
    NotInstalled,
    /// The list was longer than one check reads.
    TooMany,
}

impl Missed {
    fn column(self) -> &'static str {
        match self {
            Missed::Denied => "denied",
            Missed::Failed => "failed",
            Missed::NotInstalled => "not_installed",
            Missed::TooMany => "too_many",
        }
    }

    fn of_column(why: &str) -> Self {
        match why {
            "denied" => Missed::Denied,
            "not_installed" => Missed::NotInstalled,
            "too_many" => Missed::TooMany,
            _ => Missed::Failed,
        }
    }

    pub(super) fn of_kube(error: &kube::Error) -> Self {
        match ApiError::from_kube(error).map(|api| api.kind()) {
            Some(ApiErrorKind::Forbidden) => Missed::Denied,
            _ => Missed::Failed,
        }
    }

    pub(super) fn of_metrics(error: &MetricsError) -> Self {
        match error {
            MetricsError::NotInstalled => Missed::NotInstalled,
            MetricsError::Forbidden(_) => Missed::Denied,
            MetricsError::Failed(_) => Missed::Failed,
        }
    }
}

/// How one check went. A track that is `None` says nothing: the recording's pods were not known
/// yet, so there was nothing to match what was read with.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct CheckReads {
    pub at_ms: i64,
    pub events: Option<Result<(), Missed>>,
    pub usage: Option<Result<(), Missed>>,
    /// Pods left out at the recording's pod limit, when they were listed.
    pub pods_left_out: Option<usize>,
}

impl CheckReads {
    /// A check of which nothing could be kept.
    pub(super) fn failed(at_ms: i64) -> Self {
        CheckReads {
            at_ms,
            events: Some(Err(Missed::Failed)),
            usage: Some(Err(Missed::Failed)),
            pods_left_out: None,
        }
    }
}

/// How the checks of one track went over a recording.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrackReads {
    /// Checks that read it whole.
    pub read: u64,
    pub missed: u64,
    /// Of the last check that missed: why, and when.
    pub last_missed: Option<(Missed, i64)>,
    /// Since when every check has missed; `None` once one read it again.
    pub missing_since_ms: Option<i64>,
}

/// What a recording did not capture.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Uncaptured {
    /// Rows lost: past a limit, or after a loss in their log stream.
    pub dropped_rows: u64,
    /// When a starred recording reached its size limit: it stored nothing after.
    pub full_ms: Option<i64>,
    /// The most pods left out at once at an automatic recording's pod limit.
    pub pods_left_out: u64,
    /// How reading its events went; `None` when that is not known, as before the first check or
    /// in a recording an older Flint made.
    pub events: Option<TrackReads>,
    /// How reading its pods' usage went.
    pub usage: Option<TrackReads>,
}

/// Adds how a check went to its recording, in the caller's transaction.
pub(super) fn save_reads(
    conn: &Connection,
    id: RecordingId,
    reads: &CheckReads,
) -> Result<(), RecordingError> {
    for (track, outcome) in [("events", reads.events), ("usage", reads.usage)] {
        let Some(outcome) = outcome else {
            continue;
        };
        let missed = outcome.err();
        let missed_at = missed.map(|_| reads.at_ms);
        conn.prepare_cached(
            "INSERT INTO track_reads (recording_id, track, read_checks, missed_checks,
                                      missed_why, missed_ms, missing_since_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)
             ON CONFLICT (recording_id, track) DO UPDATE SET
                 read_checks = read_checks + excluded.read_checks,
                 missed_checks = missed_checks + excluded.missed_checks,
                 missed_why = COALESCE(excluded.missed_why, missed_why),
                 missed_ms = COALESCE(excluded.missed_ms, missed_ms),
                 missing_since_ms = CASE WHEN excluded.missed_ms IS NULL THEN NULL
                     ELSE COALESCE(missing_since_ms, excluded.missing_since_ms) END",
        )?
        .execute(params![
            id.0,
            track,
            missed.is_none(),
            missed.is_some(),
            missed.map(Missed::column),
            missed_at,
        ])?;
    }
    if let Some(left_out) = reads.pods_left_out.filter(|left_out| *left_out > 0) {
        conn.prepare_cached(
            "UPDATE recordings SET pods_left_out = MAX(pods_left_out, ?2) WHERE id = ?1",
        )?
        .execute(params![id.0, i64::try_from(left_out).unwrap_or(i64::MAX)])?;
    }
    Ok(())
}

/// What recording `id` did not capture. `known` says whether the store keeps more than the
/// dropped rows ([`super::schema::UNCAPTURED_VERSION`]).
pub(super) fn uncaptured(
    conn: &Connection,
    id: RecordingId,
    known: bool,
) -> Result<Uncaptured, RecordingError> {
    let columns = if known {
        "full_ms, pods_left_out"
    } else {
        "NULL, 0"
    };
    let mut found = conn
        .prepare_cached(&format!(
            "SELECT dropped_rows, {columns} FROM recordings WHERE id = ?1"
        ))?
        .query_row([id.0], |row| {
            Ok(Uncaptured {
                dropped_rows: row.get::<_, i64>(0)?.max(0) as u64,
                full_ms: row.get(1)?,
                pods_left_out: row.get::<_, i64>(2)?.max(0) as u64,
                ..Uncaptured::default()
            })
        })
        .optional()?
        .unwrap_or_default();
    if known {
        found.events = track(conn, id, "events")?;
        found.usage = track(conn, id, "usage")?;
    }
    Ok(found)
}

fn track(
    conn: &Connection,
    id: RecordingId,
    track: &str,
) -> Result<Option<TrackReads>, RecordingError> {
    Ok(conn
        .prepare_cached(
            "SELECT read_checks, missed_checks, missed_why, missed_ms, missing_since_ms
             FROM track_reads WHERE recording_id = ?1 AND track = ?2",
        )?
        .query_row(params![id.0, track], |row| {
            let why: Option<String> = row.get(2)?;
            let at: Option<i64> = row.get(3)?;
            Ok(TrackReads {
                read: row.get::<_, i64>(0)?.max(0) as u64,
                missed: row.get::<_, i64>(1)?.max(0) as u64,
                last_missed: why.map(|why| Missed::of_column(&why)).zip(at),
                missing_since_ms: row.get(4)?,
            })
        })
        .optional()?)
}

#[cfg(test)]
mod tests {
    use super::super::identity::ConnectionIdentity;
    use super::super::store::{DATABASE_FILE, RecordingTarget, Retention, Store};
    use super::super::{Answer, Batch, LogSource, Query, Reader, schema};
    use super::*;

    fn on() -> ConnectionIdentity {
        ConnectionIdentity::for_tests(1)
    }

    fn started(dir: &std::path::Path, retention: Retention) -> (Store, RecordingId) {
        let mut store = Store::open(dir, retention).unwrap();
        store.set_enabled(&on(), "dev", true, 0).unwrap();
        let target = RecordingTarget::Pod { name: "p".into() };
        let id = store.start(&on(), "shop", &target, 0).unwrap();
        (store, id)
    }

    fn listed(store: &Store, id: RecordingId) -> Uncaptured {
        let all = store.recordings().unwrap();
        all.into_iter().find(|s| s.id == id).unwrap().uncaptured
    }

    fn check(store: &mut Store, id: RecordingId, reads: CheckReads) {
        store
            .append_check(id, &on(), Batch::default(), reads)
            .unwrap();
    }

    fn small() -> Retention {
        Retention {
            max_recording_bytes: 32 * 1024,
            ..Retention::default()
        }
    }

    fn lines(source: &LogSource, at_ms: i64, text: &str) -> Batch {
        Batch {
            lines: vec![source.row(at_ms, text.into(), false)],
            ..Batch::default()
        }
    }

    #[test]
    fn each_track_says_whether_and_since_when_it_could_not_be_read() {
        let dir = tempfile::tempdir().unwrap();
        let (mut store, id) = started(dir.path(), Retention::default());
        assert_eq!(listed(&store, id), Uncaptured::default(), "not known yet");
        let missed = |at_ms, why| CheckReads {
            at_ms,
            events: Some(Err(why)),
            usage: Some(Ok(())),
            pods_left_out: None,
        };
        check(&mut store, id, missed(10, Missed::Failed));
        check(&mut store, id, missed(20, Missed::Denied));
        let found = listed(&store, id);
        assert_eq!(
            found.events,
            Some(TrackReads {
                read: 0,
                missed: 2,
                last_missed: Some((Missed::Denied, 20)),
                missing_since_ms: Some(10),
            })
        );
        assert_eq!(found.usage.map(|u| (u.read, u.missed)), Some((1, 0)));

        // Read again: the misses are still told, but it is not missing now.
        let read = CheckReads {
            at_ms: 30,
            events: Some(Ok(())),
            ..CheckReads::default()
        };
        check(&mut store, id, read);
        let events = listed(&store, id).events.unwrap();
        assert_eq!((events.read, events.missed), (1, 2));
        assert_eq!(events.last_missed, Some((Missed::Denied, 20)));
        assert_eq!(events.missing_since_ms, None);
        let usage = listed(&store, id).usage.unwrap();
        assert_eq!(usage.read, 1, "a check that says nothing of it adds none");

        store.stop(id, 40).unwrap();
        store.delete(id).unwrap();
        let left: i64 = store
            .connection()
            .query_row("SELECT COUNT(*) FROM track_reads", [], |row| row.get(0))
            .unwrap();
        assert_eq!(left, 0, "deleted with its recording");
    }

    #[test]
    fn the_most_pods_left_out_at_once_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let (mut store, id) = started(dir.path(), Retention::default());
        for left_out in [Some(2), Some(5), Some(1), None] {
            let reads = CheckReads {
                pods_left_out: left_out,
                ..CheckReads::default()
            };
            check(&mut store, id, reads);
        }
        assert_eq!(listed(&store, id).pods_left_out, 5);
    }

    // A starred recording at its limit says since when it stores nothing, how many rows it
    // lost, and marks the end of its log. Nothing smaller slips in after.
    #[test]
    fn a_full_starred_recording_says_where_capture_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let (mut store, id) = started(dir.path(), small());
        store.set_starred(id, true).unwrap();
        let source = LogSource::new("p", "app");
        let text = "x".repeat(1024);
        let mut stored = 0;
        for at in 0..40 {
            stored += store
                .append(id, &on(), lines(&source, at, &text))
                .unwrap()
                .stored;
        }
        let full = listed(&store, id);
        assert!(full.full_ms.is_some());
        assert_eq!(full.dropped_rows, 40 - stored);
        assert!(stored > 0 && full.dropped_rows > 0);
        let marker = format!("{} lines not recorded", full.dropped_rows);
        let last = store.contents(id, 0, 100, 1000).unwrap().lines.pop();
        assert!(last.unwrap().text.contains(&marker), "room for the marker");
        assert!(store.info(id).unwrap().bytes <= 32 * 1024);

        let other = LogSource::new("p", "tiny");
        let late = store.append(id, &on(), lines(&other, 50, "y")).unwrap();
        assert_eq!((late.stored, late.dropped), (0, 1), "it stores no more");
        assert_eq!(listed(&store, id).full_ms, full.full_ms, "since the first");
    }

    // Unstarred while it runs, it makes room and records again; what was lost stays counted. One
    // that ended keeps saying where its capture stopped.
    #[test]
    fn unstarring_a_full_recording_lets_it_record_again() {
        let dir = tempfile::tempdir().unwrap();
        let (mut store, id) = started(dir.path(), small());
        store.set_starred(id, true).unwrap();
        let big = "x".repeat(64 * 1024);
        let source = LogSource::new("p", "app");
        store.append(id, &on(), lines(&source, 1, &big)).unwrap();
        assert!(listed(&store, id).full_ms.is_some());

        store.set_starred(id, false).unwrap();
        assert_eq!(listed(&store, id).full_ms, None);
        assert_eq!(listed(&store, id).dropped_rows, 1);
        let next = LogSource::new("p", "next");
        let done = store.append(id, &on(), lines(&next, 2, "again")).unwrap();
        assert_eq!(done.stored, 1);

        store.set_starred(id, true).unwrap();
        store.append(id, &on(), lines(&next, 3, &big)).unwrap();
        store.stop(id, 4).unwrap();
        store.set_starred(id, false).unwrap();
        assert!(listed(&store, id).full_ms.is_some());
    }

    // A store of the version before is listed as it is, how its reads went not known, and
    // opened for writing it keeps its recordings.
    #[test]
    fn a_recording_from_before_says_its_reads_are_not_known() {
        let dir = tempfile::tempdir().unwrap();
        {
            let mut conn = Connection::open(dir.path().join(DATABASE_FILE)).unwrap();
            let before = usize::try_from(schema::UNCAPTURED_VERSION - 1).unwrap();
            schema::ensure_up_to(&mut conn, before).unwrap();
            conn.execute_batch(
                "INSERT INTO clusters (id, identity, context, enabled)
                     VALUES (1, zeroblob(32), 'dev', 1);
                 INSERT INTO recordings (cluster_id, namespace, target_kind, target,
                                         started_ms, ended_ms, dropped_rows)
                     VALUES (1, 'shop', 'pod', 'p', 5, 9, 3);
                 INSERT INTO log_lines (recording_id, at_ms, pod, container, text, truncated, bytes)
                     VALUES (1, 6, 'p', 'app', 'kept', 0, 70);",
            )
            .unwrap();
        }
        let expected = Uncaptured {
            dropped_rows: 3,
            ..Uncaptured::default()
        };
        let reader = Reader::open(dir.path()).unwrap().unwrap();
        let Answer::List(old) = reader.query(Query::List).unwrap() else {
            panic!("a list");
        };
        assert_eq!(old[0].uncaptured, expected);
        drop(reader);

        let store = Store::open(dir.path(), Retention::default()).unwrap();
        assert_eq!(listed(&store, RecordingId(1)), expected);
        let kept = store.contents(RecordingId(1), 0, 10, 10).unwrap();
        assert_eq!(kept.lines[0].text, "kept");
    }
}
