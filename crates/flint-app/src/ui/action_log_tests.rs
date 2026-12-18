//! The Action Log screen (UP-166): the changes newest first with the selected one's details, its
//! keys, its export, that it reads no cluster, and that closing it releases what it made.

use flint_core::action_log::{
    Action, ActionLogRead, DrainCounts, DryRun, Entry, EntryId, FILE, FleetTurn, Identity,
    OLD_FILE, Outcome, Rollout,
};
use flint_core::display::ClusterNames;
use gpui_kit::test::TestAppContextExt as _;
use gpui_kit::{AppContext as _, Entity, TestAppContext};
use jiff::Timestamp;
use jiff::tz::TimeZone;
use serde_json::json;

use super::action_log::{ABOUT, ActionLogView, EMPTY};
use super::action_log_model::{Tone, details, row_label, status};
use super::registry::Scope;
use super::registry::tests::assert_binds_scope;
use super::support_tests::{TestWorkspace, WAIT, open_workspace};
use super::workspace::Workspace;

fn id(text: &str) -> EntryId {
    serde_json::from_value(json!(text)).unwrap()
}

fn entry(name: &str) -> Entry {
    Entry {
        id: id(name),
        at: "2026-06-01T12:00:00Z".parse().unwrap(),
        cluster: "prod".to_owned(),
        server: Some("https://prod.example:6443".to_owned()),
        identity: Some(Identity {
            user: Some("admin".to_owned()),
            signed_in_as: None,
        }),
        kind: "deployments.apps".to_owned(),
        namespace: Some("shop".to_owned()),
        name: name.to_owned(),
        uid: Some("uid-1".to_owned()),
        action: Action::Scale {
            from: Some(1),
            to: 3,
        },
        dry_run: DryRun::NotRun,
        outcome: Outcome::Done,
        drain: None,
        rolls_out: false,
        rollout: None,
        fleet: None,
    }
}

fn read_of(entries: Vec<Entry>) -> ActionLogRead {
    ActionLogRead {
        entries,
        ..ActionLogRead::default()
    }
}

fn view_of(t: &TestWorkspace, cx: &mut TestAppContext) -> Option<Entity<ActionLogView>> {
    t.workspace.read_with(cx, |ws, _| ws.action_log_view())
}

/// Opens the screen and waits for its first read of the (empty) log.
async fn open_screen(cx: &mut TestAppContext, t: &TestWorkspace) -> Entity<ActionLogView> {
    t.dispatch(cx, "action_log::ShowActionLog", json!({}))
        .unwrap();
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        (workspace.read(cx).action_log_view()).is_some_and(|view| view.read(cx).state().0.is_some())
    })
    .await;
    view_of(t, cx).unwrap()
}

/// The screen with the entries `names`, newest first.
async fn listed(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
    names: &[&str],
) -> Entity<ActionLogView> {
    let view = open_screen(cx, t).await;
    let entries = names.iter().map(|name| entry(name)).collect();
    view.update(cx, |view, cx| view.set_log(Ok(read_of(entries)), cx));
    cx.run_until_parked();
    view
}

fn selected(cx: &mut TestAppContext, view: &Entity<ActionLogView>) -> Option<String> {
    view.read_with(cx, |view, _| view.selected().map(|e| e.name.clone()))
}

fn text_of(entry: &Entry, all: &[Entry], label: &str) -> Option<String> {
    details(entry, all, &ClusterNames::default(), &TimeZone::UTC)
        .into_iter()
        .find(|(l, _)| *l == label)
        .map(|(_, text)| text)
}

