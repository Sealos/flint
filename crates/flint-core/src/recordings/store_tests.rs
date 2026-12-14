use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::time::Duration;

use super::identity::ConnectionIdentity;
use super::scrub::LogSource;
use super::store::*;

const DAY_MS: i64 = 24 * 60 * 60 * 1000;

fn identity() -> ConnectionIdentity {
    ConnectionIdentity::for_tests(1)
}

#[test]
fn a_deleted_recordings_id_is_never_reused() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(dir.path());
    let id = running(&mut store, "a");
    store.stop(id, 1).unwrap();
    store.delete(id).unwrap();
    assert_ne!(store.start(&identity(), "ns", &pod("b"), 1).unwrap(), id);
}

#[test]
fn a_recording_left_running_is_ended_on_open() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(dir.path());
    let id = running(&mut store, "a");
    store
        .append(
            id,
            &identity(),
            lines(vec![line(1, "-----BEGIN PRIVATE KEY-----")]),
        )
        .unwrap();
    drop(store);
    let mut store = open(dir.path());
    assert!(matches!(
        store.append(id, &identity(), lines(vec![line(2, "MIIEsecretbody")])),
        Err(RecordingError::Ended)
    ));
    assert_ne!(store.start(&identity(), "ns", &pod("a"), 3).unwrap(), id);
}

#[test]
fn starred_data_near_the_budget_does_not_wipe_the_others() {
    let dir = tempfile::tempdir().unwrap();
    let budget = 2 * 1024 * 1024;
    let retention = Retention {
        max_total_bytes: budget,
        ..Retention::default()
    };
    let mut store = Store::open(dir.path(), retention).unwrap();
    let starred = running(&mut store, "kept");
    store.set_starred(starred, true).unwrap();
    let other = store.start(&identity(), "ns", &pod("other"), 1).unwrap();
    // One row to a page: the starred rows alone take the file past its 90% mark.
    let text = "s".repeat(3000);
    for at in 0..410 {
        store
            .append(starred, &identity(), lines(vec![line(at, &text)]))
            .unwrap();
    }
    assert!(store.used_bytes().unwrap() > (budget - budget / 8) / 10 * 9);
    for at in 410..520 {
        store
            .append(other, &identity(), lines(vec![line(at, &text)]))
            .unwrap();
    }
    assert!(count(&store, "log_lines", other) > 0);
    assert_eq!(
        store
            .connection()
            .query_row(
                "SELECT MAX(at_ms) FROM log_lines WHERE recording_id = ?1",
                [other.0],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
        519
    );
}

#[test]
fn the_database_and_its_log_stay_within_the_total_budget() {
    let dir = tempfile::tempdir().unwrap();
    let budget = 2 * 1024 * 1024;
    let retention = Retention {
        max_total_bytes: budget,
        max_age: Duration::from_millis(1),
        ..Retention::default()
    };
    let mut store = Store::open(dir.path(), retention).unwrap();
    let id = running(&mut store, "a");
    let text = "w".repeat(1000);
    for at in 0..3000 {
        store
            .append(id, &identity(), lines(vec![line(at, &text)]))
            .unwrap();
    }
    store.apply_retention(10_000).unwrap();
    let size = |name: &str| std::fs::metadata(dir.path().join(name)).map_or(0, |m| m.len());
    let wal = format!("{DATABASE_FILE}-wal");
    assert!(size(DATABASE_FILE) + size(&wal) <= budget);
}

#[test]
fn a_recordings_pages_stay_near_its_budget() {
    let dir = tempfile::tempdir().unwrap();
    let limit = 256 * 1024;
    let retention = Retention {
        max_recording_bytes: limit,
        ..Retention::default()
    };
    let mut store = Store::open(dir.path(), retention).unwrap();
    let empty = store.used_bytes().unwrap();
    let id = running(&mut store, "a");
    let text = "m".repeat(1000);
    for at in 0..1000 {
        store
            .append(id, &identity(), lines(vec![line(at, &text)]))
            .unwrap();
    }
    assert!(store.used_bytes().unwrap() - empty <= limit + 16 * 1024);
}

#[test]
fn a_key_header_seen_while_paused_still_withholds_its_body() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(dir.path());
    let id = running(&mut store, "a");
    store.pause(id, GapReason::Disconnected, 1).unwrap();
    let header = lines(vec![line(2, "-----BEGIN PRIVATE KEY-----")]);
    assert!(store.append(id, &identity(), header).is_err());
    store.resume(id, 3).unwrap();
    store
        .append(id, &identity(), lines(vec![line(4, "MIIEsecretbody")]))
        .unwrap();
    let stored = stored_lines(&store, id);
    assert_eq!(stored.len(), 1);
    assert!(stored[0].starts_with("[REDACTED:cut-off] 2 lines"));
}

#[test]
fn a_refused_connection_does_not_end_an_open_key_block() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(dir.path());
    let id = running(&mut store, "a");
    let header = lines(vec![line(1, "-----BEGIN PRIVATE KEY-----")]);
    store.append(id, &identity(), header).unwrap();
    let moved = ConnectionIdentity::for_tests(2);
    assert!(store.append(id, &moved, lines(vec![line(2, "x")])).is_err());
    store
        .append(id, &identity(), lines(vec![line(3, "MIIEsecretbody")]))
        .unwrap();
    assert!(
        stored_lines(&store, id)
            .iter()
            .all(|l| !l.contains("MIIEsecretbody"))
    );
}

/// Whether another process sees a lock on SQLite's shared-lock bytes of `path`.
fn another_process_sees_a_lock(path: &str) -> bool {
    use std::os::fd::AsRawFd as _;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    // SAFETY: `flock` is plain data, and `F_GETLK` only fills it in.
    unsafe {
        let mut lock: libc::flock = std::mem::zeroed();
        lock.l_type = libc::F_WRLCK as _;
        lock.l_whence = libc::SEEK_SET as _;
        lock.l_start = 0x4000_0002;
        lock.l_len = 510;
        assert_eq!(libc::fcntl(file.as_raw_fd(), libc::F_GETLK, &mut lock), 0);
        let unlocked: libc::c_short = libc::F_UNLCK as _;
        lock.l_type != unlocked
    }
}

#[test]
fn opening_keeps_sqlite_s_lock_on_the_database() {
    const PROBE: &str = "FLINT_RECORDINGS_LOCK_PROBE";
    if let Ok(path) = std::env::var(PROBE) {
        assert!(another_process_sees_a_lock(&path));
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "recordings::store_tests::opening_keeps_sqlite_s_lock_on_the_database",
        ])
        .env(PROBE, dir.path().join(DATABASE_FILE))
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap();
    drop(store);
    assert!(status.success());
}

fn cut(at_ms: i64, text: &str) -> LogRow {
    STREAM.with(|s| s.borrow().row(at_ms, text.into(), true))
}

