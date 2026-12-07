//! The Recordings screen (UP-112): the list by cluster, a timeline whose events move the logs,
//! its keys, that it reads no cluster, and that closing it releases what it made.

use flint_core::recordings::{
    Contents, EventKind, MAX_READ_ROWS, RecordingId, RecordingSummary, RecordingTarget, SampleRow,
    StoredEvent, StoredLine,
};
use gpui_kit::test::TestAppContextExt as _;
use gpui_kit::{AppContext as _, Entity, TestAppContext};
use serde_json::json;

use super::recordings::{Load, RecordingsView};
use super::recordings_model::{LinesRead, TimeAxis};
use super::registry::Scope;
use super::registry::tests::assert_binds_scope;
use super::support_tests::{TestWorkspace, WAIT, open_workspace};
use super::workspace::Workspace;

fn summary(
    id: i64,
    context: &str,
    name: &str,
    started: i64,
    ended: Option<i64>,
) -> RecordingSummary {
    RecordingSummary {
        id: RecordingId(id),
        cluster: 1,
        context: context.into(),
        namespace: "shop".into(),
        target: RecordingTarget::Workload {
            kind: "Deployment".into(),
            name: name.into(),
        },
        started_ms: started,
        ended_ms: ended,
        starred: false,
        paused: false,
        bytes: 0,
    }
}

fn line(at_ms: i64, text: &str) -> StoredLine {
    StoredLine {
        at_ms,
        pod: "web-1".into(),
        container: "app".into(),
        text: text.into(),
        truncated: false,
    }
}

fn event(at_ms: i64, reason: &str) -> StoredEvent {
    StoredEvent {
        at_ms,
        kind: EventKind::Warning,
        reason: reason.into(),
        object_kind: "Pod".into(),
        object_name: "web-1".into(),
        message: "container app was killed".into(),
        count: 1,
    }
}

/// One minute of a recording: an event at 10 s and an OOMKill at 40 s, lines every 5 s, and
/// samples every 15 s.
fn minute() -> Contents {
    Contents {
        lines: (0..12)
            .map(|i| line(i * 5_000, &format!("line {i}")))
            .collect(),
        events: vec![event(10_000, "BackOff"), event(40_000, "OOMKilled")],
        samples: (0..4)
            .map(|i| SampleRow {
                at_ms: i * 15_000,
                pod: "web-1".into(),
                cpu_millicores: 100 * (i + 1),
                memory_bytes: 1_000_000 * (i + 1),
            })
            .collect(),
        gaps: Vec::new(),
    }
}

fn axis() -> TimeAxis {
    TimeAxis {
        from_ms: 0,
        to_ms: 60_000,
    }
}

/// Opens the screen and waits for its first read of the (empty) store.
async fn open_screen(cx: &mut TestAppContext, t: &TestWorkspace) -> Entity<RecordingsView> {
    t.dispatch(cx, "recordings::ShowRecordings", json!({}))
        .unwrap();
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        workspace
            .read(cx)
            .recordings_view()
            .is_some_and(|view| matches!(view.read(cx).recordings(), Load::Ready(_)))
    })
    .await;
    t.workspace
        .read_with(cx, |ws, _| ws.recordings_view())
        .unwrap()
}

/// The screen with two recordings on `prod` and one on `dev`, as the store would list them.
async fn listed(cx: &mut TestAppContext, t: &TestWorkspace) -> Entity<RecordingsView> {
    let view = open_screen(cx, t).await;
    view.update(cx, |view, cx| {
        view.set_list(
            Ok(vec![
                summary(3, "prod", "api", 3_000, None),
                summary(2, "dev", "web", 2_000, Some(9_000)),
                summary(1, "prod", "web", 0, Some(60_000)),
            ]),
            cx,
        )
    });
    cx.run_until_parked();
    view
}

fn open_minute(cx: &mut TestAppContext, t: &TestWorkspace, view: &Entity<RecordingsView>) {
    t.dispatch(cx, "recordings::OpenRecording", json!({"id": 1}))
        .unwrap();
    view.update(cx, |view, cx| {
        view.set_contents(RecordingId(1), axis(), Ok(minute()), cx)
    });
    cx.run_until_parked();
}

