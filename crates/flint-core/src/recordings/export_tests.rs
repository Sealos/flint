use std::cell::{Cell, RefCell};
use std::path::PathBuf;

use super::super::identity::ConnectionIdentity;
use super::super::scrub::LogSource;
use super::super::store::{Batch, EventRow, Retention, SampleRow, Store};
use super::*;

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
        "logs.txt: 2 log lines\n",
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
    let mut f = with_retention(Retention::default(), "https://me:hunter2@host\nx");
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
    assert!(f.read("README.txt").contains("\\u{a}x\nNamespace:"));
}

// Many pages of every kind, with moments longer than a page: each row once, in order.
#[test]
fn a_long_recording_is_exported_whole() {
    let mut f = fixture();
    let source = LogSource::new("web-1", "app");
    let count = PAGE_ROWS as i64 * 5;
    // Ten lines a millisecond, and three pages' worth in one.
    let burst = PAGE_ROWS as i64 * 3;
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

#[test]
fn rows_past_what_one_moment_can_give_are_said_to_be_missing() {
    let mut f = fixture();
    let source = LogSource::new("web-1", "app");
    let most = MAX_READ_ROWS as i64;
    f.lines(&source, (0..most + 5).map(|n| (1, format!("line {n}"))));
    f.lines(&source, [(2, "next".to_owned())]);

    let exported = f.export(range(0, 10));

    assert_eq!(exported.lines, most as u64 + 1);
    assert!(f.read("logs.txt").ends_with(" next\n"));
    let said = "At 1 moment there were 5000 or more rows";
    assert!(
        f.read("README.txt").contains(said),
        "{:?}",
        exported.missing
    );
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
    assert_eq!(inside.missing.len(), 1, "{:?}", inside.missing);
    assert!(inside.missing[0].contains("lost at 1 place marked in logs.txt"));
    assert!(f.read("logs.txt").contains("2 lines not recorded"));

    std::fs::remove_dir_all(f.folder()).unwrap();
    let after = f.export(range(6_000, 7_000));
    assert_eq!(after.missing.len(), 1, "{:?}", after.missing);
    assert!(after.missing[0].starts_with("web-1/app lost log lines"));
}

#[test]
fn a_range_beyond_the_recording_says_so() {
    let mut f = fixture();
    let source = LogSource::new("web-1", "app");
    f.lines(&source, [(200_000, "only".to_owned())]);
    f.store.stop(f.id, T0 + 400_000).unwrap();

    let exported = f.export(range(-10, 500_000));

    let [started, ended, start, end] = &exported.missing[..] else {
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
    let count = PAGE_ROWS as i64 * 4;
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
    assert_eq!(csv(" @SUM(A1,A2)"), "\"' @SUM(A1,A2)\"");
    assert_eq!(plain("a\r\nb\rc\u{1b}[0m"), "a\nb\nc");
}
