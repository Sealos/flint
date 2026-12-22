use super::*;

use crate::WriteRefusal;
use crate::read::KindId;

const SERVER_TEXT: &str = "admission denied: password hunter2 is too short";

fn entry(name: &str) -> Entry {
    Entry {
        id: EntryId::new(),
        at: "2026-06-01T12:00:00Z".parse().unwrap(),
        cluster: "prod".to_owned(),
        server: Some("https://prod.example:6443".to_owned()),
        identity: Some(Identity {
            user: Some("admin".to_owned()),
            signed_in_as: None,
        }),
        kind: "deployments.apps".to_owned(),
        namespace: Some("demo".to_owned()),
        name: name.to_owned(),
        uid: Some("uid-1".to_owned()),
        action: Action::Scale {
            from: Some(1),
            to: 3,
        },
        dry_run: DryRun::NotRun,
        outcome: Outcome::Done,
        drain: None,
        rolls_out: true,
        rollout: None,
        fleet: None,
    }
}

fn line(entry: &Entry) -> String {
    serde_json::to_string(&Record {
        v: FORMAT_VERSION,
        line: Line::Entry(Box::new(entry.clone())),
    })
    .unwrap()
}

fn names(read: &ActionLogRead) -> Vec<&str> {
    read.entries.iter().map(|e| e.name.as_str()).collect()
}

fn pending(log: &ActionLog, name: &str) -> Pending {
    log.start(Box::new(entry(name)))
}

fn outcome(stored: Stored) -> WriteOutcome {
    WriteOutcome {
        uid: None,
        resource_version: None,
        stored,
        drain: None,
        synced_before: None,
        entry: None,
    }
}

async fn outcome_of(noting: fn(), error: WriteError) -> Outcome {
    let dir = tempfile::tempdir().unwrap();
    let log = ActionLog::new(dir.path());
    let answered = pending(&log, "web")
        .run(async {
            noting();
            Err(error.clone())
        })
        .await;
    assert_eq!(
        answered.unwrap_err(),
        error,
        "the write answers what it did without a log"
    );
    let mut read = log.read().await.unwrap();
    assert_eq!(read.entries.len(), 1);
    read.entries.remove(0).outcome
}

#[tokio::test]
async fn an_entry_and_its_rollout_survive_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let log = ActionLog::new(dir.path());
    let written = pending(&log, "web")
        .run(async {
            note_identity(Some("admin".to_owned()), Some("jane".to_owned()));
            note_sending();
            Ok(outcome(Stored::Generation(2)))
        })
        .await
        .unwrap();
    let id = written.entry.expect("the entry it logged");
    log.rollout_ended(&id, &RolloutEnd::RolledOut);
    let before = log.read().await.unwrap();
    drop(log);

    let after = ActionLog::new(dir.path()).read().await.unwrap();
    assert_eq!(after, before);
    let [entry] = after.entries.as_slice() else {
        panic!("one entry: {after:?}");
    };
    assert_eq!(entry.id, id);
    assert_eq!(entry.outcome, Outcome::Done);
    assert_eq!(entry.rollout, Some(Rollout::RolledOut));
    assert_eq!(
        entry.identity,
        Some(Identity {
            user: Some("admin".to_owned()),
            signed_in_as: Some("jane".to_owned()),
        })
    );
}