fn append_each(store: &mut Store, id: RecordingId, rows: Vec<LogRow>) {
    for row in rows {
        store.append(id, &identity(), lines(vec![row])).unwrap();
    }
}

#[test]
fn a_cut_line_that_lost_a_key_header_withholds_the_key_body() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(dir.path());
    let id = running(&mut store, "a");
    let rows = vec![cut(1, "noise -----BEGIN PRIV"), line(2, "MIIEsecretbody")];
    append_each(&mut store, id, rows);
    assert!(
        stored_lines(&store, id)
            .iter()
            .all(|l| !l.contains("MIIEsecretbody"))
    );
}

#[test]
fn a_cut_line_with_no_visible_header_withholds_what_follows() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(dir.path());
    let id = running(&mut store, "a");
    let rows = vec![cut(1, "plain prefix"), line(2, "MIIEsecretbody")];
    append_each(&mut store, id, rows);
    assert!(
        stored_lines(&store, id)
            .iter()
            .all(|l| !l.contains("MIIEsecretbody"))
    );
}

#[test]
fn a_token_key_cut_before_its_value_does_not_store_the_value() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(dir.path());
    let id = running(&mut store, "a");
    let rows = vec![cut(1, r#"{"token":"#), line(2, r#""tokenvaluesecret"}"#)];
    append_each(&mut store, id, rows);
    assert!(
        stored_lines(&store, id)
            .iter()
            .all(|l| !l.contains("tokenvaluesecret"))
    );
}

#[test]
fn a_value_cut_in_the_middle_is_not_stored() {
    for text in [
        r#"{"password":"my partial secret"#,
        r#"{"token":"partialsecretvalue"#,
        "connect https://admin:partialsecret",
        "auth eyJhbGciOiJIUzI1NiJ9.partialsecret",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path());
        let id = running(&mut store, "a");
        append_each(&mut store, id, vec![cut(1, text)]);
        let stored = stored_lines(&store, id).join("\n");
        assert!(!stored.contains("partial"), "stored {stored:?}");
    }
}

#[test]
fn a_full_line_longer_than_the_limit_is_scrubbed_before_it_is_clipped() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(dir.path());
    let id = running(&mut store, "a");
    let pad = "x ".repeat(crate::logs::MAX_LINE_BYTES / 2 - 8);
    let rows = vec![
        line(1, &format!("{pad}-----BEGIN PRIVATE KEY-----")),
        line(2, "MIIEsecretbody"),
    ];
    append_each(&mut store, id, rows);
    assert!(
        stored_lines(&store, id)
            .iter()
            .all(|l| !l.contains("MIIEsecretbody"))
    );
}

#[test]
fn a_cookie_array_does_not_end_the_quarantine_of_a_cut_line() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(dir.path());
    let id = running(&mut store, "a");
    let rows = vec![
        cut(1, "noise"),
        line(2, r#""cookie": ["#),
        line(3, "]"),
        line(4, "MIIEsecretbody"),
    ];
    append_each(&mut store, id, rows);
    assert!(
        stored_lines(&store, id)
            .iter()
            .all(|l| !l.contains("MIIEsecretbody"))
    );
}

#[test]
fn a_write_is_retried_while_another_connection_holds_the_lock() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(dir.path());
    let id = running(&mut store, "a");
    store.set_busy_timeout(Duration::from_millis(100));
    let path = dir.path().join(DATABASE_FILE);
    let (locked, wait) = std::sync::mpsc::channel();
    let holder = std::thread::spawn(move || {
        let blocker = rusqlite::Connection::open(path).unwrap();
        blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
        locked.send(()).unwrap();
        std::thread::sleep(Duration::from_millis(150));
        blocker.execute_batch("ROLLBACK").unwrap();
    });
    wait.recv().unwrap();
    let appended = store
        .append(id, &identity(), lines(vec![line(1, "kept")]))
        .unwrap();
    holder.join().unwrap();
    assert_eq!(appended.stored, 1);
    assert_eq!(stored_lines(&store, id), ["kept"]);
}

#[test]
fn sqlite_is_built_without_extension_loading() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let options: Vec<String> = store
        .connection()
        .prepare("PRAGMA compile_options")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(options.iter().any(|o| o == "OMIT_LOAD_EXTENSION"));
}

#[test]
fn a_second_line_does_not_evict_itself_under_a_small_budget() {
    let dir = tempfile::tempdir().unwrap();
    let retention = Retention {
        max_recording_bytes: 16 * 1024,
        ..Retention::default()
    };
    let mut store = Store::open(dir.path(), retention).unwrap();
    let id = running(&mut store, "a");
    let (first, second) = ("a".repeat(8 * 1024), "b".repeat(8 * 1024));
    append_each(&mut store, id, vec![line(1, &first), line(2, &second)]);
    assert_eq!(stored_lines(&store, id), [second]);
}

#[test]
fn closed_gaps_are_charged_capped_and_expire() {
    let dir = tempfile::tempdir().unwrap();
    let retention = Retention {
        max_age: Duration::from_millis(DAY_MS as u64),
        max_recording_bytes: 16 * 1024,
        ..Retention::default()
    };
    let mut store = Store::open(dir.path(), retention).unwrap();
    let id = running(&mut store, "a");
    for at in 0..2000 {
        store.pause(id, GapReason::Disconnected, at).unwrap();
        store.resume(id, at).unwrap();
    }
    let gaps = |store: &Store| -> i64 {
        store
            .connection()
            .query_row("SELECT COUNT(*) FROM gaps", [], |r| r.get(0))
            .unwrap()
    };
    assert!(gaps(&store) < 2000);
    assert!(store.info(id).unwrap().bytes > 0);
    assert!(store.info(id).unwrap().bytes <= 16 * 1024);
    store.apply_retention(3 * DAY_MS).unwrap();
    assert_eq!(gaps(&store), 0);
    assert_eq!(store.info(id).unwrap().bytes, 0);
}

#[test]
fn a_pinned_reader_cannot_grow_the_log_past_its_reserve() {
    let dir = tempfile::tempdir().unwrap();
    let budget = 2 * 1024 * 1024;
    let retention = Retention {
        max_total_bytes: budget,
        ..Retention::default()
    };
    let mut store = Store::open(dir.path(), retention).unwrap();
    let id = running(&mut store, "a");
    let text = "w".repeat(1000);
    store
        .append(id, &identity(), lines(vec![line(0, &text)]))
        .unwrap();
    let reader = rusqlite::Connection::open(dir.path().join(DATABASE_FILE)).unwrap();
    reader.execute_batch("BEGIN").unwrap();
    let _: i64 = reader
        .query_row("SELECT COUNT(*) FROM log_lines", [], |r| r.get(0))
        .unwrap();
    for at in 1..3000 {
        store
            .append(id, &identity(), lines(vec![line(at, &text)]))
            .unwrap();
    }
    let wal = dir.path().join(format!("{DATABASE_FILE}-wal"));
    let size = std::fs::metadata(&wal).unwrap().len();
    assert!(size <= budget / 8 + 128 * 1024, "log is {size} bytes");
    reader.execute_batch("COMMIT").unwrap();
    drop(reader);
    let before = store.info(id).unwrap().dropped_rows;
    assert!(before > 0);
    restart_stream();
    let appended = store
        .append(id, &identity(), lines(vec![line(4000, "after")]))
        .unwrap();
    assert_eq!(appended.stored, 1);
}

