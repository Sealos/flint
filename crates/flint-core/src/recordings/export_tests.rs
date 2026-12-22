use std::cell::{Cell, RefCell};
use std::path::PathBuf;

use super::super::export_read::{PAGE_BYTES, WORK};
use super::super::identity::ConnectionIdentity;
use super::super::markers::{left_out_message, unread_message};
use super::super::schema;
use super::super::scrub::{LogSource, gap_text};
use super::super::store::{Batch, DATABASE_FILE, EventRow, Retention, SampleRow, Store};
use super::super::uncaptured::{CheckReads, Missed, Since};
use super::*;

/// More rows than one page holds.
const PAGE: i64 = 1500;

/// 2026-01-01T00:00:00Z.
const T0: i64 = 1_767_225_600_000;

struct Fixture {
    data: tempfile::TempDir,
    out: tempfile::TempDir,
    store: Store,
    id: RecordingId,
}

fn identity() -> ConnectionIdentity {
    ConnectionIdentity::for_tests(1)
}

fn fixture() -> Fixture {
    with_retention(Retention::default(), "dev")
}

fn with_retention(retention: Retention, context: &str) -> Fixture {
    let data = tempfile::tempdir().unwrap();
    let mut store = Store::open(data.path(), retention).unwrap();
    store.set_enabled(&identity(), context, true, T0).unwrap();
    let web = RecordingTarget::Workload {
        kind: "Deployment".into(),
        name: "web".into(),
    };
    let id = store.start(&identity(), "shop", &web, T0).unwrap();
    Fixture {
        data,
        out: tempfile::tempdir().unwrap(),
        store,
        id,
    }
}

fn range(from: i64, to: i64) -> ExportRange {
    ExportRange {
        from_ms: T0 + from,
        to_ms: T0 + to,
    }
}

impl Fixture {
    fn append(&mut self, batch: Batch) {
        self.store.append(self.id, &identity(), batch).unwrap();
    }

    fn lines(&mut self, source: &LogSource, lines: impl IntoIterator<Item = (i64, String)>) {
        self.append(Batch {
            lines: lines
                .into_iter()
                .map(|(at, text)| source.row(T0 + at, text, false))
                .collect(),
            ..Batch::default()
        });
    }

    /// Notes that events and usage were read from the start up to `until`.
    fn read_whole(&mut self, until: i64) {
        let reads = CheckReads {
            at_ms: T0 + until,
            events: Some(Ok(())),
            usage: Some(Ok(())),
            events_since: Some(Since::Start(T0)),
            usage_since: Some(Since::Start(T0)),
            pods_left_out: None,
        };
        self.store
            .append_check(self.id, &identity(), Batch::default(), reads)
            .unwrap();
    }

    fn folder(&self) -> PathBuf {
        self.out.path().join("web")
    }

    fn try_export(
        &self,
        range: ExportRange,
        cancelled: impl Fn() -> bool,
    ) -> Result<Exported, ExportError> {
        let reader = Reader::open(self.data.path()).unwrap().unwrap();
        export(&reader, self.id, range, &self.folder(), cancelled)
    }

    fn export(&self, range: ExportRange) -> Exported {
        self.try_export(range, || false).unwrap()
    }

    fn read(&self, file: &str) -> String {
        std::fs::read_to_string(self.folder().join(file)).unwrap()
    }

    /// What is next to the destination, hidden names included.
    fn left_behind(&self) -> usize {
        std::fs::read_dir(self.out.path()).unwrap().count()
    }
}

fn event(at: i64, message: &str) -> EventRow {
    EventRow {
        at_ms: T0 + at,
        kind: EventKind::Warning,
        reason: "BackOff".into(),
        object_kind: "Pod".into(),
        object_name: "web-1".into(),
        message: message.into(),
        count: 3,
    }
}

fn sample(at: i64) -> SampleRow {
    SampleRow {
        at_ms: T0 + at,
        pod: "web-1".into(),
        cpu_millicores: 250,
        memory_bytes: 1024,
    }
}

// covers UP-116
#[test]
fn a_range_is_written_as_text_and_csv() {
    let mut f = fixture();
    let source = LogSource::new("web-1", "app");
    f.lines(
        &source,
        [
            (0, "before"),
            (1_000, "first"),
            (2_000, "last"),
            (3_000, "after"),
        ]
        .map(|(at, text)| (at, text.to_owned())),
    );
    f.append(Batch {
        events: vec![event(1_500, "said \"no\", twice")],
        samples: vec![sample(1_500), sample(3_000)],
        ..Batch::default()
    });
    f.read_whole(4_000);
    f.store.stop(f.id, T0 + 4_000).unwrap();

    let exported = f.export(range(1_000, 3_000));

    assert_eq!(
        exported,
        Exported {
            lines: 2,
            events: 1,
            samples: 1,
            missing: Vec::new(),
        }
    );
    let logs = f.read("logs.txt");
    let (header, rows) = logs.split_once('\n').unwrap();
    assert!(
        header.starts_with(
            "# Deployment web in shop on dev, from 2026-01-01T00:00:01.000Z to \
             2026-01-01T00:00:03.000Z."
        ),
        "{header}"
    );
    assert_eq!(
        rows,
        "[web-1/app] 2026-01-01T00:00:01.000Z first\n\
         [web-1/app] 2026-01-01T00:00:02.000Z last\n"
    );
    assert_eq!(
        f.read("events.csv"),
        "time,type,reason,object_kind,object_name,count,message\r\n\
         2026-01-01T00:00:01.500Z,Warning,BackOff,Pod,web-1,3,\"said \"\"no\"\", twice\"\r\n"
    );
    assert_eq!(
        f.read("metrics.csv"),
        "time,pod,cpu_millicores,memory_bytes\r\n2026-01-01T00:00:01.500Z,web-1,250,1024\r\n"
    );
    let readme = f.read("README.txt");
    for said in [
        "Deployment web\n",
        "Cluster:   dev\n",
        "Namespace: shop\n",
        "From:      2026-01-01T00:00:01.000Z\n",
        "To:        2026-01-01T00:00:03.000Z",
        "can hold secrets",
        "logs.txt: 2 log lines, the first at 2026-01-01T00:00:01.000Z\n",
        "- Nothing that this export knows of.\n",
        "Not known to this export\n",
    ] {
        assert!(readme.contains(said), "{said:?} in {readme}");
    }
}