#[tokio::test]
async fn a_log_nobody_wrote_to_is_empty_and_makes_no_file() {
    let dir = tempfile::tempdir().unwrap();
    let read = ActionLog::new(dir.path()).read().await.unwrap();
    assert_eq!(read, ActionLogRead::default());
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[tokio::test]
async fn an_error_tells_whether_anything_was_sent_and_never_quotes_the_server() {
    let rejected = || WriteError::Rejected(SERVER_TEXT.to_owned());
    let lost = || WriteError::Failed(SERVER_TEXT.to_owned());
    let cases: [(fn(), WriteError, Outcome); 9] = [
        (
            || {},
            WriteRefusal::Stopped.into(),
            Outcome::NotSent {
                why: WriteRefusal::Stopped.to_string(),
            },
        ),
        (
            || {},
            WriteError::InvalidYaml(SERVER_TEXT.to_owned()),
            Outcome::NotSent {
                why: "the YAML was not accepted".to_owned(),
            },
        ),
        (
            || {},
            rejected(),
            Outcome::NotSent {
                why: "this change cannot be made to this object".to_owned(),
            },
        ),
        (
            || note_answer(503),
            lost(),
            Outcome::NotSent {
                why: "the cluster answered a check before it with HTTP 503".to_owned(),
            },
        ),
        (
            note_sending,
            WriteError::Conflict,
            Outcome::Failed {
                why: WriteError::Conflict.to_string(),
            },
        ),
        (
            || {
                note_sending();
                note_answer(403);
            },
            lost(),
            Outcome::Failed {
                why: "the cluster answered it with HTTP 403".to_owned(),
            },
        ),
        (
            || {
                note_sending();
                note_answer(504);
            },
            rejected(),
            Outcome::Unclear {
                why: "the cluster answered it with HTTP 504".to_owned(),
            },
        ),
        // The status of a check before it says nothing about the change itself.
        (
            || {
                note_answer(404);
                note_sending();
            },
            lost(),
            Outcome::Unclear {
                why: "the cluster gave no clear answer".to_owned(),
            },
        ),
        (
            || {},
            WriteError::NodeNotRechecked(Box::new(lost())),
            Outcome::NotSent {
                why: "the node could not be checked again".to_owned(),
            },
        ),
    ];
    for (noting, error, expected) in cases {
        let outcome = outcome_of(noting, error.clone()).await;
        assert_eq!(outcome, expected, "{error:?}");
        let text = serde_json::to_string(&outcome).unwrap();
        assert!(!text.contains("hunter2"), "{text}");
    }
}

#[tokio::test]
async fn a_change_stored_otherwise_is_altered_in_flints_words() {
    let dir = tempfile::tempdir().unwrap();
    let log = ActionLog::new(dir.path());
    pending(&log, "web")
        .run(async { Ok(outcome(Stored::Altered(SERVER_TEXT.to_owned()))) })
        .await
        .unwrap();
    let read = log.read().await.unwrap();
    assert_eq!(read.entries[0].outcome, Outcome::Altered);
    assert!(!read.entries[0].rolls_out, "no rollout is followed");
    let text = std::fs::read_to_string(dir.path().join(FILE)).unwrap();
    assert!(!text.contains("hunter2"), "{text}");
}

#[tokio::test]
async fn a_write_whose_task_is_dropped_is_logged() {
    let dir = tempfile::tempdir().unwrap();
    let log = ActionLog::new(dir.path());
    drop(pending(&log, "never-sent"));
    let mut sent = Box::pin(pending(&log, "sent").run(async {
        note_sending();
        std::future::pending().await
    }));
    assert!(futures::poll!(&mut sent).is_pending());
    drop(sent);

    let read = log.read().await.unwrap();
    let outcomes: Vec<_> = read
        .entries
        .iter()
        .map(|e| (e.name.as_str(), &e.outcome))
        .collect();
    assert!(
        matches!(
            outcomes.as_slice(),
            [
                ("sent", Outcome::Unclear { .. }),
                ("never-sent", Outcome::NotSent { .. })
            ]
        ),
        "{outcomes:?}"
    );
}

#[test]
fn a_line_cut_short_spoils_itself_alone() {
    let dir = tempfile::tempdir().unwrap();
    append(dir.path(), &[line(&entry("one"))], MAX_FILE_BYTES).unwrap();
    let path = dir.path().join(FILE);
    let whole = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, format!("{whole}{}", &whole[..whole.len() / 2])).unwrap();

    append(dir.path(), &[line(&entry("two"))], MAX_FILE_BYTES).unwrap();

    let read = read(dir.path()).unwrap();
    assert_eq!(names(&read), ["two", "one"]);
    assert_eq!(read.unreadable, 1);
}

#[test]
fn lines_of_another_version_are_counted_and_kept() {
    let dir = tempfile::tempdir().unwrap();
    let newer = line(&entry("newer")).replacen("\"v\":1", "\"v\":2", 1);
    let lines = [newer.clone(), "not json".to_owned(), line(&entry("one"))];
    append(dir.path(), &lines, MAX_FILE_BYTES).unwrap();

    let read = read(dir.path()).unwrap();
    assert_eq!(names(&read), ["one"]);
    assert_eq!(read.unreadable, 2);
    let text = std::fs::read_to_string(dir.path().join(FILE)).unwrap();
    assert!(text.contains(&newer));
}