fn pod(name: &str) -> RecordingTarget {
    RecordingTarget::Pod { name: name.into() }
}

thread_local! {
    /// The log stream [`line`] and [`cut`] belong to.
    static STREAM: std::cell::RefCell<LogSource> = std::cell::RefCell::new(LogSource::new("p", "c"));
}

/// The stream really restarted.
fn restart_stream() {
    STREAM.with(|s| *s.borrow_mut() = LogSource::new("p", "c"));
}

fn line(at_ms: i64, text: &str) -> LogRow {
    STREAM.with(|s| s.borrow().row(at_ms, text.into(), false))
}

fn lines(rows: Vec<LogRow>) -> Batch {
    Batch {
        lines: rows,
        ..Batch::default()
    }
}

fn open(dir: &Path) -> Store {
    Store::open(dir, Retention::default()).unwrap()
}

fn running(store: &mut Store, name: &str) -> RecordingId {
    restart_stream();
    store.set_enabled(&identity(), "dev", true, 0).unwrap();
    store.start(&identity(), "ns", &pod(name), 0).unwrap()
}

fn count(store: &Store, table: &str, id: RecordingId) -> i64 {
    store
        .connection()
        .query_row(
            &format!("SELECT COUNT(*) FROM {table} WHERE recording_id = ?1"),
            [id.0],
            |row| row.get(0),
        )
        .unwrap()
}

fn stored_lines(store: &Store, id: RecordingId) -> Vec<String> {
    store
        .connection()
        .prepare("SELECT text FROM log_lines WHERE recording_id = ?1 ORDER BY at_ms, id")
        .unwrap()
        .query_map([id.0], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

#[test]
fn recording_is_off_until_turned_on_for_that_connection() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(dir.path());
    assert!(!store.is_enabled(&identity()).unwrap());
    assert!(matches!(
        store.start(&identity(), "ns", &pod("a"), 0),
        Err(RecordingError::Disabled)
    ));
    store.set_enabled(&identity(), "dev", true, 0).unwrap();
    assert!(store.is_enabled(&identity()).unwrap());
    assert!(!store.is_enabled(&ConnectionIdentity::for_tests(2)).unwrap());
}

#[test]
fn a_re_pointed_context_never_appends_to_the_old_recording() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(dir.path());
    let id = running(&mut store, "a");
    let moved = ConnectionIdentity::for_tests(2);
    assert!(matches!(
        store.append(id, &moved, lines(vec![line(1, "other cluster")])),
        Err(RecordingError::ConnectionChanged)
    ));
    assert_eq!(count(&store, "log_lines", id), 0);
    assert!(matches!(
        store.start(&moved, "ns", &pod("a"), 1),
        Err(RecordingError::Disabled)
    ));
    store.set_enabled(&moved, "dev", true, 1).unwrap();
    assert_ne!(store.start(&moved, "ns", &pod("a"), 1).unwrap(), id);
}

#[test]
fn starting_a_running_target_returns_its_recording() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(dir.path());
    let id = running(&mut store, "a");
    assert_eq!(store.start(&identity(), "ns", &pod("a"), 5).unwrap(), id);
    store.stop(id, 6).unwrap();
    assert_ne!(store.start(&identity(), "ns", &pod("a"), 7).unwrap(), id);
}

#[test]
fn turning_a_cluster_off_ends_its_recordings() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(dir.path());
    let id = running(&mut store, "a");
    store.pause(id, GapReason::Disconnected, 1).unwrap();
    store.set_enabled(&identity(), "dev", false, 2).unwrap();
    let info = store.info(id).unwrap();
    assert_eq!(info.ended_ms, Some(2));
    assert!(!info.paused);
    store.set_enabled(&identity(), "dev", true, 3).unwrap();
    assert!(matches!(
        store.append(id, &identity(), lines(vec![line(4, "x")])),
        Err(RecordingError::Ended)
    ));
}

#[test]
fn logs_events_and_samples_land_in_typed_tables() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(dir.path());
    let id = running(&mut store, "a");
    let batch = Batch {
        lines: vec![line(1, "hello")],
        events: vec![EventRow {
            at_ms: 2,
            kind: EventKind::Warning,
            reason: "BackOff".into(),
            object_kind: "Pod".into(),
            object_name: "p".into(),
            message: "restarting".into(),
            count: 3,
        }],
        samples: vec![SampleRow {
            at_ms: 3,
            pod: "p".into(),
            cpu_millicores: 250,
            memory_bytes: 1024,
        }],
    };
    let appended = store.append(id, &identity(), batch).unwrap();
    assert_eq!(appended.stored, 3);
    let (kind, n): (String, i64) = store
        .connection()
        .query_row("SELECT kind, count FROM events", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!((kind.as_str(), n), ("warning", 3));
    let cpu: i64 = store
        .connection()
        .query_row("SELECT cpu_millicores FROM metric_samples", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(cpu, 250);
}

#[test]
fn no_column_holds_json() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let sql: Vec<String> = store
        .connection()
        .prepare("SELECT sql FROM sqlite_master WHERE sql IS NOT NULL")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(!sql.is_empty());
    assert!(sql.iter().all(|s| !s.to_lowercase().contains("json")));
}

#[test]
fn credentials_are_replaced_before_storage() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(dir.path());
    let id = running(&mut store, "a");
    let batch = Batch {
        lines: vec![line(1, "Authorization: Bearer abcdefghijklmnop0123")],
        events: vec![EventRow {
            at_ms: 2,
            kind: EventKind::Normal,
            reason: "Pulled".into(),
            object_kind: "Pod".into(),
            object_name: "p".into(),
            message: "failed with password=hunter2secret".into(),
            count: 1,
        }],
        samples: vec![],
    };
    store.append(id, &identity(), batch).unwrap();
    drop(store);
    let mut raw = Vec::new();
    for entry in std::fs::read_dir(dir.path()).unwrap() {
        let path = entry.unwrap().path();
        if path.is_file() {
            raw.extend(std::fs::read(path).unwrap());
        }
    }
    let find = |needle: &[u8]| raw.windows(needle.len()).any(|w| w == needle);
    assert!(find(b"[REDACTED:"));
    assert!(!find(b"abcdefghijklmnop0123"));
    assert!(!find(b"hunter2secret"));
}