#[test]
fn an_export_is_readable_by_its_owner_only() {
    let f = fixture();
    f.export(range(0, 1));
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&f.folder()), 0o700);
    let mut names = Vec::new();
    for entry in std::fs::read_dir(f.folder()).unwrap() {
        let entry = entry.unwrap();
        assert_eq!(mode(&entry.path()), 0o600);
        names.push(entry.file_name().into_string().unwrap());
    }
    names.sort();
    assert_eq!(
        names,
        ["README.txt", "events.csv", "logs.txt", "metrics.csv"]
    );
    assert_eq!(f.left_behind(), 1);
}

// Text an older Flint stored before it knew a kind of credential is redacted on its way out.
#[test]
fn stored_credentials_are_redacted_again() {
    let mut f = with_retention(Retention::default(), "dev");
    let source = LogSource::new("web-1", "app");
    f.lines(&source, [(1, "one".to_owned())]);
    f.append(Batch {
        events: vec![event(1, "two")],
        ..Batch::default()
    });
    for (table, column) in [("log_lines", "text"), ("events", "message")] {
        f.store
            .connection()
            .execute(
                &format!("UPDATE {table} SET {column} = 'login password=hunter2 \u{1b}[31mred'"),
                [],
            )
            .unwrap();
    }

    f.export(range(0, 10));

    for file in ["README.txt", "logs.txt", "events.csv"] {
        let text = f.read(file);
        assert!(!text.contains("hunter2"), "{file}: {text}");
        assert!(!text.contains('\u{1b}'), "{file}: {text}");
    }
    assert!(f.read("logs.txt").contains("login password=[REDACTED"));
}

// Many pages of every kind, with moments longer than a page: each row once, in order.
#[test]
fn a_long_recording_is_exported_whole() {
    let mut f = fixture();
    let source = LogSource::new("web-1", "app");
    let count = PAGE * 5;
    // Ten lines a millisecond, and three pages' worth in one.
    let burst = PAGE * 3;
    let at = |n: i64| if n < burst { 0 } else { n / 10 };
    f.lines(&source, (0..count).map(|n| (at(n), format!("line {n}"))));
    f.append(Batch {
        events: (0..count).map(|n| event(n / 7, "again")).collect(),
        samples: (0..count).map(|n| sample(n / 3)).collect(),
        ..Batch::default()
    });

    let exported = f.export(range(0, count));

    let count = count as u64;
    assert_eq!(
        (exported.lines, exported.events, exported.samples),
        (count, count, count)
    );
    let logs = f.read("logs.txt");
    let written = logs.lines().skip(1).map(|l| l.split_once("Z ").unwrap().1);
    assert!(written.eq((0..count).map(|n| format!("line {n}"))));
}

// covers UP-116
#[test]
fn a_moment_with_more_rows_than_one_read_loses_none() {
    let mut f = fixture();
    let source = LogSource::new("web-1", "app");
    let count = 6_000;
    f.lines(&source, (0..count).map(|n| (1, format!("line {n}"))));
    f.lines(&source, [(2, "next".to_owned())]);
    f.append(Batch {
        events: (0..count).map(|_| event(1, "again")).collect(),
        samples: (0..count).map(|_| sample(1)).collect(),
        ..Batch::default()
    });

    let exported = f.export(range(0, 10));

    let count = count as u64;
    assert_eq!(
        (exported.lines, exported.events, exported.samples),
        (count + 1, count, count)
    );
    assert!(f.read("logs.txt").ends_with(" next\n"));
}

#[test]
fn pauses_are_marked_in_the_logs_and_listed() {
    let mut f = fixture();
    let source = LogSource::new("web-1", "app");
    f.lines(&source, [(1_000, "one".to_owned())]);
    f.store
        .pause(f.id, GapReason::SignInNeeded, T0 + 2_000)
        .unwrap();
    f.store.resume(f.id, T0 + 3_000).unwrap();
    f.lines(&source, [(4_000, "two".to_owned())]);
    f.store
        .pause(f.id, GapReason::Disconnected, T0 + 5_000)
        .unwrap();

    // The range starts inside the first pause.
    let exported = f.export(range(2_500, 6_000));

    let logs = f.read("logs.txt");
    let rows: Vec<&str> = logs.lines().skip(1).collect();
    assert_eq!(
        rows,
        [
            "# 2026-01-01T00:00:02.000Z paused: a sign-in was needed",
            "[web-1/app] 2026-01-01T00:00:04.000Z two",
            "# 2026-01-01T00:00:05.000Z paused: the cluster was disconnected",
        ]
    );
    assert_eq!(
        exported.missing[0],
        "Paused from 2026-01-01T00:00:02.000Z to 2026-01-01T00:00:03.000Z: a sign-in was needed."
    );
    assert!(
        exported.missing[1]
            .starts_with("Paused from 2026-01-01T00:00:05.000Z to the time of the export"),
        "{:?}",
        exported.missing
    );
}

// A stream that lost a line stores nothing until it restarts, so a loss before the range matters
// inside it, where nothing marks it.
#[test]
fn lost_log_lines_are_said_inside_and_before_the_range() {
    let mut f = fixture();
    let source = LogSource::new("web-1", "app");
    f.append(Batch {
        lines: vec![
            source.row(T0 + 1_000, "cut".into(), true),
            source.row(T0 + 5_000, "withheld".into(), false),
        ],
        ..Batch::default()
    });
    // A container that prints the marker's text has lost nothing.
    let forger = LogSource::new("web-2", "app");
    f.lines(&forger, [(1_000, format!("{CUT_MARKER} 9 lines"))]);

    // The marker is at the batch's last line.
    let inside = f.export(range(4_000, 6_000));
    assert_eq!(inside.lines, 0);
    assert!(inside.missing[0].contains("lost at 1 place marked in logs.txt"));
    assert!(f.read("logs.txt").contains("2 lines not recorded"));

    std::fs::remove_dir_all(f.folder()).unwrap();
    let after = f.export(range(6_000, 7_000));
    assert!(
        after
            .missing
            .iter()
            .any(|m| m.starts_with("web-1/app lost log lines"))
    );
}