#[test]
fn a_full_file_makes_way_for_a_new_one_and_both_are_read() {
    let dir = tempfile::tempdir().unwrap();
    for name in ["one", "two", "three"] {
        append(dir.path(), &[line(&entry(name))], 1).unwrap();
    }
    // Two files are kept: the oldest went with the second move.
    let log = read(dir.path()).unwrap();
    assert_eq!(names(&log), ["three", "two"]);

    // A rollout's end joins its entry across the two.
    let followed = entry("four");
    append(dir.path(), &[line(&followed)], 1).unwrap();
    let end = serde_json::to_string(&Record {
        v: FORMAT_VERSION,
        line: Line::Rollout {
            entry: followed.id.clone(),
            at: followed.at,
            end: Rollout::TimedOut,
        },
    })
    .unwrap();
    append(dir.path(), &[end], 1).unwrap();
    let log = read(dir.path()).unwrap();
    assert_eq!(names(&log), ["four"]);
    assert_eq!(log.entries[0].rollout, Some(Rollout::TimedOut));
}

#[test]
fn a_file_that_cannot_be_moved_away_goes_on() {
    let dir = tempfile::tempdir().unwrap();
    append(dir.path(), &[line(&entry("one"))], 1).unwrap();
    std::fs::create_dir(dir.path().join(OLD_FILE)).unwrap();
    append(dir.path(), &[line(&entry("two"))], 1).unwrap();
    let text = std::fs::read_to_string(dir.path().join(FILE)).unwrap();
    assert_eq!(text.lines().count(), 2);
}

#[tokio::test]
async fn a_file_past_the_read_bound_shows_its_newest_entries() {
    let dir = tempfile::tempdir().unwrap();
    let mut text = "x".repeat(2 * MAX_FILE_BYTES as usize);
    text.push('\n');
    text.push_str(&line(&entry("newest")));
    text.push('\n');
    std::fs::write(dir.path().join(FILE), text).unwrap();
    let read = ActionLog::new(dir.path()).read().await.unwrap();
    assert_eq!(names(&read), ["newest"]);
    assert_eq!(read.unreadable, 1);
}

#[tokio::test]
async fn a_quit_writes_what_was_logged_before_it() {
    let dir = tempfile::tempdir().unwrap();
    let log = ActionLog::new(dir.path());
    for _ in 0..20 {
        drop(pending(&log, "web"));
    }
    log.quit().await;
    let text = std::fs::read_to_string(dir.path().join(FILE)).unwrap();
    assert_eq!(text.lines().count(), 20);
}