#[test]
fn a_key_logged_over_several_appends_is_not_stored() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(dir.path());
    let id = running(&mut store, "a");
    for text in [
        "-----BEGIN PRIVATE KEY-----",
        "MIIEsecretbody",
        "-----END PRIVATE KEY-----",
        "after",
    ] {
        store
            .append(id, &identity(), lines(vec![line(1, text)]))
            .unwrap();
    }
    let stored = stored_lines(&store, id);
    assert!(stored.iter().all(|l| !l.contains("MIIEsecretbody")));
    assert_eq!(stored.last().unwrap(), "after");
}

#[test]
fn the_database_and_its_side_files_are_owner_only() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(dir.path());
    let id = running(&mut store, "a");
    store
        .append(id, &identity(), lines(vec![line(1, "x")]))
        .unwrap();
    let mut seen = 0;
    for entry in std::fs::read_dir(dir.path()).unwrap() {
        let entry = entry.unwrap();
        if entry.file_name() == OWNERS_DIR {
            continue;
        }
        let meta = entry.metadata().unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        seen += 1;
    }
    assert!(seen >= 2, "expected the database and its WAL");
}

#[test]
fn loose_permissions_are_tightened_on_open() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(DATABASE_FILE);
    drop(open(dir.path()));
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    drop(open(dir.path()));
    let mode = std::fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
}

#[test]
fn a_linked_database_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let elsewhere = dir.path().join("elsewhere");
    std::fs::write(&elsewhere, b"").unwrap();
    let data = dir.path().join("data");
    std::fs::create_dir(&data).unwrap();
    std::os::unix::fs::symlink(&elsewhere, data.join(DATABASE_FILE)).unwrap();
    assert!(matches!(
        Store::open(&data, Retention::default()),
        Err(RecordingError::NotAFile)
    ));
}

#[test]
fn a_database_of_another_version_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    store
        .connection()
        .pragma_update(None, "user_version", 99)
        .unwrap();
    drop(store);
    assert!(matches!(
        Store::open(dir.path(), Retention::default()),
        Err(RecordingError::UnknownSchema(99))
    ));
}

#[test]
fn the_recording_budget_evicts_its_oldest_rows() {
    let dir = tempfile::tempdir().unwrap();
    let retention = Retention {
        max_recording_bytes: 32 * 1024,
        ..Retention::default()
    };
    let mut store = Store::open(dir.path(), retention).unwrap();
    let id = running(&mut store, "a");
    let text = "x".repeat(1024);
    for at in 0..100 {
        store
            .append(id, &identity(), lines(vec![line(at, &text)]))
            .unwrap();
    }
    let info = store.info(id).unwrap();
    assert!(info.bytes <= 32 * 1024, "{} bytes", info.bytes);
    let newest: i64 = store
        .connection()
        .query_row("SELECT MAX(at_ms) FROM log_lines", [], |r| r.get(0))
        .unwrap();
    let oldest: i64 = store
        .connection()
        .query_row("SELECT MIN(at_ms) FROM log_lines", [], |r| r.get(0))
        .unwrap();
    assert_eq!(newest, 99);
    assert!(oldest > 0);
}

#[test]
fn a_starred_recording_keeps_its_rows_and_drops_new_ones() {
    let dir = tempfile::tempdir().unwrap();
    let retention = Retention {
        max_recording_bytes: 32 * 1024,
        ..Retention::default()
    };
    let mut store = Store::open(dir.path(), retention).unwrap();
    let id = running(&mut store, "a");
    store.set_starred(id, true).unwrap();
    let text = "x".repeat(1024);
    for at in 0..100 {
        store
            .append(id, &identity(), lines(vec![line(at, &text)]))
            .unwrap();
    }
    let info = store.info(id).unwrap();
    assert!(info.bytes <= 32 * 1024);
    assert!(info.dropped_rows > 0);
    let oldest: i64 = store
        .connection()
        .query_row("SELECT MIN(at_ms) FROM log_lines", [], |r| r.get(0))
        .unwrap();
    assert_eq!(oldest, 0);
}