// covers UP-166
#[gpui_kit::test]
async fn the_screen_says_what_it_is_and_lists_changes_with_their_details(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = open_screen(cx, &t).await;
    assert_eq!(t.label(cx, "action-log-about").as_deref(), Some(ABOUT));
    assert!(ABOUT.contains("not a team audit log"));
    assert_eq!(t.label(cx, "action-log-empty").as_deref(), Some(EMPTY));
    assert!(!dir.path().join(FILE).exists(), "reading makes no file");
    let available = t.available(cx);
    assert!(!available.contains(&"action_log::ExportActionLog"));

    let mut failed = entry("web");
    failed.outcome = Outcome::Failed {
        why: "the cluster answered it with HTTP 403".to_owned(),
    };
    view.update(cx, |view, cx| {
        view.set_log(Ok(read_of(vec![failed, entry("api")])), cx)
    });
    cx.run_until_parked();
    assert_eq!(
        t.label(cx, "action-log-count").as_deref(),
        Some("2 entries")
    );
    let row = t.label(cx, ("action-log-row", 0usize)).unwrap();
    assert!(
        row.starts_with("Failed: Scale from 1 to 3 deployments.apps web in shop on prod, "),
        "{row}"
    );
    // The newest is selected; a click selects another.
    assert_eq!(
        t.label(cx, "Outcome").as_deref(),
        Some("Outcome: Failed: the cluster answered it with HTTP 403")
    );
    t.click(cx, ("action-log-row", 1usize));
    assert_eq!(t.label(cx, "Outcome").as_deref(), Some("Outcome: Done"));
    assert_eq!(
        t.label(cx, "Kubeconfig user").as_deref(),
        Some("Kubeconfig user: admin")
    );

    // A newer entry leaves the selection on the one picked.
    view.update(cx, |view, cx| {
        view.set_log(
            Ok(read_of(vec![entry("new"), entry("web"), entry("api")])),
            cx,
        )
    });
    assert_eq!(selected(cx, &view).as_deref(), Some("api"));
}

// covers UP-166: what the log could not keep or read is said.
#[gpui_kit::test]
async fn the_screen_says_what_it_leaves_out(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = open_screen(cx, &t).await;
    assert!(t.find(cx, "action-log-unsaved").is_none());
    assert!(t.find(cx, "action-log-unreadable").is_none());
    let log = ActionLogRead {
        unreadable: 1,
        unsaved: 2,
        lost: 3,
        older_unread: true,
        ..read_of(vec![entry("web")])
    };
    view.update(cx, |view, cx| view.set_log(Ok(log), cx));
    cx.run_until_parked();
    let unsaved = t.label(cx, "action-log-unsaved").unwrap();
    assert!(unsaved.contains("2 entries"), "{unsaved}");
    let lost = t.label(cx, "action-log-lost").unwrap();
    assert!(lost.contains("3 entries"), "{lost}");
    assert!(t.find(cx, "action-log-older-unread").is_some());
    let unreadable = t.label(cx, "action-log-unreadable").unwrap();
    assert!(unreadable.contains("1 entry"), "{unreadable}");

    // A read that fails keeps the list and says it may be behind.
    view.update(cx, |view, cx| view.set_log(Err("no disk".to_owned()), cx));
    cx.run_until_parked();
    let stale = t.label(cx, "action-log-stale").unwrap();
    assert!(stale.contains("no disk"), "{stale}");
    assert_eq!(selected(cx, &view).as_deref(), Some("web"));
    // The next good read takes the warning away.
    view.update(cx, |view, cx| {
        view.set_log(Ok(read_of(vec![entry("web")])), cx)
    });
    cx.run_until_parked();
    assert!(t.find(cx, "action-log-stale").is_none());
}

// covers UP-166
#[gpui_kit::test]
async fn the_keys_move_through_the_log_and_close_it(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = listed(cx, &t, &["c", "b", "a"]).await;
    assert_eq!(selected(cx, &view).as_deref(), Some("c"));
    for (key, at) in [
        ("up", "c"),
        ("down", "b"),
        ("down", "a"),
        ("down", "a"),
        ("up", "b"),
    ] {
        t.press(cx, key);
        assert_eq!(selected(cx, &view).as_deref(), Some(at), "{key}");
    }
    t.press(cx, "escape");
    assert!(view_of(&t, cx).is_none());
}

// covers UP-166: the export is the whole log, one JSON entry a line, as the log's file holds it
// by then.
#[gpui_kit::test]
async fn an_export_writes_the_log_to_the_chosen_file(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let logged = entry("web");
    std::fs::write(
        dir.path().join(FILE),
        format!("{}\n", json!({"v": 1, "entry": logged})),
    )
    .unwrap();
    open_screen(cx, &t).await;

    // Cancelled, nothing is said or written.
    t.dispatch(cx, "action_log::ExportActionLog", json!({}))
        .unwrap();
    cx.simulate_new_path_selection(|_| None);
    cx.run_until_parked();
    assert!(t.find(cx, "action-log-note").is_none());

    t.dispatch(cx, "action_log::ExportActionLog", json!({}))
        .unwrap();
    let chosen = dir.path().join("out.jsonl");
    let path = chosen.clone();
    cx.simulate_new_path_selection(move |_| Some(path));
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        (workspace.read(cx).action_log_view()).is_some_and(|view| view.read(cx).can_export())
    })
    .await;
    let note = t.label(cx, "action-log-note").unwrap();
    assert!(note.starts_with("Saved 1 entry to "), "{note}");
    let text = std::fs::read_to_string(&chosen).unwrap();
    let lines: Vec<Entry> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines, [logged]);
}