#[tokio::test]
async fn a_quit_with_nothing_logged_makes_no_file() {
    let dir = tempfile::tempdir().unwrap();
    ActionLog::new(dir.path()).quit().await;
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

// covers UP-166: a write still waiting for its answer when Flint quits is logged at once, as
// unknown, sent or not. It goes on, and answers what it did; its end adds no second entry. So
// does one begun after the quit.
#[tokio::test]
async fn a_quit_logs_each_write_under_way_once_and_leaves_it_alone() {
    let dir = tempfile::tempdir().unwrap();
    let log = ActionLog::new(dir.path());
    let (answer, answered) = oneshot::channel::<()>();
    let mut sent = Box::pin(pending(&log, "sent").run(async {
        note_sending();
        answered.await.unwrap();
        Ok(outcome(Stored::Generation(2)))
    }));
    assert!(futures::poll!(&mut sent).is_pending());
    let checking = pending(&log, "checking");

    log.quit().await;
    let late = pending(&log, "late");
    answer.send(()).unwrap();
    let ended = sent.await.unwrap();
    assert_eq!(ended.entry, None, "no rollout is followed into the log");
    drop(checking);
    late.run(async { Err(WriteError::Conflict) })
        .await
        .unwrap_err();
    log.quit().await;

    let read = log.read().await.unwrap();
    let mut logged = names(&read);
    logged.sort_unstable();
    assert_eq!(logged, ["checking", "late", "sent"]);
    for entry in &read.entries {
        assert_eq!(
            entry.outcome,
            Outcome::Unclear {
                why: "Flint quit before the cluster answered".to_owned()
            }
        );
        assert!(!entry.rolls_out);
    }
}

// covers UP-166: a drain stopped early says why, in Flint's words.
#[tokio::test]
async fn a_stopped_drain_keeps_its_reason() {
    let dir = tempfile::tempdir().unwrap();
    let log = ActionLog::new(dir.path());
    let stopped = [
        WriteError::Rejected(SERVER_TEXT.to_owned()),
        WriteError::Replaced,
    ];
    for error in stopped {
        let mut drained = outcome(Stored::Generation(2));
        drained.drain = Some(crate::write_actions::DrainReport {
            cordoned: true,
            stopped: Some(error),
            ..Default::default()
        });
        pending(&log, "node")
            .run(async {
                note_sending();
                note_answer(403);
                Ok(drained)
            })
            .await
            .unwrap();
    }
    let read = log.read().await.unwrap();
    let mut whys: Vec<_> = read.entries.iter().map(|e| e.outcome.clone()).collect();
    whys.sort_by_key(|o| format!("{o:?}"));
    let mut expected = [
        "the cluster answered it with HTTP 403".to_owned(),
        WriteError::Replaced.to_string(),
    ]
    .map(|why| Outcome::Partial {
        why: Some(format!("the drain stopped early: {why}")),
    });
    expected.sort_by_key(|o| format!("{o:?}"));
    assert_eq!(whys, expected);
    let text = std::fs::read_to_string(dir.path().join(FILE)).unwrap();
    assert!(!text.contains("hunter2"), "{text}");
}

#[test]
fn an_older_log_that_cannot_be_read_hides_no_current_entry() {
    let dir = tempfile::tempdir().unwrap();
    append(dir.path(), &[line(&entry("one"))], MAX_FILE_BYTES).unwrap();
    assert!(!read(dir.path()).unwrap().older_unread);
    std::fs::create_dir(dir.path().join(OLD_FILE)).unwrap();
    let read = read(dir.path()).unwrap();
    assert_eq!(names(&read), ["one"]);
    assert!(read.older_unread);
}

#[test]
fn the_logs_own_files_are_told_from_others() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config");
    append(&config, &[line(&entry("one"))], MAX_FILE_BYTES).unwrap();
    let link = dir.path().join("link.jsonl");
    std::os::unix::fs::symlink(config.join(FILE), &link).unwrap();
    let other_dir = dir.path().join("other");
    std::os::unix::fs::symlink(&config, &other_dir).unwrap();
    for own in [
        config.join(FILE),
        // Not there yet.
        config.join(OLD_FILE),
        config.join(OLD_FILE.to_uppercase()),
        link,
        other_dir.join(FILE),
        other_dir.join(OLD_FILE),
    ] {
        assert!(is_log_file(&config, &own), "{own:?}");
    }
    for other in [config.join("export.jsonl"), dir.path().join(FILE)] {
        assert!(!is_log_file(&config, &other), "{other:?}");
    }
}

#[test]
fn lines_given_up_on_are_lost_not_unsaved() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config");
    std::fs::write(&config, "").unwrap();
    let status = Status {
        changed: watch::channel(0).0,
        unsaved: AtomicUsize::new(0),
        lost: AtomicUsize::new(0),
    };
    let counts = || {
        (
            status.unsaved.load(Ordering::Relaxed),
            status.lost.load(Ordering::Relaxed),
        )
    };
    let (jobs, queue) = mpsc::channel();
    for _ in 0..MAX_UNSAVED + 2 {
        jobs.send(Job::Append(line(&entry("web")))).unwrap();
    }
    drop(jobs);
    run(&config, &queue, &status);
    assert_eq!(counts(), (MAX_UNSAVED, 2));
}

#[test]
fn the_file_is_its_owners_alone() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    append(dir.path(), &[line(&entry("one"))], MAX_FILE_BYTES).unwrap();
    let mode = std::fs::metadata(dir.path().join(FILE))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
}

