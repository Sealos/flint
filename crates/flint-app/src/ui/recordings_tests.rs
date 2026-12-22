//! The Recordings screen (UP-112): the list by cluster, a timeline whose events move the logs,
//! its keys, that it reads no cluster, and that closing it releases what it made.

use flint_core::recordings::{
    AutoRecordings, Contents, EventKind, Gap, GapReason, MAX_READ_ROWS, Missed, NotRecorded,
    ReadWhole, RecordingId, RecordingSummary, RecordingTarget, RunningRecording, StoredEvent,
    StoredLine, TrackReads, Uncaptured, Unrecorded, UsageSlot,
};
use gpui_kit::component::Selectable as _;
use gpui_kit::test::{TestAppContextExt as _, TestWindowExt as _};
use gpui_kit::{
    AppContext as _, Entity, Modifiers, MouseButton, TestAppContext, VisualTestContext,
};
use serde_json::json;

use super::recordings::{
    LineRead, LineUpdate, Load, RecordingsView, Stretch, line_read, state_color,
};
use super::recordings_model::{LinesRead, TimeAxis, Timeline};
use super::recordings_uncaptured::{FULL, NO_EVENTS};
use super::registry::Scope;
use super::registry::tests::assert_binds_scope;
use super::support_tests::{TestWorkspace, WAIT, open_workspace};
use super::workspace::Workspace;
use super::workspace::home_tests::{keep_watching_beta, plugin_view};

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
        server: None,
        object: None,
        abandoned: false,
        uncaptured: Default::default(),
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

/// One minute of a recording: an event at 10 s and an OOMKill at 40 s, and lines every 5 s.
fn minute() -> Contents {
    Contents {
        lines: (0..12)
            .map(|i| line(i * 5_000, &format!("line {i}")))
            .collect(),
        events: vec![event(10_000, "BackOff"), event(40_000, "OOMKilled")],
        samples: Vec::new(),
        gaps: Vec::new(),
    }
}

/// The minute read whole, with its usage summed per 15-second slot, as the core answers.
fn stretch(contents: Contents) -> Stretch {
    let usage: Vec<UsageSlot> = (0..4)
        .map(|i| UsageSlot {
            slot: i,
            cpu_millicores: 100 * (i + 1),
            memory_bytes: 1_000_000 * (i + 1),
        })
        .collect();
    Stretch {
        span: axis(),
        view: None,
        lines: LineUpdate::Replace(LinesRead::first(0, 60_001, contents.lines.clone())),
        timeline: Timeline::new(axis(), contents, &usage),
        refresh: false,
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
        view.set_stretch(RecordingId(1), Ok(stretch(minute())), cx)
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
        Some("Cluster prod"),
        "it has the one still running"
    );
    assert_eq!(
        t.label(cx, ("recordings-cluster", 3usize)).as_deref(),
        Some("Cluster dev")
    );
    let live = t.label(cx, ("recording-row", 1usize)).unwrap();
    assert!(live.starts_with("Deployment api in shop on prod"), "{live}");
    assert!(live.ends_with(", live"), "{live}");
    let ended = t.label(cx, ("recording-row", 2usize)).unwrap();
    assert!(!ended.ends_with(", live"), "{ended}");
    assert_eq!(
        t.label(cx, "recordings-detail").as_deref(),
        Some("3 recordings")
    );
}

#[gpui_kit::test]
async fn dense_event_columns_prefer_warnings_and_keep_keyboard_access(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = listed(cx, &t).await;
    t.click(cx, ("recording-row", 2usize));
    let mut contents = minute();
    contents.events = vec![event(10_000, "Warning"); MAX_READ_ROWS];
    contents.events[0].kind = EventKind::Normal;
    contents.events[1].reason = "OOMKilled".into();
    view.update(cx, |view, cx| {
        view.set_stretch(RecordingId(1), Ok(stretch(contents)), cx)
    });
    cx.run_until_parked();
    assert!(t.label(cx, ("recording-event", 0usize)).is_none());
    assert!(t.label(cx, ("recording-event", 2usize)).is_none());
    t.click(cx, ("recording-event", 1usize));
    assert_eq!(view.read_with(cx, |v, _| v.event_cursor()), Some(1));
    view.update(cx, |v, cx| v.step(2, cx));
    cx.run_until_parked();
    assert_eq!(view.read_with(cx, |v, _| v.event_cursor()), Some(3));
    assert!(
        t.label(cx, ("recording-event", 1usize))
            .unwrap()
            .contains("OOMKilled")
    );
}