#[gpui_kit::test]
async fn the_screen_lists_recordings_by_cluster_with_live_ones_marked(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = open_screen(cx, &t).await;
    // No recording was ever made: the store is not created to say so.
    assert!(t.find(cx, "recordings-empty").is_some());
    assert!(
        !dir.path()
            .join(flint_core::recordings::DATABASE_FILE)
            .exists()
    );

    view.update(cx, |view, cx| {
        view.set_list(
            Ok(vec![
                summary(3, "prod", "api", 3_000, None),
                summary(2, "dev", "web", 2_000, Some(9_000)),
                summary(1, "prod", "web", 0, Some(60_000)),
            ]),
            cx,
        )
    });
    cx.run_until_parked();
    assert_eq!(
        t.label(cx, ("recordings-cluster", 0usize)).as_deref(),
        Some("Cluster dev")
    );
    assert_eq!(
        t.label(cx, ("recordings-cluster", 2usize)).as_deref(),
        Some("Cluster prod")
    );
    let live = t.label(cx, ("recording-row", 3usize)).unwrap();
    assert!(live.starts_with("Deployment api in shop on prod"), "{live}");
    assert!(live.ends_with(", live"), "{live}");
    let ended = t.label(cx, ("recording-row", 4usize)).unwrap();
    assert!(!ended.ends_with(", live"), "{ended}");
    assert_eq!(
        t.label(cx, "recordings-detail").as_deref(),
        Some("3 recordings")
    );
}

#[gpui_kit::test]
async fn clicking_an_event_moves_the_logs_to_its_moment(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = listed(cx, &t).await;
    t.click(cx, ("recording-row", 4usize));
    assert_eq!(
        view.read_with(cx, |v, _| v.opened_id()),
        Some(RecordingId(1))
    );
    view.update(cx, |view, cx| {
        view.set_contents(RecordingId(1), axis(), Ok(minute()), cx)
    });
    cx.run_until_parked();
    assert_eq!(
        t.label(cx, "recordings-title").as_deref(),
        Some("Deployment web")
    );
    assert_eq!(
        t.label(cx, ("recording-event", 1usize)).as_deref(),
        Some("Warning OOMKilled Pod web-1: container app was killed")
    );
    let timeline = view.read_with(cx, |v, _| v.timeline().cloned()).unwrap();
    let Load::Ready(timeline) = timeline else {
        panic!("no timeline");
    };
    assert_eq!(timeline.cpu.len(), 5);
    assert_eq!(timeline.cpu[0], Some(100_000_000));

    t.click(cx, ("recording-event", 1usize));
    // The OOMKill at 40 s: the line logged at that moment, the ninth.
    assert_eq!(view.read_with(cx, |v, _| v.moment_line()), Some(8));
    assert_eq!(view.read_with(cx, |v, _| v.event_cursor()), Some(1));
    assert!(
        t.label(cx, "recording-selected-event")
            .unwrap()
            .contains("OOMKilled")
    );
}

#[gpui_kit::test]
async fn an_event_past_the_lines_read_reads_the_logs_from_its_moment(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = listed(cx, &t).await;
    t.dispatch(cx, "recordings::OpenRecording", json!({"id": 1}))
        .unwrap();
    // The first read stops at the row limit, a second before the OOMKill.
    let mut contents = minute();
    contents.lines = (0..MAX_READ_ROWS as i64)
        .map(|i| line(i * 39_000 / MAX_READ_ROWS as i64, "early"))
        .collect();
    view.update(cx, |view, cx| {
        view.set_contents(RecordingId(1), axis(), Ok(contents), cx)
    });
    cx.run_until_parked();
    t.dispatch(cx, "recordings::ShowRecordingEvent", json!({"index": 1}))
        .unwrap();
    // The store has no such recording: wait for the core to say so before standing in for it.
    let shown = view.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| !shown.read(cx).lines_loading())
        .await;
    // The core reads of the minute before the moment and the lines from it arrive here instead.
    view.update(cx, |view, cx| {
        view.set_lines(
            RecordingId(1),
            Ok(LinesRead::around(
                40_000,
                -20_000,
                vec![line(30_000, "before")],
                false,
                vec![line(40_000, "killed")],
                false,
                60_001,
            )),
            cx,
        )
    });
    cx.run_until_parked();
    assert_eq!(view.read_with(cx, |v, _| v.moment_line()), Some(1));
    assert_eq!(view.read_with(cx, |v, _| v.lines().unwrap().len()), 2);
}