#[test]
fn a_range_beyond_the_recording_says_so() {
    let mut f = fixture();
    let source = LogSource::new("web-1", "app");
    f.lines(&source, [(200_000, "only".to_owned())]);
    f.store.stop(f.id, T0 + 400_000).unwrap();

    let exported = f.export(range(-10, 500_000));

    let [started, ended, start, end, _events, _usage] = &exported.missing[..] else {
        panic!("{:?}", exported.missing);
    };
    assert!(started.contains("started at 2026-01-01T00:00:00.000Z"));
    assert!(ended.contains("ended at 2026-01-01T00:06:40.000Z"));
    assert!(start.contains("from 2026-01-01T00:00:00.000Z to 2026-01-01T00:03:20.000Z"));
    assert!(end.contains("from 2026-01-01T00:03:20.000Z to 2026-01-01T00:06:40.000Z"));
}

#[test]
fn a_running_recording_says_it_goes_on() {
    let f = fixture();
    let exported = f.export(ExportRange {
        from_ms: T0,
        to_ms: i64::MAX,
    });
    assert!(exported.missing[0].contains("had not ended"));
    assert!(exported.missing[1].starts_with("Nothing is stored from"));
}

#[test]
fn rows_removed_while_exporting_are_said_to_be_missing() {
    let mut f = fixture();
    let source = LogSource::new("web-1", "app");
    let count = PAGE * 4;
    f.lines(&source, (0..count).map(|n| (n, format!("line {n}"))));
    let (reader, folder) = (Reader::open(f.data.path()).unwrap().unwrap(), f.folder());
    let (id, asked, store) = (f.id, Cell::new(0), RefCell::new(&mut f.store));

    let exported = export(&reader, id, range(0, count), &folder, || {
        asked.set(asked.get() + 1);
        if asked.get() == 2 {
            // Past the first page, the storage limits take all but the last line.
            let cutoff = T0 + count - 1;
            let age = i64::try_from(Retention::default().max_age.as_millis()).unwrap();
            store.borrow_mut().apply_retention(cutoff + age).unwrap();
        }
        false
    })
    .unwrap();

    assert!(exported.lines < count as u64);
    assert!(
        exported
            .missing
            .iter()
            .any(|m| m.contains("while it was being exported")),
        "{:?}",
        exported.missing
    );
}

#[test]
fn a_cancelled_export_leaves_nothing() {
    let mut f = fixture();
    let source = LogSource::new("web-1", "app");
    f.lines(&source, (0..1_000).map(|n| (n, format!("line {n}"))));
    let asked = Cell::new(0);
    f.try_export(range(0, 1_000), || {
        asked.set(asked.get() + 1);
        false
    })
    .unwrap();
    std::fs::remove_dir_all(f.folder()).unwrap();

    // At every point it is asked, the one just before the folder gets its name included.
    for stop_at in 1..=asked.get() {
        asked.set(0);
        let result = f.try_export(range(0, 1_000), || {
            asked.set(asked.get() + 1);
            asked.get() == stop_at
        });
        assert!(matches!(result, Err(ExportError::Cancelled)), "{stop_at}");
        assert_eq!(f.left_behind(), 0, "{stop_at}");
    }
}

#[test]
fn a_failed_export_leaves_nothing() {
    let mut f = fixture();
    let source = LogSource::new("web-1", "app");
    f.lines(&source, (0..1_000).map(|n| (n, format!("line {n}"))));
    f.store.stop(f.id, T0 + 1_000).unwrap();
    let (reader, folder) = (Reader::open(f.data.path()).unwrap().unwrap(), f.folder());
    let (id, asked, store) = (f.id, Cell::new(0), RefCell::new(&mut f.store));

    // The recording is deleted after the first page.
    let result = export(&reader, id, range(0, 1_000), &folder, || {
        asked.set(asked.get() + 1);
        if asked.get() == 2 {
            store.borrow_mut().delete(id).unwrap();
        }
        false
    });

    assert!(matches!(
        result,
        Err(ExportError::Recording(RecordingError::UnknownRecording))
    ));
    assert_eq!(f.left_behind(), 0);
}

#[test]
fn nothing_that_exists_is_replaced() {
    let f = fixture();
    std::fs::create_dir(f.folder()).unwrap();
    assert!(matches!(
        f.try_export(range(0, 1), || false),
        Err(ExportError::Exists)
    ));
    std::fs::remove_dir(f.folder()).unwrap();
    std::os::unix::fs::symlink(f.out.path().join("nowhere"), f.folder()).unwrap();
    assert!(matches!(
        f.try_export(range(0, 1), || false),
        Err(ExportError::Exists)
    ));
    assert_eq!(f.left_behind(), 1);
    assert!(matches!(
        f.try_export(range(1, 1), || false),
        Err(ExportError::EmptyRange)
    ));
}

#[test]
fn csv_fields_are_quoted_and_never_run_as_formulas() {
    assert_eq!(csv("plain text"), "plain text");
    assert_eq!(csv("a,b"), "\"a,b\"");
    assert_eq!(csv("a\nb"), "\"a\nb\"");
    assert_eq!(csv("=1+1"), "'=1+1");
    assert_eq!(csv(" @SUM(A1,A2)"), "\" '@SUM(A1,A2)\"");
    assert_eq!(plain("a\r\nb\rc\u{1b}[0m"), "a\nb\nc");
}