#[gpui_kit::test]
async fn clicking_an_event_moves_the_logs_to_its_moment(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = listed(cx, &t).await;
    t.click(cx, ("recording-row", 2usize));
    assert_eq!(
        view.read_with(cx, |v, _| v.opened_id()),
        Some(RecordingId(1))
    );
    view.update(cx, |view, cx| {
        view.set_stretch(RecordingId(1), Ok(stretch(minute())), cx)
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
    // Read again with an earlier event in front, the keys stay on the OOMKill.
    let mut again = minute();
    again.events.insert(0, event(1_000, "Scheduled"));
    view.update(cx, |view, cx| {
        view.set_stretch(RecordingId(1), Ok(stretch(again)), cx)
    });
    cx.run_until_parked();
    assert_eq!(view.read_with(cx, |v, _| v.event_cursor()), Some(2));
    assert_eq!(view.read_with(cx, |v, _| v.moment_line()), Some(8));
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
        view.set_stretch(RecordingId(1), Ok(stretch(contents)), cx)
    });
    cx.run_until_parked();
    t.dispatch(cx, "recordings::ShowRecordingEvent", json!({"index": 1}))
        .unwrap();
    // The store has no such recording: wait for the core to say so before standing in for it.
    let shown = view.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| !shown.read(cx).lines_loading())
        .await;
    // The core reads of the lines leading up to the moment and from it on arrive here instead.
    view.update(cx, |view, cx| {
        view.set_lines(
            RecordingId(1),
            Ok(LinesRead::around(
                40_000,
                0,
                vec![line(30_000, "before")],
                2,
                vec![line(40_000, "killed")],
                2,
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
    // The cursor starts on the first recording, the one running on prod; Tab moves on.
    assert_eq!(
        view.read_with(cx, |v, _| v.cursor_recording()),
        Some(RecordingId(3))
    );
    t.press(cx, "tab");
    t.press(cx, "down");
    assert_eq!(
        view.read_with(cx, |v, _| v.cursor_recording()),
        Some(RecordingId(2))
    );
    t.press(cx, "shift-tab");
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
        view.set_stretch(RecordingId(1), Ok(stretch(minute())), cx)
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
    t.dispatch(cx, "workspace::OpenHome", json!({})).unwrap();
    assert!(
        t.workspace
            .read_with(cx, |ws, _| ws.recordings_view())
            .is_none()
    );
}

#[gpui_kit::test]
async fn the_sidebar_entry_opens_the_screen_with_no_cluster(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    assert!(t.model.read_with(cx, |m, _| m.active.is_none()));
    let home_selected = |cx: &mut TestAppContext| {
        t.workspace
            .read_with(cx, |ws, cx| ws.open_home_button(cx).is_selected())
    };
    assert!(home_selected(cx));
    t.click(cx, "open-recordings");
    cx.run_until_parked();
    assert!(
        t.workspace
            .read_with(cx, |ws, _| ws.recordings_view())
            .is_some()
    );
    assert!(!home_selected(cx));
    let available = t.available(cx);
    assert!(!available.contains(&"workspace::OpenCrossClusterProblem"));
    assert!(!available.contains(&"workspace::FleetFromHomeProblem"));
    assert!(!t.server_was_contacted());
}

#[gpui_kit::test]
async fn the_cluster_behind_the_screen_closes_and_the_screen_waits_for_a_real_move(
    cx: &mut TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.open_pods(cx, &[("demo", "web", 0)]).await;
    assert!(t.list(cx).is_some());
    t.dispatch(cx, "recordings::ShowRecordings", json!({}))
        .unwrap();
    cx.run_until_parked();
    // No list or detail stays behind the screen, so none of their writes or sessions can run.
    assert!(t.list(cx).is_none());
    assert!(t.detail(cx).is_none());
    let available = t.available(cx);
    for write in [
        "workspace::DeleteObject",
        "workspace::ScaleObject",
        "workspace::RestartObject",
        "detail::OpenShell",
        "detail::ForwardPort",
        "detail::EditYaml",
        "detail::OpenLogs",
        "resource_list::FocusFilter",
    ] {
        assert!(!available.contains(&write), "{write} in {available:?}");
    }
    assert!(
        available
            .iter()
            .all(|name| !name.starts_with("resource_list::"))
    );
    // Going forward with nowhere to go leaves the screen open.
    let _ = t.dispatch(cx, "workspace::GoForward", json!({}));
    assert!(
        t.workspace
            .read_with(cx, |ws, _| ws.recordings_view())
            .is_some()
    );
    // A kind opened from the navigation shows, and the screen gives way to it.
    t.dispatch(cx, "workspace::OpenView", json!({ "kind": "pods" }))
        .unwrap();
    cx.run_until_parked();
    assert!(t.list(cx).is_some());
    assert!(
        t.workspace
            .read_with(cx, |ws, _| ws.recordings_view())
            .is_none()
    );
}

/// The minute's recording, showing the stretch from `from_ms` up to `to_ms` of it.
fn stretch_at(from_ms: i64, to_ms: i64) -> Stretch {
    let shown = TimeAxis { from_ms, to_ms };
    Stretch {
        view: (shown != axis()).then_some(shown),
        timeline: Timeline::new(shown, minute(), &[]),
        ..stretch(minute())
    }
}

#[gpui_kit::test]
async fn zooming_and_moving_reach_every_stretch_of_a_recording(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = listed(cx, &t).await;
    open_minute(cx, &t, &view);
    // Each asks for its stretch, which shows once it is read.
    let step = |cx: &mut TestAppContext, zoom: Option<f64>, pan: i64, from_ms, to_ms| {
        view.update(cx, |view, cx| {
            match zoom {
                Some(factor) => view.zoom(factor, cx),
                None => view.pan(pan, cx),
            }
            assert_eq!(view.asked(), Some(TimeAxis { from_ms, to_ms }));
            view.set_stretch(RecordingId(1), Ok(stretch_at(from_ms, to_ms)), cx);
        });
        cx.run_until_parked();
    };
    step(cx, Some(0.5), 0, 15_000, 45_000);
    let shown = t.label(cx, "recording-stretch-text").unwrap();
    assert!(shown.contains(":15 – "), "{shown}");
    step(cx, None, 1, 30_000, 60_000);
    step(cx, None, -1, 15_000, 45_000);
    // Out again to the whole recording.
    step(cx, Some(2.), 0, 0, 60_000);
    assert_eq!(view.read_with(cx, |v, _| v.view()), None);
    assert_eq!(
        t.label(cx, "recording-stretch-text").as_deref(),
        Some("Showing the whole recording")
    );
    // Asked for again before the first is read, they add up.
    view.update(cx, |view, cx| {
        view.zoom(0.5, cx);
        view.pan(1, cx);
        let asked = view.asked().unwrap();
        assert_eq!((asked.from_ms, asked.to_ms), (30_000, 60_000));
        assert_eq!(view.view(), None, "nothing changes until it is read");
    });
}

// covers UP-112: the keys and actions zoom and move too.
#[gpui_kit::test]
async fn the_keys_zoom_and_move(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = listed(cx, &t).await;
    // The store has no such recording, so what a key asks for fails, and says so.
    for key in ["=", "left"] {
        open_minute(cx, &t, &view);
        if key == "left" {
            view.update(cx, |view, cx| {
                view.set_stretch(RecordingId(1), Ok(stretch_at(30_000, 60_000)), cx)
            });
            cx.run_until_parked();
        }
        assert!(t.label(cx, "recordings-unread").is_none(), "{key}");
        t.press(cx, key);
        cx.wait_for(t.window, WAIT, |window, _| {
            window.try_find("recordings-unread").is_some()
        })
        .await;
    }
}

// covers UP-112: a zoom that fails leaves the stretch shown with its own times, tracks and
// lines, and says why; the next read that works clears it.
#[gpui_kit::test]
async fn a_failed_zoom_keeps_the_stretch_and_its_label_together(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = listed(cx, &t).await;
    open_minute(cx, &t, &view);
    let label = t.label(cx, "recording-stretch-text");
    view.update(cx, |view, cx| {
        view.zoom(0.5, cx);
        view.set_stretch(RecordingId(1), Err("disk trouble".into()), cx);
    });
    cx.run_until_parked();
    assert_eq!(t.label(cx, "recording-stretch-text"), label);
    let why = t.label(cx, "recordings-unread").unwrap();
    assert!(
        why.starts_with("Could not show that stretch: disk trouble. Showing what was read at "),
        "{why}"
    );
    view.read_with(cx, |v, _| {
        assert_eq!((v.view(), v.asked()), (None, None));
        assert_eq!(v.lines().unwrap().len(), 12);
        let Some(Load::Ready(timeline)) = v.timeline() else {
            panic!("no timeline");
        };
        assert_eq!(timeline.axis, axis());
    });
    view.update(cx, |view, cx| {
        view.set_stretch(RecordingId(1), Ok(stretch_at(15_000, 45_000)), cx)
    });
    cx.run_until_parked();
    assert!(t.label(cx, "recordings-unread").is_none());
}

// covers UP-112: once the list or the timeline could not be read again, everything drawn is of
// the last moment both were: state, times, gaps and bars, said to be of then, on the header, the
// rows and for assistive technology.
#[gpui_kit::test]
async fn a_failed_refresh_never_leaves_live_standing(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = listed(cx, &t).await;
    view.update(cx, |view, cx| view.open(RecordingId(3), cx));
    let read = |seconds: i64| {
        let mut read = live_lines(seconds);
        let contents = Contents {
            gaps: vec![Gap {
                from_ms: 1_000,
                to_ms: None,
                reason: GapReason::Disconnected,
            }],
            ..Contents::default()
        };
        read.timeline = Timeline::new(read.span, contents, &[]);
        read
    };
    view.update(cx, |view, cx| {
        view.set_stretch(RecordingId(3), Ok(read(3)), cx)
    });
    cx.run_until_parked();
    let label = |cx: &mut TestAppContext, id: &'static str| t.label(cx, id).unwrap();
    assert_eq!(label(cx, "recordings-state"), "Live");
    assert!(label(cx, "recordings-detail").contains(" · since "));

    // As it was then, in every part.
    let as_then = |cx: &mut TestAppContext| {
        cx.run_until_parked();
        let state = label(cx, "recordings-state");
        let at = state.strip_prefix("Live at ").expect(&state).to_owned();
        let detail = label(cx, "recordings-detail");
        assert!(
            detail.ends_with(&format!(" – {at}, when it was read")),
            "{detail}"
        );
        let gap = t.label(cx, ("recording-gap", 0usize)).unwrap();
        assert!(
            gap.ends_with(&format!(" to {at}, when it was read")),
            "{gap}"
        );
        let why = label(cx, "recordings-unread");
        assert!(why.starts_with("Could not refresh: disk trouble"), "{why}");
        assert!(why.ends_with(&format!("read at {at}.")), "{why}");
        view.read_with(cx, |v, _| match v.timeline() {
            Some(Load::Ready(timeline)) => assert_eq!(timeline.axis.to_ms, 3_000),
            _ => panic!("no timeline"),
        });
    };
    view.update(cx, |view, cx| {
        view.set_stretch(RecordingId(3), Err("disk trouble".into()), cx)
    });
    as_then(cx);

    // The list says more, and the timeline fails: its state is not drawn over the old bars.
    // What can be done follows the list.
    view.update(cx, |view, cx| {
        view.set_list(Ok(vec![summary(3, "prod", "api", 3_000, Some(8_000))]), cx);
        view.set_stretch(RecordingId(3), Err("disk trouble".into()), cx);
    });
    as_then(cx);
    assert!(t.find(cx, "recording-stop-3").is_none(), "it has ended");

    // The list fails, and a timeline read before it did arrives: newer than the state.
    view.update(cx, |view, cx| {
        view.set_list(Err("disk trouble".into()), cx);
        view.set_stretch(RecordingId(3), Ok(read(9)), cx);
    });
    as_then(cx);

    // Both read again: all of now.
    view.update(cx, |view, cx| {
        view.set_list(Ok(vec![summary(3, "prod", "api", 3_000, None)]), cx);
        view.set_stretch(RecordingId(3), Ok(read(9)), cx);
    });
    cx.run_until_parked();
    assert_eq!(label(cx, "recordings-state"), "Live");
    assert!(t.label(cx, "recordings-unread").is_none());

    // The rows of a list that could not be read again.
    view.update(cx, |view, cx| {
        view.back(cx);
        view.set_list(Err("disk trouble".into()), cx);
    });
    cx.run_until_parked();
    let row = t.label(cx, ("recording-row", 1usize)).unwrap();
    assert!(row.contains(", when it was read, live at "), "{row}");
}

// covers UP-112: an open recording a list no longer holds is said to be as it was, and is not
// read again and again.
#[gpui_kit::test]
async fn an_open_recording_no_longer_listed_says_so(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = listed(cx, &t).await;
    view.update(cx, |view, cx| view.open(RecordingId(3), cx));
    view.update(cx, |view, cx| {
        view.set_stretch(RecordingId(3), Ok(live_lines(3)), cx);
        view.set_list(Ok(vec![summary(2, "dev", "web", 2_000, Some(9_000))]), cx);
    });
    cx.run_until_parked();
    let state = t.label(cx, "recordings-state").unwrap();
    assert!(state.starts_with("Live at "), "{state}");
    let why = t.label(cx, "recordings-unread").unwrap();
    assert!(
        why.contains("no longer among the recordings listed"),
        "{why}"
    );
    assert!(!view.read_with(cx, |v, _| v.follows_live()));
}

// covers UP-112: moved to an event, a running recording offers the way back to its newest
// lines, and then follows them again. When they can't be read, the moment and the way stay.
#[gpui_kit::test]
async fn jump_to_newest_follows_a_running_recording_again(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = listed(cx, &t).await;
    view.update(cx, |view, cx| view.open(RecordingId(3), cx));
    let lines = |count: i64| {
        let mut read = live_lines(count);
        let events = Contents {
            events: vec![event(20_000, "OOMKilled")],
            ..Contents::default()
        };
        read.timeline = Timeline::new(read.span, events, &[]);
        read
    };
    let read = |cx: &mut TestAppContext, count: i64| {
        view.update(cx, |view, cx| {
            view.set_stretch(RecordingId(3), Ok(lines(count)), cx)
        });
        cx.run_until_parked();
    };
    let at_end = |cx: &mut TestAppContext| view.read_with(cx, |v, _| v.logs_drawn_at_end());
    read(cx, 300);
    assert!(t.find(cx, "recording-newest").is_none(), "it follows");

    view.update(cx, |view, cx| view.show_event(0, cx));
    cx.run_until_parked();
    assert!(t.find(cx, "recording-newest").is_some());
    read(cx, 301);
    assert_eq!(at_end(cx), Some(false));

    // The store has no such recording: the jump fails.
    t.click(cx, "recording-newest");
    cx.wait_for(t.window, WAIT, |window, _| {
        window.try_find("recordings-unread").is_some()
    })
    .await;
    assert!(t.find(cx, "recording-newest").is_some(), "to try again");
    assert_eq!(view.read_with(cx, |v, _| v.moment_line()), Some(20));
    read(cx, 302);
    assert_eq!(at_end(cx), Some(false), "a later refresh does not jump");

    view.update(cx, |view, cx| {
        view.jump_to_newest(cx);
        view.set_stretch(RecordingId(3), Ok(lines(303)), cx);
    });
    cx.run_until_parked();
    assert_eq!(view.read_with(cx, |v, _| v.moment_line()), None);
    assert_eq!(at_end(cx), Some(true));
    assert!(t.find(cx, "recording-newest").is_none());
    read(cx, 400);
    assert_eq!(at_end(cx), Some(true));
}

// covers UP-112: a press on one recording's Star or Delete, released once the list has put
// another recording there, does nothing to that one.
#[gpui_kit::test]
async fn a_click_never_reaches_a_recording_that_moved_under_it(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = listed(cx, &t).await;
    let ended = |id, started| summary(id, "prod", "web", started, Some(started + 10));
    let list = |cx: &mut TestAppContext, recordings: Vec<RecordingSummary>| {
        view.update(cx, |view, cx| view.set_list(Ok(recordings), cx));
        cx.run_until_parked();
        cx.update_window(t.window, |_, window, cx| window.render_frame(cx))
            .unwrap();
    };
    list(cx, vec![ended(1, 1_000)]);
    let middle = |cx: &mut TestAppContext, id: &'static str| {
        cx.update_window(t.window, |_, window, _| window.find(id).bounds().center())
            .unwrap()
    };
    let at = middle(cx, "recording-delete");
    let mouse = |cx: &mut TestAppContext, down: bool| {
        let mut v = VisualTestContext::from_window(t.window, cx);
        v.simulate_mouse_move(at, None, Modifiers::default());
        if down {
            v.simulate_mouse_down(at, MouseButton::Left, Modifiers::default());
        } else {
            v.simulate_mouse_up(at, MouseButton::Left, Modifiers::default());
        }
        cx.run_until_parked();
    };
    mouse(cx, true);
    // As long a name, so its Delete is in the same place.
    list(cx, vec![ended(5, 1_000)]);
    assert_eq!(middle(cx, "recording-delete"), at);
    mouse(cx, false);
    let asked = |cx: &mut TestAppContext| {
        cx.update_window(t.window, |_, window, cx| super::confirm::shown(window, cx))
            .unwrap()
    };
    assert!(asked(cx).is_none(), "nothing is asked of the other one");

    // Pressed and released on one recording, it asks.
    mouse(cx, true);
    mouse(cx, false);
    assert!(asked(cx).is_some());
}

// covers UP-112: a cluster set deleted while the list is narrowed to it narrows nothing.
#[gpui_kit::test]
async fn a_deleted_set_is_no_filter(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = listed(cx, &t).await;
    let set = flint_core::cluster_sets::ClusterSet {
        id: "s1".into(),
        name: "Live".into(),
        members: vec![flint_core::settings::ClusterPin::new("dev", "https://dev")],
    };
    view.update(cx, |view, cx| {
        view.set_sets(std::slice::from_ref(&set), cx);
        view.change_filter(
            |filter| {
                filter
                    .choices
                    .insert(super::recordings_list::ListField::Set, "s1".into());
            },
            cx,
        );
        assert_eq!(view.selected().map(|r| r.id), Some(RecordingId(2)));
        view.set_sets(&[], cx);
        assert_eq!(view.selected().map(|r| r.id), Some(RecordingId(2)));
    });
    cx.run_until_parked();
    assert_eq!(
        t.label(cx, "recordings-detail").as_deref(),
        Some("3 recordings")
    );
}

// covers UP-112: a search and the filters narrow the list, the keys staying on what is shown.
#[gpui_kit::test]
async fn the_list_is_searched_and_filtered(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = listed(cx, &t).await;
    let detail = |cx: &mut TestAppContext| t.label(cx, "recordings-detail").unwrap();
    assert_eq!(detail(cx), "3 recordings");
    t.press(cx, "/");
    cx.run_until_parked();
    t.type_text(cx, "web dev");
    cx.run_until_parked();
    assert_eq!(detail(cx), "1 of 3 recordings");
    assert_eq!(
        view.read_with(cx, |v, _| v.cursor_recording()),
        Some(RecordingId(2))
    );
    t.dispatch(cx, "recordings::ClearRecordingFilters", json!({}))
        .unwrap();
    cx.run_until_parked();
    assert_eq!(detail(cx), "3 recordings");

    t.dispatch(
        cx,
        "recordings::SetRecordingFilter",
        json!({"field": "State", "value": "Running"}),
    )
    .unwrap();
    cx.run_until_parked();
    assert_eq!(detail(cx), "1 of 3 recordings");
    t.dispatch(
        cx,
        "recordings::SetRecordingFilter",
        json!({"field": "Cluster", "value": "dev"}),
    )
    .unwrap();
    cx.run_until_parked();
    assert!(t.find(cx, "recordings-no-match").is_some());
    assert_eq!(view.read_with(cx, |v, _| v.selected().map(|r| r.id)), None);
}

// covers UP-112: Stop, Star and Delete name their recording, and stay about it when the list
// changes order under them.
#[gpui_kit::test]
async fn the_actions_name_their_recording_and_stay_on_it(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = listed(cx, &t).await;
    assert_eq!(
        t.label(cx, "recordings-selected").as_deref(),
        Some("Selected: Deployment api in shop on prod")
    );
    assert_eq!(
        t.label(cx, "recording-stop-3").as_deref(),
        Some("Stop recording Deployment api in shop on prod")
    );
    t.press(cx, "down");
    assert_eq!(
        t.label(cx, "recording-delete").as_deref(),
        Some("Delete the recording of Deployment web in shop on prod")
    );
    // Asked about recording 1, then the list moves another one to its place and drops it.
    t.dispatch(cx, "recordings::DeleteRecordingById", json!({"id": 1}))
        .unwrap();
    let asked = cx
        .update_window(t.window, |_, window, cx| super::confirm::shown(window, cx))
        .unwrap()
        .expect("Delete asks first");
    assert_eq!(asked.title, "Delete the recording of Deployment web?");
    t.press(cx, "enter");
    view.update(cx, |view, cx| {
        view.set_list(
            Ok(vec![
                summary(9, "prod", "new", 90_000, None),
                summary(2, "dev", "web", 2_000, Some(9_000)),
            ]),
            cx,
        )
    });
    cx.run_until_parked();
    assert_eq!(
        t.label(cx, "recordings-selected").as_deref(),
        Some("Selected: Deployment new in shop on prod")
    );
    // Its button was drawn for recording 1: it is refused, and acts on no other.
    let refused = t.dispatch(
        cx,
        "recordings::StarRecordingById",
        json!({"id": 1, "starred": true}),
    );
    assert!(refused.is_err());
    let running = t.dispatch(cx, "recordings::DeleteRecordingById", json!({"id": 9}));
    assert!(running.is_err(), "it is stopped first");
}

// covers UP-114: a recording waiting for a sign-in says so on its row and header, its open gap
// comes first however many came before, and nothing is claimed to run.
#[gpui_kit::test]
async fn a_paused_recording_says_why_everywhere(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let gap = |from_ms, to_ms, reason| Gap {
        from_ms,
        to_ms,
        reason,
    };
    let open = gap(50_000, None, GapReason::SignInNeeded);
    let paused = Uncaptured {
        open_gap: Some(open),
        ..Uncaptured::default()
    };
    let view = open_screen(cx, &t).await;
    let recording = RecordingSummary {
        paused: true,
        uncaptured: paused,
        ..summary(1, "prod", "web", 0, None)
    };
    view.update(cx, |view, cx| view.set_list(Ok(vec![recording]), cx));
    cx.run_until_parked();
    let row = t.label(cx, ("recording-row", 1usize)).unwrap();
    assert!(row.ends_with("paused: sign-in needed"), "{row}");

    view.update(cx, |view, cx| view.open(RecordingId(1), cx));
    let mut contents = minute();
    contents.gaps = (0..5)
        .map(|n| gap(n * 1_000, Some(n * 1_000 + 500), GapReason::Disconnected))
        .chain([open])
        .collect();
    view.update(cx, |view, cx| {
        view.set_stretch(RecordingId(1), Ok(stretch(contents)), cx)
    });
    cx.run_until_parked();
    assert_eq!(
        t.label(cx, "recordings-state").as_deref(),
        Some("Paused: sign-in needed")
    );
    let first = t.label(cx, ("recording-gap", 0usize)).unwrap();
    assert!(first.starts_with("Paused: sign-in needed from "), "{first}");
    assert!(first.ends_with(" to now"), "{first}");
}

// covers UP-114: the sidebar tells a paused recording from one that runs, and the screen offers
// a way to sign in only while this Flint's own recording waits for one. Nothing signs in.
#[gpui_kit::test]
async fn a_paused_recording_shows_in_the_sidebar_and_offers_its_sign_in(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = open_screen(cx, &t).await;
    let recording = summary(1, "kind-alpha", "web", 0, None);
    view.update(cx, |view, cx| {
        view.set_list(Ok(vec![recording.clone()]), cx)
    });
    let runs = |cx: &mut TestAppContext, paused: Option<GapReason>| {
        let paused = paused.map(|reason| Gap {
            from_ms: 1,
            to_ms: None,
            reason,
        });
        t.workspace.update(cx, |ws, cx| {
            ws.pretend_running(
                vec![RunningRecording {
                    id: recording.id,
                    context: recording.context.clone(),
                    server: String::new(),
                    namespace: recording.namespace.clone(),
                    target: recording.target.clone(),
                    object: None,
                    paused,
                }],
                cx,
            )
        });
        cx.run_until_parked();
    };
    runs(cx, None);
    assert_eq!(
        t.label(cx, "open-recordings").as_deref(),
        Some("Recordings (1 running)")
    );
    assert!(t.find(cx, "recording-paused").is_none());
    runs(cx, Some(GapReason::Disconnected));
    assert!(t.find(cx, "recording-paused").is_none());

    runs(cx, Some(GapReason::SignInNeeded));
    assert_eq!(
        t.label(cx, "open-recordings").as_deref(),
        Some("Recordings (1 paused)")
    );
    let text = t.label(cx, "recording-paused").unwrap();
    assert!(
        text.starts_with("Deployment web in shop is paused: nothing is recorded until "),
        "{text}"
    );
    // Not kept watching, so its own card offers no sign-in: it is opened instead.
    assert!(t.find(cx, "recording-open-cluster").is_some());
    assert!(!t.server_was_contacted());
}

// covers UP-114: kept watching, its card's own Sign In Once is offered here, and once that was
// agreed to nothing more is until the next check. Why a sign-in was refused shows only for the
// cluster it was of.
#[gpui_kit::test]
async fn a_paused_recording_offers_its_cards_sign_in_and_no_second_one(cx: &mut TestAppContext) {
    use flint_core::keep_watching::{BackgroundSignIn, KeepWatching};

    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = open_screen(cx, &t).await;
    let recording = summary(1, "kind-beta", "web", 0, None);
    view.update(cx, |view, cx| {
        view.set_list(Ok(vec![recording.clone()]), cx)
    });
    let paused = RunningRecording {
        id: recording.id,
        context: recording.context.clone(),
        server: String::new(),
        namespace: recording.namespace.clone(),
        target: recording.target.clone(),
        object: None,
        paused: Some(Gap {
            from_ms: 1,
            to_ms: None,
            reason: GapReason::SignInNeeded,
        }),
    };
    t.workspace
        .update(cx, |ws, cx| ws.pretend_running(vec![paused], cx));
    keep_watching_beta(
        cx,
        &t,
        plugin_view(KeepWatching::NeedsConfirming, BackgroundSignIn::Off),
    );
    let refused = |cx: &mut TestAppContext, cluster: &str| {
        t.workspace
            .update(cx, |ws, cx| ws.pretend_sign_in_refused(cluster, cx));
        cx.run_until_parked();
        t.label(cx, "recording-sign-in-error")
    };
    assert_eq!(refused(cx, "kind-alpha"), None, "it was of another cluster");
    assert_eq!(refused(cx, "kind-beta").as_deref(), Some("refused"));
    assert!(t.find(cx, "home-sign-in-kind-beta").is_some());
    assert!(t.find(cx, "recording-open-cluster").is_none());

    keep_watching_beta(
        cx,
        &t,
        plugin_view(KeepWatching::Watching, BackgroundSignIn::On),
    );
    cx.run_until_parked();
    assert!(t.find(cx, "home-sign-in-kind-beta").is_none());
    assert!(t.find(cx, "recording-open-cluster").is_none());
    let text = t.label(cx, "recording-paused").unwrap();
    assert!(
        text.ends_with("the recording goes on at its next check."),
        "{text}"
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
        view.set_stretch(RecordingId(3), Ok(stretch(minute())), cx)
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

// covers UP-110: workloads and pods are recorded as their kind; other kinds cannot be.
#[test]
fn workloads_and_pods_record_as_their_kind() {
    use super::detail::Subject;
    use super::workspace::recording::{recorded_kind, target_of};

    assert_eq!(
        target_of("Deployment", "web"),
        Some(RecordingTarget::Workload {
            kind: "Deployment".into(),
            name: "web".into()
        })
    );
    assert_eq!(
        target_of("Pod", "web-1"),
        Some(RecordingTarget::Pod {
            name: "web-1".into()
        })
    );
    for kind in ["StatefulSet", "DaemonSet", "Job"] {
        assert!(target_of(kind, "x").is_some(), "{kind}");
    }
    assert_eq!(target_of("ConfigMap", "x"), None);
    assert_eq!(target_of("deployments", "x"), None, "a kind, not a plural");
    assert_eq!(recorded_kind(Subject::Pod), Some("Pod"));
    assert_eq!(recorded_kind(Subject::Other), None);
}

// covers UP-112: a running recording offers Stop and cannot be deleted; an ended one offers
// Delete, which asks first; Enter keeps it, and confirming deletes it from the store.
#[gpui_kit::test]
async fn deleting_a_recording_asks_first_and_a_running_one_is_stopped_first(
    cx: &mut TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = listed(cx, &t).await;

    view.update(cx, |view, cx| view.open(RecordingId(3), cx));
    cx.run_until_parked();
    assert!(t.find(cx, "recording-stop-3").is_some(), "it runs");
    assert!(
        t.dispatch(cx, "recordings::DeleteSelectedRecording", json!({}))
            .is_err(),
        "a running recording is stopped before it is deleted"
    );
    assert!(
        t.dispatch(cx, "recordings::StopSelectedRecording", json!({}))
            .is_ok()
    );

    view.update(cx, |view, cx| view.open(RecordingId(1), cx));
    cx.run_until_parked();
    assert!(t.find(cx, "recording-stop-1").is_none(), "it has ended");
    assert_eq!(
        t.label(cx, "recording-star-1").as_deref(),
        Some("Star the recording of Deployment web in shop on prod")
    );
    let shown = |cx: &mut TestAppContext| {
        cx.update_window(t.window, |_, window, cx| super::confirm::shown(window, cx))
            .unwrap()
    };
    t.dispatch(cx, "recordings::DeleteSelectedRecording", json!({}))
        .unwrap();
    let dialog = shown(cx).expect("Delete asks first");
    assert_eq!(dialog.title, "Delete the recording of Deployment web?");
    assert_eq!(
        dialog.text,
        "Its logs, events and usage in shop on prod are removed from this computer. This can't \
         be undone."
    );
    assert_eq!(
        (dialog.ok.as_str(), dialog.default_cancel),
        ("Delete", true)
    );
    t.press(cx, "enter");
    assert!(shown(cx).is_none(), "Enter cancels");
    assert_eq!(
        view.read_with(cx, |v, _| v.opened_id()),
        Some(RecordingId(1))
    );

    t.dispatch(cx, "recordings::DeleteSelectedRecording", json!({}))
        .unwrap();
    t.dispatch(cx, "ui::Confirm", json!(null)).unwrap();
    let screen = view.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        let view = screen.read(cx);
        view.opened_id().is_none()
            && matches!(view.recordings(), Load::Ready(listed) if listed.is_empty())
    })
    .await;
    assert!(t.find(cx, "recordings-failed").is_none());
}

// covers UP-112: Star asks the store, and a failure says why instead of passing unseen.
#[gpui_kit::test]
async fn a_failed_star_says_why(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = listed(cx, &t).await;
    view.update(cx, |view, cx| view.open(RecordingId(1), cx));
    cx.run_until_parked();

    // The store holds no recording 1: starring it fails.
    t.dispatch(cx, "recordings::StarSelectedRecording", json!({}))
        .unwrap();
    let window = t.window;
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("recordings-failed").is_some()
    })
    .await;
    let why = t.label(cx, "recordings-failed").unwrap();
    assert!(
        why.starts_with("The recording of Deployment web in shop on prod could not be starred"),
        "{why}"
    );
}

// covers UP-110: the empty screen says how to record, and offers Home's problems and the
// automatic recording settings.
#[gpui_kit::test]
async fn the_empty_screen_says_how_to_record(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let _view = open_screen(cx, &t).await;
    let text = t.label(cx, "recordings-empty").unwrap();
    assert!(text.contains("choose Record"), "{text}");
    assert!(t.find(cx, "recordings-empty-settings").is_some());
    t.click(cx, "recordings-empty-home");
    assert!(
        t.workspace
            .read_with(cx, |ws, _| ws.recordings_view())
            .is_none(),
        "Home replaces the screen"
    );
}

/// A live recording's `count` lines, one a second, read whole: fewer than one read's limit.
fn live_lines(count: i64) -> Stretch {
    let contents = Contents {
        lines: (0..count)
            .map(|i| line(i * 1_000, &format!("line {i}")))
            .collect(),
        events: Vec::new(),
        samples: Vec::new(),
        gaps: Vec::new(),
    };
    let to_ms = count * 1_000;
    let axis = TimeAxis { from_ms: 0, to_ms };
    Stretch {
        span: axis,
        view: None,
        lines: LineUpdate::Replace(LinesRead::first(0, to_ms + 1, contents.lines.clone())),
        timeline: Timeline::new(axis, contents, &[]),
        refresh: true,
    }
}

// covers UP-112: a running recording opens on its newest line however few lines it has, keeps
// up with its end on each refresh, and stays put once scrolled up.
#[gpui_kit::test]
async fn a_running_recording_opens_on_its_newest_lines_and_follows_them(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = listed(cx, &t).await;
    t.dispatch(cx, "recordings::OpenRecording", json!({"id": 3}))
        .unwrap();
    let read = |cx: &mut TestAppContext, count: i64| {
        view.update(cx, |view, cx| {
            view.set_stretch(RecordingId(3), Ok(live_lines(count)), cx)
        });
        cx.run_until_parked();
    };
    let at_end = |cx: &mut TestAppContext| view.read_with(cx, |v, _| v.logs_drawn_at_end());
    let offset = |cx: &mut TestAppContext| view.read_with(cx, |v, _| v.logs_offset()).unwrap();

    read(cx, 300);
    assert_eq!(at_end(cx), Some(true), "opens on its newest line");
    assert!(offset(cx) > 0.0);

    read(cx, 400);
    assert_eq!(at_end(cx), Some(true), "a refresh keeps it at the end");

    // Scrolled as the wheel does: the list moves at the next draw.
    view.update(cx, |view, cx| {
        view.scroll_logs_to(0);
        cx.notify();
    });
    cx.run_until_parked();
    assert_eq!(at_end(cx), Some(false));
    read(cx, 500);
    assert_eq!(at_end(cx), Some(false), "scrolled up, it stays put");
    assert_eq!(offset(cx), 0.0);
}

/// `count` lines, one a second, read whole, with one event at each of `events` milliseconds.
fn lines_with_events(count: i64, events: &[i64]) -> Stretch {
    let contents = Contents {
        lines: (0..count)
            .map(|i| line(i * 1_000, &format!("line {i}")))
            .collect(),
        events: events.iter().map(|at| event(*at, "OOMKilled")).collect(),
        samples: Vec::new(),
        gaps: Vec::new(),
    };
    let axis = TimeAxis {
        from_ms: 0,
        to_ms: count * 1_000,
    };
    Stretch {
        span: axis,
        view: None,
        lines: LineUpdate::Replace(LinesRead::first(0, axis.to_ms + 1, contents.lines.clone())),
        timeline: Timeline::new(axis, contents, &[]),
        refresh: false,
    }
}

// covers UP-112: an event moves the logs so the lines leading up to it show above its line, and
// it and the lines after it show too; at either end of the logs, or when they all fit, the
// event's line is simply in view.
#[gpui_kit::test]
async fn an_event_shows_the_lines_leading_up_to_it_above_its_line(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = listed(cx, &t).await;
    t.click(cx, ("recording-row", 2usize));
    // Events in the middle, at the second line, at the last line and after the last line.
    view.update(cx, |view, cx| {
        let read = lines_with_events(300, &[150_000, 1_000, 299_000, 299_500]);
        view.set_stretch(RecordingId(1), Ok(read), cx)
    });
    cx.run_until_parked();
    let shown = |cx: &mut TestAppContext, event: usize| {
        view.update(cx, |view, cx| view.show_event(event, cx));
        cx.run_until_parked();
        view.read_with(cx, |v, _| {
            (v.moment_line().unwrap(), v.logs_visible_lines().unwrap())
        })
    };
    let events = view.read_with(cx, |v, _| match v.timeline() {
        Some(Load::Ready(timeline)) => timeline.events.clone(),
        _ => panic!("no timeline"),
    });
    let index_of = |at: i64| events.iter().position(|e| e.at_ms == at).unwrap();

    let (line, (first, last)) = shown(cx, index_of(150_000));
    assert_eq!(line, 150);
    assert!(
        first < 150 && 150 < last,
        "lines on both sides: {first}..{last}"
    );
    assert!(150 - first >= 2 && last - 150 >= 2, "{first}..{last}");

    let (line, (first, last)) = shown(cx, index_of(1_000));
    assert_eq!(line, 1);
    assert_eq!(first, 0, "the logs start at their first line");
    assert!(last > 1);

    let (line, (first, last)) = shown(cx, index_of(299_000));
    assert_eq!(line, 299);
    assert!(first < 299 && last == 299, "{first}..{last}");

    // After the last line (still within the recording), the last line is the moment.
    let (line, (first, last)) = shown(cx, index_of(299_500));
    assert_eq!(line, 299);
    assert!(first < 299 && last == 299, "{first}..{last}");
}

// covers UP-112: a log shorter than the view shows whole, the moment's line among it.
#[gpui_kit::test]
async fn an_event_in_logs_shorter_than_the_view_shows_them_all(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = listed(cx, &t).await;
    t.click(cx, ("recording-row", 2usize));
    view.update(cx, |view, cx| {
        view.set_stretch(RecordingId(1), Ok(lines_with_events(3, &[1_000])), cx)
    });
    cx.run_until_parked();
    view.update(cx, |view, cx| view.show_event(0, cx));
    cx.run_until_parked();
    let (moment, (first, last)) = view.read_with(cx, |v, _| {
        (v.moment_line().unwrap(), v.logs_visible_lines().unwrap())
    });
    assert_eq!((moment, first), (1, 0));
    assert!(last >= 2);
}

// covers UP-112: a live refresh keeps the place the reader scrolled to, and the moment's line.
#[gpui_kit::test]
async fn a_refresh_keeps_the_readers_place_and_the_highlighted_line(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = listed(cx, &t).await;
    t.click(cx, ("recording-row", 2usize));
    let read = || lines_with_events(300, &[150_000]);
    view.update(cx, |view, cx| {
        view.set_stretch(RecordingId(1), Ok(read()), cx)
    });
    cx.run_until_parked();
    view.update(cx, |view, cx| view.show_event(0, cx));
    cx.run_until_parked();
    view.update(cx, |view, cx| {
        view.scroll_logs_to(10);
        cx.notify();
    });
    cx.run_until_parked();
    let before = view.read_with(cx, |v, _| v.logs_offset());
    view.update(cx, |view, cx| {
        let mut again = read();
        again.refresh = true;
        view.set_stretch(RecordingId(1), Ok(again), cx)
    });
    cx.run_until_parked();
    assert_eq!(view.read_with(cx, |v, _| v.logs_offset()), before);
    assert_eq!(view.read_with(cx, |v, _| v.moment_line()), Some(150));
}

/// Lines one a second from second `from` up to `to` of a recording 300 seconds long, as a read
/// of that stretch (the whole recording when it spans it), with an event at each of `events`.
fn stretch_of(from: i64, to: i64, events: &[i64], refresh: bool) -> Stretch {
    let axis = TimeAxis {
        from_ms: from * 1_000,
        to_ms: to * 1_000,
    };
    let span = TimeAxis {
        from_ms: 0,
        to_ms: 300_000,
    };
    let contents = Contents {
        lines: (from..to)
            .map(|i| line(i * 1_000, &format!("line {i}")))
            .collect(),
        events: events.iter().map(|at| event(*at, "OOMKilled")).collect(),
        samples: Vec::new(),
        gaps: Vec::new(),
    };
    Stretch {
        span,
        view: (axis != span).then_some(axis),
        lines: LineUpdate::Replace(LinesRead::first(
            axis.from_ms,
            axis.to_ms + 1,
            contents.lines.clone(),
        )),
        timeline: Timeline::new(axis, contents, &[]),
        refresh,
    }
}

/// The screen on the whole of a 300-second recording with an event at 150 s, scrolled to the
/// line of the event and then up to line 10, as a reader would.
async fn scrolled_to_ten(cx: &mut TestAppContext, t: &TestWorkspace) -> Entity<RecordingsView> {
    let view = listed(cx, t).await;
    t.click(cx, ("recording-row", 2usize));
    view.update(cx, |view, cx| {
        view.set_stretch(
            RecordingId(1),
            Ok(stretch_of(0, 300, &[150_000], false)),
            cx,
        )
    });
    cx.run_until_parked();
    view.update(cx, |view, cx| view.show_event(0, cx));
    cx.run_until_parked();
    view.update(cx, |view, cx| {
        view.scroll_logs_to(10);
        cx.notify();
    });
    cx.run_until_parked();
    view
}

// covers UP-112: zoom and pan read another stretch; with the moment still in it, its line is
// centred again, and with the moment out of it the logs do not jump.
#[gpui_kit::test]
async fn zoom_and_pan_centre_the_moment_again_unless_it_left_the_stretch(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = scrolled_to_ten(cx, &t).await;
    let visible = |cx: &mut TestAppContext| {
        view.read_with(cx, |v, _| {
            (v.moment_line(), v.logs_visible_lines().unwrap())
        })
    };

    // Zoomed in: the moment is the 51st line of 100 read.
    view.update(cx, |view, cx| view.zoom(0.5, cx));
    view.update(cx, |view, cx| {
        view.set_stretch(
            RecordingId(1),
            Ok(stretch_of(100, 200, &[150_000], false)),
            cx,
        )
    });
    cx.run_until_parked();
    let (moment, (first, last)) = visible(cx);
    assert_eq!(moment, Some(50));
    assert!(first < 50 && 50 < last, "{first}..{last}");

    // Panned later with the moment still in it, it sits at another row.
    view.update(cx, |view, cx| view.pan(1, cx));
    view.update(cx, |view, cx| {
        view.set_stretch(
            RecordingId(1),
            Ok(stretch_of(130, 230, &[150_000], false)),
            cx,
        )
    });
    cx.run_until_parked();
    let (moment, (first, last)) = visible(cx);
    assert_eq!(moment, Some(20));
    assert!(first < 20 && 20 < last, "{first}..{last}");

    // A stretch without it: no moment, and the place is where it was.
    view.update(cx, |view, cx| {
        view.scroll_logs_to(5);
        cx.notify();
    });
    cx.run_until_parked();
    let before = view.read_with(cx, |v, _| v.logs_offset());
    view.update(cx, |view, cx| view.pan(1, cx));
    view.update(cx, |view, cx| {
        view.set_stretch(
            RecordingId(1),
            Ok(stretch_of(200, 300, &[150_000], false)),
            cx,
        )
    });
    cx.run_until_parked();
    assert_eq!(view.read_with(cx, |v, _| v.moment_line()), None);
    assert_eq!(view.read_with(cx, |v, _| v.logs_offset()), before);
}

// covers UP-112: a live refresh keeps the reader's place also right after a zoom, and when the
// read drops lines in front of it, the same line stays at the top of the view.
#[gpui_kit::test]
async fn a_refresh_after_a_zoom_keeps_the_place_and_the_line_at_the_top(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = scrolled_to_ten(cx, &t).await;
    view.update(cx, |view, cx| view.zoom(0.5, cx));
    view.update(cx, |view, cx| {
        view.set_stretch(
            RecordingId(1),
            Ok(stretch_of(100, 200, &[150_000], false)),
            cx,
        )
    });
    cx.run_until_parked();
    view.update(cx, |view, cx| {
        view.scroll_logs_to(30);
        cx.notify();
    });
    cx.run_until_parked();
    let top = |cx: &mut TestAppContext| {
        view.read_with(cx, |v, _| {
            let (first, _) = v.logs_visible_lines().unwrap();
            v.lines().unwrap()[first].text.clone()
        })
    };
    assert_eq!(top(cx), "line 130");
    let before = view.read_with(cx, |v, _| v.logs_offset());
    view.update(cx, |view, cx| {
        view.set_stretch(
            RecordingId(1),
            Ok(stretch_of(100, 200, &[150_000], true)),
            cx,
        )
    });
    cx.run_until_parked();
    assert_eq!(view.read_with(cx, |v, _| v.logs_offset()), before);
    assert_eq!(view.read_with(cx, |v, _| v.moment_line()), Some(50));

    // The stretch slides on: 20 lines gone in front, 20 new behind.
    view.update(cx, |view, cx| {
        view.set_stretch(
            RecordingId(1),
            Ok(stretch_of(120, 220, &[150_000], true)),
            cx,
        )
    });
    cx.run_until_parked();
    assert_eq!(top(cx), "line 130", "the same line stays at the top");
    assert_eq!(view.read_with(cx, |v, _| v.moment_line()), Some(30));
}

#[test]
fn state_colors_map_live_paused_and_starred() {
    let theme = gpui_kit::component::Theme::default();
    assert_eq!(state_color("Live", &theme), theme.success);
    assert_eq!(state_color("Live · Starred", &theme), theme.success);
    assert_eq!(state_color("Paused", &theme), theme.warning);
    assert_eq!(state_color("Paused · Starred", &theme), theme.warning);
    assert_eq!(state_color("Starred", &theme), theme.muted_foreground);
    assert_eq!(state_color(FULL, &theme), theme.warning);
}

#[gpui_kit::test]
async fn replay_moves_the_logs_to_the_incident(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = listed(cx, &t).await;
    t.dispatch(
        cx,
        "recordings::OpenRecording",
        json!({"id": 1, "at_ms": 40000}),
    )
    .unwrap();
    view.update(cx, |view, cx| {
        view.set_stretch(RecordingId(1), Ok(stretch(minute())), cx)
    });
    assert_eq!(view.read_with(cx, |v, _| v.moment_line()), Some(8));
}

#[test]
fn live_refresh_reads_around_the_selected_moment_even_as_the_window_slides() {
    let old = TimeAxis {
        from_ms: 0,
        to_ms: 100,
    };
    let span = TimeAxis {
        from_ms: 0,
        to_ms: 120,
    };
    let sliding = TimeAxis {
        from_ms: 20,
        to_ms: 120,
    };
    for shown in [span, sliding] {
        assert_eq!(
            line_read(true, Some(old), shown, span, Some(50)),
            LineRead::Around(50)
        );
    }
    assert_eq!(
        line_read(true, Some(old), old, old, Some(50)),
        LineRead::Around(50)
    );
    assert_eq!(
        line_read(true, Some(old), old, span, Some(50)),
        LineRead::Keep
    );
}

#[gpui_kit::test]
async fn a_line_held_back_by_the_window_arrives_once_and_in_time_order(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = listed(cx, &t).await;
    t.dispatch(cx, "recordings::OpenRecording", json!({"id": 3}))
        .unwrap();
    let refresh = |cx: &mut TestAppContext, after, last, lines| {
        let mut read = live_lines(1);
        read.lines = LineUpdate::Tail { after, last, lines };
        view.update(cx, |v, cx| v.set_stretch(RecordingId(3), Ok(read), cx));
        cx.run_until_parked();
    };
    refresh(cx, None, Some(1), vec![line(10, "first")]);
    // Nothing new is inside the window: the cursor stays.
    refresh(cx, Some(1), None, Vec::new());
    // The window reaches both lines, which were stored as A then B.
    refresh(cx, Some(1), Some(3), vec![line(15, "B"), line(30, "A")]);
    refresh(cx, Some(3), None, Vec::new());
    view.read_with(cx, |v, _| {
        let texts: Vec<_> = v.lines().unwrap().iter().map(|l| l.text.as_str()).collect();
        assert_eq!(texts, ["first", "B", "A"]);
    });
}

#[gpui_kit::test]
async fn live_deltas_keep_only_the_newest_page_and_follow_same_time_lines(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = listed(cx, &t).await;
    t.dispatch(cx, "recordings::OpenRecording", json!({"id": 3}))
        .unwrap();
    let n = MAX_READ_ROWS as i64;
    let refresh = |cx: &mut TestAppContext, after, last, lines| {
        let mut read = live_lines(1);
        read.lines = LineUpdate::Tail { after, last, lines };
        view.update(cx, |v, cx| v.set_stretch(RecordingId(3), Ok(read), cx));
        cx.run_until_parked();
    };
    refresh(cx, None, Some(n), vec![line(500, "first"); MAX_READ_ROWS]);
    refresh(cx, Some(n), Some(n + 1), vec![line(500, "next")]);
    refresh(cx, Some(n + 1), Some(n + 2), vec![line(400, "late")]);
    refresh(cx, Some(n + 2), None, Vec::new());
    view.read_with(cx, |v, _| {
        let lines = v.lines().unwrap();
        assert_eq!(lines.len(), MAX_READ_ROWS);
        assert_eq!(lines[0].text, "first");
        assert_eq!(lines.last().unwrap().text, "next");
        assert_eq!(v.logs_drawn_at_end(), Some(true));
    });
}

/// The screen with one recording of `web`, running and starred, that misses `uncaptured`, opened
/// on a minute with neither events nor usage.
async fn opened_with(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
    uncaptured: Uncaptured,
) -> Entity<RecordingsView> {
    let view = open_screen(cx, t).await;
    let recording = RecordingSummary {
        starred: true,
        uncaptured,
        ..summary(1, "prod", "web", 0, None)
    };
    view.update(cx, |view, cx| view.set_list(Ok(vec![recording]), cx));
    cx.run_until_parked();
    view
}

fn open_empty(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
    view: &Entity<RecordingsView>,
    whole_events: bool,
) {
    t.dispatch(cx, "recordings::OpenRecording", json!({"id": 1}))
        .unwrap();
    let mut empty = stretch(minute());
    let whole = ReadWhole {
        events: true,
        usage: false,
    };
    empty.timeline = Timeline::new(axis(), Contents::default(), &[]);
    if whole_events {
        empty.timeline = empty.timeline.read(whole);
    }
    view.update(cx, |view, cx| {
        view.set_stretch(RecordingId(1), Ok(empty), cx)
    });
    cx.run_until_parked();
}

// covers UP-113: a starred recording at its limit is shown full, not live, with what it lost,
// in the list and on its timeline.
#[gpui_kit::test]
async fn a_full_starred_recording_is_not_shown_as_live(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let full = Uncaptured {
        dropped_rows: 1_234,
        full_ms: Some(30_000),
        ..Uncaptured::default()
    };
    let view = opened_with(cx, &t, full).await;
    let row = t.label(cx, ("recording-row", 1usize)).unwrap();
    assert!(
        row.ends_with("full: no longer recording, capture incomplete: 1,234 rows lost"),
        "{row}"
    );
    open_empty(cx, &t, &view, false);
    assert_eq!(t.label(cx, "recordings-state").as_deref(), Some(FULL));
    assert_eq!(
        t.label(cx, "recordings-incomplete").as_deref(),
        Some("Capture incomplete: 1,234 rows lost")
    );
    let note = t.label(cx, ("recording-missing", 0usize)).unwrap();
    assert!(note.starts_with("Full since "), "{note}");
}

// covers UP-112: events and usage the cluster refused are said on their tracks, never as an
// empty stretch.
#[gpui_kit::test]
async fn tracks_that_could_not_be_read_say_so(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let denied = Some(TrackReads {
        read: 0,
        missed: 4,
        last_missed: Some((Missed::Denied, 60_000)),
        missing_since_ms: Some(0),
    });
    let read = Some(TrackReads {
        read: 4,
        missed: 0,
        last_missed: None,
        missing_since_ms: None,
    });
    let missing = Uncaptured {
        events: denied,
        usage: denied,
        ..Uncaptured::default()
    };
    let view = opened_with(cx, &t, missing).await;
    open_empty(cx, &t, &view, false);
    assert_eq!(
        t.label(cx, "recording-selected-event").as_deref(),
        Some("Events could not be read: access denied")
    );
    for track in ["recording-cpu", "recording-memory"] {
        assert_eq!(
            t.label(cx, track).as_deref(),
            Some("Usage could not be read: access denied")
        );
    }
    assert!(t.label(cx, "recordings-incomplete").is_none());

    let read = Uncaptured {
        events: read,
        ..Uncaptured::default()
    };
    let view = opened_with(cx, &t, read).await;
    open_empty(cx, &t, &view, true);
    assert_eq!(
        t.label(cx, "recording-selected-event").as_deref(),
        Some(NO_EVENTS)
    );
}

// covers UP-111: a failing workload automatic recording left out is named above the list, with
// why and a Record that asks the core, which refuses one it no longer tells.
#[gpui_kit::test]
async fn a_failing_workload_not_recorded_is_named_with_record(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = open_screen(cx, &t).await;
    assert!(t.label(cx, "recordings-auto-summary").is_none());
    let auto = AutoRecordings {
        in_use: 4,
        unrecorded: vec![Unrecorded {
            cluster: "kind-alpha".into(),
            definition: 1,
            namespace: "shop".into(),
            target: RecordingTarget::Workload {
                kind: "Deployment".into(),
                name: "web".into(),
            },
            why: NotRecorded::AllInUse,
        }],
    };
    view.update(cx, |view, cx| view.set_auto(auto, cx));
    cx.run_until_parked();
    assert_eq!(
        t.label(cx, "recordings-auto-summary").as_deref(),
        Some("4 of 4 automatic recordings in use; 1 failing workload not recorded")
    );
    let named = t.label(cx, ("recordings-not-recorded", 0usize)).unwrap();
    assert!(named.starts_with("Deployment web in shop on "), "{named}");
    assert!(named.contains("all 4 automatic recordings"), "{named}");

    t.click(cx, "recordings-record-0");
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        let refused = workspace.read(cx).action_error();
        refused.is_some_and(|why| why.contains("Can't record Deployment web in shop"))
    })
    .await;
    view.update(cx, |view, cx| view.set_auto(AutoRecordings::default(), cx));
    cx.run_until_parked();
    assert!(t.label(cx, "recordings-auto-summary").is_none());
}

#[gpui_kit::test]
async fn probe_the_filters_by_keyboard(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = listed(cx, &t).await;
    let mut seen = Vec::new();
    let mut note = |cx: &mut TestAppContext, what: &str| {
        let on_screen = cx
            .update_window(t.window, |_, window, cx| {
                view.read(cx).focus_handle().is_focused(window)
            })
            .unwrap();
        let focused = cx
            .update_window(t.window, |_, window, cx| format!("{:?}", window.focused(cx)))
            .unwrap();
        let v = view.read_with(cx, |v, _| (v.cursor_recording(), v.opened_id()));
        seen.push(format!("{what}: screen {on_screen} {focused} {v:?}"));
    };
    note(cx, "start");
    for key in ["/", "tab", "enter", "tab", "enter", "down", "enter"] {
        t.press(cx, key);
        note(cx, key);
    }
    panic!("PROBE {seen:#?}");
}