#[test]
fn files_others_could_read_become_the_owners_alone() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    let mode = |name: &str| {
        let file = std::fs::metadata(dir.path().join(name)).unwrap();
        file.permissions().mode() & 0o777
    };
    let open_up = |name: &str| {
        let readable = std::fs::Permissions::from_mode(0o644);
        std::fs::set_permissions(dir.path().join(name), readable).unwrap();
    };
    append(dir.path(), &[line(&entry("one"))], MAX_FILE_BYTES).unwrap();
    open_up(FILE);
    append(dir.path(), &[line(&entry("two"))], MAX_FILE_BYTES).unwrap();
    assert_eq!(mode(FILE), 0o600);
    // Moved away while others could read it.
    open_up(FILE);
    append(dir.path(), &[line(&entry("three"))], 1).unwrap();
    assert_eq!((mode(FILE), mode(OLD_FILE)), (0o600, 0o600));
    open_up(OLD_FILE);
    append(dir.path(), &[line(&entry("four"))], MAX_FILE_BYTES).unwrap();
    assert_eq!(mode(OLD_FILE), 0o600);
    assert_eq!(names(&read(dir.path()).unwrap()).len(), 4);
}

#[tokio::test]
async fn what_could_not_be_saved_is_said_and_saved_with_the_next_entry() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config");
    // A file where the directory should be: nothing can be written in it.
    std::fs::write(&config, "").unwrap();
    let log = ActionLog::new(&config);
    let mut changes = log.changes();
    let written = pending(&log, "one")
        .run(async { Ok(outcome(Stored::Unknown)) })
        .await;
    assert!(written.is_ok(), "the write is not failed by its log");
    changes.changed().await.unwrap();
    assert_eq!(log.0.status.unsaved.load(Ordering::Relaxed), 1);

    std::fs::remove_file(&config).unwrap();
    let read = log.read().await.unwrap();
    assert_eq!((read.entries.len(), read.unsaved), (0, 1));
    drop(pending(&log, "two"));
    let read = log.read().await.unwrap();
    assert_eq!(read.unsaved, 0);
    let mut names = names(&read);
    names.sort_unstable();
    assert_eq!(names, ["one", "two"]);
}

#[tokio::test]
async fn a_fleet_run_logs_the_members_it_did_not_try() {
    let dir = tempfile::tempdir().unwrap();
    let log = ActionLog::new(dir.path());
    let member = |cluster: &str, refused| FleetMember {
        cluster: cluster.to_owned(),
        server: format!("https://user:pass@{cluster}.example:6443"),
        refused,
    };
    let fleet = log.fleet(
        &FleetAction::Scale { to: 5 },
        &FleetObject {
            kind: KindId::new("apps", "deployments"),
            namespace: Some("demo".to_owned()),
            name: "web".to_owned(),
        },
        vec![member("a", false), member("b", true), member("c", false)],
    );
    let error = WriteError::Rejected(SERVER_TEXT.to_owned());
    // Its own write logged this one.
    fleet.failed("a", &error);
    fleet.failed("b", &error);
    fleet.skipped("c", &FleetSkip::AfterFailure);

    let read = log.read().await.unwrap();
    let [c, b] = read.entries.as_slice() else {
        panic!("two entries: {read:?}");
    };
    let turn = |entry: &Entry| entry.fleet.clone().map(|f| (f.run, f.turn, f.of));
    assert_eq!(turn(b), Some((fleet.run.clone(), 2, 3)));
    assert_eq!(turn(c), Some((fleet.run.clone(), 3, 3)));
    assert_eq!(b.dry_run, DryRun::Refused);
    assert!(matches!(&b.outcome, Outcome::NotSent { why } if !why.contains("hunter2")));
    assert_eq!(c.dry_run, DryRun::Accepted);
    assert!(matches!(c.outcome, Outcome::Skipped { .. }));
    assert_eq!(c.action, Action::Scale { from: None, to: 5 });
    let text = std::fs::read_to_string(dir.path().join(FILE)).unwrap();
    assert!(!text.contains("pass"), "{text}");
}

#[test]
fn an_export_is_one_entry_a_line() {
    let mut entries = [entry("one"), entry("two")];
    entries[0].rollout = Some(Rollout::Failed);
    let text = export(&entries).unwrap();
    let back: Vec<Entry> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(back, entries);
}