fn says(exported: &Exported, start: &str) -> bool {
    exported.missing.iter().any(|m| m.contains(start))
}

/// Loses a line of `source` and marks it at `at`.
fn lose(f: &mut Fixture, source: &LogSource, at: i64) {
    f.append(Batch {
        lines: vec![source.row(T0 + at, "cut".into(), true)],
        ..Batch::default()
    });
}

// A loss carries the time it was noticed, which can be hours after the lines it took.
#[test]
fn a_loss_noticed_long_after_the_range_is_said() {
    let mut f = fixture();
    let source = LogSource::new("web-1", "app");
    f.lines(&source, [(1_000, "one".to_owned())]);
    lose(&mut f, &source, 7_200_000);

    let exported = f.export(range(0, 2_000));

    assert!(
        says(
            &exported,
            "web-1/app lost log lines, noticed at 2026-01-01T02:00:00.000Z"
        ),
        "{:?}",
        exported.missing
    );
}

#[test]
fn a_stream_that_restarted_before_the_range_is_left_out() {
    let mut f = fixture();
    lose(&mut f, &LogSource::new("web-1", "app"), 1_000);
    lose(&mut f, &LogSource::new("web-2", "app"), 1_000);
    let again = LogSource::new("web-1", "app");
    f.lines(
        &again,
        [(2_000, "back".to_owned()), (5_000, "on".to_owned())],
    );

    let exported = f.export(range(4_000, 6_000));

    assert!(!says(&exported, "web-1/app"), "{:?}", exported.missing);
    assert!(says(&exported, "web-2/app"), "{:?}", exported.missing);
}

#[test]
fn the_losses_nearest_the_range_are_named() {
    let mut f = fixture();
    for n in 0..150 {
        lose(&mut f, &LogSource::new(format!("web-{n}"), "app"), n);
    }
    let exported = f.export(range(1_000, 2_000));
    assert!(says(&exported, "web-149/app"), "{:?}", exported.missing);
    assert!(!says(&exported, "web-0/app"));
    assert!(says(&exported, "at least the losses"));
}

#[test]
fn rows_that_were_never_stored_are_said() {
    let mut f = with_retention(
        Retention {
            max_recording_bytes: 32 * 1024,
            ..Retention::default()
        },
        "dev",
    );
    f.store.set_starred(f.id, true).unwrap();
    // Samples have no marker: only the count tells.
    f.append(Batch {
        samples: (0..2_000).map(sample).collect(),
        ..Batch::default()
    });
    let exported = f.export(ExportRange {
        from_ms: T0,
        to_ms: now_ms() + 1,
    });
    assert!(
        says(&exported, "could not be stored"),
        "{:?}",
        exported.missing
    );
    assert!(says(&exported, "reached its size limit"));
}

#[test]
fn checks_that_could_not_read_and_pods_left_out_are_said() {
    let mut f = fixture();
    let reads = |at, events, usage| CheckReads {
        at_ms: T0 + at,
        events: Some(events),
        usage: Some(usage),
        usage_since: usage.is_ok().then_some(Since::At(T0 + at - 3_000)),
        pods_left_out: Some(3),
        ..CheckReads::default()
    };
    for reads in [
        reads(1_000, Err(Missed::Denied), Err(Missed::Failed)),
        reads(5_000, Err(Missed::Denied), Ok(())),
    ] {
        f.store
            .append_check(f.id, &identity(), Batch::default(), reads)
            .unwrap();
    }

    // Usage was read again before this range, events never were.
    let exported = f.export(range(3_000, 4_000));

    assert!(
        says(
            &exported,
            "The events of the recording could not be read in 2 of 2 checks, last at \
             2026-01-01T00:00:05.000Z: access denied."
        ),
        "{:?}",
        exported.missing
    );
    assert!(!says(&exported, "CPU and memory"));
    assert!(says(&exported, "3 pods were"));

    std::fs::remove_dir_all(f.folder()).unwrap();
    let exported = f.export(range(0, 4_000));
    assert!(says(
        &exported,
        "CPU and memory of the recording could not be read in 1 of 2 checks"
    ));
}

#[test]
fn a_failed_containers_log_that_could_not_be_read_is_said() {
    let mut f = fixture();
    for at in [1_500, 9_000_000] {
        f.append(Batch {
            events: vec![EventRow {
                reason: EARLIER_LOGS_MISSING.into(),
                ..event(at, "could not be read")
            }],
            ..Batch::default()
        });
    }
    let exported = f.export(range(1_000, 2_000));
    let said = |at: &str| {
        says(
            &exported,
            &format!("failed container of web-1 could not be read, noticed at {at}"),
        )
    };
    assert!(said("2026-01-01T00:00:01.500Z"), "{:?}", exported.missing);
    assert!(said("2026-01-01T02:30:00.000Z"), "{:?}", exported.missing);
}

#[test]
fn two_pauses_that_begin_together_are_both_said() {
    let mut f = fixture();
    for (reason, until) in [
        (GapReason::SignInNeeded, 2_000),
        (GapReason::Disconnected, 3_000),
    ] {
        f.store.pause(f.id, reason, T0 + 2_000).unwrap();
        f.store.resume(f.id, T0 + until).unwrap();
    }
    let exported = f.export(range(0, 4_000));
    assert!(
        says(&exported, "a sign-in was needed"),
        "{:?}",
        exported.missing
    );
    assert!(says(&exported, "the cluster was disconnected"));
}

#[test]
fn a_recording_older_than_a_list_holds_is_exported() {
    let f = fixture();
    f.store
        .connection()
        .execute_batch(&format!(
            "WITH RECURSIVE n (i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {})
             INSERT INTO recordings (cluster_id, namespace, target_kind, target, started_ms, ended_ms)
             SELECT 1, 'shop', 'pod', 'p' || i, {T0} + i, {T0} + i FROM n;",
            super::super::MAX_LISTED + 1
        ))
        .unwrap();
    f.export(range(0, 1));
}

