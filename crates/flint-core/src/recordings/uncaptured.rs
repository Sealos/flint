//! What a recording did not capture, besides its gaps: rows lost, a starred recording that reached
//! its size limit, pods left out at a pod limit, and checks that could not read its events or its
//! usage. A reader must be able to tell "nothing happened" from "Flint could not see it".

use rusqlite::{Connection, OptionalExtension as _, params};

use super::read::Gap;
use super::schema;
use super::store::{GapReason, RecordingError, RecordingId};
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
    /// It was read, but the cluster refused the list of pods it is matched with.
    PodsDenied,
    /// It was read, but the pods it is matched with could not be.
    PodsFailed,
    /// The cluster refused the read of the workload recorded, so nothing could be told its own.
    WorkloadDenied,
    /// The workload recorded could not be read.
    WorkloadFailed,
}

impl Missed {
    fn column(self) -> &'static str {
        match self {
            Missed::Denied => "denied",
            Missed::Failed => "failed",
            Missed::NotInstalled => "not_installed",
            Missed::TooMany => "too_many",
            Missed::PodsDenied => "pods_denied",
            Missed::PodsFailed => "pods_failed",
            Missed::WorkloadDenied => "workload_denied",
            Missed::WorkloadFailed => "workload_failed",
        }
    }

    fn of_column(why: &str) -> Self {
        match why {
            "denied" => Missed::Denied,
            "not_installed" => Missed::NotInstalled,
            "too_many" => Missed::TooMany,
            "pods_denied" => Missed::PodsDenied,
            "pods_failed" => Missed::PodsFailed,
            "workload_denied" => Missed::WorkloadDenied,
            "workload_failed" => Missed::WorkloadFailed,
            _ => Missed::Failed,
        }
    }

    pub(super) fn of_kube(error: &kube::Error) -> Self {
        match ApiError::from_kube(error).map(|api| api.kind()) {
            Some(ApiErrorKind::Forbidden) => Missed::Denied,
            _ => Missed::Failed,
        }
    }

    /// Why a track was missed when the pods could not be read.
    pub(super) fn of_pods(error: &kube::Error) -> Self {
        match Missed::of_kube(error) {
            Missed::Denied => Missed::PodsDenied,
            _ => Missed::PodsFailed,
        }
    }

    /// Why a check was missed when the workload could not be read.
    pub(super) fn of_workload(error: &kube::Error) -> Self {
        match Missed::of_kube(error) {
            Missed::Denied => Missed::WorkloadDenied,
            _ => Missed::WorkloadFailed,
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

/// The longest a check that read a track whole may come after the one before and still say that
/// nothing happened between them: a few intervals. A computer that slept is longer.
pub(super) const SPAN_STEP_MS: i64 = 60_000;
/// How much of a stretch's end may be past the last check that read it, and of its start before
/// the recording's: a check's interval and what it takes.
const EDGE_MS: i64 = 30_000;
/// Most read spans one recording keeps of a track: the newest.
const MAX_SPANS: i64 = 256;

/// From when a check that read a track whole says all that happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Since {
    /// From the recording's start, which was at about this time.
    Start(i64),
    /// From this time: the last check that did too.
    At(i64),
}

/// How one check went. A track that is `None` says nothing: the recording's pods were not known
/// yet, so there was nothing to match what was read with.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct CheckReads {
    pub at_ms: i64,
    pub events: Option<Result<(), Missed>>,
    pub usage: Option<Result<(), Missed>>,
    /// From when on, up to this check, every event of the recording was read. `None` when that
    /// can't be said, though events may have been read.
    pub events_since: Option<Since>,
    pub usage_since: Option<Since>,
    /// Pods left out at the recording's pod limit, when they were listed.
    pub pods_left_out: Option<usize>,
}