// covers UP-166: an export never replaces the log it reads, also through a link.
#[gpui_kit::test]
async fn an_export_refuses_the_logs_own_files(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let kept = format!("{}\n", json!({"v": 1, "entry": entry("web")}));
    let log = dir.path().join(FILE);
    std::fs::write(&log, &kept).unwrap();
    let link = dir.path().join("link.jsonl");
    std::os::unix::fs::symlink(&log, &link).unwrap();
    open_screen(cx, &t).await;
    let rotated = dir.path().join(OLD_FILE);
    for chosen in [log.clone(), link, rotated.clone()] {
        t.dispatch(cx, "action_log::ExportActionLog", json!({}))
            .unwrap();
        cx.simulate_new_path_selection(move |_| Some(chosen));
        let workspace = t.workspace.clone();
        cx.wait_for(t.window, WAIT, move |_, cx| {
            (workspace.read(cx).action_log_view()).is_some_and(|view| view.read(cx).can_export())
        })
        .await;
        let note = t.label(cx, "action-log-note").unwrap();
        assert!(note.contains("is the log itself"), "{note}");
        assert_eq!(std::fs::read_to_string(&log).unwrap(), kept);
        assert!(!rotated.exists());
    }
}

// covers UP-166: picking the cluster already open goes back to it.
#[gpui_kit::test]
async fn picking_the_active_cluster_closes_the_screen(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.open_pods(cx, &[("demo", "web", 0)]).await;
    open_screen(cx, &t).await;
    let active = t
        .workspace
        .read_with(cx, |ws, _| ws.shown_cluster().map(str::to_owned))
        .expect("a cluster is open");
    t.dispatch(
        cx,
        "workspace::SelectCluster",
        json!({ "cluster": active.clone() }),
    )
    .unwrap();
    cx.run_until_parked();
    assert!(view_of(&t, cx).is_none());
    t.workspace
        .read_with(cx, |ws, _| assert_eq!(ws.shown_cluster(), Some(&*active)));
}

// covers UP-166
#[gpui_kit::test]
async fn the_screen_reads_no_cluster_and_stands_in_the_main_area(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.click(cx, "open-action-log");
    cx.run_until_parked();
    assert!(view_of(&t, cx).is_some());
    t.dispatch(cx, "action_log::RefreshActionLog", json!({}))
        .unwrap();
    assert!(!t.server_was_contacted());
    let recordings = |cx: &mut TestAppContext| {
        t.workspace
            .read_with(cx, |ws, _| ws.recordings_view().is_some())
    };

    // It and Recordings take each other's place, and Home takes either's.
    t.dispatch(cx, "recordings::ShowRecordings", json!({}))
        .unwrap();
    cx.run_until_parked();
    assert!(recordings(cx) && view_of(&t, cx).is_none());
    t.dispatch(cx, "action_log::ShowActionLog", json!({}))
        .unwrap();
    cx.run_until_parked();
    assert!(!recordings(cx) && view_of(&t, cx).is_some());
    t.dispatch(cx, "workspace::OpenHome", json!({})).unwrap();
    assert!(view_of(&t, cx).is_none());
}

// covers UP-166: no list or detail stays behind the screen, so none of their writes can run.
#[gpui_kit::test]
async fn what_the_main_area_showed_closes_behind_the_screen(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.open_pods(cx, &[("demo", "web", 0)]).await;
    t.dispatch(cx, "action_log::ShowActionLog", json!({}))
        .unwrap();
    cx.run_until_parked();
    assert!(t.list(cx).is_none());
    assert!(t.detail(cx).is_none());
    let available = t.available(cx);
    for write in [
        "workspace::DeleteObject",
        "workspace::ScaleObject",
        "workspace::RestartObject",
        "detail::OpenShell",
        "detail::EditYaml",
    ] {
        assert!(!available.contains(&write), "{write} in {available:?}");
    }
    t.dispatch(cx, "workspace::OpenView", json!({ "kind": "pods" }))
        .unwrap();
    cx.run_until_parked();
    assert!(t.list(cx).is_some());
    assert!(view_of(&t, cx).is_none());
}