// Names and reasons come from the cluster too, and can hold a credential.
#[test]
fn an_events_reason_is_redacted() {
    exports_no_secret("events", "reason", "events.csv");
}

#[test]
fn an_events_object_name_is_redacted() {
    exports_no_secret("events", "object_name", "events.csv");
}

#[test]
fn an_events_object_kind_is_redacted() {
    exports_no_secret("events", "object_kind", "events.csv");
}

#[test]
fn a_samples_pod_name_is_redacted() {
    exports_no_secret("metric_samples", "pod", "metrics.csv");
}

fn exports_no_secret(table: &str, column: &str, file: &str) {
    let mut f = fixture();
    f.append(Batch {
        events: vec![event(1, "one")],
        samples: vec![sample(1)],
        ..Batch::default()
    });
    f.store
        .connection()
        .execute(
            &format!("UPDATE {table} SET {column} = 'password=hunter2'"),
            [],
        )
        .unwrap();
    f.export(range(0, 10));
    let text = f.read(file);
    assert!(text.contains("password=[REDACTED"), "{text}");
    assert!(!text.contains("hunter2"), "{text}");
}

#[test]
fn a_context_that_can_be_the_servers_address_is_hidden() {
    for context in [
        "https://k8s.example.com",
        "default/api-prod-example-com:6443/admin",
        "admin@k8s.example.com",
        "k8s.example.xn--p1ai",
        "10.1.2.3",
        "10.1.2.3-admin",
        "admin-10.1.2.3",
        "k8s.example.com-admin",
        "admin:k8s.example.com:x9",
        "api-prod-example-com:6443-admin",
        "admin-fe80::1-prod",
        "prod_v1.31",
        "prod\nx",
    ] {
        let f = with_retention(Retention::default(), context);
        f.export(range(0, 1));
        for file in ["README.txt", "logs.txt"] {
            let text = f.read(file);
            assert!(text.contains("[redacted] (its name"), "{context}: {text}");
            for part in ["example", "10.1.2.3", "prod"] {
                assert!(!text.contains(part), "{context}: {text}");
            }
        }
    }
    let arn = "arn:aws:eks:eu-west-1:000000000000:cluster/prod";
    for context in ["kind-dev", arn, "team-a/prod_v1"] {
        let f = with_retention(Retention::default(), context);
        f.export(range(0, 1));
        assert!(
            f.read("README.txt")
                .contains(&format!("Cluster:   {context}\n"))
        );
    }
}

#[test]
fn a_formula_after_a_semicolon_or_a_line_break_is_quoted() {
    assert_eq!(
        csv("x;=HYPERLINK(1)"),
        "\"x;'=HYPERLINK(1)\"",
        "for a spreadsheet that splits at semicolons"
    );
    assert_eq!(csv("x; \"=1\""), "\"x; \"\"'=1\"\"\"");
    assert_eq!(csv("a\n+1"), "\"a\n'+1\"");
    assert_eq!(csv("a\t@b"), "\"a\t'@b\"");
    assert_eq!(csv("a=b, c-d"), "\"a=b, c-d\"");
}

// A short range late in a long recording reads about as much as in a short recording: neither
// the rows before it nor the search for losses grows with what is stored.
#[test]
fn a_short_range_does_not_read_the_whole_recording() {
    let work = |count: i64| {
        let mut f = fixture();
        lose(&mut f, &LogSource::new("web-0", "app"), 0);
        let source = LogSource::new("web-1", "app");
        f.lines(&source, (0..count).map(|n| (n, format!("line {n}"))));
        lose(&mut f, &source, count + 1_000);
        WORK.set(0);
        let exported = f.export(range(count - 10, count));
        assert_eq!(exported.lines, 10);
        assert!(says(&exported, "web-0/app") && says(&exported, "web-1/app"));
        WORK.get()
    };
    let (short, long) = (work(3_000), work(30_000));
    assert!(
        short > 0 && long < short * 11 / 10,
        "{short} and {long} steps"
    );
}

// A page ends at its bytes too, so long lines do not fill memory.
#[test]
fn a_page_is_bounded_by_bytes() {
    let mut f = fixture();
    let source = LogSource::new("web-1", "app");
    let text = "x".repeat(60 * 1024);
    f.lines(&source, (0..50).map(|n| (n / 25, text.clone())));
    let reader = Reader::open(f.data.path()).unwrap().unwrap();

    let (mut lines, mut pages) = (Rows::lines(), Vec::new());
    loop {
        let page = lines.next(&reader, f.id, range(0, 10)).unwrap();
        pages.push(page.rows.len());
        if !page.more {
            break;
        }
    }

    assert_eq!(pages.iter().sum::<usize>(), 50);
    assert!(pages.len() >= 3, "{pages:?}");
    assert!(pages.iter().all(|rows| rows * text.len() < 2 * PAGE_BYTES));
}

#[test]
fn only_drafts_a_crash_left_are_removed() {
    let out = tempfile::tempdir().unwrap();
    let draft = |name: &str| {
        let path = out.path().join(name);
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join(LOGS_FILE), "lines").unwrap();
        path
    };
    let left = draft(".flint-export-left");
    drop(mark_draft(&left).unwrap());
    let running = draft(".flint-export-running");
    let mark = mark_draft(&running).unwrap();
    let unmarked = draft(".flint-export-unmarked");
    let other_mark = draft(".flint-export-other");
    std::fs::write(other_mark.join(DRAFT_FILE), "something else").unwrap();
    let other_name = draft("export");
    drop(mark_draft(&other_name).unwrap());
    let more_in_it = draft(".flint-export-more");
    drop(mark_draft(&more_in_it).unwrap());
    std::fs::write(more_in_it.join("notes.txt"), "mine").unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    drop(mark_draft(elsewhere.path()).unwrap());
    std::os::unix::fs::symlink(elsewhere.path(), out.path().join(".flint-export-link")).unwrap();

    assert_eq!(remove_abandoned_drafts(out.path()).unwrap(), 1);

    assert!(!left.exists());
    for kept in [&running, &unmarked, &other_mark, &other_name] {
        assert!(kept.join(LOGS_FILE).exists(), "{}", kept.display());
    }
    assert!(more_in_it.join("notes.txt").exists());
    assert!(elsewhere.path().join(DRAFT_FILE).exists());

    drop(mark);
    assert_eq!(remove_abandoned_drafts(out.path()).unwrap(), 1);
    assert!(!running.exists());
}