impl CheckReads {
    /// A check of which nothing could be kept.
    pub(super) fn missed(at_ms: i64, why: Missed) -> Self {
        CheckReads {
            at_ms,
            events: Some(Err(why)),
            usage: Some(Err(why)),
            ..CheckReads::default()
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
    /// Log lines up to here were removed since, for their age or to make room.
    pub logs_evicted_ms: Option<i64>,
    /// The pause it is in now: nothing is recorded until it ends.
    pub open_gap: Option<Gap>,
    /// How reading its events went; `None` when that is not known, as before the first check or
    /// in a recording an older Flint made.
    pub events: Option<TrackReads>,
    /// How reading its pods' usage went.
    pub usage: Option<TrackReads>,
}

/// Which tracks were read over the whole of a stretch of time: only then does none mean that
/// nothing happened.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReadWhole {
    pub events: bool,
    pub usage: bool,
}

/// Whether each track of `id` was read whole from `from_ms` to `to_ms`: one unbroken run of
/// checks covers it, and nothing in it was removed since. A pause, a check skipped, failed or
/// partly stored, and a recording that was full all break the run.
///
/// The last check may still be due at the end. Of a running recording only its own writer can
/// say that nothing broke since (`live`), and of an ended one only a clean stop: a crash may have
/// kept a failed check from being noted.
pub(super) fn read_whole(
    conn: &Connection,
    id: RecordingId,
    range: (i64, i64),
    live: bool,
) -> Result<ReadWhole, RecordingError> {
    Ok(ReadWhole {
        events: track_whole(conn, id, "events", range, live)?,
        usage: track_whole(conn, id, "usage", range, live)?,
    })
}

fn track_whole(
    conn: &Connection,
    id: RecordingId,
    track: &str,
    (from_ms, to_ms): (i64, i64),
    live: bool,
) -> Result<bool, RecordingError> {
    let found: Option<(i64, Option<i64>, bool, bool)> = conn
        .prepare_cached(&format!(
            "SELECT started_ms, {track}_evicted_ms, ended_ms IS NOT NULL, {track}_to_end
             FROM recordings WHERE id = ?1"
        ))?
        .query_row([id.0], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .optional()?;
    let Some((started, evicted, ended, to_end)) = found else {
        return Ok(false);
    };
    if evicted.is_some_and(|upto| upto >= from_ms) || from_ms < started - EDGE_MS {
        return Ok(false);
    }
    let from_ms = from_ms.max(started);
    let read_to: Option<i64> = conn
        .prepare_cached(
            "SELECT to_ms FROM read_spans WHERE recording_id = ?1 AND track = ?2 AND from_ms <= ?3
             ORDER BY from_ms DESC, id DESC LIMIT 1",
        )?
        .query_row(params![id.0, track, from_ms], |row| row.get(0))
        .optional()?;
    let Some(read_to) = read_to else {
        return Ok(false);
    };
    if read_to >= to_ms {
        return Ok(true);
    }
    let end_known = if ended { to_end } else { live };
    if !end_known || to_ms - read_to > EDGE_MS {
        return Ok(false);
    }
    // The end no check has reached yet: nothing may have broken the run there.
    let broken: bool = conn
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM read_spans WHERE recording_id = ?1 AND track = ?2
                                AND from_ms > ?3 AND from_ms <= ?4)
                 OR EXISTS (SELECT 1 FROM gaps WHERE recording_id = ?1 AND from_ms <= ?4
                                AND (to_ms IS NULL OR to_ms > ?3))
                 OR EXISTS (SELECT 1 FROM track_reads WHERE recording_id = ?1 AND track = ?2
                                AND unread_ms > ?3)
                 OR EXISTS (SELECT 1 FROM recordings WHERE id = ?1 AND full_ms IS NOT NULL)",
        )?
        .query_row(params![id.0, track, read_to, to_ms], |row| row.get(0))?;
    Ok(!broken)
}