#[gpui_kit::test]
async fn the_keys_move_through_the_list_and_the_events(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = listed(cx, &t).await;
    // The cursor starts on the first recording, under dev; Tab moves on to prod's.
    assert_eq!(
        view.read_with(cx, |v, _| v.cursor_recording()),
        Some(RecordingId(2))
    );
    t.press(cx, "tab");
    assert_eq!(
        view.read_with(cx, |v, _| v.cursor_recording()),
        Some(RecordingId(3))
    );
    t.press(cx, "down");
    t.press(cx, "shift-tab");
    t.press(cx, "down");
    assert_eq!(
        view.read_with(cx, |v, _| v.cursor_recording()),
        Some(RecordingId(1))
    );
    t.press(cx, "enter");
    assert_eq!(
        view.read_with(cx, |v, _| v.opened_id()),
        Some(RecordingId(1))
    );
    view.update(cx, |view, cx| {
        view.set_contents(RecordingId(1), axis(), Ok(minute()), cx)
    });
    cx.run_until_parked();
    t.press(cx, "tab");
    t.press(cx, "tab");
    assert_eq!(view.read_with(cx, |v, _| v.event_cursor()), Some(1));
    t.press(cx, "enter");
    assert_eq!(view.read_with(cx, |v, _| v.moment_line()), Some(8));
    // Esc goes back to the list, and from the list closes the screen.
    t.press(cx, "escape");
    assert_eq!(view.read_with(cx, |v, _| v.opened_id()), None);
    t.press(cx, "escape");
    assert!(
        t.workspace
            .read_with(cx, |ws, _| ws.recordings_view())
            .is_none()
    );
}

#[gpui_kit::test]
async fn the_screen_reads_no_cluster_and_closes_on_leaving(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = listed(cx, &t).await;
    open_minute(cx, &t, &view);
    t.dispatch(cx, "recordings::RefreshRecordings", json!({}))
        .unwrap();
    assert!(!t.server_was_contacted());
    assert!(t.model.read_with(cx, |m, _| m.active.is_none()));
    let nav_open = t
        .workspace
        .read_with(cx, |ws, cx| ws.nav_view().read(cx).recordings_open());
    assert!(nav_open);
    t.dispatch(cx, "workspace::OpenHome", json!({})).unwrap();
    assert!(
        t.workspace
            .read_with(cx, |ws, _| ws.recordings_view())
            .is_none()
    );
}

#[gpui_kit::test]
fn the_screen_binds_exactly_its_actions() {
    assert_binds_scope(Scope::Recordings, |names| {
        RecordingsView::bind_actions(Workspace::bind_recordings_actions(names))
    });
}

// Leaks (docs/TESTING.md, "Memory leaks"): a closed screen releases its view and its reads,
// the live timeline's refresh too; and nothing it made outlives the window.
#[gpui_kit::test]
async fn a_closed_recordings_screen_releases_what_it_made(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let snapshot = cx.update(|cx| cx.leak_detector_snapshot());
    let view = listed(cx, &t).await;
    // Recording 3 still runs, so its timeline reads itself again now and then.
    t.dispatch(cx, "recordings::OpenRecording", json!({"id": 3}))
        .unwrap();
    view.update(cx, |view, cx| {
        view.set_contents(RecordingId(3), axis(), Ok(minute()), cx)
    });
    cx.run_until_parked();
    let weak = view.downgrade();
    drop(view);
    t.dispatch(cx, "recordings::CloseRecordings", json!({}))
        .unwrap();
    cx.run_until_parked();
    weak.assert_released();

    let view = listed(cx, &t).await;
    open_minute(cx, &t, &view);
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