// None stored means none happened only where every moment was read.
#[test]
fn events_and_usage_not_read_over_the_range_are_said() {
    let mut f = fixture();
    f.read_whole(10_000);
    let source = LogSource::new("web-1", "app");
    f.lines(&source, [(2_000, "quiet".to_owned())]);
    let whole = f.export(range(1_000, 9_000));
    assert_eq!(whole.missing, Vec::<String>::new());

    std::fs::remove_dir_all(f.folder()).unwrap();
    let beyond = f.export(range(1_000, 100_000));
    for what in [
        "The events are not known",
        "The CPU and memory are not known",
    ] {
        assert!(says(&beyond, what), "{:?}", beyond.missing);
    }
}

#[test]
fn each_reason_a_check_missed_is_named() {
    for (why, said) in [
        (Missed::PodsDenied, "access to its pods denied"),
        (Missed::PodsFailed, "its pods could not be read"),
        (Missed::WorkloadDenied, "access to the workload denied"),
        (Missed::WorkloadFailed, "the workload could not be read"),
    ] {
        let mut f = fixture();
        let missed = CheckReads::missed(T0 + 1_000, why);
        f.store.note_checks(f.id, &[missed]);
        let exported = f.export(range(0, 2_000));
        assert!(says(&exported, said), "{:?}", exported.missing);
    }
}

// A full recording marks every stream it has no room for. It is one loss, named once.
#[test]
fn a_full_recording_is_named_once_for_all_its_streams() {
    let mut f = with_retention(
        Retention {
            max_recording_bytes: 32 * 1024,
            ..Retention::default()
        },
        "dev",
    );
    f.store.set_starred(f.id, true).unwrap();
    let sources = [1, 2, 3].map(|n| LogSource::new(format!("web-{n}"), "app"));
    f.lines(&sources[0], [(1_000, "one".to_owned())]);
    f.lines(&sources[0], [(5_000, "x".repeat(60 * 1024))]);
    for source in &sources[1..] {
        f.lines(source, [(5_000, "lost".to_owned())]);
    }
    let named = |exported: &Exported| {
        let said = exported.missing.iter();
        said.filter(|m| m.contains("full") || m.contains("size limit") || m.contains("web-"))
            .count()
    };

    // Before it was full, over that time, and after it.
    for (from, to) in [(0, 2_000), (4_000, 6_000), (6_000, 7_000)] {
        let exported = f.export(range(from, to));
        assert_eq!(named(&exported), 1, "{from}: {:?}", exported.missing);
        std::fs::remove_dir_all(f.folder()).unwrap();
    }
    let until_now = f.export(ExportRange {
        from_ms: T0,
        to_ms: now_ms() + 1,
    });
    assert_eq!(named(&until_now), 1, "{:?}", until_now.missing);
    assert!(says(&until_now, "reached its size limit"));
    assert_eq!(until_now.lines, 1, "its end marker is not a log line");
    std::fs::remove_dir_all(f.folder()).unwrap();

    // With room again before the range, it cost the range nothing.
    f.store.set_starred(f.id, false).unwrap();
    for source in &sources {
        f.lines(source, [(8_000, "again".to_owned())]);
    }
    let later = f.export(range(9_000, 10_000));
    assert_eq!(named(&later), 0, "{:?}", later.missing);
}

#[test]
fn only_a_full_recordings_marker_reads_as_one() {
    assert!(is_full_marker(&gap_text(3, false)));
    assert!(!is_full_marker(&gap_text(3, true)));
}

// Where a timeline says "No events recorded", the README must not read as if there were none: after
// a crash, for a recording another Flint runs, and after a stop nobody vouched for.
#[test]
fn no_events_is_said_only_where_every_moment_was_read() {
    for (vouched, crashed, running) in [
        (true, false, false),
        (false, false, false),
        (false, true, false),
        (false, false, true),
    ] {
        let mut f = fixture();
        f.read_whole(10_000);
        let source = LogSource::new("web-1", "app");
        f.lines(&source, [(12_000, "after the last check".to_owned())]);
        if crashed {
            let Fixture {
                data,
                out,
                store,
                id,
            } = f;
            drop(store);
            let store = Store::open(data.path(), Retention::default()).unwrap();
            f = Fixture {
                data,
                out,
                store,
                id,
            };
        } else if !running {
            f.store.stop(f.id, T0 + 12_000).unwrap();
            f.store.read_to_end(f.id, vouched, vouched);
        }

        let exported = f.export(range(1_000, 12_000));

        let case = format!("vouched {vouched}, crashed {crashed}, running {running}");
        let readme = f.read("README.txt");
        for (none, unsure) in [
            ("no Kubernetes events\n", "no Kubernetes events recorded"),
            (
                "no CPU and memory samples\n",
                "no CPU and memory samples recorded",
            ),
        ] {
            assert_eq!(readme.contains(none), vouched, "{case}: {readme}");
            assert_eq!(readme.contains(unsure), !vouched, "{case}: {readme}");
        }
        assert_eq!(
            says(&exported, "The events are not known to have been read"),
            !vouched,
            "{case}: {:?}",
            exported.missing
        );
    }
}

// A range the recording never ran in was not read at all.
#[test]
fn a_range_outside_the_recording_is_not_said_to_be_quiet() {
    let mut f = fixture();
    f.read_whole(10_000);
    f.store.stop(f.id, T0 + 10_000).unwrap();
    f.store.read_to_end(f.id, true, true);
    let exported = f.export(range(20_000, 30_000));
    assert!(says(
        &exported,
        "The events are not known to have been read"
    ));
    assert!(
        f.read("README.txt")
            .contains("no Kubernetes events recorded")
    );
}