/// Adds the time a check covered to the run of checks it goes on, or starts a new one.
fn save_span(
    conn: &Connection,
    id: RecordingId,
    track: &str,
    since: Since,
    at_ms: i64,
) -> Result<(), RecordingError> {
    let from = match since {
        Since::At(from) => {
            let longer = conn
                .prepare_cached(
                    "UPDATE read_spans SET to_ms = ?4
                     WHERE recording_id = ?1 AND track = ?2 AND to_ms = ?3 AND ?4 >= ?3",
                )?
                .execute(params![id.0, track, from, at_ms])?;
            if longer > 0 {
                return Ok(());
            }
            from
        }
        Since::Start(_) => conn
            .prepare_cached("SELECT started_ms FROM recordings WHERE id = ?1")?
            .query_row([id.0], |row| row.get(0))?,
    };
    conn.prepare_cached(
        "INSERT INTO read_spans (recording_id, track, from_ms, to_ms) VALUES (?1, ?2, ?3, ?4)",
    )?
    .execute(params![id.0, track, from.min(at_ms), at_ms])?;
    conn.prepare_cached(
        "DELETE FROM read_spans WHERE id IN
         (SELECT id FROM read_spans WHERE recording_id = ?1 AND track = ?2
          ORDER BY id DESC LIMIT -1 OFFSET ?3)",
    )?
    .execute(params![id.0, track, MAX_SPANS])?;
    Ok(())
}

/// Rows of `table` up to `upto_ms` were removed from a recording: of its logs or a track, nothing
/// can be said of that time any more.
pub(super) fn note_evicted(
    conn: &Connection,
    recording: i64,
    table: &str,
    upto_ms: i64,
) -> Result<(), RecordingError> {
    let track = match table {
        "events" => "events",
        "metric_samples" => "usage",
        "log_lines" => "logs",
        _ => return Ok(()),
    };
    conn.prepare_cached(&format!(
        "UPDATE recordings SET {track}_evicted_ms = MAX(COALESCE({track}_evicted_ms, ?2), ?2)
         WHERE id = ?1"
    ))?
    .execute(params![recording, upto_ms])?;
    Ok(())
}

/// Adds how a check went to its recording, in the caller's transaction. `kept` says its rows
/// were all stored. Says whether it adds to what a list shows as missing.
pub(super) fn save_reads(
    conn: &Connection,
    id: RecordingId,
    reads: &CheckReads,
    kept: bool,
) -> Result<bool, RecordingError> {
    for (track, outcome, since) in [
        ("events", reads.events, reads.events_since),
        ("usage", reads.usage, reads.usage_since),
    ] {
        if let Some(since) = since.filter(|_| kept) {
            save_span(conn, id, track, since, reads.at_ms)?;
        }
        let Some(outcome) = outcome else {
            continue;
        };
        let missed = outcome.err();
        let missed_at = missed.map(|_| reads.at_ms);
        // Read, but not of every pod, or not all of it stored: it breaks the run as a miss does.
        let unread_at = (since.is_none() || !kept).then_some(reads.at_ms);
        conn.prepare_cached(
            "INSERT INTO track_reads (recording_id, track, read_checks, missed_checks,
                                      missed_why, missed_ms, missing_since_ms, unread_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6, ?7)
             ON CONFLICT (recording_id, track) DO UPDATE SET
                 read_checks = read_checks + excluded.read_checks,
                 missed_checks = missed_checks + excluded.missed_checks,
                 missed_why = COALESCE(excluded.missed_why, missed_why),
                 missed_ms = COALESCE(excluded.missed_ms, missed_ms),
                 unread_ms = COALESCE(excluded.unread_ms, unread_ms),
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
            unread_at,
        ])?;
    }
    let Some(left_out) = reads.pods_left_out else {
        return Ok(false);
    };
    let more = conn
        .prepare_cached(
            "UPDATE recordings SET pods_left_out = ?2 WHERE id = ?1 AND pods_left_out < ?2",
        )?
        .execute(params![id.0, i64::try_from(left_out).unwrap_or(i64::MAX)])?;
    Ok(more > 0)
}