#[gpui_kit::test]
fn the_screen_binds_exactly_its_actions() {
    assert_binds_scope(Scope::ActionLog, |names| {
        ActionLogView::bind_actions(Workspace::bind_action_log_actions(names))
    });
}

// Leaks (docs/TESTING.md, "Memory leaks"): a closed screen releases its view and its reads, the
// one that follows the log too; and nothing it made outlives the window.
#[gpui_kit::test]
async fn a_closed_action_log_releases_what_it_made(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let snapshot = cx.update(|cx| cx.leak_detector_snapshot());
    let view = listed(cx, &t, &["web"]).await;
    let weak = view.downgrade();
    drop(view);
    t.dispatch(cx, "action_log::CloseActionLog", json!({}))
        .unwrap();
    cx.run_until_parked();
    weak.assert_released();

    let view = listed(cx, &t, &["web"]).await;
    let weak = view.downgrade();
    drop(view);
    let workspace = t.workspace.downgrade();
    let window = t.window;
    drop(t);
    cx.update_window(window, |_, window, _| window.remove_window())
        .unwrap();
    cx.run_until_parked();
    weak.assert_released();
    workspace.assert_released();
    cx.update(|cx| cx.assert_no_new_leaks(&snapshot));
}

#[test]
fn a_rollout_that_failed_outranks_the_accepted_write() {
    let mut entry = entry("web");
    assert_eq!(status(&entry), ("Done", Tone::Fine));
    entry.rolls_out = true;
    let pending = text_of(&entry, &[], "Rollout").unwrap();
    assert!(pending.starts_with("No result"), "{pending}");
    entry.rollout = Some(Rollout::Failed);
    assert_eq!(status(&entry), ("Rollout failed", Tone::Failed));
    assert_eq!(text_of(&entry, &[], "Outcome").as_deref(), Some("Done"));
    assert_eq!(
        text_of(&entry, &[], "Rollout").as_deref(),
        Some("Rollout failed")
    );
}

#[test]
fn an_entry_says_whether_anything_changed() {
    let mut entry = entry("web");
    let why = || "a reason".to_owned();
    for (outcome, starts, tone) in [
        (
            Outcome::NotSent { why: why() },
            "Not sent, nothing was changed: a reason",
            Tone::Warning,
        ),
        (
            Outcome::Unclear { why: why() },
            "Unclear, it may or may not have been changed: a reason",
            Tone::Failed,
        ),
        (
            Outcome::Skipped { why: why() },
            "Skipped: a reason",
            Tone::Warning,
        ),
    ] {
        entry.outcome = outcome;
        assert_eq!(text_of(&entry, &[], "Outcome").as_deref(), Some(starts));
        assert_eq!(status(&entry).1, tone);
    }
    entry.outcome = Outcome::Partial {
        why: Some("the drain stopped early: a request to the cluster failed".to_owned()),
    };
    entry.drain = Some(DrainCounts {
        evicted: 3,
        blocked: 1,
        ..DrainCounts::default()
    });
    assert_eq!(
        text_of(&entry, &[], "Outcome").as_deref(),
        Some("Partly done: the drain stopped early: a request to the cluster failed")
    );
    assert_eq!(
        text_of(&entry, &[], "Pods").as_deref(),
        Some("3 evicted, 1 left, 0 not tried, 0 still terminating")
    );
}

// covers UP-166: a run that did not get to every member shows.
#[test]
fn a_fleet_entry_says_its_place_and_whether_members_are_missing() {
    let member = |turn: usize| Entry {
        fleet: Some(FleetTurn {
            run: id("run"),
            turn,
            of: 3,
        }),
        ..entry(&format!("web-{turn}"))
    };
    let all: Vec<_> = (1..=3).map(member).collect();
    assert_eq!(
        text_of(&all[1], &all, "Fleet run").as_deref(),
        Some("Cluster 2 of 3")
    );
    let cut = text_of(&all[1], &all[..2], "Fleet run").unwrap();
    assert!(
        cut.starts_with("Cluster 2 of 3. 1 of them has no entry"),
        "{cut}"
    );
    let today: Timestamp = all[0].at;
    assert_eq!(
        row_label(&all[0], &ClusterNames::default(), today, &TimeZone::UTC),
        "Done: Scale from 1 to 3 deployments.apps web-1 in shop on prod (fleet, 1 of 3), 12:00:00"
    );
}