#[test]
fn the_total_budget_holds_and_takes_the_oldest_recording_first() {
    let dir = tempfile::tempdir().unwrap();
    let budget = 2 * 1024 * 1024;
    let retention = Retention {
        max_total_bytes: budget,
        ..Retention::default()
    };
    let mut store = Store::open(dir.path(), retention).unwrap();
    restart_stream();
    store.set_enabled(&identity(), "dev", true, 0).unwrap();
    let old = store.start(&identity(), "ns", &pod("old"), 1).unwrap();
    let new = store.start(&identity(), "ns", &pod("new"), 2).unwrap();
    let text = "y".repeat(4096);
    for at in 0..300 {
        store
            .append(old, &identity(), lines(vec![line(at, &text)]))
            .unwrap();
    }
    let before = count(&store, "log_lines", old);
    for at in 300..600 {
        store
            .append(new, &identity(), lines(vec![line(at, &text)]))
            .unwrap();
    }
    assert!(store.used_bytes().unwrap() <= budget);
    assert!(count(&store, "log_lines", old) < before);
    assert_eq!(
        store
            .connection()
            .query_row(
                "SELECT MAX(at_ms) FROM log_lines WHERE recording_id = ?1",
                [new.0],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
        599
    );
    let file = std::fs::metadata(dir.path().join(DATABASE_FILE))
        .unwrap()
        .len();
    assert!(file <= budget, "file is {file} bytes");
}

#[test]
fn starred_rows_survive_the_total_budget() {
    let dir = tempfile::tempdir().unwrap();
    let budget = 1024 * 1024;
    let retention = Retention {
        max_total_bytes: budget,
        ..Retention::default()
    };
    let mut store = Store::open(dir.path(), retention).unwrap();
    let starred = running(&mut store, "kept");
    let other = store.start(&identity(), "ns", &pod("other"), 1).unwrap();
    store.set_starred(starred, true).unwrap();
    let text = "z".repeat(4096);
    store
        .append(starred, &identity(), lines(vec![line(0, &text)]))
        .unwrap();
    for at in 1..500 {
        store
            .append(other, &identity(), lines(vec![line(at, &text)]))
            .unwrap();
    }
    assert_eq!(count(&store, "log_lines", starred), 1);
    assert!(store.used_bytes().unwrap() <= budget);
}

#[test]
fn retention_removes_old_rows_but_not_starred_ones() {
    let dir = tempfile::tempdir().unwrap();
    let retention = Retention {
        max_age: Duration::from_millis(DAY_MS as u64),
        ..Retention::default()
    };
    let mut store = Store::open(dir.path(), retention).unwrap();
    let plain = running(&mut store, "plain");
    let starred = store.start(&identity(), "ns", &pod("starred"), 0).unwrap();
    store.set_starred(starred, true).unwrap();
    for id in [plain, starred] {
        store
            .append(
                id,
                &identity(),
                lines(vec![line(0, "old"), line(2 * DAY_MS, "new")]),
            )
            .unwrap();
    }
    let before = store.info(plain).unwrap().bytes;
    store.apply_retention(2 * DAY_MS + 1).unwrap();
    assert_eq!(stored_lines(&store, plain), ["new"]);
    assert_eq!(stored_lines(&store, starred), ["old", "new"]);
    assert!(store.info(plain).unwrap().bytes < before);
}

#[test]
fn retention_removes_an_ended_recording_left_empty() {
    let dir = tempfile::tempdir().unwrap();
    let retention = Retention {
        max_age: Duration::from_millis(DAY_MS as u64),
        ..Retention::default()
    };
    let mut store = Store::open(dir.path(), retention).unwrap();
    let id = running(&mut store, "a");
    store
        .append(id, &identity(), lines(vec![line(0, "old")]))
        .unwrap();
    store.stop(id, 1).unwrap();
    store.apply_retention(3 * DAY_MS).unwrap();
    assert!(matches!(
        store.info(id),
        Err(RecordingError::UnknownRecording)
    ));
}

#[test]
fn a_paused_recording_refuses_rows_and_marks_the_gap() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(dir.path());
    let id = running(&mut store, "a");
    store.pause(id, GapReason::SignInNeeded, 10).unwrap();
    store.pause(id, GapReason::SignInNeeded, 11).unwrap();
    assert!(store.info(id).unwrap().paused);
    assert!(matches!(
        store.append(id, &identity(), lines(vec![line(12, "x")])),
        Err(RecordingError::Paused)
    ));
    store.resume(id, 20).unwrap();
    store
        .append(id, &identity(), lines(vec![line(21, "x")]))
        .unwrap();
    let gap: (i64, i64, String) = store
        .connection()
        .query_row("SELECT from_ms, to_ms, reason FROM gaps", [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .unwrap();
    assert_eq!(gap, (10, 20, "sign_in_needed".to_owned()));
}

#[test]
fn an_overlong_line_is_stored_only_as_a_cut_marker() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(dir.path());
    let id = running(&mut store, "a");
    let text = "é".repeat(crate::logs::MAX_LINE_BYTES);
    store
        .append(id, &identity(), lines(vec![line(1, &text)]))
        .unwrap();
    let (stored, cut): (String, bool) = store
        .connection()
        .query_row("SELECT text, truncated FROM log_lines", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert!(stored.starts_with("[REDACTED:cut-off] 1 lines"));
    assert!(!stored.contains('é'));
    assert!(cut);
}

#[test]
fn an_overlong_event_message_is_stored_only_as_a_cut_marker() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(dir.path());
    let id = running(&mut store, "a");
    let batch = Batch {
        events: vec![EventRow {
            at_ms: 1,
            kind: EventKind::Warning,
            reason: "Failed".into(),
            object_kind: "Pod".into(),
            object_name: "p".into(),
            message: format!("token 'SECRET{}", "x".repeat(crate::logs::MAX_LINE_BYTES)),
            count: 1,
        }],
        ..Batch::default()
    };
    store.append(id, &identity(), batch).unwrap();
    let message: String = store
        .connection()
        .query_row("SELECT message FROM events", [], |r| r.get(0))
        .unwrap();
    assert_eq!(message, "[REDACTED:cut-off]");
}

#[test]
fn a_forged_pem_footer_after_a_cut_does_not_resume_text() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(dir.path());
    let id = running(&mut store, "a");
    let rows = vec![
        cut(1, "noise"),
        line(2, "-----BEGIN PRIVATE KEY-----"),
        line(3, "-----END PRIVATE KEY-----"),
        line(4, "SECRETBODY"),
    ];
    append_each(&mut store, id, rows);
    let stored = stored_lines(&store, id);
    assert_eq!(stored.len(), 1);
    assert!(stored[0].contains("4 lines not recorded"));
}

#[test]
fn a_600_line_pem_after_a_cut_stores_none_of_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(dir.path());
    let id = running(&mut store, "a");
    let mut rows = vec![cut(1, "noise")];
    rows.extend((0..600).map(|at| line(at + 2, &format!("SECRETBODY{at}"))));
    append_each(&mut store, id, rows);
    let stored = stored_lines(&store, id);
    assert_eq!(stored.len(), 1);
    assert!(stored[0].contains("601 lines not recorded"));
    assert_eq!(store.info(id).unwrap().dropped_rows, 601);
}

#[test]
fn a_cut_record_stores_no_part_of_a_quoted_value() {
    for text in [
        "--token 'opaque,continued",
        r#"{"token":"opaque,continued"#,
        r#"{"a":"opaque"#,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path());
        let id = running(&mut store, "a");
        append_each(&mut store, id, vec![cut(1, text)]);
        let stored = stored_lines(&store, id).join("\n");
        assert!(!stored.contains("opaque"), "stored {stored:?}");
    }
}