// The marker of earlier logs a recording left out names the workload, not a pod.
#[test]
fn earlier_logs_that_were_left_out_are_said() {
    let mut f = fixture();
    f.append(Batch {
        events: vec![EventRow {
            object_kind: "Deployment".into(),
            object_name: "web".into(),
            reason: EARLIER_LOGS_MISSING.into(),
            ..event(1_000, &left_out_message(7))
        }],
        ..Batch::default()
    });
    let exported = f.export(range(0, 2_000));
    assert!(
        says(
            &exported,
            "The logs of 7 more failed containers of Deployment web were left out, noticed at \
             2026-01-01T00:00:01.000Z"
        ),
        "{:?}",
        exported.missing
    );
}

#[test]
fn an_exported_message_gives_the_reason_and_not_the_technical_detail() {
    let mut f = fixture();
    let why = "client error (Connect): invalid peer certificate: not valid for name \
               \"api.prod.example.com\": tcp connect to 10.20.30.40:6443: connection refused by \
               https://api.prod.example.com:6443";
    f.append(Batch {
        events: vec![EventRow {
            reason: EARLIER_LOGS_MISSING.into(),
            ..event(1_000, &unread_message("app", why))
        }],
        ..Batch::default()
    });

    f.export(range(0, 2_000));

    for file in ["README.txt", "logs.txt", "events.csv", "metrics.csv"] {
        let text = f.read(file);
        for part in ["example.com", "10.20.30.40", "6443", "certificate"] {
            assert!(!text.contains(part), "{part} in {file}: {text}");
        }
    }
    let events = f.read("events.csv");
    let message =
        "The logs of container app's instance that failed could not be read: no connection";
    assert!(events.contains(message), "{events}");
    let readme = f.read("README.txt");
    assert!(
        readme.contains("web-1 could not be read (no connection)"),
        "{readme}"
    );
}

// What Kubernetes wrote stays as it is.
#[test]
fn a_kubernetes_event_keeps_its_message() {
    let mut f = fixture();
    let message = "Back-off pulling image: could not be read: i/o timeout";
    f.append(Batch {
        events: vec![event(1_000, message)],
        ..Batch::default()
    });
    f.export(range(0, 2_000));
    assert!(f.read("events.csv").contains(message));
}

// The size budget removes the oldest lines first, and a few seconds of them are missing too.
#[test]
fn logs_the_storage_limits_removed_are_said_however_few() {
    let mut f = with_retention(
        Retention {
            max_recording_bytes: 32 * 1024,
            ..Retention::default()
        },
        "dev",
    );
    f.read_whole(20_000);
    let source = LogSource::new("web-1", "app");
    for n in 0..40 {
        f.lines(&source, [(n * 500, format!("{n} {}", "x".repeat(1024)))]);
    }
    f.store.stop(f.id, T0 + 20_000).unwrap();

    let exported = f.export(range(0, 20_000));

    assert!(exported.lines < 40, "some made room");
    assert!(
        says(&exported, "The storage limits removed the logs up to 2026"),
        "{:?}",
        exported.missing
    );
    let removed = f.store.recordings().unwrap()[0].uncaptured.logs_evicted_ms;
    let first = f.read("logs.txt").lines().nth(1).unwrap().to_owned();
    assert!(
        removed.is_some_and(|upto| !first.contains(&time(upto))),
        "{first}"
    );

    // What is still kept whole says nothing of it.
    std::fs::remove_dir_all(f.folder()).unwrap();
    let kept = f.export(ExportRange {
        from_ms: removed.unwrap() + 1,
        to_ms: T0 + 20_000,
    });
    assert!(!says(&kept, "removed the logs"), "{:?}", kept.missing);
}

/// Exports while `change` is made to the store at one moment, for each moment there is, and
/// gives `check` what was written.
fn at_every_moment(
    setup: impl Fn() -> Fixture,
    range: ExportRange,
    change: impl Fn(&mut Store, RecordingId),
    check: impl Fn(&Exported, &str),
) {
    let mut moment = 1;
    loop {
        let mut f = setup();
        let (reader, folder, id) = (
            Reader::open(f.data.path()).unwrap().unwrap(),
            f.folder(),
            f.id,
        );
        let asked = Cell::new(0);
        let store = RefCell::new(&mut f.store);
        let exported = export(&reader, id, range, &folder, || {
            asked.set(asked.get() + 1);
            if asked.get() == moment {
                change(&mut store.borrow_mut(), id);
            }
            false
        })
        .unwrap();
        check(&exported, &f.read("README.txt"));
        if asked.get() <= moment {
            assert!(moment > 3, "made between the parts too");
            return;
        }
        moment += 1;
    }
}

// A check that comes in between can store an event of the range after the events were read.
#[test]
fn an_event_stored_while_exporting_is_not_denied() {
    let setup = || {
        let mut f = fixture();
        f.read_whole(10_000);
        f
    };
    let change = |store: &mut Store, id| {
        let reads = CheckReads {
            at_ms: T0 + 21_000,
            events: Some(Ok(())),
            usage: Some(Ok(())),
            events_since: Some(Since::At(T0 + 10_000)),
            usage_since: Some(Since::At(T0 + 10_000)),
            pods_left_out: None,
        };
        let batch = Batch {
            events: vec![event(15_000, "late")],
            ..Batch::default()
        };
        store.append_check(id, &identity(), batch, reads).unwrap();
    };
    at_every_moment(setup, range(0, 20_000), change, |exported, readme| {
        assert!(
            exported.events == 1 || !readme.contains("no Kubernetes events\n"),
            "{readme}"
        );
    });
}