/// What recording `id` did not capture, as far as a store of schema `version` keeps it: before
/// [`schema::UNCAPTURED_VERSION`], only the dropped rows.
pub(super) fn uncaptured(
    conn: &Connection,
    id: RecordingId,
    version: i64,
) -> Result<Uncaptured, RecordingError> {
    let known = version >= schema::UNCAPTURED_VERSION;
    let columns = if version >= schema::LOSSES_VERSION {
        "full_ms, pods_left_out, logs_evicted_ms"
    } else if known {
        "full_ms, pods_left_out, NULL"
    } else {
        "NULL, 0, NULL"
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
                logs_evicted_ms: row.get(3)?,
                ..Uncaptured::default()
            })
        })
        .optional()?
        .unwrap_or_default();
    found.open_gap = conn
        .prepare_cached(
            "SELECT from_ms, reason FROM gaps WHERE recording_id = ?1 AND to_ms IS NULL",
        )?
        .query_row([id.0], |row| {
            let reason: String = row.get(1)?;
            Ok(Gap {
                from_ms: row.get(0)?,
                to_ms: None,
                reason: GapReason::of_column(&reason),
            })
        })
        .optional()?;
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
    use super::super::store::{
        DATABASE_FILE, EventKind, EventRow, FULL_TEXT, RecordingTarget, Retention, Store,
    };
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
            ..CheckReads::default()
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
        assert_eq!(found.usage.map(|u| (u.read, u.missed)), Some((2, 0)));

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
        assert_eq!(usage.read, 2, "a check that says nothing of it adds none");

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
        let ending = |store: &Store| -> Vec<String> {
            let lines = store.contents(id, 0, 100, 1000).unwrap().lines;
            let texts = lines.into_iter().map(|l| l.text);
            texts.filter(|t| !t.starts_with('x')).collect()
        };
        let marker = format!(
            "[REDACTED:cut-off] {} lines not recorded while the recording was full",
            full.dropped_rows
        );
        assert_eq!(ending(&store), [FULL_TEXT.to_owned(), marker]);
        assert!(store.info(id).unwrap().bytes <= 32 * 1024);

        let other = LogSource::new("p", "tiny");
        let late = store.append(id, &on(), lines(&other, 50, "y")).unwrap();
        assert_eq!((late.stored, late.dropped), (0, 1), "it stores no more");
        assert_eq!(listed(&store, id).full_ms, full.full_ms, "since the first");
    }

    // Unstarred while it runs, it records again from the very streams it was full with, each
    // saying first what is missing; a key split over the full time is still redacted.
    #[test]
    fn unstarring_a_full_recording_lets_its_streams_record_again() {
        let dir = tempfile::tempdir().unwrap();
        let (mut store, id) = started(dir.path(), small());
        store.set_starred(id, true).unwrap();
        let (app, web) = (LogSource::new("p", "app"), LogSource::new("p", "web"));
        let big = "x".repeat(64 * 1024);
        store.append(id, &on(), lines(&app, 1, &big)).unwrap();
        assert!(listed(&store, id).full_ms.is_some());
        store.append(id, &on(), lines(&web, 2, "lost")).unwrap();
        let header = "-----BEGIN PRIVATE KEY-----";
        store.append(id, &on(), lines(&app, 3, header)).unwrap();

        store.set_starred(id, false).unwrap();
        assert_eq!(listed(&store, id).full_ms, None);
        for (source, at, text) in [
            (&app, 4, "MIIEsecretbody"),
            (&app, 5, "-----END PRIVATE KEY-----"),
            (&app, 6, "app again"),
            (&web, 7, "web again"),
        ] {
            let done = store.append(id, &on(), lines(source, at, text)).unwrap();
            assert_eq!((done.stored, done.dropped), (1, 0), "{text}");
        }
        let kept = store.contents(id, 0, 100, 100).unwrap().lines;
        let of = |container: &str| -> Vec<&str> {
            let lines = kept.iter().filter(|l| l.container == container);
            lines.map(|l| l.text.as_str()).collect()
        };
        assert!(of("app").iter().all(|t| !t.contains("secretbody")));
        assert_eq!(of("app").last(), Some(&"app again"));
        let app_gap = "2 lines not recorded while the recording was full";
        assert!(of("app").iter().any(|t| t.contains(app_gap)), "{kept:?}");
        assert!(of("web")[0].contains("1 lines not recorded"), "{kept:?}");
        assert_eq!(of("web").last(), Some(&"web again"));
        assert_eq!(listed(&store, id).dropped_rows, 3);

        // Full again: another marker, not the first one's count.
        store.set_starred(id, true).unwrap();
        store.append(id, &on(), lines(&web, 8, &big)).unwrap();
        let kept = store.contents(id, 8, 100, 100).unwrap().lines;
        assert!(kept.iter().any(|l| l.text.contains("1 lines not recorded")));
        store.stop(id, 9).unwrap();
        store.set_starred(id, false).unwrap();
        assert!(
            listed(&store, id).full_ms.is_some(),
            "an ended one keeps it"
        );
    }

    // Two streams of one batch far apart in time: each one's marker is at its own lines, so it
    // comes before what the stream stores next.
    #[test]
    fn a_streams_marker_comes_before_its_resumed_lines() {
        let dir = tempfile::tempdir().unwrap();
        let (mut store, id) = started(dir.path(), small());
        store.set_starred(id, true).unwrap();
        let (app, web) = (LogSource::new("p", "app"), LogSource::new("p", "web"));
        let batch = Batch {
            lines: vec![
                app.row(5, "x".repeat(64 * 1024), false),
                web.row(100, "lost".into(), false),
            ],
            ..Batch::default()
        };
        store.append(id, &on(), batch).unwrap();
        store.set_starred(id, false).unwrap();
        store.append(id, &on(), lines(&app, 6, "resumed")).unwrap();
        let kept = store.contents(id, 0, 200, 100).unwrap().lines;
        let place = |text: &str| {
            let mut app = kept.iter().filter(|l| l.container == "app");
            app.position(|l| l.text.contains(text)).unwrap()
        };
        assert!(place("not recorded while") < place("resumed"), "{kept:?}");
    }

    // Every change a list shows as missing is told, so an open list can follow it.
    #[test]
    fn each_loss_is_told() {
        let dir = tempfile::tempdir().unwrap();
        let (mut store, id) = started(dir.path(), small());
        store.set_starred(id, true).unwrap();
        let source = LogSource::new("p", "app");
        let before = store.losses();
        store.append(id, &on(), lines(&source, 1, "kept")).unwrap();
        assert_eq!(store.losses(), before, "nothing was lost");
        let big = "x".repeat(64 * 1024);
        store.append(id, &on(), lines(&source, 2, &big)).unwrap();
        assert!(store.losses() > before);
    }

    fn covering(at_ms: i64, since: Since) -> CheckReads {
        CheckReads {
            at_ms,
            events: Some(Ok(())),
            usage: Some(Ok(())),
            events_since: Some(since),
            usage_since: Some(since),
            pods_left_out: None,
        }
    }

    const MINUTE: i64 = 60_000;

    /// A recording checked every 15 s for five minutes.
    fn five_minutes(dir: &std::path::Path) -> (Store, RecordingId) {
        let (mut store, id) = started(dir, small());
        check(&mut store, id, covering(100, Since::Start(5)));
        let mut last = 100;
        while last < 5 * MINUTE {
            check(&mut store, id, covering(last + 15_000, Since::At(last)));
            last += 15_000;
        }
        (store, id)
    }

    fn whole(store: &Store, id: RecordingId, from_ms: i64, to_ms: i64) -> bool {
        read_whole(&store.conn, id, (from_ms, to_ms), true)
            .unwrap()
            .events
    }

    #[test]
    fn a_stretch_is_whole_only_when_every_moment_of_it_was_read() {
        let dir = tempfile::tempdir().unwrap();
        let (mut store, id) = five_minutes(dir.path());
        assert!(whole(&store, id, 0, 5 * MINUTE), "from its very start");
        assert!(whole(&store, id, MINUTE, 2 * MINUTE));
        assert!(
            whole(&store, id, 0, 5 * MINUTE + 20_000),
            "the next check is due"
        );
        assert!(!whole(&store, id, 0, 6 * MINUTE));
        assert!(
            !whole(&store, id, -10 * MINUTE, 5 * MINUTE),
            "before it began"
        );

        // A run that broke and began again leaves the time between unread.
        check(&mut store, id, covering(7 * MINUTE, Since::At(7 * MINUTE)));
        let next = covering(7 * MINUTE + 15_000, Since::At(7 * MINUTE));
        check(&mut store, id, next);
        assert!(!whole(&store, id, 0, 7 * MINUTE + 15_000));
        assert!(whole(&store, id, 7 * MINUTE, 7 * MINUTE + 15_000));
    }

    #[test]
    fn a_pause_a_miss_and_a_full_recording_leave_the_end_unread() {
        let end = 5 * MINUTE + 20_000;
        for case in ["pause", "miss", "pods left out", "full"] {
            let dir = tempfile::tempdir().unwrap();
            let (mut store, id) = five_minutes(dir.path());
            assert!(whole(&store, id, 0, end));
            let at = 5 * MINUTE + 10_000;
            match case {
                "pause" => store
                    .pause(id, super::super::GapReason::Disconnected, at)
                    .unwrap(),
                "miss" => {
                    let missed = CheckReads::missed(at, Missed::Failed);
                    store.note_checks(id, &[missed]);
                }
                // Read, but not for every pod: the recording may stop right after it.
                "pods left out" => {
                    let partial = CheckReads {
                        at_ms: at,
                        events: Some(Ok(())),
                        usage: Some(Ok(())),
                        pods_left_out: Some(2),
                        ..CheckReads::default()
                    };
                    check(&mut store, id, partial);
                }
                _ => {
                    store.set_starred(id, true).unwrap();
                    let big = "x".repeat(64 * 1024);
                    let source = LogSource::new("p", "app");
                    store.append(id, &on(), lines(&source, at, &big)).unwrap();
                }
            }
            assert!(!whole(&store, id, 0, end), "{case}");
            assert!(whole(&store, id, 0, 4 * MINUTE), "{case}: before it");
        }
    }

    #[test]
    fn a_check_a_full_recording_could_not_keep_does_not_cover_its_time() {
        let dir = tempfile::tempdir().unwrap();
        let (mut store, id) = five_minutes(dir.path());
        store.set_starred(id, true).unwrap();
        let big = "x".repeat(64 * 1024);
        let source = LogSource::new("p", "app");
        store.append(id, &on(), lines(&source, 1, &big)).unwrap();
        let last = 5 * MINUTE + 100;
        check(&mut store, id, covering(last + 15_000, Since::At(last)));
        store.set_starred(id, false).unwrap();
        let next = covering(last + 30_000, Since::At(last + 15_000));
        check(&mut store, id, next);
        assert!(!whole(&store, id, 0, last + 30_000));
    }

    // The end of a recording no check has reached yet counts as read only after a clean stop that
    // says so: after a crash, or read by another Flint, a failed check may not have been noted.
    #[test]
    fn an_end_nobody_vouches_for_is_not_read() {
        let end = 5 * MINUTE + 20_000;
        let ask = |store: &Store, id| {
            let query = Query::ReadWhole {
                id,
                from_ms: 0,
                to_ms: end,
            };
            match store.query(query).unwrap() {
                Answer::ReadWhole(whole) => whole.events,
                _ => panic!("not an answer"),
            }
        };
        for (vouched, crashed) in [(true, false), (false, false), (false, true)] {
            let dir = tempfile::tempdir().unwrap();
            let (mut store, id) = five_minutes(dir.path());
            assert!(ask(&store, id), "it runs here");
            let reader = Reader::open(dir.path()).unwrap().unwrap();
            let query = Query::ReadWhole {
                id,
                from_ms: 0,
                to_ms: end,
            };
            let elsewhere = reader.query(query).unwrap();
            assert_eq!(elsewhere, Answer::ReadWhole(ReadWhole::default()));
            drop(reader);
            if !crashed {
                store.stop(id, end).unwrap();
                store.read_to_end(id, vouched, vouched);
            }
            drop(store);
            let store = Store::open(dir.path(), small()).unwrap();
            assert_eq!(ask(&store, id), vouched, "crashed: {crashed}");
            assert!(whole(&store, id, 0, 5 * MINUTE), "what was read stays so");
        }
    }

    // A check a full database could not take is not stored: its rows are offered again, and its
    // time is not read, told once there is room.
    #[test]
    fn a_check_a_full_database_refused_is_not_stored() {
        let dir = tempfile::tempdir().unwrap();
        let tight = Retention {
            max_total_bytes: 1024 * 1024,
            ..Retention::default()
        };
        let (mut store, id) = started(dir.path(), tight);
        store.set_starred(id, true).unwrap();
        check(&mut store, id, covering(100, Since::Start(5)));
        let other = RecordingTarget::Pod { name: "big".into() };
        let big = store.start(&on(), "shop", &other, 0).unwrap();
        store.set_starred(big, true).unwrap();
        let text = "x".repeat(8 * 1024);
        let mut full = false;
        for at in 0..400 {
            let source = LogSource::new("big", "app");
            let done = store.append(big, &on(), lines(&source, at, &text)).unwrap();
            full |= done.dropped > 0;
        }
        assert!(full, "only starred data is left");

        let event = || Batch {
            events: vec![EventRow {
                at_ms: 15_000,
                kind: EventKind::Warning,
                reason: "BackOff".into(),
                object_kind: "Pod".into(),
                object_name: "p".into(),
                message: "m".repeat(20 * 1024),
                count: 1,
            }],
            ..Batch::default()
        };
        assert!(whole(&store, id, 0, 16_000), "before the check");
        let reads = covering(15_100, Since::At(100));
        let refused = store.append_check(id, &on(), event(), reads);
        assert!(refused.is_err(), "nothing of it is stored: {refused:?}");
        let query = Query::ReadWhole {
            id,
            from_ms: 0,
            to_ms: 16_000,
        };
        let unread = Answer::ReadWhole(ReadWhole::default());
        assert_eq!(store.query(query.clone()).unwrap(), unread);

        // Room again: the rows are stored, and the time before stays unread.
        store.set_starred(big, false).unwrap();
        let again = covering(30_000, Since::At(30_000));
        let done = store.append_check(id, &on(), event(), again).unwrap();
        assert_eq!((done.stored, done.dropped), (1, 0));
        assert_eq!(store.query(query).unwrap(), unread);
        let missing = listed(&store, id);
        assert_eq!(missing.events.map(|e| e.missed), Some(1));
        assert_eq!(missing.dropped_rows, 0, "stored after all");
    }

    // Events that made room for newer rows are gone: that time is no longer known.
    #[test]
    fn evicted_events_leave_their_time_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let (mut store, id) = five_minutes(dir.path());
        let event = EventRow {
            at_ms: MINUTE,
            kind: EventKind::Warning,
            reason: "BackOff".into(),
            object_kind: "Pod".into(),
            object_name: "p".into(),
            message: String::new(),
            count: 1,
        };
        let batch = Batch {
            events: vec![event],
            ..Batch::default()
        };
        store.append(id, &on(), batch).unwrap();
        assert!(whole(&store, id, 0, 5 * MINUTE));
        let source = LogSource::new("p", "app");
        let text = "x".repeat(1024);
        for n in 0..40 {
            store
                .append(id, &on(), lines(&source, 2 * MINUTE + n, &text))
                .unwrap();
        }
        assert!(
            store
                .contents(id, 0, MINUTE + 1, 9)
                .unwrap()
                .events
                .is_empty()
        );
        assert!(!whole(&store, id, 0, 5 * MINUTE));
        assert!(whole(&store, id, 2 * MINUTE, 5 * MINUTE));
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