#[test]
fn a_token_value_on_the_row_after_its_key_is_not_stored() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(dir.path());
    let id = running(&mut store, "a");
    let rows = vec![line(1, r#""token":"#), line(2, r#""SECRETVALUE""#)];
    append_each(&mut store, id, rows);
    assert!(
        stored_lines(&store, id)
            .iter()
            .all(|l| !l.contains("SECRETVALUE"))
    );
}

#[test]
fn a_starred_recording_stores_nothing_of_a_stream_after_its_budget_drop() {
    let dir = tempfile::tempdir().unwrap();
    let retention = Retention {
        max_recording_bytes: 16 * 1024,
        ..Retention::default()
    };
    let mut store = Store::open(dir.path(), retention).unwrap();
    let id = running(&mut store, "a");
    store.set_starred(id, true).unwrap();
    let big = "x".repeat(32 * 1024);
    let batch = lines(vec![line(1, &big), line(2, "SECRETBODY")]);
    store.append(id, &identity(), batch).unwrap();
    append_each(&mut store, id, vec![line(3, "SECRETBODY")]);
    assert!(
        stored_lines(&store, id)
            .iter()
            .all(|l| !l.contains("SECRETBODY"))
    );
    assert_eq!(store.info(id).unwrap().dropped_rows, 3);
}

/// A store whose write-ahead log a reader keeps from being reclaimed, already past its limit.
fn pinned(dir: &Path) -> (Store, RecordingId, rusqlite::Connection) {
    let retention = Retention {
        max_total_bytes: 1024 * 1024,
        ..Retention::default()
    };
    let mut store = Store::open(dir, retention).unwrap();
    let id = running(&mut store, "a");
    append_each(&mut store, id, vec![line(0, "first")]);
    let reader = rusqlite::Connection::open(dir.join(DATABASE_FILE)).unwrap();
    reader.execute_batch("BEGIN").unwrap();
    let _: i64 = reader
        .query_row("SELECT COUNT(*) FROM log_lines", [], |r| r.get(0))
        .unwrap();
    let text = "w".repeat(1000);
    for at in 1..1000 {
        let _ = store.append(id, &identity(), lines(vec![line(at, &text)]));
    }
    (store, id, reader)
}

#[test]
fn every_write_respects_a_pinned_log() {
    let dir = tempfile::tempdir().unwrap();
    let (mut store, id, reader) = pinned(dir.path());
    let wal = dir.path().join(format!("{DATABASE_FILE}-wal"));
    let before = std::fs::metadata(&wal).unwrap().len();
    for _ in 0..200 {
        assert!(matches!(
            store.set_starred(id, true),
            Err(RecordingError::LogFull)
        ));
    }
    assert!(matches!(store.resume(id, 1), Err(RecordingError::LogFull)));
    assert!(matches!(store.stop(id, 1), Err(RecordingError::LogFull)));
    assert!(matches!(store.delete(id), Err(RecordingError::LogFull)));
    assert_eq!(std::fs::metadata(&wal).unwrap().len(), before);
    drop(reader);
    store.set_starred(id, true).unwrap();
}

#[test]
fn side_files_keep_a_path_that_is_not_utf8() {
    use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
    let raw = std::ffi::OsString::from_vec(b"/tmp/rec\xff/recordings.sqlite".to_vec());
    let wal = side_file(Path::new(&raw), "-wal");
    assert_eq!(
        wal.as_os_str().as_bytes(),
        b"/tmp/rec\xff/recordings.sqlite-wal"
    );
}

#[test]
fn first_opens_wait_for_each_other() {
    let dir = tempfile::tempdir().unwrap();
    let held = OPEN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let path = dir.path().to_owned();
    let opening = std::thread::spawn(move || {
        Store::open(&path, Retention::default()).unwrap();
    });
    std::thread::sleep(Duration::from_millis(50));
    assert!(!dir.path().join(DATABASE_FILE).exists());
    drop(held);
    opening.join().unwrap();
    assert!(dir.path().join(DATABASE_FILE).exists());
}

#[test]
fn deleting_a_recording_removes_its_rows() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(dir.path());
    let id = running(&mut store, "a");
    store
        .append(id, &identity(), lines(vec![line(1, "x")]))
        .unwrap();
    assert!(
        matches!(store.delete(id), Err(RecordingError::StillRecording)),
        "a running recording keeps its rows"
    );
    assert_eq!(count(&store, "log_lines", id), 1);
    store.stop(id, 2).unwrap();
    store.delete(id).unwrap();
    assert_eq!(count(&store, "log_lines", id), 0);
    assert!(matches!(
        store.info(id),
        Err(RecordingError::UnknownRecording)
    ));
}

#[test]
fn contents_reads_a_time_range_oldest_first() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(dir.path());
    let id = running(&mut store, "a");
    let batch = Batch {
        lines: vec![line(30, "third"), line(10, "first"), line(20, "second")],
        events: vec![EventRow {
            at_ms: 15,
            kind: EventKind::Warning,
            reason: "BackOff".into(),
            object_kind: "Pod".into(),
            object_name: "a".into(),
            message: "restarting".into(),
            count: 3,
        }],
        samples: vec![SampleRow {
            at_ms: 25,
            pod: "a".into(),
            cpu_millicores: 5,
            memory_bytes: 6,
        }],
    };
    store.append(id, &identity(), batch).unwrap();
    store.pause(id, GapReason::Disconnected, 40).unwrap();

    let all = store.contents(id, 0, 100, 10).unwrap();
    let texts: Vec<_> = all.lines.iter().map(|l| l.text.as_str()).collect();
    assert_eq!(texts, ["first", "second", "third"]);
    assert_eq!(
        (all.lines[0].pod.as_str(), all.lines[0].container.as_str()),
        ("p", "c")
    );
    assert_eq!(all.events[0].kind, EventKind::Warning);
    assert_eq!(all.events[0].count, 3);
    assert_eq!(all.samples[0].cpu_millicores, 5);
    assert_eq!(
        all.gaps,
        [super::Gap {
            from_ms: 40,
            to_ms: None,
            reason: GapReason::Disconnected
        }]
    );

    let some = store.contents(id, 15, 30, 1).unwrap();
    let texts: Vec<_> = some.lines.iter().map(|l| l.text.as_str()).collect();
    assert_eq!(texts, ["second"], "from inclusive, to exclusive, limited");
    assert!(some.gaps.is_empty(), "the gap starts after the range");
    assert!(matches!(
        store.contents(RecordingId(999), 0, 1, 1),
        Err(RecordingError::UnknownRecording)
    ));
}

fn ended_ms(store: &Store, id: RecordingId) -> Option<i64> {
    store.info(id).unwrap().ended_ms
}

/// A recording as a writer of this token left it, with an open gap.
fn left_running(store: &mut Store, name: &str, token: &str) -> RecordingId {
    let id = running(store, name);
    store.pause(id, GapReason::Disconnected, 1).unwrap();
    store
        .connection()
        .execute(
            "UPDATE recordings SET owner = ?2 WHERE id = ?1",
            rusqlite::params![id.0, token],
        )
        .unwrap();
    id
}

fn open_gaps(store: &Store, id: RecordingId) -> i64 {
    store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM gaps WHERE recording_id = ?1 AND to_ms IS NULL",
            [id.0],
            |row| row.get(0),
        )
        .unwrap()
}

#[test]
fn another_open_stores_recordings_keep_running() {
    let dir = tempfile::tempdir().unwrap();
    let mut first = open(dir.path());
    let id = running(&mut first, "a");
    let mut second = open(dir.path());
    assert_eq!(ended_ms(&second, id), None);
    assert!(matches!(
        second.start(&identity(), "ns", &pod("a"), 1),
        Err(RecordingError::RecordedElsewhere)
    ));
    let appended = first
        .append(id, &identity(), lines(vec![line(2, "still recording")]))
        .unwrap();
    assert_eq!(appended.stored, 1);
    drop(first);
    let third = open(dir.path());
    assert!(ended_ms(&third, id).is_some());
    drop(third);
    assert_ne!(second.start(&identity(), "ns", &pod("a"), 3).unwrap(), id);
}

#[test]
fn a_crashed_writers_recordings_are_ended_on_open() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(dir.path());
    let no_file = left_running(&mut store, "a", &"1".repeat(32));
    let unheld = left_running(&mut store, "b", &"2".repeat(32));
    let unowned = left_running(&mut store, "c", "");
    let lock = dir
        .path()
        .join(OWNERS_DIR)
        .join(format!("{}.lock", "2".repeat(32)));
    std::fs::write(&lock, "").unwrap();
    let other = open(dir.path());
    for id in [no_file, unheld, unowned] {
        assert!(ended_ms(&other, id).is_some());
        assert_eq!(open_gaps(&other, id), 0);
    }
    assert!(!lock.exists(), "a gone writer's lock file is removed");
}