#[test]
fn an_event_removed_while_exporting_is_not_denied() {
    let setup = || {
        let mut f = fixture();
        f.append(Batch {
            events: vec![event(5_000, "early")],
            samples: vec![sample(15_000)],
            ..Batch::default()
        });
        f.read_whole(20_000);
        f
    };
    let change = |store: &mut Store, _| {
        let age = i64::try_from(Retention::default().max_age.as_millis()).unwrap();
        store.apply_retention(T0 + 6_000 + age).unwrap();
    };
    at_every_moment(setup, range(0, 20_000), change, |exported, readme| {
        assert!(
            exported.events == 1 || !readme.contains("no Kubernetes events\n"),
            "{readme}"
        );
    });
}

// One container can have any number of loss markers: the search looks at the nearest.
#[test]
fn many_losses_of_one_container_are_not_all_looked_at() {
    let work = |count: i64| {
        let mut f = fixture();
        f.lines(
            &LogSource::new("web-2", "app"),
            [(100_000, "one".to_owned())],
        );
        let marker = gap_text(1, true);
        for from in [0, 200_000] {
            f.store
                .connection()
                .execute(
                    "WITH RECURSIVE n (i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < ?2)
                     INSERT INTO log_lines
                         (recording_id, at_ms, pod, container, text, truncated, bytes)
                     SELECT ?1, ?3 + i, 'web-1', 'app', ?4, 1, 100 FROM n",
                    rusqlite::params![f.id.0, count, T0 + from, marker],
                )
                .unwrap();
        }
        WORK.set(0);
        let exported = f.export(range(100_000, 100_001));
        assert!(says(&exported, "web-1/app lost log lines"));
        assert!(
            says(&exported, "at least the losses"),
            "{:?}",
            exported.missing
        );
        WORK.get()
    };
    let (some, many) = (work(3_000), work(30_000));
    assert!(some > 0 && many < some * 11 / 10, "{some} and {many} steps");
}

// Without the indexes the search would read everything: it is left out, and the README says so.
#[test]
fn a_store_not_brought_up_to_date_says_losses_were_not_looked_for() {
    let data = tempfile::tempdir().unwrap();
    {
        let mut conn = rusqlite::Connection::open(data.path().join(DATABASE_FILE)).unwrap();
        let before = usize::try_from(LOSSES_VERSION - 1).unwrap();
        schema::ensure_up_to(&mut conn, before).unwrap();
        conn.execute_batch(&format!(
            "INSERT INTO clusters (id, identity, context, enabled)
                 VALUES (1, zeroblob(32), 'dev', 1);
             INSERT INTO recordings (cluster_id, namespace, target_kind, target, started_ms, ended_ms)
                 VALUES (1, 'shop', 'pod', 'p', {T0}, {T0} + 9000);
             INSERT INTO log_lines (recording_id, at_ms, pod, container, text, truncated, bytes)
                 VALUES (1, {T0} + 5000, 'p', 'app', 'kept', 0, 70);"
        ))
        .unwrap();
    }
    let out = tempfile::tempdir().unwrap();
    let reader = Reader::open(data.path()).unwrap().unwrap();
    let folder = out.path().join("p");
    let exported = export(
        &reader,
        RecordingId(1),
        range(4_000, 6_000),
        &folder,
        || false,
    )
    .unwrap();
    assert_eq!(exported.lines, 1);
    assert!(
        says(&exported, "were not looked for"),
        "{:?}",
        exported.missing
    );
}

#[test]
fn the_search_for_losses_can_be_cancelled() {
    let mut f = fixture();
    lose(&mut f, &LogSource::new("web-1", "app"), 1_000);
    let reader = Reader::open(f.data.path()).unwrap().unwrap();
    let found = reader.losses(f.id, range(2_000, 3_000), &|| true).unwrap();
    assert!(found.is_none());
}

// Its end is the last it stored, so nothing else in the range tells that more may have followed.
#[test]
fn an_interrupted_recording_says_so_up_to_its_end() {
    let mut f = fixture();
    let source = LogSource::new("web-1", "app");
    f.lines(
        &source,
        [(1_000, "one".to_owned()), (200_000, "last".to_owned())],
    );
    let Fixture {
        data,
        out,
        store,
        id,
    } = f;
    drop(store);
    let store = Store::open(data.path(), Retention::default()).unwrap();
    let f = Fixture {
        data,
        out,
        store,
        id,
    };
    for (to, said) in [
        (300_000, true),
        (200_001, true),
        (200_000, true),
        (199_000, true),
        (100_000, false),
    ] {
        let exported = f.export(range(0, to));
        assert_eq!(
            says(&exported, "was interrupted"),
            said,
            "{to}: {:?}",
            exported.missing
        );
        std::fs::remove_dir_all(f.folder()).unwrap();
    }
}

// The clock can be behind the end of a recording: all of an ended one is still looked at.
#[test]
fn a_clock_set_back_does_not_shorten_an_ended_recording() {
    let start = now_ms() - 10_000;
    let data = tempfile::tempdir().unwrap();
    let mut store = Store::open(data.path(), Retention::default()).unwrap();
    store.set_enabled(&identity(), "dev", true, start).unwrap();
    let web = RecordingTarget::Pod { name: "web".into() };
    let id = store.start(&identity(), "shop", &web, start).unwrap();
    // Read well past now, and not up to the end.
    let reads = CheckReads {
        at_ms: start + 3_600_000,
        events: Some(Ok(())),
        usage: Some(Ok(())),
        events_since: Some(Since::Start(start)),
        usage_since: Some(Since::Start(start)),
        pods_left_out: None,
    };
    store
        .append_check(id, &identity(), Batch::default(), reads)
        .unwrap();
    store.stop(id, start + 7_200_000).unwrap();
    let out = tempfile::tempdir().unwrap();
    let reader = Reader::open(data.path()).unwrap().unwrap();
    let whole = ExportRange {
        from_ms: start,
        to_ms: start + 7_200_000,
    };

    let exported = export(&reader, id, whole, &out.path().join("web"), || false).unwrap();

    assert!(
        says(&exported, "The events are not known to have been read"),
        "{:?}",
        exported.missing
    );
}