// A list tells which open recordings a gone writer left, from the store itself and from a
// read-only reader, without removing the gone writer's lock file: only a writer tidies. Its own
// and another live writer's recordings are running.
#[test]
fn a_list_marks_what_a_gone_writer_left_and_only_looks() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(dir.path());
    let own = running(&mut store, "own");
    let mut other = open(dir.path());
    let theirs = running(&mut other, "theirs");
    let gone = left_running(&mut store, "gone", &"4".repeat(32));
    let lock = dir
        .path()
        .join(OWNERS_DIR)
        .join(format!("{}.lock", "4".repeat(32)));
    std::fs::write(&lock, "").unwrap();
    let ended = running(&mut store, "ended");
    store.stop(ended, 2).unwrap();

    let reader = super::Reader::open(dir.path()).unwrap().unwrap();
    let super::Answer::List(read) = reader.query(super::Query::List).unwrap() else {
        panic!("a list");
    };
    for listed in [store.recordings().unwrap(), read] {
        let of = |id: RecordingId| listed.iter().find(|s| s.id == id).unwrap();
        assert!(of(own).running() && !of(own).abandoned);
        assert!(of(theirs).running() && !of(theirs).abandoned);
        assert!(of(gone).abandoned && !of(gone).running());
        assert_eq!(of(gone).ended_ms, None, "a list ends nothing");
        assert!(!of(ended).abandoned && !of(ended).running());
    }
    assert!(lock.exists(), "a list leaves a gone writer's file");
    drop(other);
    // Once the other writer is gone, its recording lists as left too.
    let listed = store.recordings().unwrap();
    assert!(listed.iter().any(|s| s.id == theirs && s.abandoned));
}

// A recording a crashed writer left open, once a writer opens, ends at the last it stored (its
// pause's start here, the line before it otherwise), not when the writer opened, however much
// later; and it still lists as interrupted, from the store and from a reader.
#[test]
fn a_crashed_writers_recording_ends_at_its_last_row_and_stays_interrupted() {
    let dir = tempfile::tempdir().unwrap();
    let id = {
        let mut store = open(dir.path());
        let id = running(&mut store, "a");
        store
            .append(id, &identity(), lines(vec![line(40, "last words")]))
            .unwrap();
        id
    };
    let paused = {
        let mut store = open(dir.path());
        left_running(&mut store, "b", &"5".repeat(32))
    };
    let store = open(dir.path());
    assert_eq!(ended_ms(&store, id), Some(40), "its last line");
    assert_eq!(ended_ms(&store, paused), Some(1), "its pause's start");
    assert_eq!(open_gaps(&store, paused), 0);
    let reader = super::Reader::open(dir.path()).unwrap().unwrap();
    let super::Answer::List(read) = reader.query(super::Query::List).unwrap() else {
        panic!("a list");
    };
    for listed in [store.recordings().unwrap(), read] {
        for id in [id, paused] {
            let summary = listed.iter().find(|s| s.id == id).unwrap();
            assert!(summary.abandoned && !summary.running());
        }
    }
}

// A recording whose end this writer could not store then is ended on request at the last it
// stored, and lists as interrupted.
#[test]
fn a_recording_whose_end_was_not_stored_is_ended_at_its_last_row() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(dir.path());
    let id = running(&mut store, "a");
    store
        .append(id, &identity(), lines(vec![line(40, "last words")]))
        .unwrap();
    store.end_unstored(&[id]).unwrap();
    assert_eq!(ended_ms(&store, id), Some(40));
    let listed = store.recordings().unwrap();
    assert!(
        listed
            .iter()
            .any(|s| s.id == id && s.abandoned && !s.running())
    );
}

// Opening a store tidies a gone writer's lock file even when nothing is recording.
#[test]
fn opening_removes_a_gone_writers_file_with_nothing_running() {
    let dir = tempfile::tempdir().unwrap();
    drop(open(dir.path()));
    let lock = dir
        .path()
        .join(OWNERS_DIR)
        .join(format!("{}.lock", "5".repeat(32)));
    std::fs::write(&lock, "").unwrap();
    let _store = open(dir.path());
    assert!(!lock.exists(), "a gone writer's lock file is removed");
}

// A store an older build wrote names no writers: nothing in it lists as left by a gone one.
#[test]
fn an_older_store_lists_nothing_as_left() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(DATABASE_FILE);
    {
        let mut conn = rusqlite::Connection::open(&path).unwrap();
        super::schema::ensure_up_to(&mut conn, 1).unwrap();
        conn.execute_batch(
            "INSERT INTO clusters (id, identity, context, enabled)
                 VALUES (1, zeroblob(32), 'dev', 1);
             INSERT INTO recordings (cluster_id, namespace, target_kind, target, started_ms)
                 VALUES (1, 'shop', 'pod', 'p', 5);",
        )
        .unwrap();
    }
    let reader = super::Reader::open(dir.path()).unwrap().unwrap();
    let super::Answer::List(listed) = reader.query(super::Query::List).unwrap() else {
        panic!("a list");
    };
    assert!(listed[0].running() && !listed[0].abandoned);
}

#[test]
fn a_gone_writers_running_target_is_taken_over() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(dir.path());
    let id = left_running(&mut store, "a", &"3".repeat(32));
    let started = store.start(&identity(), "ns", &pod("a"), 5).unwrap();
    assert_ne!(started, id);
    // At the last it stored (its pause's start), not at the takeover, and still interrupted.
    assert_eq!(ended_ms(&store, id), Some(1));
    assert_eq!(open_gaps(&store, id), 0);
    let listed = store.recordings().unwrap();
    assert!(listed.iter().any(|s| s.id == id && s.abandoned));
}

#[test]
fn the_owners_folder_is_owner_only_and_a_closed_store_leaves_no_lock() {
    let dir = tempfile::tempdir().unwrap();
    let owners = dir.path().join(OWNERS_DIR);
    let store = open(dir.path());
    let meta = std::fs::metadata(&owners).unwrap();
    assert_eq!(meta.permissions().mode() & 0o777, 0o700);
    let files: Vec<_> = std::fs::read_dir(&owners).unwrap().collect();
    assert_eq!(files.len(), 1);
    let file = files[0].as_ref().unwrap().metadata().unwrap();
    assert_eq!(file.permissions().mode() & 0o777, 0o600);
    drop(store);
    assert_eq!(std::fs::read_dir(&owners).unwrap().count(), 0);
}

// A second Flint on the same file can't delete what the first is still recording.
#[test]
fn another_flints_running_recording_is_not_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let mut first = open(dir.path());
    let id = running(&mut first, "a");
    let mut second = open(dir.path());

    assert!(matches!(
        second.delete(id),
        Err(RecordingError::StillRecording)
    ));
    first.stop(id, 1).unwrap();
    second.delete(id).unwrap();
}

// A recording a Flint that is gone left open is ended on request, and can then be deleted.
#[test]
fn a_recording_left_by_a_gone_flint_is_ended_then_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let mut second = open(dir.path());
    let id = {
        let mut first = open(dir.path());
        running(&mut first, "a")
    };

    second.end_abandoned().unwrap();
    assert!(second.info(id).unwrap().ended_ms.is_some());
    second.delete(id).unwrap();
}

/// A store of `budget` bytes in all, one recording of which may take all of it.
pub(super) fn budgeted(budget: u64) -> Retention {
    Retention {
        max_total_bytes: budget,
        max_recording_bytes: budget,
        ..Retention::default()
    }
}

/// Appends small lines to `id` until the file is within 160 KiB of `file_budget`, short of it, so
/// no append starts an eviction. Says the last line's time.
pub(super) fn fill_near(store: &mut Store, id: RecordingId, file_budget: u64) -> i64 {
    let text = "e".repeat(1000);
    let mut at = 0;
    while store.used_bytes().unwrap() <= file_budget - 160 * 1024 {
        let rows = (0..64)
            .map(|_| {
                at += 1;
                line(at, &text)
            })
            .collect();
        store.append(id, &identity(), lines(rows)).unwrap();
    }
    at
}

pub(super) fn recorded_bytes(store: &Store, id: RecordingId) -> u64 {
    store
        .connection()
        .query_row("SELECT bytes FROM recordings WHERE id = ?1", [id.0], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap() as u64
}

#[test]
fn eviction_frees_its_pass_in_bounded_steps_oldest_first() {
    let dir = tempfile::tempdir().unwrap();
    let budget = 8 * 1024 * 1024;
    let file_budget = budget - budget / 8;
    let mut store = Store::open(dir.path(), budgeted(budget)).unwrap();
    let id = running(&mut store, "a");
    let last = fill_near(&mut store, id, file_budget);
    let used = store.used_bytes().unwrap();
    let pass = used - file_budget / 10 * 9;
    let before = recorded_bytes(&store, id);
    store.start_eviction().unwrap();
    // A step frees at most a quarter of the write-ahead log's reserve, and one row over it.
    let step = budget / 8 / 4;
    let mut steps = 0;
    while store.evicting() {
        let left = recorded_bytes(&store, id);
        store.evict_step().unwrap();
        assert!(left - recorded_bytes(&store, id) <= step + 2048);
        steps += 1;
        assert!(steps < 100, "the pass does not end");
    }
    assert!(steps >= 2, "a pass of {pass} bytes ran in {steps} step");
    // It ends once the file is back under 90% of its budget, or it freed its whole pass.
    let after = store.used_bytes().unwrap();
    assert!(after <= file_budget / 10 * 9 || before - recorded_bytes(&store, id) >= pass);
    assert!(after < used);
    // The oldest lines went, and every newer one is still there.
    let (oldest, newest, rows): (i64, i64, i64) = store
        .connection()
        .query_row(
            "SELECT MIN(at_ms), MAX(at_ms), COUNT(*) FROM log_lines WHERE recording_id = ?1",
            [id.0],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert!(oldest > 1);
    assert_eq!(newest, last);
    assert_eq!(rows, last - oldest + 1);
}

#[test]
fn eviction_takes_the_oldest_rows_across_tables_and_gaps() {
    let dir = tempfile::tempdir().unwrap();
    let retention = Retention {
        max_recording_bytes: 16 * 1024,
        ..Retention::default()
    };
    let mut store = Store::open(dir.path(), retention).unwrap();
    let id = running(&mut store, "a");
    let text = "x".repeat(1000);
    let event = |at_ms: i64| EventRow {
        at_ms,
        kind: EventKind::Normal,
        reason: "R".into(),
        object_kind: "Pod".into(),
        object_name: "p".into(),
        message: text.clone(),
        count: 1,
    };
    // Lines and events taking turns, well over the recording's budget.
    for at in 0..40 {
        let mut batch = if at % 2 == 0 {
            lines(vec![line(at, &text)])
        } else {
            Batch::default()
        };
        if at % 2 == 1 {
            batch.events.push(event(at));
        }
        store.append(id, &identity(), batch).unwrap();
    }
    let oldest = |table: &str| -> i64 {
        store
            .connection()
            .query_row(
                &format!("SELECT MIN(at_ms) FROM {table} WHERE recording_id = ?1"),
                [id.0],
                |r| r.get(0),
            )
            .unwrap()
    };
    // What is kept is the newest rows of both tables together: neither kept an older row while
    // the other lost a newer one.
    let (lines_from, events_from) = (oldest("log_lines"), oldest("events"));
    assert!(
        lines_from.abs_diff(events_from) == 1,
        "{lines_from} {events_from}"
    );
    let kept = count(&store, "log_lines", id) + count(&store, "events", id);
    assert_eq!(kept, 40 - lines_from.min(events_from));
}

// A write the full file refused gets whole pages, however many tiny old recordings come first
// in the eviction order: freeing their rows frees no page.
#[test]
fn a_full_write_frees_whole_pages_past_tiny_old_recordings() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path(), budgeted(8 * 1024 * 1024)).unwrap();
    for n in 0..20 {
        let tiny = running(&mut store, &format!("tiny-{n}"));
        store
            .append(tiny, &identity(), lines(vec![line(n, "tiny")]))
            .unwrap();
    }
    let big = running(&mut store, "big");
    let text = "b".repeat(1000);
    for at in 0..40 {
        let rows = (0..50).map(|n| line(100 + at * 50 + n, &text)).collect();
        store.append(big, &identity(), lines(rows)).unwrap();
    }
    let page: i64 = store
        .connection()
        .pragma_query_value(None, "page_size", |r| r.get(0))
        .unwrap();
    let want = 4 * page as u64;
    let before = store.used_bytes().unwrap();
    store.free_for(want).unwrap();
    assert!(before - store.used_bytes().unwrap() >= want);
}

// A pass evicts only what was there when it started: rows stored while it runs are kept, and it
// ends when nothing older is left to evict.
#[test]
fn an_eviction_pass_never_takes_rows_stored_after_it_started() {
    let dir = tempfile::tempdir().unwrap();
    let budget = 8 * 1024 * 1024;
    let mut store = Store::open(dir.path(), budgeted(budget)).unwrap();
    let small = running(&mut store, "small");
    store
        .append(small, &identity(), lines(vec![line(1, "old")]))
        .unwrap();
    // Starred data takes the file past 90% of its budget; it is never evicted.
    let starred = running(&mut store, "starred");
    store.set_starred(starred, true).unwrap();
    fill_near(&mut store, starred, budget - budget / 8);
    store.start_eviction().unwrap();
    assert!(store.evicting());
    restart_stream();
    let new: Vec<_> = (0..5).map(|n| line(10_000 + n, "new")).collect();
    store.append(small, &identity(), lines(new)).unwrap();
    let mut steps = 0;
    while store.evicting() {
        store.evict_step().unwrap();
        steps += 1;
        assert!(steps < 100, "the pass does not end");
    }
    assert_eq!(stored_lines(&store, small), ["new"; 5]);
}
