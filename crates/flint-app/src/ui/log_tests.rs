//! View tests for a log tab, in a headless GPUI window (`#[gpui_kit::test]`). Snapshots are fed
//! by hand; the first scan of a search runs through a real core's `search_logs`.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use flint_core::logs::LogBuffer;
use flint_core::{
    CoreConfig, CoreHandle, LineSelection, LineSource, LogLine, LogSnapshot, LogState, LogSubject,
    LogTarget, PodSet, PodSetStatus, Settings, StreamStatus, WorkloadKind, WorkloadTarget,
};
use gpui_kit::component::WindowExt as _;
use gpui_kit::test::{TestAppContextExt as _, TestWindowExt as _};
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Bounds, Context, Entity, InteractiveElement as _,
    IntoElement, Modifiers, ParentElement as _, Point, Render, ScrollDelta, Styled as _,
    TestAppContext, Window, WindowBounds, WindowOptions, div, point, px, size,
};

use super::{LogRequest, LogView};
use crate::ui::dock::{DockItem, TabStatus};
use crate::ui::registry::{self, Close, SaveLines, SaveScope};

const WAIT: Duration = Duration::from_secs(10);

fn core() -> (CoreHandle, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let core = CoreHandle::start(CoreConfig {
        config_dir: dir.path().to_owned(),
        settings: Settings::default(),
        settings_error: None,
        kubeconfig_base: Vec::new(),
        home: None,
        watch_files: false,
        watch_timing: Default::default(),
    })
    .unwrap();
    (core, dir)
}

fn request() -> LogRequest {
    LogRequest {
        cluster: "test".into(),
        subject: LogSubject::Pod(LogTarget {
            namespace: "demo".into(),
            pod: "web-1".into(),
            container: Some("app".into()),
        }),
        previous: false,
    }
}

/// The logs of Deployment `web`, every pod and container.
fn workload_request() -> LogRequest {
    LogRequest {
        cluster: "test".into(),
        subject: LogSubject::Workload(WorkloadTarget {
            namespace: "demo".into(),
            pods: PodSet::Workload {
                kind: WorkloadKind::Deployment,
                name: "web".into(),
            },
            container: None,
        }),
        previous: false,
    }
}

/// Lines as a session's buffer holds them, and snapshots of it.
struct Feed {
    buffer: LogBuffer,
    version: u64,
}

impl Feed {
    fn new(limit: usize) -> Self {
        Feed {
            buffer: LogBuffer::new(limit),
            version: 0,
        }
    }

    /// Adds lines `from..to`, each `2024-05-01T12:00:00Z line N`, with an error every fifth.
    fn push(&mut self, from: u64, to: u64) -> &mut Self {
        for n in from..to {
            let text = if n % 5 == 4 {
                format!("2024-05-01T12:00:00Z ERROR line {n}")
            } else {
                format!("2024-05-01T12:00:00Z line {n}")
            };
            self.buffer.push(LogLine::parse(&text, false));
        }
        self
    }

    fn snapshot(&mut self, state: LogState, paused: bool, held_back: u64) -> Arc<LogSnapshot> {
        self.version += 1;
        Arc::new(LogSnapshot {
            lines: self.buffer.view(),
            state,
            paused,
            held_back,
            version: self.version,
            pods: None,
            follow_notice: None,
            trimmed: false,
        })
    }

    fn streaming(&mut self) -> Arc<LogSnapshot> {
        self.snapshot(LogState::Streaming, false, 0)
    }
}

/// A log tab alone in a window, focused, reading snapshots only from the test.
fn open(cx: &mut TestAppContext, core: CoreHandle) -> (AnyWindowHandle, Entity<LogView>) {
    open_request(cx, core, request())
}

fn open_request(
    cx: &mut TestAppContext,
    core: CoreHandle,
    request: LogRequest,
) -> (AnyWindowHandle, Entity<LogView>) {
    open_sized(cx, core, request, 1000.)
}

/// A log tab alone in a window `width` wide.
fn open_sized(
    cx: &mut TestAppContext,
    core: CoreHandle,
    request: LogRequest,
    width: f32,
) -> (AnyWindowHandle, Entity<LogView>) {
    open_in(cx, core, request, width, 400.)
}

fn open_in(
    cx: &mut TestAppContext,
    core: CoreHandle,
    request: LogRequest,
    width: f32,
    height: f32,
) -> (AnyWindowHandle, Entity<LogView>) {
    cx.executor().allow_parking();
    cx.update(|cx| {
        gpui_kit::init(cx);
        registry::init(cx);
    });
    cx.update(|cx| {
        let (window, view) = gpui_kit::open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: Point::default(),
                    size: size(px(width), px(height)),
                })),
                ..Default::default()
            },
            cx,
            |window, cx| {
                cx.new(|cx| {
                    let mut view = LogView::new(core, request, window, cx);
                    view.stop_streaming();
                    // Timestamps in UTC, whatever the machine's time zone.
                    view.tz = jiff::tz::TimeZone::UTC;
                    view
                })
            },
        )
        .unwrap();
        window
            .update(cx, |_, window, cx| {
                let focus = view.read(cx).focus.clone();
                window.focus(&focus, cx);
            })
            .unwrap();
        (window, view)
    })
}

fn feed(cx: &mut TestAppContext, view: &Entity<LogView>, snapshot: Arc<LogSnapshot>) {
    view.update(cx, |view, cx| view.set_snapshot(snapshot, cx));
}

/// Draws one frame of `window`.
fn draw(cx: &mut TestAppContext, window: AnyWindowHandle) {
    cx.update_window(window, |_, window, cx| window.render_frame(cx))
        .unwrap();
}

fn line_id(id: u64) -> (&'static str, usize) {
    ("log-line", id as usize)
}

fn press(cx: &mut TestAppContext, window: AnyWindowHandle, key: &str) {
    cx.update_window(window, |_, window, cx| window.press(key, cx))
        .unwrap();
    cx.run_until_parked();
}

// covers UP-40, UP-42: a tab that gave lines back to the shared memory budget says so, so a
// short history is not taken for a quiet pod (#254).
#[gpui_kit::test]
async fn a_trimmed_tab_says_older_lines_were_dropped(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, view) = open(cx, core);
    let mut lines = Feed::new(3);
    feed(cx, &view, lines.push(0, 3).streaming());
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find(line_id(2)).is_some()
    })
    .await;
    assert!(
        cx.update_window(window, |_, window, _| window
            .try_find("log-trimmed")
            .is_none())
            .unwrap()
    );
    assert!(!view.read_with(cx, |v, _| v.view_state().trimmed));

    feed(cx, &view, lines.push(3, 1237).streaming());
    let expected = "1,234 older lines dropped; oldest kept: 12:00:00";
    cx.wait_for(window, WAIT, |window, _| {
        window
            .try_find("log-trimmed")
            .is_some_and(|notice| notice.label() == Some(expected))
    })
    .await;
    run(cx, window, "logs::SaveLogs", serde_json::Value::Null);
    cx.wait_for(window, WAIT, |window, _| {
        window
            .try_find("save-logs-description")
            .is_some_and(|dialog| dialog.label().is_some_and(|text| text.contains(expected)))
    })
    .await;
}

// A tab shown during a trim never draws a line below the cutoff, and a snapshot queued before the
// trim does not bring those lines back.
#[gpui_kit::test]
async fn a_trim_cutoff_keeps_removed_rows_off_the_first_frame(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, view) = open(cx, core);
    let mut lines = Feed::new(50);
    let older = lines.push(0, 6).streaming();
    feed(cx, &view, older.clone());
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find(line_id(2)).is_some()
    })
    .await;

    view.update(cx, |view, _| view.set_trim_cutoff(3));
    draw(cx, window);
    let drawn = |cx: &mut TestAppContext, id| {
        cx.update_window(window, |_, window, _| {
            window.try_find(line_id(id)).is_some()
        })
        .unwrap()
    };
    assert!(!drawn(cx, 2), "a line below the cutoff was drawn");
    assert!(drawn(cx, 3));

    feed(cx, &view, older);
    draw(cx, window);
    assert_eq!(view.read_with(cx, |v, _| v.snapshot().lines.first_id()), 3);
    assert!(
        view.read_with(cx, |v, _| v.snapshot().trimmed),
        "it says lines were dropped"
    );
    assert!(!drawn(cx, 2), "a queued snapshot brought a line back");
    assert!(drawn(cx, 3));

    // A snapshot entirely below the cutoff shows no line, and stays as it is on the next frame.
    view.update(cx, |view, _| view.set_trim_cutoff(100));
    draw(cx, window);
    let empty = view.read_with(cx, |v, _| v.snapshot().clone());
    assert!(empty.lines.is_empty());
    draw(cx, window);
    assert!(view.read_with(cx, |v, _| Arc::ptr_eq(v.snapshot(), &empty)));
}

// covers UP-42: an ended tab whose every line the budget dropped says so; one that never had a
// line does not.
#[gpui_kit::test]
async fn an_ended_tab_says_when_all_its_lines_were_dropped(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, view) = open(cx, core);
    let ended = |trimmed, version| {
        Arc::new(LogSnapshot {
            lines: Default::default(),
            state: LogState::Ended {
                hop: Default::default(),
                error: None,
                pod_deleted: false,
            },
            paused: false,
            held_back: 0,
            version,
            pods: None,
            follow_notice: None,
            trimmed,
        })
    };
    feed(cx, &view, ended(false, 1_000));
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("log-empty").is_some()
    })
    .await;
    let detail = |cx: &mut TestAppContext| {
        cx.update_window(window, |_, window, _| {
            window.try_find("log-empty-detail").is_some()
        })
        .unwrap()
    };
    assert!(!detail(cx), "no lines were ever dropped");
    feed(cx, &view, ended(true, 1_001));
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("log-empty-detail").is_some()
    })
    .await;
}

// covers UP-40: the tab shows the session's state and its lines, and keeps the list in step
// with the ring buffer as lines arrive and are evicted.
#[gpui_kit::test]
async fn a_log_tab_shows_its_state_and_follows_the_buffer(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, view) = open(cx, core);
    let status = |cx: &mut TestAppContext| view.read_with(cx, |v, _| v.tab_status());
    // Fed by hand: the real session (on no cluster) may already have ended.
    let mut lines = Feed::new(50);
    feed(cx, &view, lines.snapshot(LogState::Connecting, false, 0));
    assert_eq!(status(cx), TabStatus::Starting);
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("log-empty").is_some()
    })
    .await;

    feed(cx, &view, lines.push(0, 3).streaming());
    cx.wait_for(window, WAIT, |window, _| {
        (0..3).all(|id| window.try_find(line_id(id)).is_some())
            && window.try_find("log-empty").is_none()
    })
    .await;
    assert_eq!(status(cx), TabStatus::Live);
    assert_eq!(
        view.read_with(cx, |v, _| v.tab_title()),
        "web-1 · app".to_owned()
    );

    // Following a chatty pod: 80 more lines into a 50-line buffer evict the oldest; the list
    // keeps one item per line, and the newest line is on screen.
    feed(cx, &view, lines.push(3, 83).streaming());
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find(line_id(82)).is_some()
    })
    .await;
    view.read_with(cx, |v, _| {
        assert_eq!(v.list.item_count(), v.snapshot.lines.len());
        assert_eq!(v.snapshot.lines.first_id(), 33);
        assert!(v.list.is_following_tail());
    });

    // Reconnecting and ended states, with the error shown over the kept lines.
    feed(
        cx,
        &view,
        lines.snapshot(
            LogState::Reconnecting {
                hop: Default::default(),
                error: Some("unexpected EOF".into()),
                attempt: 2,
                back_off: false,
            },
            false,
            0,
        ),
    );
    assert_eq!(status(cx), TabStatus::Retrying);
    feed(
        cx,
        &view,
        lines.snapshot(
            LogState::Ended {
                hop: Default::default(),
                error: Some("container not found".into()),
                pod_deleted: false,
            },
            false,
            0,
        ),
    );
    assert_eq!(status(cx), TabStatus::Failed);
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("log-ended").is_some()
    })
    .await;
    assert_eq!(view.read_with(cx, |v, _| v.list.item_count()), 50);

    // A pod deleted after its log was read is an ordinary end: no failure, no error notice.
    feed(
        cx,
        &view,
        lines.snapshot(
            LogState::Ended {
                hop: Default::default(),
                error: None,
                pod_deleted: true,
            },
            false,
            0,
        ),
    );
    assert_eq!(status(cx), TabStatus::Ended);
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("log-ended").is_none()
    })
    .await;
    assert_eq!(view.read_with(cx, |v, _| v.list.item_count()), 50);
}

// covers UP-40: Space pauses and resumes following, the toolbar counts the lines held back,
// and scrolling up stops following until Jump to Newest Line.
#[gpui_kit::test]
async fn pause_holds_lines_back_and_scrolling_up_stops_following(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, view) = open(cx, core);
    let mut lines = Feed::new(1000);
    feed(cx, &view, lines.push(0, 200).streaming());
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find(line_id(199)).is_some()
    })
    .await;

    press(cx, window, "space");
    view.read_with(cx, |v, _| {
        assert!(v.is_paused() && v.session.is_paused());
    });
    // The core keeps the lines shown and counts the ones that arrive meanwhile.
    feed(cx, &view, lines.snapshot(LogState::Streaming, true, 42));
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("log-paused").is_some()
    })
    .await;
    press(cx, window, "space");
    view.read_with(cx, |v, _| assert!(!v.is_paused() && !v.session.is_paused()));
    feed(cx, &view, lines.push(200, 242).streaming());
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("log-paused").is_none() && window.try_find(line_id(241)).is_some()
    })
    .await;

    // Scrolling up stops following: new lines arrive below, out of view.
    cx.update_window(window, |_, window, cx| {
        window.scroll(
            line_id(241),
            ScrollDelta::Pixels(point(px(0.), px(2000.))),
            cx,
        )
    })
    .unwrap();
    cx.run_until_parked();
    assert!(!view.read_with(cx, |v, _| v.list.is_following_tail()));
    feed(cx, &view, lines.push(242, 250).streaming());
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("log-jump").is_some()
    })
    .await;
    cx.update_window(window, |_, window, cx| {
        assert!(window.try_find(line_id(249)).is_none());
        window.click("log-jump", cx);
    })
    .unwrap();
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find(line_id(249)).is_some() && window.try_find("log-jump").is_none()
    })
    .await;
    assert!(view.read_with(cx, |v, _| v.list.is_following_tail()));

    // Home goes to the oldest line and stops following; End follows again and resumes a pause.
    press(cx, window, "home");
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find(line_id(0)).is_some()
    })
    .await;
    assert!(!view.read_with(cx, |v, _| v.list.is_following_tail()));
    press(cx, window, "space");
    press(cx, window, "end");
    view.read_with(cx, |v, _| {
        assert!(v.list.is_following_tail());
        assert!(!v.is_paused() && !v.session.is_paused());
    });
}

// covers UP-40, UP-43: the search highlights matches, counts them, keeps matching new lines,
// and Cmd-G / Shift-Cmd-G / Enter move between them.
#[gpui_kit::test]
async fn search_highlights_counts_and_moves_between_matches(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, view) = open(cx, core);
    let mut lines = Feed::new(1000);
    feed(cx, &view, lines.push(0, 20).streaming());
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find(line_id(19)).is_some()
    })
    .await;

    press(cx, window, "secondary-f");
    cx.update_window(window, |_, window, cx| window.input("error", cx))
        .unwrap();
    cx.wait_for(window, WAIT, |window, cx| {
        let v = view.read(cx);
        !v.searching && v.search.count() == 4 && window.try_find("log-matches").is_some()
    })
    .await;
    // Error lines are 4, 9, 14 and 19; their text is highlighted where it matches.
    view.read_with(cx, |v, _| {
        assert_eq!(
            v.search.matches().iter().copied().collect::<Vec<_>>(),
            [4, 9, 14, 19]
        );
        let line = v.snapshot.lines.get(9).unwrap();
        let shown = crate::ui::log_model::shown_line(line, v.line_view(), &v.query, None);
        assert_eq!(&shown.text[shown.matches[0].clone()], "ERROR");
        assert_eq!(line.severity, flint_core::Severity::Error);
    });

    // Enter in the field goes to the first match; Cmd-G and Shift-Cmd-G move from there.
    press(cx, window, "enter");
    assert_eq!(view.read_with(cx, |v, _| v.current_match), Some(4));
    let focus = view.read_with(cx, |v, _| v.focus.clone());
    cx.update_window(window, |_, window, cx| window.focus(&focus, cx))
        .unwrap();
    press(cx, window, "secondary-g");
    press(cx, window, "secondary-g");
    assert_eq!(view.read_with(cx, |v, _| v.current_match), Some(14));
    press(cx, window, "secondary-shift-g");
    assert_eq!(view.read_with(cx, |v, _| v.current_match), Some(9));
    assert_eq!(
        view.read_with(cx, |v, _| crate::ui::log_model::match_text(
            &v.search,
            v.current_match
        )),
        "2 of 4"
    );

    // Following keeps matching new lines, without a new scan, by the time they are drawn.
    feed(cx, &view, lines.push(20, 30).streaming());
    draw(cx, window);
    assert_eq!(
        view.read_with(cx, |v, _| (v.searching, v.search.count())),
        (false, 6)
    );
    // Wrapping around: next from the last match is the first.
    view.update(cx, |v, _| v.current_match = Some(29));
    press(cx, window, "secondary-g");
    assert_eq!(view.read_with(cx, |v, _| v.current_match), Some(4));
}

// covers UP-44: a click selects a line, Shift-click and Shift-arrows extend it, following pauses
// while selecting, Cmd-C copies the lines as shown, and Esc clears and resumes.
#[gpui_kit::test]
async fn selecting_pauses_and_copies_the_lines_as_shown(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, view) = open(cx, core);
    let mut lines = Feed::new(1000);
    feed(cx, &view, lines.push(0, 10).streaming());
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find(line_id(9)).is_some()
    })
    .await;

    cx.update_window(window, |_, window, cx| window.click(line_id(2), cx))
        .unwrap();
    cx.run_until_parked();
    view.read_with(cx, |v, _| {
        assert_eq!(v.selection, Some(LineSelection::line(2)));
        assert!(v.session.is_paused(), "selecting pauses following");
    });
    cx.update_window(window, |_, window, cx| {
        window.click_with_modifiers(line_id(4), Modifiers::shift(), cx)
    })
    .unwrap();
    cx.run_until_parked();
    press(cx, window, "shift-down");
    assert_eq!(
        view.read_with(cx, |v, _| v.selection),
        Some(LineSelection::new(2, 5))
    );
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("log-selection").is_some()
    })
    .await;

    press(cx, window, "secondary-c");
    let copied = cx.read_from_clipboard().and_then(|c| c.text()).unwrap();
    assert_eq!(copied, "line 2\nline 3\nERROR line 4\nline 5");
    // With timestamps shown, they are copied too.
    press(cx, window, "t");
    press(cx, window, "secondary-c");
    let copied = cx.read_from_clipboard().and_then(|c| c.text()).unwrap();
    assert!(
        copied.starts_with("2024-05-01T12:00:00Z line 2\n"),
        "{copied}"
    );

    // Lines arriving meanwhile do not move the selection.
    feed(
        cx,
        &view,
        lines.push(10, 12).snapshot(LogState::Streaming, true, 2),
    );
    assert_eq!(
        view.read_with(cx, |v, _| v.selection),
        Some(LineSelection::new(2, 5))
    );
    // End follows again with the lines still selected; selecting more pauses again.
    press(cx, window, "end");
    view.read_with(cx, |v, _| {
        assert!(v.selection.is_some() && !v.session.is_paused());
    });
    press(cx, window, "shift-up");
    assert!(
        view.read_with(cx, |v, _| v.session.is_paused()),
        "selecting after a resume pauses again"
    );
    press(cx, window, "escape");
    view.read_with(cx, |v, _| {
        assert_eq!(v.selection, None);
        assert!(!v.session.is_paused(), "clearing the selection resumes");
    });

    // Up and Down with nothing selected start at the newest line; Cmd-A selects all.
    press(cx, window, "up");
    assert_eq!(
        view.read_with(cx, |v, _| v.selection),
        Some(LineSelection::line(11))
    );
    press(cx, window, "up");
    assert_eq!(
        view.read_with(cx, |v, _| v.selection),
        Some(LineSelection::line(10))
    );
    press(cx, window, "secondary-a");
    assert_eq!(
        view.read_with(cx, |v, _| v.selection),
        Some(LineSelection::new(0, 11))
    );
}

// covers UP-43: timestamps and wrapping are view toggles; the session is not reopened.
#[gpui_kit::test]
async fn timestamps_and_wrap_toggle_without_reloading(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, view) = open(cx, core);
    let mut lines = Feed::new(100);
    feed(cx, &view, lines.push(0, 5).streaming());
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find(line_id(4)).is_some()
    })
    .await;
    let shown = |cx: &mut TestAppContext| {
        view.read_with(cx, |v, _| {
            let line = v.snapshot.lines.get(4).unwrap();
            crate::ui::log_model::shown_line(line, v.line_view(), &v.query, None).text
        })
    };
    assert_eq!(shown(cx), "ERROR line 4");
    cx.update_window(window, |_, window, cx| window.click("log-timestamps", cx))
        .unwrap();
    cx.run_until_parked();
    assert_eq!(shown(cx), "12:00:00.000 ERROR line 4");
    press(cx, window, "w");
    view.read_with(cx, |v, _| {
        assert!(v.wrap && v.timestamps);
        // The same session, with the same lines.
        assert_eq!(v.request(), &request());
        assert_eq!(v.snapshot().lines.len(), 5);
        assert_eq!(v.snapshot().version, 1);
    });
    press(cx, window, "t");
    assert_eq!(shown(cx), "ERROR line 4");
}

// covers UP-46 (#75): save writes the chosen lines as shown, not redacted, where the user
// picked in the save dialog.
#[gpui_kit::test]
async fn save_writes_matches_as_shown_to_the_chosen_file(cx: &mut TestAppContext) {
    let (core, dir) = core();
    let (window, view) = open(cx, core);
    let mut lines = Feed::new(100);
    feed(cx, &view, lines.push(0, 10).streaming());
    view.update(cx, |v, cx| v.set_query("error".into(), cx));
    cx.wait_for(window, WAIT, |_, cx| {
        let v = view.read(cx);
        !v.searching && v.search.count() == 2
    })
    .await;

    // With nothing selected, saving the selection asks nothing.
    view.read_with(cx, |v, _| {
        assert!(v.check_save(SaveScope::Selection).is_err());
        assert!(v.check_save(SaveScope::Matches).is_ok());
    });
    cx.update_window(window, |_, window, cx| {
        registry::dispatch(
            "logs::SaveLines",
            serde_json::json!({"lines": "selection"}),
            window,
            cx,
        )
    })
    .unwrap()
    .unwrap();
    cx.run_until_parked();
    assert!(!cx.did_prompt_for_new_path());

    cx.update_window(window, |_, window, cx| {
        window.dispatch_action(
            Box::new(SaveLines {
                lines: SaveScope::Matches,
                timestamps: Some(true),
            }),
            cx,
        )
    })
    .unwrap();
    cx.run_until_parked();
    // First a confirmation that says the file is not redacted; the save dialog only after it.
    assert!(!cx.did_prompt_for_new_path());
    cx.wait_for(window, WAIT, |window, cx| window.has_active_dialog(cx))
        .await;
    cx.update_window(window, |_, window, cx| {
        registry::dispatch("ui::Confirm", serde_json::Value::Null, window, cx)
    })
    .unwrap()
    .unwrap();
    cx.run_until_parked();
    assert!(cx.did_prompt_for_new_path());
    let path = dir.path().join("matches.log");
    let chosen = path.clone();
    cx.simulate_new_path_selection(move |_| Some(chosen));
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("log-note").is_some()
    })
    .await;
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "2024-05-01T12:00:00Z ERROR line 4\n2024-05-01T12:00:00Z ERROR line 9\n"
    );
    let note = view.read_with(cx, |v, _| v.note.clone().unwrap().text);
    assert!(
        note.contains("not redacted") && note.contains("2 lines"),
        "{note}"
    );
}

/// Asks to save every line and confirms, so the file picker is open.
async fn save_up_to_the_picker(cx: &mut TestAppContext, window: AnyWindowHandle) {
    cx.update_window(window, |_, window, cx| {
        window.dispatch_action(
            Box::new(SaveLines {
                lines: SaveScope::All,
                timestamps: None,
            }),
            cx,
        )
    })
    .unwrap();
    cx.wait_for(window, WAIT, |window, cx| window.has_active_dialog(cx))
        .await;
    cx.update_window(window, |_, window, cx| {
        registry::dispatch("ui::Confirm", serde_json::Value::Null, window, cx)
    })
    .unwrap()
    .unwrap();
    cx.run_until_parked();
    assert!(cx.did_prompt_for_new_path());
}

// covers UP-46: cancelling the file picker replaces an earlier save's note and ends the save.
#[gpui_kit::test]
async fn a_cancelled_picker_leaves_no_stale_success(cx: &mut TestAppContext) {
    let (core, dir) = core();
    let (window, view) = open(cx, core);
    let mut lines = Feed::new(100);
    feed(cx, &view, lines.push(0, 3).streaming());

    save_up_to_the_picker(cx, window).await;
    let path = dir.path().join("first.log");
    cx.simulate_new_path_selection(move |_| Some(path));
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("log-note").is_some()
    })
    .await;

    save_up_to_the_picker(cx, window).await;
    cx.simulate_new_path_selection(|_| None);
    cx.run_until_parked();

    let note = view.read_with(cx, |v, _| v.note.clone().unwrap().text);
    assert_eq!(note, "Save cancelled.");
    cx.update(|cx| {
        let slots = cx.default_global::<super::save::SaveSlots>();
        let held: Vec<_> = (0..super::save::MAX_SAVES).map(|_| slots.take()).collect();
        assert!(held.iter().all(Option::is_some), "the save ended");
    });
}

// covers UP-46: a save past the cap is refused with a reason, and asks nothing.
#[gpui_kit::test]
async fn a_save_past_the_cap_is_refused(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, view) = open(cx, core);
    let mut lines = Feed::new(100);
    feed(cx, &view, lines.push(0, 3).streaming());
    let _running: Vec<_> = cx.update(|cx| {
        let slots = cx.default_global::<super::save::SaveSlots>();
        (0..super::save::MAX_SAVES).map(|_| slots.take()).collect()
    });

    cx.update_window(window, |_, window, cx| {
        window.dispatch_action(
            Box::new(SaveLines {
                lines: SaveScope::All,
                timestamps: None,
            }),
            cx,
        )
    })
    .unwrap();
    cx.run_until_parked();

    cx.update_window(window, |_, window, cx| {
        assert!(!window.has_active_dialog(cx));
    })
    .unwrap();
    let note = view.read_with(cx, |v, _| v.note.clone().unwrap().text);
    assert!(note.contains("still running"), "{note}");
}

// covers UP-46: a save that fails after its tab closed is still reported, in the window.
#[gpui_kit::test]
async fn a_failed_save_of_a_closed_tab_is_reported(cx: &mut TestAppContext) {
    let (core_a, _dir_a) = core();
    let (core_b, _dir_b) = core();
    let (window, _view) = open(cx, core_a);
    let closed = cx
        .update_window(window, |_, window, cx| {
            cx.new(|cx| {
                let mut view = LogView::new(core_b, request(), window, cx);
                view.stop_streaming();
                view
            })
            .downgrade()
        })
        .unwrap();
    cx.run_until_parked();
    assert!(closed.upgrade().is_none());

    let mut app = cx.to_async();
    LogView::finish_save(&closed, window, Err("disk full".to_owned()), &mut app);
    cx.run_until_parked();

    let shown = cx
        .update_window(window, |_, window, cx| window.notifications(cx).len())
        .unwrap();
    assert_eq!(shown, 1);
}

// covers UP-45: a workload tab prefixes each line with its pod and container (a view toggle,
// copied as shown) and counts the workload's streams in the toolbar.
#[gpui_kit::test]
async fn a_workload_tab_shows_sources_and_stream_counts(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, view) = open_request(cx, core, workload_request());
    assert_eq!(
        view.read_with(cx, |v, _| v.tab_title()),
        "Deployment/web".to_owned()
    );
    let mut buffer = LogBuffer::new(100);
    for (pod, text) in [
        ("web-1", "GET /a"),
        ("web-2", "ERROR boom"),
        ("web-1", "GET /b"),
    ] {
        let mut line = LogLine::parse(&format!("2024-05-01T12:00:00Z {text}"), false);
        line.source = Some(Arc::new(LineSource::new(pod, "app")));
        buffer.push(line);
    }
    let stream = |pod: &str, state| {
        StreamStatus::new(
            Arc::new(LineSource::new(pod, "app")),
            format!("uid-{pod}"),
            state,
        )
    };
    let pods = PodSetStatus {
        selector: Some("app=web".into()),
        pods: 2,
        streams: vec![
            stream("web-1", LogState::Streaming),
            stream("web-2", LogState::Streaming),
        ],
        max_streams: 50,
        ..Default::default()
    };
    feed(
        cx,
        &view,
        Arc::new(LogSnapshot {
            lines: buffer.view(),
            state: LogState::Streaming,
            paused: false,
            held_back: 0,
            version: 1,
            pods: Some(Arc::new(pods)),
            follow_notice: None,
            trimmed: false,
        }),
    );
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("log-streams").is_some()
            && window.try_find("log-sources").is_some()
            && window.try_find(line_id(2)).is_some()
    })
    .await;

    press(cx, window, "secondary-a");
    press(cx, window, "secondary-c");
    let copied = cx.read_from_clipboard().and_then(|c| c.text()).unwrap();
    assert_eq!(
        copied,
        "[web-1/app] GET /a\n[web-2/app] ERROR boom\n[web-1/app] GET /b"
    );
    // P hides the prefix without reloading; copy follows what is shown.
    press(cx, window, "p");
    press(cx, window, "secondary-c");
    let copied = cx.read_from_clipboard().and_then(|c| c.text()).unwrap();
    assert_eq!(copied, "GET /a\nERROR boom\nGET /b");

    // With the prefix shown, the search finds a pod's lines by its name.
    press(cx, window, "p");
    view.update(cx, |v, cx| v.set_query("web-2".into(), cx));
    cx.wait_for(window, WAIT, |_, cx| {
        let v = view.read(cx);
        !v.searching && v.search.count() == 1
    })
    .await;
}

// covers UP-40: moving to a match far below the lines on screen shows it, though the rows in
// between were never drawn (so the list has not measured them).
#[gpui_kit::test]
async fn a_far_match_is_scrolled_into_view(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, view) = open(cx, core);
    let mut buffer = LogBuffer::new(5000);
    for n in 0..3000 {
        let text = if n == 2500 {
            "needle here".to_owned()
        } else {
            format!("line {n}")
        };
        buffer.push(LogLine::parse(&text, false));
    }
    feed(
        cx,
        &view,
        Arc::new(LogSnapshot {
            lines: buffer.view(),
            state: LogState::Streaming,
            paused: false,
            held_back: 0,
            version: 1,
            pods: None,
            follow_notice: None,
            trimmed: false,
        }),
    );
    press(cx, window, "home");
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find(line_id(0)).is_some()
    })
    .await;
    view.update(cx, |v, cx| v.set_query("needle".into(), cx));
    cx.wait_for(window, WAIT, |_, cx| {
        let v = view.read(cx);
        !v.searching && v.search.count() == 1
    })
    .await;
    press(cx, window, "secondary-g");
    assert_eq!(view.read_with(cx, |v, _| v.current_match), Some(2500));
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find(line_id(2500)).is_some_and(|line| {
            let y = f32::from(line.bounds().origin.y);
            (0. ..400.).contains(&y)
        })
    })
    .await;
}

// covers UP-46: in a narrow dock, with a search and a pause showing, Save moves into the "⋯"
// menu, which stays on screen; Save Matching Lines and Save Selected Lines also have keys and
// palette entries.
#[gpui_kit::test]
async fn a_narrow_toolbar_keeps_save_reachable(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, view) = open_sized(cx, core, request(), 420.);
    let mut lines = Feed::new(100);
    feed(
        cx,
        &view,
        lines.push(0, 10).snapshot(LogState::Streaming, true, 7),
    );
    view.update(cx, |v, cx| {
        v.user_paused = true;
        v.set_query("error".into(), cx);
    });
    cx.wait_for(window, WAIT, |window, cx| {
        !view.read(cx).searching
            && window.try_find("log-next-match").is_some()
            && window.try_find("log-more").is_some_and(|save| {
                let b = save.bounds();
                f32::from(b.origin.x + b.size.width) <= 420. && f32::from(b.size.width) > 0.
            })
    })
    .await;
    for name in ["logs::SaveMatchingLines", "logs::SaveSelectedLines"] {
        let spec = registry::find(name).unwrap();
        assert!(!spec.keys.is_empty(), "{name} has a key");
    }
    press(cx, window, "secondary-shift-s");
    cx.wait_for(window, WAIT, |window, cx| window.has_active_dialog(cx))
        .await;
}

/// A log tab inside a host that, like the workspace, closes the detail pane on Esc, so a test
/// sees whether Esc in the tab falls through to it.
struct Host {
    log: Entity<LogView>,
    closed: Rc<Cell<u32>>,
}

impl Render for Host {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let closed = self.closed.clone();
        div()
            .key_context(registry::WORKSPACE)
            .on_action(move |_: &Close, _, _| closed.set(closed.get() + 1))
            .size_full()
            .child(self.log.clone())
    }
}

// covers UP-40, UP-43: in the search field, the first Esc clears the search and the second
// returns focus to the lines; in the lines, Esc clears the selection and otherwise does
// nothing, never closing the detail pane behind the tab.
#[gpui_kit::test]
async fn esc_clears_the_search_then_leaves_it_and_never_closes_the_detail(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    cx.executor().allow_parking();
    cx.update(|cx| {
        gpui_kit::init(cx);
        registry::init(cx);
    });
    let closed = Rc::new(Cell::new(0));
    let (window, view) = cx.update(|cx| {
        let closed = closed.clone();
        let mut log = None;
        let window = gpui_kit::open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: Point::default(),
                    size: size(px(1000.), px(400.)),
                })),
                ..Default::default()
            },
            cx,
            |window, cx| {
                let view = cx.new(|cx| {
                    let mut view = LogView::new(core, request(), window, cx);
                    view.stop_streaming();
                    view
                });
                log = Some(view.clone());
                cx.new(|_| Host { log: view, closed })
            },
        )
        .unwrap()
        .0;
        (window, log.unwrap())
    });
    let mut lines = Feed::new(100);
    feed(cx, &view, lines.push(0, 10).streaming());
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find(line_id(9)).is_some()
    })
    .await;
    let focus = view.read_with(cx, |v, _| v.focus.clone());
    cx.update_window(window, |_, window, cx| window.focus(&focus, cx))
        .unwrap();
    let log_focused = |cx: &mut TestAppContext| {
        cx.update_window(window, |_, window, _| focus.is_focused(window))
            .unwrap()
    };
    cx.update_window(window, |_, window, cx| window.click(line_id(2), cx))
        .unwrap();
    cx.run_until_parked();
    assert!(view.read_with(cx, |v, _| v.selection.is_some()));
    press(cx, window, "escape");
    assert!(view.read_with(cx, |v, _| v.selection.is_none()));
    press(cx, window, "escape");
    assert_eq!(
        closed.get(),
        0,
        "Esc in the lines never closes the detail pane"
    );
    assert!(log_focused(cx));

    // In the search field: the first Esc clears the search, the next goes back to the lines.
    press(cx, window, "secondary-f");
    cx.update_window(window, |_, window, cx| window.input("line", cx))
        .unwrap();
    cx.wait_for(window, WAIT, |_, cx| {
        let v = view.read(cx);
        !v.searching && v.search.count() == 10
    })
    .await;
    press(cx, window, "escape");
    view.read_with(cx, |v, cx| {
        assert!(v.query.text.is_empty(), "the first Esc clears the search");
        assert!(v.search_input.read(cx).value().is_empty());
    });
    assert!(!log_focused(cx), "the field keeps focus");
    press(cx, window, "escape");
    assert!(log_focused(cx), "the second Esc returns to the lines");
    assert_eq!(closed.get(), 0);
}

// covers UP-40, UP-44: at 1280 and 760 points wide (and the dock widths of those windows),
// with a workload's counts, a search, a selection pause and a scroll away from the newest
// line, the toolbar stays one row with every control on screen, and only one notice strip
// shows: a copy replaces the selection hint, and times out.
#[gpui_kit::test]
async fn the_toolbar_is_one_row_and_notices_replace_each_other(cx: &mut TestAppContext) {
    for width in [1280., 980., 860., 760., 470.] {
        let (core, _dir) = core();
        let (window, view) = open_sized(cx, core, workload_request(), width);
        let mut buffer = LogBuffer::new(1000);
        for n in 0..200 {
            let pod = ["api-79db669d5-cd27k", "api-79db669d5-6zn94"][n % 2];
            let mut line = LogLine::parse(&format!("2024-05-01T12:00:00Z GET /{n}"), false);
            line.source = Some(Arc::new(LineSource::new(pod, "api")));
            buffer.push(line);
        }
        let stream = |pod: &str| {
            StreamStatus::new(
                Arc::new(LineSource::new(pod, "api")),
                format!("uid-{pod}"),
                LogState::Streaming,
            )
        };
        let pods = PodSetStatus {
            selector: Some("app=api".into()),
            pods: 2,
            streams: vec![stream("api-79db669d5-cd27k"), stream("api-79db669d5-6zn94")],
            max_streams: 50,
            ..Default::default()
        };
        feed(
            cx,
            &view,
            Arc::new(LogSnapshot {
                lines: buffer.view(),
                state: LogState::Streaming,
                paused: true,
                held_back: 53,
                version: 1,
                pods: Some(Arc::new(pods)),
                follow_notice: None,
                trimmed: false,
            }),
        );
        view.update(cx, |v, cx| v.set_query("GET".into(), cx));
        cx.wait_for(window, WAIT, |window, cx| {
            !view.read(cx).searching && window.try_find(line_id(199)).is_some()
        })
        .await;
        cx.update_window(window, |_, window, cx| window.click(line_id(199), cx))
            .unwrap();
        cx.run_until_parked();
        press(cx, window, "home");
        press(cx, window, "secondary-c");
        let fit = crate::ui::log_model::toolbar_fit(Some(width));
        let controls = if fit.toggles { "log-save" } else { "log-more" };
        cx.wait_for(window, WAIT, |window, _| {
            window.try_find("log-not-following").is_some()
                && window.try_find("log-paused").is_some()
                && window.try_find(controls).is_some()
        })
        .await;
        cx.update_window(window, |_, window, _| {
            let toolbar = window.find("log-toolbar").bounds();
            assert_eq!(
                f32::from(toolbar.size.height),
                crate::ui::workspace::HEADER_HEIGHT,
                "one row at {width}"
            );
            let right = window.find("log-controls").bounds();
            assert!(
                f32::from(right.origin.x + right.size.width) <= width,
                "the controls fit at {width}: {right:?}"
            );
            let control = window.find(controls).bounds();
            assert!(f32::from(control.origin.x + control.size.width) <= width);
            assert!(
                f32::from(control.origin.y) < f32::from(toolbar.origin.y + toolbar.size.height)
            );
            for id in ["log-wrap", "log-errors-only", "log-save"] {
                assert_eq!(window.try_find(id).is_some(), fit.pinned, "{id} at {width}");
            }
            for id in [
                "log-timestamps",
                "log-regex",
                "log-matching-only",
                "log-range",
            ] {
                assert_eq!(
                    window.try_find(id).is_some(),
                    fit.toggles,
                    "{id} at {width}"
                );
            }
            assert_eq!(
                window.try_find("log-more").is_some(),
                !fit.toggles,
                "log-more at {width}"
            );
            let state = window.find("log-state").bounds();
            assert!(
                f32::from(state.size.width) >= 40.,
                "the status keeps a slot at {width}"
            );
            // One strip: the copy's note, not also the selection hint.
            assert!(window.try_find("log-note").is_some(), "{width}");
            assert!(window.try_find("log-selection").is_none(), "{width}");
        })
        .unwrap();
        // The note times out; the selection hint comes back in its place.
        cx.executor().advance_clock(super::NOTE_TIMEOUT);
        cx.wait_for(window, WAIT, |window, _| {
            window.try_find("log-note").is_none() && window.try_find("log-selection").is_some()
        })
        .await;
        cx.update_window(window, |_, window, _| window.remove_window())
            .unwrap();
        cx.run_until_parked();
    }
}

// covers UP-48: around the width where every toggle is drawn, a workload tab with Errors Only,
// Matching and a count of lines with no level keeps every control on the one row.
#[gpui_kit::test]
async fn a_filtered_toolbar_keeps_its_buttons_on_screen(cx: &mut TestAppContext) {
    for width in [980., 1000., 1040.] {
        let (core, _dir) = core();
        let (window, view) = open_sized(cx, core, workload_request(), width);
        let mut lines = Feed::new(100_000);
        feed(cx, &view, lines.push(0, 20_000).streaming());
        view.update(cx, |v, cx| v.set_query("line".into(), cx));
        run(
            cx,
            window,
            "logs::ToggleMatchingOnly",
            serde_json::Value::Null,
        );
        run(
            cx,
            window,
            "logs::ChooseLogLevels",
            serde_json::json!({"levels": "Errors Only"}),
        );
        cx.wait_for(window, WAIT, |window, cx| {
            let v = view.read(cx);
            !v.searching && !v.filter_pending() && window.try_find("log-next-match").is_some()
        })
        .await;
        let state = view.read_with(cx, |v, _| v.view_state());
        assert_eq!(state.filter.without_level, 16_000);
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let toolbar = window.find("log-toolbar").bounds();
            assert_eq!(
                f32::from(toolbar.size.height),
                crate::ui::workspace::HEADER_HEIGHT,
                "one row at {width}"
            );
            for id in [
                "log-search",
                "log-prev-match",
                "log-next-match",
                "log-regex",
                "log-matching-only",
                "log-context",
                "log-errors-only",
                "log-save",
                "log-range",
            ] {
                let b = window.find(id).bounds();
                assert!(
                    f32::from(b.size.width) > 0. && f32::from(b.origin.x + b.size.width) <= width,
                    "{id} fits at {width}: {b:?}"
                );
            }
            window.remove_window();
        })
        .unwrap();
        cx.run_until_parked();
    }
}

// #1340: at a common dock width of 860 px, Wrap, Errors and Save stay pinned on the toolbar,
// the overflow menu lists only the collapsed controls, and an active filter shows a chip.
#[gpui_kit::test]
async fn narrow_toolbar_at_860_keeps_pinned_toggles_and_shows_filter_chip(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, view) = open_sized(cx, core, request(), 860.);
    let mut buffer = LogBuffer::new(100);
    buffer.push(LogLine::parse("2024-05-01T12:00:00Z INFO ready", false));
    buffer.push(LogLine::parse("2024-05-01T12:00:01Z ERROR boom", false));
    feed(
        cx,
        &view,
        Arc::new(LogSnapshot {
            lines: buffer.view(),
            state: LogState::Streaming,
            paused: false,
            held_back: 0,
            version: 1,
            pods: None,
            follow_notice: None,
            trimmed: false,
        }),
    );
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("log-wrap").is_some()
            && window.try_find("log-errors-only").is_some()
            && window.try_find("log-save").is_some()
            && window.try_find("log-more").is_some()
    })
    .await;
    cx.update_window(window, |_, window, _| {
        let toolbar = window.find("log-toolbar").bounds();
        assert_eq!(
            f32::from(toolbar.size.height),
            crate::ui::workspace::HEADER_HEIGHT
        );
        for id in ["log-wrap", "log-errors-only", "log-save", "log-more"] {
            let b = window.find(id).bounds();
            assert!(
                f32::from(b.origin.x + b.size.width) <= 860. && f32::from(b.size.width) > 0.,
                "{id} fits at 860 px: {b:?}"
            );
        }
        for id in [
            "log-timestamps",
            "log-regex",
            "log-matching-only",
            "log-range",
            "log-filter-chip",
        ] {
            assert!(window.try_find(id).is_none(), "{id} should not be shown");
        }
    })
    .unwrap();

    // The "⋯" menu holds the collapsed toggles without duplicating Wrap, Errors or Save.
    cx.update_window(window, |_, window, cx| window.click("log-more", cx))
        .unwrap();
    let entries = menu_entries(cx, window);
    assert!(entries.iter().any(|e| e == "Timestamps"), "{entries:?}");
    assert!(entries.iter().any(|e| e == "Regex Search"), "{entries:?}");
    assert!(
        entries.iter().any(|e| e == "Matching Lines Only"),
        "{entries:?}"
    );
    assert!(!entries.iter().any(|e| e == "Wrap Lines"), "{entries:?}");
    assert!(!entries.iter().any(|e| e == "Errors Only"), "{entries:?}");
    assert!(
        !entries.iter().any(|e| e.starts_with("Save ")),
        "{entries:?}"
    );
    press(cx, window, "escape");

    // Activating filters surfaces a chip naming them while keeping the toolbar one row.
    view.update(cx, |v, cx| v.set_query("boom".into(), cx));
    run(cx, window, "logs::ToggleLogRegex", serde_json::Value::Null);
    run(
        cx,
        window,
        "logs::ToggleMatchingOnly",
        serde_json::Value::Null,
    );
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("log-filter-chip").is_some()
    })
    .await;
    cx.update_window(window, |_, window, _| {
        let chip = window.find("log-filter-chip");
        assert_eq!(chip.label(), Some("Regex · Matching"));
        let b = chip.bounds();
        assert!(f32::from(b.origin.x + b.size.width) <= 860. && f32::from(b.size.width) > 0.);
        let toolbar = window.find("log-toolbar").bounds();
        assert_eq!(
            f32::from(toolbar.size.height),
            crate::ui::workspace::HEADER_HEIGHT
        );
    })
    .unwrap();

    // Clearing the filters hides the chip again.
    run(cx, window, "logs::ToggleLogRegex", serde_json::Value::Null);
    run(
        cx,
        window,
        "logs::ToggleMatchingOnly",
        serde_json::Value::Null,
    );
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("log-filter-chip").is_none()
    })
    .await;
}

// covers UP-40: once the stream has ended, Pause and "Paused" go and every line held back
// shows; following state stays said beside Jump.
#[gpui_kit::test]
async fn an_ended_stream_has_no_pause(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, view) = open(cx, core);
    let mut lines = Feed::new(100);
    feed(
        cx,
        &view,
        lines.push(0, 10).snapshot(LogState::Streaming, true, 4),
    );
    press(cx, window, "space");
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("log-paused").is_some() && window.try_find("log-pause").is_some()
    })
    .await;
    feed(
        cx,
        &view,
        lines.push(10, 14).snapshot(
            LogState::Ended {
                hop: Default::default(),
                error: None,
                pod_deleted: false,
            },
            false,
            0,
        ),
    );
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("log-paused").is_none() && window.try_find("log-pause").is_none()
    })
    .await;
    view.read_with(cx, |v, _| {
        assert!(
            !v.is_paused() && !v.session.is_paused(),
            "nothing held back"
        );
        assert!(!v.can_pause());
    });
}

// covers #271: at the dock's least height, a log that failed before any line still lets the
// expanded error be reached: the empty state scrolls.
#[gpui_kit::test]
async fn an_expanded_error_stays_reachable_at_the_least_dock_height(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, view) = open_in(cx, core, request(), 470., 90.);
    let mut lines = Feed::new(100);
    let said = format!(
        "Forbidden: pods is forbidden: User \"demo-viewer\" cannot get resource \"pods\" in API \
         group \"\" in the namespace \"demo\"{}",
        " and more words that make this message long".repeat(8)
    );
    feed(
        cx,
        &view,
        lines.snapshot(
            LogState::Ended {
                hop: Default::default(),
                error: Some(said.clone()),
                pod_deleted: false,
            },
            false,
            0,
        ),
    );
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("log-toggle-details").is_some()
    })
    .await;
    cx.update_window(window, |_, _, cx| {
        view.update(cx, |v, cx| v.toggle_error_details(cx))
    })
    .unwrap();
    draw(cx, window);
    cx.update_window(window, |_, window, cx| {
        window.scroll(
            "log-empty",
            ScrollDelta::Pixels(point(px(0.), px(-2000.))),
            cx,
        )
    })
    .unwrap();
    draw(cx, window);
    cx.update_window(window, |_, window, _| {
        let pane = window.find("log-empty").bounds();
        let detail = window.find("log-ended-detail").bounds();
        assert!(
            detail.bottom() <= pane.bottom() + px(1.),
            "the end of the error is reachable: {detail:?} in {pane:?}"
        );
    })
    .unwrap();
    assert!(drawn_texts(cx, window).iter().any(|t| t.contains(&said)));
}

// covers UP-40 and #271: a 403 offers Copy error and expandable details. A previous
// instance whose log could not be read can still be reconnected.
#[gpui_kit::test]
async fn errors_offer_reconnect_when_it_can_help(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, view) = open_sized(cx, core.clone(), request(), 470.);
    let mut lines = Feed::new(100);
    let forbidden = "Forbidden: pods is forbidden: User \"demo-viewer\" cannot get resource \"pods\" \
                     in API group \"\" in the namespace \"demo\"";
    feed(
        cx,
        &view,
        lines.push(0, 5).snapshot(
            LogState::Ended {
                hop: Default::default(),
                error: Some(forbidden.into()),
                pod_deleted: false,
            },
            false,
            0,
        ),
    );
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("log-ended").is_some()
    })
    .await;
    cx.update_window(window, |_, window, cx| {
        assert!(window.try_find("log-copy-error").is_some());
        assert!(window.try_find("log-reconnect").is_none());
        assert!(window.try_find("log-ended-detail").is_none());
        assert_eq!(
            window.find("log-toggle-details").label(),
            Some("Show details")
        );
        view.update(cx, |v, cx| v.toggle_error_details(cx));
    })
    .unwrap();
    draw(cx, window);
    cx.update_window(window, |_, window, _| {
        let detail = window.find("log-ended-detail").bounds();
        assert!(f32::from(detail.size.width) <= 470.);
        assert!(f32::from(detail.size.height) > 18., "wrapped: {detail:?}");
    })
    .unwrap();
    let status = view.read_with(cx, |v, _| {
        crate::ui::log_model::state_text(&v.snapshot.state, true).text
    });
    assert_eq!(status, "Ended · no permission");
    assert!(!view.read_with(cx, |v, _| v.can_restart()));

    let previous = LogRequest {
        previous: true,
        ..request()
    };
    let (window, view) = open_sized(cx, core, previous, 760.);
    let mut empty = Feed::new(100);
    feed(
        cx,
        &view,
        empty.snapshot(
            LogState::Ended {
                hop: Default::default(),
                error: Some(format!(
                    "{}: unable to retrieve container logs for containerd://c54f",
                    flint_core::logs::PREVIOUS_NOT_AVAILABLE
                )),
                pod_deleted: false,
            },
            false,
            0,
        ),
    );
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("log-reconnect").is_some()
            && window.try_find("log-toggle-details").is_some()
    })
    .await;
    assert!(view.read_with(cx, |v, _| v.has_ended() && v.can_restart()));
    assert!(
        cx.update_window(window, |_, window, _| window
            .try_find("log-retry")
            .is_none())
            .unwrap(),
        "one way to read the logs again: Reconnect"
    );
}

// covers UP-43: shown timestamps are one width, so the text lines up; the current match is
// drawn unlike the other matches.
#[gpui_kit::test]
async fn timestamps_line_up_and_the_current_match_stands_out(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, view) = open(cx, core);
    let mut buffer = LogBuffer::new(100);
    for text in [
        "2024-05-01T12:00:00Z a",
        "2024-05-01T12:00:00.5Z b",
        "2024-05-01T12:00:00.123456789Z c",
        "no timestamp d",
    ] {
        buffer.push(LogLine::parse(text, false));
    }
    feed(
        cx,
        &view,
        Arc::new(LogSnapshot {
            lines: buffer.view(),
            state: LogState::Streaming,
            paused: false,
            held_back: 0,
            version: 1,
            pods: None,
            follow_notice: None,
            trimmed: false,
        }),
    );
    press(cx, window, "t");
    cx.wait_for(window, WAIT, |window, _| {
        (0..4usize).all(|id| window.try_find(("log-time", id)).is_some())
    })
    .await;
    cx.update_window(window, |_, window, _| {
        let widths: Vec<f32> = (0..4usize)
            .map(|id| f32::from(window.find(("log-time", id)).bounds().size.width))
            .collect();
        assert!(
            widths.iter().all(|w| (w - widths[0]).abs() < 0.5),
            "{widths:?}"
        );
    })
    .unwrap();
    cx.update(|cx| {
        let theme = gpui_kit::component::ActiveTheme::theme(cx).clone();
        let color = theme.info;
        let current = LogView::highlight(crate::ui::log_model::Part::Match, true, color, &theme);
        let other = LogView::highlight(crate::ui::log_model::Part::Match, false, color, &theme);
        assert_ne!(current.background_color, other.background_color);
        assert!(current.font_weight.is_some() && current.underline.is_some());
    });
}

/// The entries of the open popup menu.
fn menu_entries(cx: &mut TestAppContext, window: AnyWindowHandle) -> Vec<String> {
    cx.run_until_parked();
    cx.update_window(window, |_, window, _| {
        let menu = window.within("popup-menu");
        (0usize..)
            .map_while(|ix| menu.try_find(ix))
            .map(|item| item.label().unwrap_or_default().to_owned())
            .collect()
    })
    .unwrap()
}

// covers UP-40: a pod that cannot start says why, with no attempt counter, and the tab list says
// what the tab says.
#[gpui_kit::test]
async fn a_waiting_tab_says_why_and_the_list_says_the_same(cx: &mut TestAppContext) {
    use flint_core::logs::ContainerWait;

    let waiting = |wait| LogState::Waiting { wait };
    let cases = [
        (
            waiting(ContainerWait::Unscheduled),
            "Pod isn't scheduled yet",
            TabStatus::Retrying,
        ),
        (
            waiting(ContainerWait::NotStarted(Some("ImagePullBackOff".into()))),
            "Container hasn't started: ImagePullBackOff",
            TabStatus::Retrying,
        ),
        (
            waiting(ContainerWait::NotStarted(None)),
            "Container hasn't started",
            TabStatus::Retrying,
        ),
        (
            LogState::Reconnecting {
                hop: Default::default(),
                error: None,
                attempt: 4,
                back_off: true,
            },
            crate::ui::log_model::BACK_OFF,
            TabStatus::Retrying,
        ),
        (
            LogState::Ended {
                hop: Default::default(),
                error: Some("Forbidden: pods \"web\" is forbidden".into()),
                pod_deleted: false,
            },
            "Ended · no permission",
            TabStatus::Failed,
        ),
    ];
    let (core, _dir) = core();
    let (window, view) = open(cx, core);
    let mut lines = Feed::new(100);
    for (state, text, status) in cases {
        feed(cx, &view, lines.snapshot(state, false, 0));
        draw(cx, window);
        view.read_with(cx, |v, _| {
            assert_eq!(v.status_state().1, text);
            assert_eq!(v.tab_status(), status);
            assert_eq!(v.tab_status_text(), text);
            let listed = crate::ui::dock_model::list_label(
                Some("Logs"),
                "web",
                1,
                "dev",
                &v.tab_status_text(),
            );
            assert_eq!(listed, format!("Logs: web — dev · {text}"));
        });
    }
}

// covers UP-40: a long status (a crash loop's back-off, a reconnect's error) is cut inside its
// slot, with an ellipsis, rather than clipped by the slot's edge.
#[gpui_kit::test]
async fn a_long_status_is_cut_inside_its_slot(cx: &mut TestAppContext) {
    for state in [
        LogState::Reconnecting {
            hop: Default::default(),
            error: None,
            attempt: 4,
            back_off: true,
        },
        LogState::Reconnecting {
            hop: Default::default(),
            error: Some("the log stream broke: an unexpected and long reason".into()),
            attempt: 12,
            back_off: false,
        },
    ] {
        let (core, _dir) = core();
        let (window, view) = open_sized(cx, core, request(), 470.);
        let mut lines = Feed::new(100);
        feed(cx, &view, lines.push(0, 10).snapshot(state, true, 53));
        view.update(cx, |v, _| v.user_paused = true);
        cx.wait_for(window, WAIT, |window, _| {
            window.try_find("log-paused").is_some() && window.try_find("log-state-text").is_some()
        })
        .await;
        cx.update_window(window, |_, window, _| {
            let slot = window.find("log-state").bounds();
            let text = window.find("log-state-text").bounds();
            assert!(
                text.origin.x + text.size.width <= slot.origin.x + slot.size.width + px(0.5),
                "the status text fits its slot: {text:?} in {slot:?}"
            );
            let paused = window.find("log-paused").bounds();
            assert!(f32::from(paused.size.width) > 0.);
        })
        .unwrap();
        cx.update_window(window, |_, window, _| window.remove_window())
            .unwrap();
        cx.run_until_parked();
    }
}

// covers UP-46: in a very narrow tab, "⋯" is the last control to go: it stays on screen and
// holds Save. "Not following" is said only while a followed stream runs.
#[gpui_kit::test]
async fn the_overflow_menu_stays_reachable_and_holds_save(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, view) = open_sized(cx, core, workload_request(), 320.);
    let mut buffer = LogBuffer::new(1000);
    for n in 0..100 {
        let mut line = LogLine::parse(&format!("2024-05-01T12:00:00Z GET /{n}"), false);
        line.source = Some(Arc::new(LineSource::new("api-79db669d5-cd27k", "api")));
        buffer.push(line);
    }
    let snapshot = |state| {
        Arc::new(LogSnapshot {
            lines: buffer.view(),
            state,
            paused: false,
            held_back: 0,
            version: 1,
            pods: None,
            follow_notice: None,
            trimmed: false,
        })
    };
    feed(cx, &view, snapshot(LogState::Streaming));
    view.update(cx, |v, cx| v.set_query("GET".into(), cx));
    cx.wait_for(window, WAIT, |window, cx| {
        !view.read(cx).searching && window.try_find(line_id(99)).is_some()
    })
    .await;
    press(cx, window, "home");
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("log-not-following").is_some() && window.try_find("log-more").is_some()
    })
    .await;
    cx.update_window(window, |_, window, _| {
        // "⋯" and the search's arrows (among the controls when narrow) are all on screen.
        for id in ["log-more", "log-prev-match", "log-next-match"] {
            let b = window.find(id).bounds();
            assert!(
                f32::from(b.origin.x + b.size.width) <= 320. && f32::from(b.size.width) > 0.,
                "{id} on screen: {b:?}"
            );
        }
        let main = window.find("log-main").bounds();
        let next = window.find("log-next-match").bounds();
        assert!(
            next.origin.x >= main.origin.x + main.size.width,
            "not cut with the rest"
        );
    })
    .unwrap();
    cx.update_window(window, |_, window, cx| window.click("log-more", cx))
        .unwrap();
    let entries = menu_entries(cx, window);
    assert!(
        entries.iter().any(|e| e == "Save All Lines…"),
        "{entries:?}"
    );
    press(cx, window, "escape");

    // An ended stream has nothing to follow.
    feed(
        cx,
        &view,
        snapshot(LogState::Ended {
            hop: Default::default(),
            error: None,
            pod_deleted: false,
        }),
    );
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("log-not-following").is_none() && window.try_find("log-jump").is_some()
    })
    .await;
}

// covers UP-43: with timestamps shown, a dated separator starts the lines and each new day;
// the toggle's tooltip names the zone.
#[gpui_kit::test]
async fn a_dated_separator_starts_each_day(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, view) = open(cx, core);
    let mut buffer = LogBuffer::new(100);
    for text in [
        "2026-11-19T23:59:58Z a",
        "2026-11-19T23:59:59Z b",
        "2026-11-20T00:00:00Z c",
    ] {
        buffer.push(LogLine::parse(text, false));
    }
    feed(
        cx,
        &view,
        Arc::new(LogSnapshot {
            lines: buffer.view(),
            state: LogState::Streaming,
            paused: false,
            held_back: 0,
            version: 1,
            pods: None,
            follow_notice: None,
            trimmed: false,
        }),
    );
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find(line_id(2)).is_some()
    })
    .await;
    assert!(
        cx.update_window(window, |_, window, _| window
            .try_find(("log-day", 0usize))
            .is_none())
            .unwrap(),
        "no dates without timestamps"
    );
    press(cx, window, "t");
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find(("log-day", 0usize)).is_some()
            && window.try_find(("log-day", 2usize)).is_some()
    })
    .await;
    cx.update_window(window, |_, window, _| {
        assert!(window.try_find(("log-day", 1usize)).is_none());
        // The separator sits above its line.
        let day = window.find(("log-day", 2usize)).bounds();
        let line = window.find(line_id(2)).bounds();
        assert!(day.origin.y < line.origin.y);
    })
    .unwrap();
    assert!(view.read_with(cx, |v, _| !v.tz_name.is_empty()));
}

/// The tab's part of the automation state, and where focus is in it.
fn state(cx: &mut TestAppContext, view: &Entity<LogView>) -> serde_json::Value {
    view.read_with(cx, |v, _| {
        let (status, text) = v.status_state();
        serde_json::json!({
            "status": status,
            "status_text": text,
            "tab": v.view_state(),
        })
    })
}

fn focus_in(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    view: &Entity<LogView>,
) -> Option<crate::ui::view_state::Focus> {
    cx.update_window(window, |_, window, cx| view.read(cx).focus_in(window, cx))
        .unwrap()
}

// covers UP-40, UP-43, UP-44: the automation state reports what the tab shows: its status in
// plain words, its line count and newest lines with their severity, held-back lines, following,
// the toggles, the search and its current match, the selection, and where focus is.
#[gpui_kit::test]
async fn the_state_reports_lines_toggles_search_and_selection(cx: &mut TestAppContext) {
    use crate::ui::view_state::{Focus, LogTabState};
    use serde_json::json;

    let (core, _dir) = core();
    let (window, view) = open(cx, core);
    let mut lines = Feed::new(1000);
    feed(cx, &view, lines.snapshot(LogState::Connecting, false, 0));
    let s = state(cx, &view);
    assert_eq!(s["status"], json!({"state": "connecting"}));
    assert_eq!(s["tab"]["lines"], 0);
    assert_eq!(s["tab"]["last_lines"], json!([]));

    feed(cx, &view, lines.push(0, 20).streaming());
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find(line_id(19)).is_some()
    })
    .await;
    let s = state(cx, &view);
    assert_eq!(s["status"], json!({"state": "streaming"}));
    assert_eq!(s["status_text"], "Streaming");
    let tab = &s["tab"];
    assert_eq!(tab["lines"], 20);
    assert_eq!(
        (&tab["follows"], &tab["following"]),
        (&json!(true), &json!(true))
    );
    assert_eq!(
        (&tab["timestamps"], &tab["wrap"], &tab["sources"]),
        (&json!(false), &json!(false), &json!(false))
    );
    assert_eq!(tab["last_lines"].as_array().unwrap().len(), 20);
    assert_eq!(
        tab["last_lines"][19],
        json!({"id": 19, "text": "ERROR line 19", "severity": "error", "source": null})
    );
    assert_eq!(focus_in(cx, window, &view), Some(Focus::Log));

    // The search: its query, matches and current match, with focus in its field.
    press(cx, window, "secondary-f");
    assert_eq!(focus_in(cx, window, &view), Some(Focus::LogSearch));
    cx.update_window(window, |_, window, cx| window.input("error", cx))
        .unwrap();
    cx.wait_for(window, WAIT, |_, cx| {
        let v = view.read(cx);
        !v.searching && v.search.count() == 4
    })
    .await;
    press(cx, window, "enter");
    assert_eq!(
        state(cx, &view)["tab"]["search"],
        json!({"query": "error", "matches": 4, "current": 1, "searching": false})
    );

    // Toggles.
    let focus = view.read_with(cx, |v, _| v.focus.clone());
    cx.update_window(window, |_, window, cx| window.focus(&focus, cx))
        .unwrap();
    press(cx, window, "t");
    press(cx, window, "w");
    let tab = state(cx, &view)["tab"].clone();
    assert_eq!(
        (&tab["timestamps"], &tab["wrap"]),
        (&json!(true), &json!(true))
    );

    // A selection pauses; lines that arrive meanwhile are held back.
    cx.update_window(window, |_, window, cx| window.click(line_id(2), cx))
        .unwrap();
    cx.run_until_parked();
    cx.update_window(window, |_, window, cx| {
        window.click_with_modifiers(line_id(4), Modifiers::shift(), cx)
    })
    .unwrap();
    cx.run_until_parked();
    feed(cx, &view, lines.snapshot(LogState::Streaming, true, 3));
    let tab = state(cx, &view)["tab"].clone();
    assert_eq!(tab["selection"], json!({"first": 2, "last": 4, "lines": 3}));
    assert_eq!(
        (&tab["paused"], &tab["held_back"]),
        (&json!(true), &json!(3))
    );
    press(cx, window, "escape");
    assert_eq!(state(cx, &view)["tab"]["selection"], json!(null));

    // Only the newest lines go out.
    feed(cx, &view, lines.push(20, 120).streaming());
    let tab = state(cx, &view)["tab"].clone();
    assert_eq!(tab["lines"], 120);
    let last = tab["last_lines"].as_array().unwrap();
    assert_eq!(last.len(), LogTabState::LINE_LIMIT);
    assert_eq!(last[0]["id"], 70);
    assert_eq!(last[LogTabState::LINE_LIMIT - 1]["id"], 119);

    // An error, in plain words.
    feed(
        cx,
        &view,
        lines.snapshot(
            LogState::Ended {
                hop: Default::default(),
                error: Some("Forbidden: pods \"web-1\" is forbidden".into()),
                pod_deleted: false,
            },
            false,
            0,
        ),
    );
    let s = state(cx, &view);
    assert_eq!(
        s["status"],
        json!({"state": "failed", "reason": "You don't have permission to read this pod's logs."})
    );
    assert_eq!(s["status_text"], "Ended · no permission");
    assert_eq!(s["tab"]["paused"], false);
}

// covers UP-45: a workload tab reports its streams and each line's source, with the prefix on.
#[gpui_kit::test]
async fn the_state_reports_a_workloads_streams_and_sources(cx: &mut TestAppContext) {
    use serde_json::json;

    let (core, _dir) = core();
    let (window, view) = open_request(cx, core, workload_request());
    let mut buffer = LogBuffer::new(100);
    let mut line = LogLine::parse("2024-05-01T12:00:00Z WARN slow", false);
    line.source = Some(Arc::new(LineSource::new("web-2", "app")));
    buffer.push(line);
    let stream = |pod: &str, state| {
        StreamStatus::new(
            Arc::new(LineSource::new(pod, "app")),
            format!("uid-{pod}"),
            state,
        )
    };
    let pods = PodSetStatus {
        selector: Some("app=web".into()),
        pods: 2,
        streams: vec![
            stream("web-1", LogState::Streaming),
            stream(
                "web-2",
                LogState::Ended {
                    hop: Default::default(),
                    error: Some("Forbidden".into()),
                    pod_deleted: false,
                },
            ),
        ],
        waiting: 1,
        max_streams: 50,
        ..Default::default()
    };
    feed(
        cx,
        &view,
        Arc::new(LogSnapshot {
            lines: buffer.view(),
            state: LogState::Streaming,
            paused: false,
            held_back: 0,
            version: 1,
            pods: Some(Arc::new(pods)),
            follow_notice: None,
            trimmed: false,
        }),
    );
    let tab = state(cx, &view)["tab"].clone();
    assert_eq!(
        tab["streams"],
        json!({"pods": 2, "live": 1, "connecting": 0, "waiting": 1, "failed": 1, "ended": 0,
               "capped": 0, "each": [
            {"pod": "web-1", "container": "app", "state": "streaming"},
            {"pod": "web-2", "container": "app", "state": "failed"},
        ]})
    );
    assert_eq!(tab["sources"], true);
    assert_eq!(
        tab["last_lines"],
        json!([{"id": 0, "text": "WARN slow", "severity": "warning", "source": "web-2/app"}])
    );
    press(cx, window, "p");
    assert_eq!(state(cx, &view)["tab"]["sources"], false);
}

/// Draws `frames` frames of `window` and returns the time one took.
fn frame_cost(cx: &mut TestAppContext, window: AnyWindowHandle, frames: u32) -> Duration {
    let started = std::time::Instant::now();
    for _ in 0..frames {
        cx.update_window(window, |_, window, _| window.refresh())
            .unwrap();
        cx.run_until_parked();
    }
    started.elapsed() / frames
}

/// A quick measure of what a log tab costs on the UI thread (in the headless test window): a
/// frame with a large selection, a copy of it, and the snapshots a hidden tab with a search takes
/// in. Ignored: run it in release mode with `--ignored --nocapture` to compare changes.
#[gpui_kit::test]
#[ignore = "measurement: run with --release --ignored --nocapture"]
async fn measure_log_tab_costs(cx: &mut TestAppContext) {
    let (core, _dir) = core();

    // A frame and a copy with every one of 1M lines selected.
    let (window, view) = open(cx, core.clone());
    let mut lines = Feed::new(1_000_000);
    feed(cx, &view, lines.push(0, 1_000_000).streaming());
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("log-view").is_some()
    })
    .await;
    view.update(cx, |v, _| {
        v.selection = Some(LineSelection::new(0, 999_999))
    });
    let per_frame = frame_cost(cx, window, 50);
    eprintln!("1M lines selected: {per_frame:?} per frame");
    let started = std::time::Instant::now();
    cx.update_window(window, |_, window, cx| {
        window.dispatch_action(Box::new(registry::CopyLines), cx)
    })
    .unwrap();
    let copy = started.elapsed();
    cx.run_until_parked();
    let copied = cx.read_from_clipboard().and_then(|c| c.text()).unwrap();
    assert_eq!(copied.lines().count(), 1_000_000);
    eprintln!("copy of 1M lines: {copy:?} on the UI thread");
    cx.update_window(window, |_, window, _| window.remove_window())
        .unwrap();
    cx.run_until_parked();

    // A tab of 100k lines that follows a fast pod: 100 snapshots of 1,600 new lines each,
    // which evict as many. The tab is hidden (not drawn), so this is what a snapshot costs.
    let (window, shelf, view) = open_on_shelf(cx, core);
    let mut lines = Feed::new(100_000);
    feed(cx, &view, lines.push(0, 100_000).streaming());
    cx.run_until_parked();
    let show = |cx: &mut TestAppContext, shown| {
        shelf.update(cx, |s, cx| {
            s.shown = shown;
            cx.notify();
        });
        cx.update_window(window, |_, window, cx| window.render_frame(cx))
            .unwrap();
    };
    show(cx, false);
    let snapshots: Vec<_> = (0..100u64)
        .map(|i| {
            let from = 100_000 + i * 1_600;
            lines.push(from, from + 1_600).streaming()
        })
        .collect();
    let started = std::time::Instant::now();
    for snapshot in &snapshots[..50] {
        feed(cx, &view, snapshot.clone());
    }
    let plain = started.elapsed() / 50;
    eprintln!("hidden tab, snapshot of 1.6k new lines in 100k, no search: {plain:?}");

    // The same with a search.
    view.update(cx, |v, cx| v.set_query("error line 9".into(), cx));
    cx.wait_for(window, WAIT, |_, cx| !view.read(cx).searching)
        .await;
    let started = std::time::Instant::now();
    for snapshot in &snapshots[50..] {
        feed(cx, &view, snapshot.clone());
    }
    let searched = started.elapsed() / 50;
    eprintln!("hidden tab, snapshot of 1.6k new lines in 100k, with a search: {searched:?}");
    let started = std::time::Instant::now();
    show(cx, true);
    eprintln!(
        "first frame once shown (80k lines behind): {:?}",
        started.elapsed()
    );
    cx.wait_for(window, WAIT, |_, cx| !view.read(cx).searching)
        .await;
    show(cx, true);
    let expected = lines
        .buffer
        .view()
        .range(lines.buffer.first_id(), lines.buffer.last_id().unwrap() + 1)
        .filter(|(_, l)| l.text.contains("ERROR line 9"))
        .count();
    assert_eq!(view.read_with(cx, |v, _| v.search.count()), expected);
}

/// A log tab in a host that draws it only while `shown`, as the dock draws only the tab shown.
struct Shelf {
    log: Entity<LogView>,
    shown: bool,
}

impl Render for Shelf {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .children(self.shown.then(|| self.log.clone()))
    }
}

/// A log tab on a [`Shelf`], shown, reading snapshots only from the test.
fn open_on_shelf(
    cx: &mut TestAppContext,
    core: CoreHandle,
) -> (AnyWindowHandle, Entity<Shelf>, Entity<LogView>) {
    cx.executor().allow_parking();
    cx.update(|cx| {
        gpui_kit::init(cx);
        registry::init(cx);
    });
    cx.update(|cx| {
        let (window, shelf) = gpui_kit::open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: Point::default(),
                    size: size(px(1000.), px(400.)),
                })),
                ..Default::default()
            },
            cx,
            |window, cx| {
                cx.new(|cx| {
                    let log = cx.new(|cx| {
                        let mut view = LogView::new(core, request(), window, cx);
                        view.stop_streaming();
                        view
                    });
                    Shelf { log, shown: true }
                })
            },
        )
        .unwrap();
        let log = shelf.read(cx).log.clone();
        (window, shelf, log)
    })
}

// covers UP-43: a tab that is not drawn (hidden behind another tab, or with the dock hidden)
// scans nothing as lines arrive; once drawn, its search has every match of the lines shown,
// without those evicted meanwhile. Far behind, it catches up on the core's threads.
#[gpui_kit::test]
async fn a_hidden_tab_catches_up_its_search_when_shown(cx: &mut TestAppContext) {
    use super::CATCH_UP_ON_UI;

    let (core, _dir) = core();
    let (window, shelf, view) = open_on_shelf(cx, core);
    let mut lines = Feed::new(1000);
    feed(cx, &view, lines.push(0, 20).streaming());
    view.update(cx, |v, cx| v.set_query("error".into(), cx));
    cx.wait_for(window, WAIT, |_, cx| {
        let v = view.read(cx);
        !v.searching && v.search.count() == 4
    })
    .await;

    // Hidden: snapshots leave the search behind (2,000 lines, 1,000 of them evicted).
    shelf.update(cx, |s, cx| {
        s.shown = false;
        cx.notify();
    });
    draw(cx, window);
    for from in (20..2020).step_by(100) {
        feed(cx, &view, lines.push(from, from + 100).streaming());
    }
    view.read_with(cx, |v, _| {
        assert_eq!(v.search.count(), 4, "nothing scanned while hidden");
        assert_eq!(v.search.pending(&v.snapshot.lines), 1000);
    });
    let show = |cx: &mut TestAppContext, shown| {
        shelf.update(cx, |s, cx| {
            s.shown = shown;
            cx.notify();
        });
        draw(cx, window);
    };
    show(cx, true);
    let expected: Vec<u64> = (1020..2020).filter(|n| n % 5 == 4).collect();
    view.read_with(cx, |v, _| {
        assert!(!v.searching);
        assert_eq!(
            v.search.matches().iter().copied().collect::<Vec<_>>(),
            expected
        );
    });

    // Far behind: the catch-up runs off the UI thread, and lands with the same result.
    let mut lines = Feed::new(CATCH_UP_ON_UI as usize * 2);
    feed(cx, &view, lines.push(0, 10).streaming());
    view.update(cx, |v, cx| v.set_query("ERROR".into(), cx));
    cx.wait_for(window, WAIT, |_, cx| !view.read(cx).searching)
        .await;
    show(cx, false);
    let end = 10 + CATCH_UP_ON_UI + 1;
    feed(cx, &view, lines.push(10, end).streaming());
    assert_eq!(view.read_with(cx, |v, _| v.search.count()), 2);
    show(cx, true);
    assert!(view.read_with(cx, |v, _| v.searching), "scans on the core");
    cx.wait_for(window, WAIT, |_, cx| {
        let v = view.read(cx);
        !v.searching && v.search.pending(&v.snapshot.lines) == 0
    })
    .await;
    let expected = (0..end).filter(|n| n % 5 == 4).count();
    assert_eq!(view.read_with(cx, |v, _| v.search.count()), expected);
}

// covers UP-44: the selection hint counts the lines present, also when the selection is cut,
// and a copy of many lines lands on the clipboard with its note.
#[gpui_kit::test]
async fn a_large_selection_is_counted_and_copied(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, view) = open(cx, core);
    let mut lines = Feed::new(30_000);
    feed(cx, &view, lines.push(0, 30_000).streaming());
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("log-view").is_some()
    })
    .await;
    press(cx, window, "secondary-a");
    // Lines 0..=29,999 are selected; the next snapshot evicts the first 10,000.
    feed(
        cx,
        &view,
        lines
            .push(30_000, 40_000)
            .snapshot(LogState::Streaming, true, 0),
    );
    draw(cx, window);
    view.read_with(cx, |v, _| {
        let selection = v.selection.unwrap();
        assert_eq!(selection, LineSelection::new(10_000, 29_999));
        assert_eq!(selection.present_len(&v.snapshot.lines), 20_000);
    });
    press(cx, window, "secondary-c");
    let copied = cx.read_from_clipboard().and_then(|c| c.text()).unwrap();
    assert_eq!(copied.lines().count(), 20_000);
    assert!(copied.starts_with("line 10000\n"), "{}", &copied[..20]);
    let note = view.read_with(cx, |v, _| v.note.clone().unwrap().text);
    assert_eq!(note, "Copied 20,000 lines as shown, not redacted.");
}

// covers UP-43: between a snapshot and the next frame (here, a tab not drawn), the guards of Next
// Match and Save Matching Lines read the matches found, without evicted ones and testing no line.
// Next Match itself catches up first. While a catch-up runs on the core's threads, they are
// refused.
#[gpui_kit::test]
async fn match_actions_see_the_lines_shown_and_wait_for_a_scan(cx: &mut TestAppContext) {
    use super::CATCH_UP_ON_UI;
    use crate::ui::registry::NextMatch;

    let (core, _dir) = core();
    let (window, shelf, view) = open_on_shelf(cx, core);
    let mut lines = Feed::new(4);
    // Lines 6..10 are kept: the error at 9 matches.
    feed(cx, &view, lines.push(0, 10).streaming());
    view.update(cx, |v, cx| v.set_query("error".into(), cx));
    cx.wait_for(window, WAIT, |_, cx| {
        let v = view.read(cx);
        !v.searching && v.search.count() == 1
    })
    .await;
    shelf.update(cx, |s, cx| {
        s.shown = false;
        cx.notify();
    });
    draw(cx, window);

    // Lines 10..14 evict the match and hold none.
    feed(cx, &view, lines.push(10, 14).streaming());
    view.read_with(cx, |v, _| {
        assert!(!v.has_matches(), "the evicted matches do not count");
        assert!(v.check_save(SaveScope::Matches).is_err());
    });
    // Line 14 matches, not scanned yet.
    feed(cx, &view, lines.push(14, 15).streaming());
    view.read_with(cx, |v, _| {
        assert!(!v.has_matches(), "a line not scanned yet is not tested");
        let refused = v.check_save(SaveScope::Matches).unwrap_err();
        assert!(refused.to_string().contains("still searching"), "{refused}");
        let search = v.view_state().search;
        assert_eq!((search.matches, search.searching), (0, false));
    });
    let next = |cx: &mut TestAppContext| {
        cx.update_window(window, |_, window, cx| {
            view.update(cx, |v, cx| v.next_match(&NextMatch, window, cx))
        })
        .unwrap();
        view.read_with(cx, |v, _| v.current_match)
    };
    assert_eq!(next(cx), Some(14));
    view.read_with(cx, |v, _| {
        assert!(v.has_matches());
        assert!(v.check_save(SaveScope::Matches).is_ok());
        let search = v.view_state().search;
        assert_eq!((search.matches, search.searching), (1, false));
    });

    // Far behind: shown, it scans on the core's threads, and the actions wait for it.
    let mut lines = Feed::new(CATCH_UP_ON_UI as usize * 2);
    feed(cx, &view, lines.push(0, 10).streaming());
    view.update(cx, |v, cx| v.set_query("ERROR".into(), cx));
    cx.wait_for(window, WAIT, |_, cx| !view.read(cx).searching)
        .await;
    feed(
        cx,
        &view,
        lines.push(10, 10 + CATCH_UP_ON_UI + 1).streaming(),
    );
    shelf.update(cx, |s, cx| {
        s.shown = true;
        cx.notify();
    });
    draw(cx, window);
    view.read_with(cx, |v, _| {
        assert!(v.searching);
        assert!(!v.has_matches());
        let search = v.view_state().search;
        assert_eq!((search.matches, search.searching), (0, true));
        let refused = v.check_save(SaveScope::Matches).unwrap_err();
        assert!(refused.to_string().contains("still searching"), "{refused}");
    });
    assert_eq!(next(cx), None, "nothing moves while searching");
    cx.wait_for(window, WAIT, |_, cx| !view.read(cx).searching)
        .await;
    assert_eq!(next(cx), Some(4));
}

// covers UP-44: a copy still being built when the tab closes reaches the clipboard; of copies
// in flight, the latest asked for wins, whichever lands last: a slow copy of many lines then a
// fast one with the tab closed in between, and copies from two tabs. Several iterations, so
// the copies finish in different orders.
#[gpui_kit::test(iterations = 20)]
async fn a_copy_lands_after_its_tab_closes(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, view) = open(cx, core.clone());
    let (other_window, other) = open(cx, core);
    let mut lines = Feed::new(50_000);
    let snapshot = lines.push(0, 50_000).streaming();
    feed(cx, &view, snapshot.clone());
    feed(cx, &other, snapshot);
    cx.run_until_parked();
    let copy =
        |cx: &mut TestAppContext, window: AnyWindowHandle, view: &Entity<LogView>, selection| {
            view.update(cx, |v, _| v.selection = Some(selection));
            cx.update_window(window, |_, window, cx| {
                let focus = view.read(cx).focus.clone();
                window.focus(&focus, cx);
                window.dispatch_action(Box::new(registry::CopyLines), cx)
            })
            .unwrap();
        };
    let clipboard = |cx: &mut TestAppContext| cx.read_from_clipboard().and_then(|c| c.text());

    // Two tabs: the slow copy in one, then a fast one in the other.
    copy(cx, window, &view, LineSelection::new(0, 49_999));
    copy(cx, other_window, &other, LineSelection::new(2, 3));
    cx.run_until_parked();
    assert_eq!(clipboard(cx).as_deref(), Some("line 2\nline 3"));

    // One tab: a slow copy, then a fast one, and the tab closes before either lands.
    copy(cx, window, &view, LineSelection::new(0, 49_999));
    copy(cx, window, &view, LineSelection::new(5, 6));
    let released = view.downgrade();
    drop(view);
    cx.update_window(window, |_, window, _| window.remove_window())
        .unwrap();
    cx.run_until_parked();
    assert!(released.upgrade().is_none(), "the tab is gone");
    assert_eq!(clipboard(cx).as_deref(), Some("line 5\nline 6"));
}

/// Runs log action `name` with `args`, as a button or the palette does.
fn run(cx: &mut TestAppContext, window: AnyWindowHandle, name: &str, args: serde_json::Value) {
    cx.update_window(window, |_, window, cx| {
        registry::dispatch(name, args, window, cx)
    })
    .unwrap()
    .unwrap();
}

/// The ids of the rows the tab shows, oldest first.
fn rows(cx: &mut TestAppContext, view: &Entity<LogView>) -> Vec<u64> {
    view.read_with(cx, |v, _| {
        (0..v.row_count()).filter_map(|ix| v.row_id(ix)).collect()
    })
}

/// Waits until the tab's filter has scanned and shows `count` rows.
async fn until_rows(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    view: &Entity<LogView>,
    count: usize,
) {
    let view = view.clone();
    cx.wait_for(window, WAIT, move |_, cx| {
        let v = view.read(cx);
        !v.filtering && v.row_count() == count
    })
    .await;
}

// covers UP-48: "Errors" shows only warnings and errors, keeps doing so as lines come, counts
// them against the buffer, and turning it off shows every line again.
#[gpui_kit::test]
async fn errors_only_shows_warnings_and_errors_as_they_come(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, view) = open(cx, core);
    let mut lines = Feed::new(1000);
    feed(cx, &view, lines.push(0, 20).streaming());
    draw(cx, window);

    run(cx, window, "logs::CycleLogLevels", serde_json::Value::Null);
    until_rows(cx, window, &view, 4).await;
    assert_eq!(rows(cx, &view), [4, 9, 14, 19]);
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find(line_id(9)).is_some() && window.try_find(line_id(8)).is_none()
    })
    .await;
    let state = view.read_with(cx, |v, _| v.view_state());
    assert_eq!(state.filter.rows, Some(4));
    assert_eq!(state.filter.levels, "Warn+");
    assert_eq!(
        state.last_lines.iter().map(|l| l.id).collect::<Vec<_>>(),
        [4, 9, 14, 19]
    );
    assert_eq!(
        crate::ui::log_model::shown_count(Some(4), 20),
        "4 of 20 lines"
    );

    // Following: new errors join, other lines do not; nothing is scanned twice.
    feed(cx, &view, lines.push(20, 30).streaming());
    draw(cx, window);
    assert_eq!(rows(cx, &view), [4, 9, 14, 19, 24, 29]);
    view.read_with(cx, |v, _| assert_eq!(v.list.item_count(), 6));
    // The plain lines state no level: the count says how many were left out.
    let state = view.read_with(cx, |v, _| v.view_state());
    assert_eq!(state.filter.without_level, 24);

    // The next step shows errors alone, the one after it every line.
    run(cx, window, "logs::CycleLogLevels", serde_json::Value::Null);
    cx.wait_for(window, WAIT, |_, cx| !view.read(cx).filter_pending())
        .await;
    let state = view.read_with(cx, |v, _| v.view_state());
    assert_eq!(state.filter.levels, "Errors Only");
    assert_eq!(state.filter.rows, Some(6));

    run(
        cx,
        window,
        "logs::ChooseLogLevels",
        serde_json::json!({"levels": "All Levels"}),
    );
    until_rows(cx, window, &view, 30).await;
    assert!(!view.read_with(cx, |v, _| v.is_filtered()));
}

// covers UP-48: a regex filters to its matching lines, combines with Errors, and clearing it
// brings back every line of the buffer.
#[gpui_kit::test]
async fn regex_filter_combines_with_errors_and_clears(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, view) = open(cx, core);
    let mut lines = Feed::new(1000);
    feed(cx, &view, lines.push(0, 20).streaming());
    draw(cx, window);

    run(cx, window, "logs::ToggleLogRegex", serde_json::Value::Null);
    view.update(cx, |v, cx| v.set_query(r"line 1[0-4]$".into(), cx));
    run(
        cx,
        window,
        "logs::ToggleMatchingOnly",
        serde_json::Value::Null,
    );
    until_rows(cx, window, &view, 5).await;
    assert_eq!(rows(cx, &view), [10, 11, 12, 13, 14]);

    run(cx, window, "logs::CycleLogLevels", serde_json::Value::Null);
    until_rows(cx, window, &view, 1).await;
    assert_eq!(rows(cx, &view), [14]);

    run(
        cx,
        window,
        "logs::ChooseLogLevels",
        serde_json::json!({"levels": "All Levels"}),
    );
    run(
        cx,
        window,
        "logs::ToggleMatchingOnly",
        serde_json::Value::Null,
    );
    until_rows(cx, window, &view, 20).await;
    assert!(!view.read_with(cx, |v, _| v.is_filtered()));
    assert_eq!(rows(cx, &view), (0..20).collect::<Vec<u64>>());
}

// covers UP-48: an invalid pattern matches nothing and says why at any width; fixing it, or
// going back to plain text, shows lines again.
#[gpui_kit::test]
async fn an_invalid_regex_says_why_and_recovers(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, view) = open_sized(cx, core, request(), 400.);
    let mut lines = Feed::new(1000);
    feed(cx, &view, lines.push(0, 20).streaming());
    draw(cx, window);

    run(cx, window, "logs::ToggleLogRegex", serde_json::Value::Null);
    view.update(cx, |v, cx| v.set_query("(line".into(), cx));
    run(
        cx,
        window,
        "logs::ToggleMatchingOnly",
        serde_json::Value::Null,
    );
    until_rows(cx, window, &view, 0).await;
    let error = view.read_with(cx, |v, _| v.pattern_error.clone()).unwrap();
    assert_eq!(error, "Invalid pattern: unclosed group");
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("log-pattern-error").is_some()
    })
    .await;

    view.update(cx, |v, cx| v.set_query("(line 3)$".into(), cx));
    until_rows(cx, window, &view, 1).await;
    assert_eq!(rows(cx, &view), [3]);
    assert_eq!(view.read_with(cx, |v, _| v.pattern_error.clone()), None);

    // The same broken text is an ordinary search as plain text.
    view.update(cx, |v, cx| v.set_query("(line".into(), cx));
    until_rows(cx, window, &view, 0).await;
    run(cx, window, "logs::ToggleLogRegex", serde_json::Value::Null);
    assert_eq!(view.read_with(cx, |v, _| v.pattern_error.clone()), None);
    view.update(cx, |v, cx| v.set_query(String::new(), cx));
    until_rows(cx, window, &view, 20).await;
}

// covers UP-48: a regex catch-up is held to a bound on text: long lines go to the core's
// threads even when they are few, and a plain query's budget is unchanged.
#[test]
fn a_regex_catch_up_is_bounded_by_text() {
    use super::filter::UiScanBudget;
    use flint_core::SearchQuery;
    use flint_core::logs::{GUARD_SCAN_BYTES, GUARD_SCAN_LINES};
    let catch_up_fits_ui = |query: &SearchQuery, pending, lines: &_| {
        super::filter::catch_up_fits_ui(query, pending, lines, &mut UiScanBudget::default())
    };

    let mut short = LogBuffer::new(GUARD_SCAN_LINES + 10);
    for _ in 0..GUARD_SCAN_LINES + 1 {
        short.push(LogLine::parse("short", false));
    }
    let mut long = LogBuffer::new(10);
    for _ in 0..3 {
        long.push(LogLine::parse(&"x".repeat(GUARD_SCAN_BYTES / 2), false));
    }
    let regex = SearchQuery {
        regex: true,
        ..SearchQuery::new("x")
    };
    let plain = SearchQuery::new("x");

    let many = GUARD_SCAN_LINES as u64;
    assert!(catch_up_fits_ui(&regex, many, &short.view()));
    assert!(!catch_up_fits_ui(&regex, many + 1, &short.view()));
    assert!(catch_up_fits_ui(&plain, many + 1, &short.view()));
    assert!(catch_up_fits_ui(&regex, 2, &long.view()));
    assert!(!catch_up_fits_ui(&regex, 3, &long.view()));
    assert!(catch_up_fits_ui(&plain, 3, &long.view()));

    // The search and the filter of one frame share the budget; a scan that does not fit takes
    // none of it.
    let mut budget = UiScanBudget::default();
    let view = long.view();
    assert!(super::filter::catch_up_fits_ui(
        &regex,
        2,
        &view,
        &mut budget
    ));
    assert!(!super::filter::catch_up_fits_ui(
        &regex,
        1,
        &view,
        &mut budget
    ));
    let mut budget = UiScanBudget::default();
    assert!(!super::filter::catch_up_fits_ui(
        &regex,
        3,
        &view,
        &mut budget
    ));
    assert!(super::filter::catch_up_fits_ui(
        &regex,
        2,
        &view,
        &mut budget
    ));
}

// covers UP-48: a plain catch-up of few, very long lines goes to the core's threads too.
#[test]
fn a_plain_catch_up_is_bounded_by_text() {
    use super::filter::{PLAIN_CATCH_UP_BYTES, UiScanBudget, catch_up_fits_ui};
    use flint_core::SearchQuery;

    let line = "x".repeat(60 * 1024);
    let fit = PLAIN_CATCH_UP_BYTES / line.len();
    let mut buffer = LogBuffer::new(fit + 2);
    for _ in 0..fit + 1 {
        buffer.push(LogLine::parse(&line, false));
    }
    let view = buffer.view();
    let plain = SearchQuery::new("needle");
    let mut budget = UiScanBudget::default();
    assert!(catch_up_fits_ui(&plain, fit as u64, &view, &mut budget));
    assert!(
        !catch_up_fits_ui(&plain, fit as u64, &view, &mut budget),
        "the search and the filter of a frame share the budget"
    );
    assert!(!catch_up_fits_ui(
        &plain,
        fit as u64 + 1,
        &view,
        &mut UiScanBudget::default()
    ));
}

// covers UP-48: the first rows after a filter showed none go back to the place it held.
#[gpui_kit::test]
async fn rows_after_an_empty_filter_return_to_the_held_place(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, view) = open(cx, core);
    let mut lines = Feed::new(1_000);
    feed(cx, &view, lines.push(1000, 1024).streaming());
    draw(cx, window);
    view.update(cx, |v, cx| {
        v.context = 3;
        v.set_query("line 2".into(), cx);
    });
    run(
        cx,
        window,
        "logs::ToggleMatchingOnly",
        serde_json::Value::Null,
    );
    until_rows(cx, window, &view, 0).await;
    view.update(cx, |v, _| {
        v.list.pause_following_tail();
        v.held_anchor = Some(23);
    });

    // Ids 24 on match, so ids 21 to 23 come as their context.
    feed(cx, &view, lines.push(2000, 2100).streaming());
    until_rows(cx, window, &view, 103).await;
    draw(cx, window);
    view.read_with(cx, |v, _| {
        assert_eq!(v.row_id(v.list.logical_scroll_top().item_ix), Some(23));
        assert_eq!(v.held_anchor, None);
    });
}

// covers UP-48: a drag goes on after a filter hid every selected row, to a row still shown.
#[gpui_kit::test]
async fn a_drag_survives_a_filter_that_hides_its_rows(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, view) = open(cx, core);
    let mut lines = Feed::new(100);
    feed(cx, &view, lines.push(0, 10).streaming());
    draw(cx, window);
    view.update(cx, |v, _| {
        v.selection = Some(LineSelection::line(0));
        v.drag_selecting = true;
    });
    run(cx, window, "logs::CycleLogLevels", serde_json::Value::Null);
    until_rows(cx, window, &view, 2).await;
    view.read_with(cx, |v, _| assert!(!v.has_selection() && v.is_selecting()));

    run(
        cx,
        window,
        "logs::DragSelection",
        serde_json::json!({"line": 4}),
    );
    view.read_with(cx, |v, _| {
        assert_eq!(v.selection.map(|s| s.head), Some(4));
    });
    // A hidden destination is not taken.
    run(
        cx,
        window,
        "logs::DragSelection",
        serde_json::json!({"line": 5}),
    );
    view.read_with(cx, |v, _| {
        assert_eq!(v.selection.map(|s| s.head), Some(4));
        assert!(v.check_line::<registry::DragSelection>(5).is_err());
    });
}

// covers UP-48: Set Context Lines refuses a value over the limit and says why, so the palette
// stays open; the view keeps its context.
#[gpui_kit::test]
async fn context_lines_over_the_limit_are_refused(cx: &mut TestAppContext) {
    assert!(LogView::check_context(100).is_ok());
    let refusal = LogView::check_context(101).unwrap_err().to_string();
    assert!(refusal.contains("0 to 100"), "{refusal}");

    let (core, _dir) = core();
    let (window, view) = open(cx, core);
    let mut lines = Feed::new(100);
    feed(cx, &view, lines.push(0, 10).streaming());
    draw(cx, window);
    let action = crate::ui::registry::SetLogContext { lines: 101 };
    cx.update_window(window, |_, window, cx| {
        window.dispatch_action(Box::new(action), cx)
    })
    .unwrap();
    cx.run_until_parked();
    view.read_with(cx, |v, _| assert_eq!(v.context, 0));
}

// #309: clearing a regex while its long lines are being scanned, then restoring it, asks for
// those lines again: the cancelled scan's results never landed.
#[gpui_kit::test]
async fn a_restored_regex_scans_its_long_lines_again(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (_window, view) = open(cx, core);
    let text = format!(
        "{}needle",
        "x".repeat(flint_core::logs::HIGHLIGHT_BYTES * 2)
    );
    let line = LogLine::parse(&text, false);
    view.update(cx, |v, cx| {
        v.regex = true;
        v.set_query("needle".into(), cx);
        let query = v.query.clone();
        v.highlights
            .borrow_mut()
            .matches(1, &line, &query, None, None);
        assert_eq!(v.highlights.borrow_mut().take_wanted(), [1]);

        v.set_query(String::new(), cx);
        v.set_query("needle".into(), cx);
        v.highlights
            .borrow_mut()
            .matches(1, &line, &query, None, None);
        assert_eq!(v.highlights.borrow_mut().take_wanted(), [1]);
    });
}

// covers UP-48: a regex over sources counts their bytes toward the UI thread's budget.
#[test]
fn a_regex_catch_up_counts_source_bytes() {
    use super::filter::{UiScanBudget, catch_up_fits_ui};
    use flint_core::SearchQuery;
    use flint_core::logs::GUARD_SCAN_BYTES;

    let source = Arc::new(LineSource::new(&"p".repeat(200), "c"));
    let count = GUARD_SCAN_BYTES / source.label().len() + 1;
    let mut buffer = LogBuffer::new(count + 1);
    for _ in 0..count {
        let mut line = LogLine::parse("x", false);
        line.source = Some(source.clone());
        buffer.push(line);
    }
    let lines = buffer.view();
    let query = SearchQuery {
        regex: true,
        ..SearchQuery::new("missing")
    };
    let with_sources = SearchQuery {
        sources: true,
        ..query.clone()
    };
    let pending = count as u64;
    assert!(catch_up_fits_ui(
        &query,
        pending,
        &lines,
        &mut UiScanBudget::default()
    ));
    assert!(!catch_up_fits_ui(
        &with_sources,
        pending,
        &lines,
        &mut UiScanBudget::default()
    ));
}

// covers UP-48: matching lines only, and context around them; a search no line matches says
// so.
#[gpui_kit::test]
async fn matching_lines_only_with_context(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, view) = open(cx, core);
    let mut lines = Feed::new(1000);
    feed(cx, &view, lines.push(0, 20).streaming());
    draw(cx, window);

    view.update(cx, |v, cx| v.set_query("error line 1".into(), cx));
    run(
        cx,
        window,
        "logs::ToggleMatchingOnly",
        serde_json::Value::Null,
    );
    until_rows(cx, window, &view, 2).await;
    assert_eq!(rows(cx, &view), [14, 19]);

    run(
        cx,
        window,
        "logs::SetLogContext",
        serde_json::json!({"lines": 1}),
    );
    until_rows(cx, window, &view, 5).await;
    assert_eq!(rows(cx, &view), [13, 14, 15, 18, 19]);
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("log-context").is_some()
    })
    .await;

    // Next Match goes through the matches shown, once the search has scanned too.
    cx.wait_for(window, WAIT, |_, cx| {
        let v = view.read(cx);
        !v.searching && v.search.count() == 2
    })
    .await;
    run(cx, window, "logs::NextMatch", serde_json::Value::Null);
    assert_eq!(view.read_with(cx, |v, _| v.current_match), Some(14));

    // A search no line matches shows nothing, and says so.
    view.update(cx, |v, cx| v.set_query("line (".into(), cx));
    until_rows(cx, window, &view, 0).await;
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("log-filter-empty").is_some()
    })
    .await;
}

// covers UP-48: a full buffer is filtered on the core's threads: the toggle returns at once, the
// tab says it is filtering, and the rows come when the scan lands.
#[gpui_kit::test]
async fn a_full_buffer_filters_off_the_ui_thread(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, view) = open(cx, core);
    let mut lines = Feed::new(100_000);
    feed(cx, &view, lines.push(0, 100_000).streaming());
    draw(cx, window);
    run(cx, window, "logs::CycleLogLevels", serde_json::Value::Null);
    // Nothing scanned on the UI thread yet: every line stays shown while it filters.
    view.read_with(cx, |v, _| {
        assert!(v.filtering);
        assert_saves_wait_for_filter(v);
        assert!(!v.is_filtered());
        assert_eq!(v.row_count(), 100_000);
    });
    until_rows(cx, window, &view, 20_000).await;
}

fn assert_saves_wait_for_filter(view: &LogView) {
    for scope in [SaveScope::All, SaveScope::Matches, SaveScope::Selection] {
        let reason = view.check_save(scope).unwrap_err();
        assert!(reason.to_string().contains("still filtering"), "{reason}");
    }
}

// covers UP-48: a filtered tab far behind (resumed after a long pause) catches up on the core's
// threads, keeping its rows on screen until then.
#[gpui_kit::test]
async fn a_filter_far_behind_catches_up_off_the_ui_thread(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, view) = open(cx, core);
    let mut lines = Feed::new(100_000);
    feed(cx, &view, lines.push(0, 100).streaming());
    draw(cx, window);
    run(cx, window, "logs::CycleLogLevels", serde_json::Value::Null);
    until_rows(cx, window, &view, 20).await;
    // Thirty thousand lines in one snapshot, as after a resume.
    feed(cx, &view, lines.push(100, 30_100).streaming());
    view.read_with(cx, |v, _| assert_saves_wait_for_filter(v));
    draw(cx, window);
    view.read_with(cx, |v, _| {
        assert!(v.catching_up, "far behind: caught up off the UI thread");
        assert_saves_wait_for_filter(v);
        assert_eq!(v.row_count(), 20, "the rows shown stay meanwhile");
    });
    until_rows(cx, window, &view, 6_020).await;
    view.read_with(cx, |v, _| {
        assert!(!v.catching_up);
        assert!(v.check_save(SaveScope::All).is_ok());
    });
}

// covers UP-46, UP-48: a filtered tab saves and copies the rows it shows, not the lines it hides.
#[gpui_kit::test]
async fn a_filtered_tab_saves_and_copies_the_rows_it_shows(cx: &mut TestAppContext) {
    let (core, dir) = core();
    let (window, view) = open(cx, core);
    let mut lines = Feed::new(100);
    feed(cx, &view, lines.push(0, 10).streaming());
    draw(cx, window);
    run(cx, window, "logs::CycleLogLevels", serde_json::Value::Null);
    until_rows(cx, window, &view, 2).await;

    run(
        cx,
        window,
        "logs::SaveLines",
        serde_json::json!({"lines": "all", "timestamps": true}),
    );
    cx.wait_for(window, WAIT, |window, cx| window.has_active_dialog(cx))
        .await;
    run(cx, window, "ui::Confirm", serde_json::Value::Null);
    cx.run_until_parked();
    let path = dir.path().join("errors.log");
    let chosen = path.clone();
    cx.simulate_new_path_selection(move |_| Some(chosen));
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("log-note").is_some()
    })
    .await;
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "2024-05-01T12:00:00Z ERROR line 4\n2024-05-01T12:00:00Z ERROR line 9\n"
    );

    // Select all, then copy: the two rows shown, not the eight lines between.
    let focus = view.read_with(cx, |v, _| v.focus.clone());
    cx.update_window(window, |_, window, cx| window.focus(&focus, cx))
        .unwrap();
    run(cx, window, "logs::SelectAllLines", serde_json::Value::Null);
    run(cx, window, "logs::CopyLines", serde_json::Value::Null);
    cx.run_until_parked();
    let copied = cx.read_from_clipboard().and_then(|c| c.text()).unwrap();
    // Newlines between the rows, none after the last, as an unfiltered copy: a pasted row is
    // not entered.
    assert_eq!(copied, "ERROR line 4\nERROR line 9");
}

// covers UP-48: turning a filter on or off keeps the reader's place: the list goes back to the
// line at its top, or the first row after it, also through a filter that shows nothing.
#[gpui_kit::test]
async fn a_filter_change_keeps_the_place(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, view) = open(cx, core);
    let mut lines = Feed::new(1000);
    feed(cx, &view, lines.push(0, 1000).streaming());
    draw(cx, window);
    view.update(cx, |v, _| {
        v.list.scroll_to(gpui_kit::ListOffset {
            item_ix: 500,
            offset_in_item: px(0.),
        })
    });
    draw(cx, window);
    let top = |cx: &mut TestAppContext| {
        view.read_with(cx, |v, _| v.row_id(v.list.logical_scroll_top().item_ix))
    };
    assert_eq!(top(cx), Some(500));
    run(cx, window, "logs::CycleLogLevels", serde_json::Value::Null);
    until_rows(cx, window, &view, 200).await;
    assert_eq!(top(cx), Some(504), "the first error after line 500");
    run(
        cx,
        window,
        "logs::ChooseLogLevels",
        serde_json::json!({"levels": "All Levels"}),
    );
    until_rows(cx, window, &view, 1000).await;
    assert_eq!(top(cx), Some(504));

    // Through a filter that shows nothing: the place is held until rows return.
    view.update(cx, |v, cx| v.set_query("no such line".into(), cx));
    run(
        cx,
        window,
        "logs::ToggleMatchingOnly",
        serde_json::Value::Null,
    );
    until_rows(cx, window, &view, 0).await;
    run(
        cx,
        window,
        "logs::ToggleMatchingOnly",
        serde_json::Value::Null,
    );
    until_rows(cx, window, &view, 1000).await;
    assert_eq!(top(cx), Some(504));
}

// covers UP-48: as lines come and go, the matches among the rows shown are kept up to date
// from what was found before, the same as finding them again over every match.
#[gpui_kit::test]
async fn shown_matches_follow_new_and_evicted_lines(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, view) = open(cx, core);
    let mut lines = Feed::new(40);
    feed(cx, &view, lines.push(0, 20).streaming());
    draw(cx, window);
    view.update(cx, |v, cx| v.set_query("line 1".into(), cx));
    run(cx, window, "logs::CycleLogLevels", serde_json::Value::Null);
    run(
        cx,
        window,
        "logs::SetLogContext",
        serde_json::json!({"lines": 1}),
    );
    until_rows(cx, window, &view, 11).await;
    cx.wait_for(window, WAIT, |_, cx| !view.read(cx).searching)
        .await;
    let generations = view.read_with(cx, |v, _| (v.search_generation, v.filter_generation));
    for to in (27..=202).step_by(7) {
        let from = view.read_with(cx, |v, _| v.snapshot.lines.end_id());
        // Found from what was found before.
        view.read_with(cx, |v, _| v.shown_matches());
        feed(cx, &view, lines.push(from, to).streaming());
        draw(cx, window);
        let (kept, again) = view.read_with(cx, |v, _| {
            let kept = v.shown_matches();
            *v.shown_matches.borrow_mut() = None;
            (kept, v.shown_matches())
        });
        assert_eq!(kept, again, "up to line {to}");
    }
    let (shown, now) = view.read_with(cx, |v, _| {
        (
            v.shown_matches(),
            (v.search_generation, v.filter_generation),
        )
    });
    assert_eq!(now, generations, "lines only came and went");
    // Lines 162 to 201 are in the buffer: the errors 164 to 199 and a line either side, of
    // which those up to 199 say "line 1".
    assert_eq!(shown.front().map(|k| k.id()), Some(163));
    assert_eq!(shown.back().map(|k| k.id()), Some(199));
}

// covers UP-48: a refilter on its way is not lost to a long catch-up, and a context change
// during a first scan restarts it with the new context.
#[gpui_kit::test]
async fn refilters_finish_whatever_arrives_meanwhile(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, view) = open(cx, core);
    let mut lines = Feed::new(100_000);
    feed(cx, &view, lines.push(0, 20).streaming());
    draw(cx, window);
    // Context set while the first scan runs: the rows come with it.
    run(cx, window, "logs::CycleLogLevels", serde_json::Value::Null);
    run(
        cx,
        window,
        "logs::SetLogContext",
        serde_json::json!({"lines": 1}),
    );
    until_rows(cx, window, &view, 11).await;
    assert_eq!(rows(cx, &view), [3, 4, 5, 8, 9, 10, 13, 14, 15, 18, 19]);

    // A refilter, then thirty thousand lines in one snapshot before it lands: it still lands.
    run(
        cx,
        window,
        "logs::SetLogContext",
        serde_json::json!({"lines": 0}),
    );
    feed(cx, &view, lines.push(20, 30_020).streaming());
    draw(cx, window);
    until_rows(cx, window, &view, 6_004).await;
    view.read_with(cx, |v, _| {
        assert!(!v.filtering && !v.catching_up);
        assert_eq!(v.list.item_count(), 6_004);
    });
}

// covers UP-46, UP-48: with nothing shown, Save, Save Matching Lines and Copy say so rather than
// write nothing; the match count is of the matches shown.
#[gpui_kit::test]
async fn a_filter_that_hides_everything_saves_and_copies_nothing(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, view) = open(cx, core);
    let mut lines = Feed::new(100);
    feed(cx, &view, lines.push(0, 4).streaming());
    draw(cx, window);
    // Lines 0 to 3 selected, none an error.
    view.update(cx, |v, _| v.selection = Some(LineSelection::new(0, 3)));
    run(cx, window, "logs::CycleLogLevels", serde_json::Value::Null);
    until_rows(cx, window, &view, 0).await;
    view.read_with(cx, |v, _| {
        assert!(!v.has_lines());
        assert!(v.check_save(SaveScope::All).is_err());
        assert!(v.check_save(SaveScope::Selection).is_err());
        assert_eq!(v.view_state().selection.map(|s| s.lines), Some(0));
    });
    run(cx, window, "logs::CopyLines", serde_json::Value::Null);
    cx.run_until_parked();
    let note = view.read_with(cx, |v, _| v.note.clone().map(|n| n.text));
    assert_eq!(
        note.as_deref(),
        Some("Nothing copied: no selected line is shown.")
    );

    // Errors arrive; a search for "line" matches every line, but counts the errors shown.
    feed(cx, &view, lines.push(4, 10).streaming());
    view.update(cx, |v, cx| v.set_query("line".into(), cx));
    cx.wait_for(window, WAIT, |_, cx| {
        let v = view.read(cx);
        !v.searching && v.row_count() == 2
    })
    .await;
    assert_eq!(view.read_with(cx, |v, _| v.shown_match_count()), (2, None));
    assert_eq!(view.read_with(cx, |v, _| v.view_state().search.matches), 2);
}

// covers UP-48: a query changed while Matching filters drops the old query's filter at once;
// the rows shown stay until the new one lands.
#[gpui_kit::test]
async fn a_new_query_drops_the_old_filter_on_its_way(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, view) = open(cx, core);
    let mut lines = Feed::new(1_000);
    feed(cx, &view, lines.push(0, 20).streaming());
    draw(cx, window);
    run(
        cx,
        window,
        "logs::ToggleMatchingOnly",
        serde_json::Value::Null,
    );
    view.update(cx, |v, cx| v.set_query("line 1".into(), cx));
    until_rows(cx, window, &view, 11).await;
    let generation = view.read_with(cx, |v, _| v.filter_generation);
    view.update(cx, |v, cx| v.set_query("error".into(), cx));
    view.read_with(cx, |v, _| {
        assert!(v.filtering, "the old filter is no longer what is coming");
        assert!(v.filter_generation > generation);
        assert_eq!(v.row_count(), 11, "the rows shown stay meanwhile");
    });
    until_rows(cx, window, &view, 4).await;
    assert_eq!(rows(cx, &view), [4, 9, 14, 19]);
}

// covers UP-48: rows of lines that left the buffer go with the snapshot, before any catch-up,
// so the first row is always a line shown.
#[gpui_kit::test]
async fn evicted_rows_go_with_the_snapshot(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, view) = open(cx, core);
    let mut lines = Feed::new(10);
    feed(cx, &view, lines.push(0, 10).streaming());
    draw(cx, window);
    run(cx, window, "logs::CycleLogLevels", serde_json::Value::Null);
    until_rows(cx, window, &view, 2).await;
    // Lines 0 to 4 leave the buffer; line 9 is the only row left until the tab is drawn.
    let snapshot = lines.push(10, 15).streaming();
    view.update(cx, |v, cx| {
        v.set_snapshot(snapshot, cx);
        assert_eq!(v.row_count(), 1);
        assert_eq!(v.row_id(0), Some(9));
        assert_eq!(v.list.item_count(), 1);
    });
    draw(cx, window);
    assert_eq!(rows(cx, &view), [9, 14]);
}

// covers UP-48: a filter scanned anew replaces what was found from the old rows, even when the
// new rows have the same count and ends.
#[gpui_kit::test]
async fn new_rows_with_the_same_ends_count_their_own_matches(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, view) = open(cx, core);
    let mut lines = Feed::new(100);
    for text in ["ERROR a x", "ERROR b", "info c x", "ERROR d x"] {
        lines.buffer.push(LogLine::parse(text, false));
    }
    feed(cx, &view, lines.streaming());
    view.update(cx, |v, cx| v.set_query("error".into(), cx));
    run(cx, window, "logs::CycleLogLevels", serde_json::Value::Null);
    until_rows(cx, window, &view, 3).await;
    cx.wait_for(window, WAIT, |_, cx| !view.read(cx).searching)
        .await;
    assert_eq!(view.read_with(cx, |v, _| v.shown_match_count().0), 3);
    // Rows 0, 2 and 3: the same count and ends, two of them errors.
    view.update(cx, |v, _| {
        let spec = flint_core::FilterSpec {
            query: Some(flint_core::SearchQuery::new("x")),
            ..Default::default()
        };
        let mut filter = flint_core::LogFilter::new(spec);
        filter.update(&v.snapshot.lines);
        assert_eq!(v.install_filter(filter), 3);
        assert_eq!(v.shown_match_count().0, 2);
    });
}

// covers UP-48: in a filtered tab showing nothing, Jump to Newest still follows the tail, and a
// selection the filter hides can still be cleared (ending the pause it started).
#[gpui_kit::test]
async fn an_empty_filtered_tab_jumps_and_clears_its_selection(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, view) = open(cx, core);
    let mut lines = Feed::new(100);
    feed(cx, &view, lines.push(0, 4).streaming());
    draw(cx, window);
    view.update(cx, |v, _| v.selection = Some(LineSelection::new(0, 3)));
    run(cx, window, "logs::CycleLogLevels", serde_json::Value::Null);
    until_rows(cx, window, &view, 0).await;
    view.read_with(cx, |v, _| {
        assert!(v.can_jump_to_end());
        assert!(v.is_selecting());
        assert!(!v.has_selection());
    });
    run(cx, window, "logs::JumpToEnd", serde_json::Value::Null);
    run(cx, window, "logs::ClearSelection", serde_json::Value::Null);
    view.read_with(cx, |v, _| assert!(v.selection.is_none()));
}

// covers #268: a workload tab's streams button lists each container with its state, the ones that
// failed first and with what the error means, and Escape closes it.
#[gpui_kit::test]
async fn the_streams_list_shows_each_pod_and_why_one_failed(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, view) = open_request(cx, core, workload_request());
    let stream = |pod: &str, state| {
        StreamStatus::new(
            Arc::new(LineSource::new(pod, "app")),
            format!("uid-{pod}"),
            state,
        )
    };
    let pods = PodSetStatus {
        selector: Some("app=web".into()),
        pods: 3,
        streams: vec![
            stream("web-1", LogState::Streaming),
            stream(
                "web-2",
                LogState::Ended {
                    hop: Default::default(),
                    error: Some(
                        "Forbidden: pods \"web-2\" is forbidden\nAuthorization: Bearer \
                         abcdefghijklmnop0123456789"
                            .into(),
                    ),
                    pod_deleted: false,
                },
            ),
            stream(
                "web-3",
                LogState::Waiting {
                    wait: flint_core::logs::ContainerWait::NotStarted(Some(
                        "ImagePullBackOff".into(),
                    )),
                },
            ),
        ],
        waiting: 1,
        capped: 2,
        max_streams: 32,
    };
    let mut lines = Feed::new(10);
    let mut snapshot = (*lines.streaming()).clone();
    snapshot.pods = Some(Arc::new(pods));
    feed(cx, &view, Arc::new(snapshot));
    draw(cx, window);
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("log-streams").is_some()
    })
    .await;
    cx.update_window(window, |_, window, cx| window.click("log-streams", cx))
        .unwrap();
    let entries = menu_entries(cx, window);
    assert_eq!(
        entries,
        [
            "web-2/app · Failed · You don't have permission to read this pod's logs.",
            // What the server said, on one line and without the credential it carried.
            "Forbidden: pods \"web-2\" is forbidden Authorization: Bearer [REDACTED:authorization]",
            "Retry web-2/app",
            "web-3/app · Container hasn't started: ImagePullBackOff",
            "web-1/app · Streaming",
            // The separator, then what the containers without a stream wait for.
            "",
            "1 container not started yet: read once they start.",
            "2 containers not read: at most 32 streams are read at once. They start as others end.",
        ],
        "the failed one first, with its error"
    );
    press(cx, window, "escape");
}

// covers #265: a range is a choice of the tab: the range menu offers the presets with the current
// one checked, and choosing one keeps the earlier lines until the first new lines arrive.
#[gpui_kit::test]
async fn choosing_a_range_keeps_the_rows_and_matches_until_new_lines_arrive(
    cx: &mut TestAppContext,
) {
    let (core, _dir) = core();
    let (window, view) = open(cx, core);
    let mut lines = Feed::new(100);
    feed(cx, &view, lines.push(0, 30).streaming());
    draw(cx, window);
    view.update(cx, |v, cx| v.set_query("line 1".into(), cx));
    run(cx, window, "logs::CycleLogLevels", serde_json::Value::Null);
    // The errors: lines 4, 9, 14, 19, 24 and 29.
    until_rows(cx, window, &view, 6).await;
    assert_eq!(state(cx, &view)["tab"]["range"], "All lines");
    cx.update_window(window, |_, window, cx| window.click("log-range", cx))
        .unwrap();
    assert_eq!(
        menu_entries(cx, window),
        [
            "All lines",
            "Newest 100 lines",
            "Newest 1,000 lines",
            "Last 5 min",
            "Last 1 h",
            "Last 24 h",
        ]
    );
    press(cx, window, "escape");

    cx.wait_for(window, WAIT, |_, cx| !view.read(cx).searching)
        .await;
    run(cx, window, "logs::NextMatch", serde_json::Value::Null);
    run(cx, window, "logs::SelectAllLines", serde_json::Value::Null);
    let earlier = view.read_with(cx, |v, _| (v.selection, v.current_match, v.search.count()));
    assert!(earlier.0.is_some() && earlier.1.is_some() && earlier.2 > 0);
    run(
        cx,
        window,
        "logs::SetLogRange",
        serde_json::json!({"last_seconds": 3600}),
    );
    view.update(cx, |v, _| v.stop_streaming());
    let mut fresh = Feed::new(100);
    for state in [LogState::Connecting, LogState::Streaming] {
        feed(cx, &view, fresh.snapshot(state, false, 0));
        draw(cx, window);
        view.read_with(cx, |v, _| {
            assert_eq!(v.snapshot.lines.len(), 30);
            assert_eq!(v.list.item_count(), 6);
            assert_eq!((v.selection, v.current_match, v.search.count()), earlier);
            let note = v.range_notice().unwrap();
            assert!(note.contains("Earlier lines are kept"), "{note}");
        });
    }
    feed(cx, &view, fresh.push(100, 105).streaming());
    draw(cx, window);
    let tab = state(cx, &view)["tab"].clone();
    assert_eq!(tab["range"], "Last 1 h");
    assert_eq!(tab["lines"], 5);
    assert_eq!(tab["search"]["query"], "line 1");
    assert_eq!(tab["filter"]["levels"], "Warn+");
    view.read_with(cx, |v, _| {
        assert!(v.selection.is_none() && v.current_match.is_none());
        assert_eq!(v.list.item_count(), 1);
        assert!(v.range_notice().is_none());
        assert_eq!(v.snapshot.lines.get(0).unwrap().text.as_ref(), "line 100");
    });
    // The same range again changes nothing; the buffer's returns to the default.
    run(
        cx,
        window,
        "logs::SetLogRange",
        serde_json::json!({"last_seconds": 3600}),
    );
    run(cx, window, "logs::SetLogRange", serde_json::json!({}));
    assert_eq!(state(cx, &view)["tab"]["range"], "All lines");
}

#[gpui_kit::test]
async fn failed_and_empty_ranges_keep_the_earlier_lines(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, view) = open(cx, core);
    let mut earlier = Feed::new(10);
    feed(cx, &view, earlier.push(0, 5).streaming());
    for (error, message) in [
        (Some("Forbidden".to_owned()), "Range change failed"),
        (None, "No lines found in this range"),
    ] {
        view.update(cx, |v, cx| {
            v.set_range(flint_core::LogRange::Tail(100), cx);
            v.stop_streaming();
            // The new session's cutoff cannot evict rows from the preceding session.
            v.set_trim_cutoff(10);
        });
        let ended = LogState::Ended {
            error,
            hop: Default::default(),
            pod_deleted: false,
        };
        feed(cx, &view, Feed::new(10).snapshot(ended, false, 0));
        draw(cx, window);
        view.read_with(cx, |v, _| {
            assert_eq!(v.snapshot.lines.len(), 5);
            assert_eq!(v.list.item_count(), 5);
            assert_eq!(
                v.range_notice(),
                Some(format!("{message}. Earlier lines are kept."))
            );
        });
    }
}

#[gpui_kit::test]
async fn a_workload_with_no_remaining_reader_shows_the_stream_failure(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, view) = open_request(cx, core, workload_request());
    let mut fresh = Feed::new(10);
    let mut failed = fresh.streaming();
    let stream = |pod: &str, reason: &str| {
        StreamStatus::new(
            Arc::new(LineSource::new(pod, "app")),
            format!("uid-{pod}"),
            LogState::Ended {
                error: Some(reason.into()),
                hop: Default::default(),
                pod_deleted: false,
            },
        )
    };
    Arc::make_mut(&mut failed).pods = Some(Arc::new(PodSetStatus {
        pods: 2,
        streams: vec![
            stream("web-1", "Permission denied"),
            stream("web-2", "Log missing"),
        ],
        ..Default::default()
    }));
    let reason = "Stream failed: Permission denied · See Streams for details.";
    feed(cx, &view, failed.clone());
    draw(cx, window);
    let texts = drawn_texts(cx, window);
    assert!(texts.iter().any(|text| text == reason));
    assert!(!texts.iter().any(|text| text == "Waiting for log lines…"));
    view.read_with(cx, |v, _| {
        assert_eq!(v.tab_status(), TabStatus::Failed);
        assert_eq!(v.tab_status_text(), reason);
        assert_eq!(v.status_state().1, reason);
    });

    let mut partial = (*failed).clone();
    Arc::make_mut(partial.pods.as_mut().unwrap()).streams[1].state = LogState::Streaming;
    feed(cx, &view, Arc::new(partial));
    view.read_with(cx, |v, _| assert_eq!(v.tab_status(), TabStatus::Partial));

    feed(cx, &view, Feed::new(10).push(0, 3).streaming());
    view.update(cx, |v, cx| {
        v.set_range(flint_core::LogRange::Tail(100), cx);
        v.stop_streaming();
    });
    feed(cx, &view, failed);
    view.read_with(cx, |v, _| {
        assert_eq!(v.snapshot.lines.len(), 3);
        assert_eq!(v.tab_status(), TabStatus::Failed);
        assert_eq!(
            v.range_notice(),
            Some(format!(
                "Range change failed. {reason} Earlier lines are kept."
            ))
        );
    });
}

// covers UP-42 (#1459): Close Ended Dock Tabs leaves a workload's tab whose streams all failed, as
// it still follows its pods, and takes it once its session ended.
#[gpui_kit::test]
async fn close_ended_leaves_a_workload_tab_that_still_follows(cx: &mut TestAppContext) {
    use crate::ui::dock::{Dock, DockTab, TabKey};
    use crate::ui::dock_model::TabCluster;
    let (core, _dir) = core();
    let (window, view) = open_request(cx, core, workload_request());
    let (dock, tab) = cx
        .update_window(window, |_, window, cx| {
            let dock = cx.new(Dock::new);
            let tab = dock.update(cx, |dock, cx| {
                let shown = view.clone();
                let key = TabKey::Logs(workload_request());
                let cluster = TabCluster::new("kind-alpha", None);
                dock.open(key, cluster, |_, _| DockTab::Logs(shown), window, cx)
            });
            (dock, tab)
        })
        .unwrap();
    let ended = |error: &str| LogState::Ended {
        error: Some(error.into()),
        hop: Default::default(),
        pod_deleted: false,
    };
    let mut source = Feed::new(10);
    let mut failed = source.streaming();
    Arc::make_mut(&mut failed).pods = Some(Arc::new(PodSetStatus {
        pods: 1,
        streams: vec![StreamStatus::new(
            Arc::new(LineSource::new("web-1", "app")),
            "uid-web-1",
            ended("Permission denied"),
        )],
        ..Default::default()
    }));
    feed(cx, &view, failed);
    view.read_with(cx, |v, _| assert_eq!(v.tab_status(), TabStatus::Failed));
    let none: [u64; 0] = [];
    assert_eq!(dock.read_with(cx, |d, cx| d.ended_tabs(cx)), none);
    feed(cx, &view, source.snapshot(ended("gone"), false, 0));
    assert_eq!(dock.read_with(cx, |d, cx| d.ended_tabs(cx)), [tab]);
}

// covers #265: a range takes one of a line count, seconds and a time, each above zero.
#[test]
fn a_range_action_is_checked() {
    use crate::ui::registry::SetLogRange;
    use flint_core::LogRange;

    let check = |tail, last_seconds, since: Option<&str>| {
        LogView::check_range(&SetLogRange {
            tail,
            last_seconds,
            since: since.map(str::to_owned),
        })
    };
    assert_eq!(check(None, None, None).unwrap(), LogRange::Buffer);
    assert_eq!(check(Some(100), None, None).unwrap(), LogRange::Tail(100));
    assert_eq!(check(None, Some(300), None).unwrap(), LogRange::Last(300));
    let at = "2024-05-01T12:00:00Z";
    assert_eq!(
        check(None, None, Some(at)).unwrap(),
        LogRange::Since(at.parse().unwrap())
    );
    for refused in [
        check(Some(0), None, None),
        check(None, Some(0), None),
        check(Some(1), Some(1), None),
        check(None, None, Some("yesterday")),
        check(Some(1), None, Some(at)),
    ] {
        assert!(refused.is_err(), "{refused:?}");
    }
    // What a menu entry performs is the range it names.
    for range in LogRange::PRESETS
        .into_iter()
        .chain([LogRange::Since(at.parse().unwrap())])
    {
        let action = crate::ui::log_model::range_action(range);
        assert_eq!(LogView::check_range(&action).unwrap(), range);
    }
}

// covers #265: a new range keeps what the tab had: the dock does not tell the new session again
// that its tab is the one shown, so it is told here, and Pause stays on (the new stream starts
// paused).
#[gpui_kit::test]
async fn a_new_range_keeps_the_shown_tab_and_the_pause(cx: &mut TestAppContext) {
    let (_server, _dir, window, view) = on_fake_api(
        cx,
        LogSubject::Pod(LogTarget {
            namespace: "demo".into(),
            pod: "talker".into(),
            container: Some("app".into()),
        }),
    );
    let mut lines = Feed::new(100);
    feed(cx, &view, lines.push(0, 3).streaming());
    view.read_with(cx, |v, _| v.set_shown(true));
    run(cx, window, "logs::TogglePause", serde_json::Value::Null);
    run(
        cx,
        window,
        "logs::SetLogRange",
        serde_json::json!({"tail": 100}),
    );
    view.update(cx, |v, _| v.stop_streaming());
    view.read_with(cx, |v, _| {
        assert!(v.is_shown(), "the shown tab keeps the budget's protection");
        assert!(v.is_paused(), "the pause stays");
        assert!(v.session.is_paused(), "and the new stream starts paused");
    });
    let mut pending = Feed::new(100);
    for held_back in [0, 2] {
        feed(
            cx,
            &view,
            pending.snapshot(LogState::Streaming, true, held_back),
        );
        view.read_with(cx, |v, _| {
            assert_eq!(
                v.range_notice().as_deref(),
                Some("Tab paused. New lines are held until resumed. Earlier lines are kept.")
            );
        });
    }
    run(cx, window, "logs::TogglePause", serde_json::Value::Null);
    feed(cx, &view, pending.push(3, 5).streaming());
    view.read_with(cx, |v, _| assert!(v.range_notice().is_none()));
}

// covers #265: a filtered tab's new range shows only the lines its filter passes, from the very
// first ones that come: none waits for a scan unfiltered, so none is saved either.
#[gpui_kit::test]
async fn a_new_range_filters_its_first_lines(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, view) = open(cx, core);
    let mut lines = Feed::new(100);
    feed(cx, &view, lines.push(0, 10).streaming());
    draw(cx, window);
    run(cx, window, "logs::CycleLogLevels", serde_json::Value::Null);
    until_rows(cx, window, &view, 2).await;
    run(
        cx,
        window,
        "logs::SetLogRange",
        serde_json::json!({"last_seconds": 300}),
    );
    view.update(cx, |v, _| v.stop_streaming());
    // The new session's first lines: an error every fifth.
    let mut fresh = Feed::new(100);
    feed(cx, &view, fresh.push(0, 10).streaming());
    view.read_with(cx, |v, _| {
        assert!(v.is_filtered(), "filtered from its first lines");
        assert!(v.row_count() <= 2, "no line the filter hides is shown");
    });
    draw(cx, window);
    assert_eq!(rows(cx, &view), [4, 9], "the errors only");
}

// covers #265: the palette's Set Log Range… asks which of the range menu's choices to read
// rather than run at once; the exact form is for automation only.
#[test]
fn the_palette_asks_which_range() {
    use crate::ui::log_model::RANGE_CHOICES;
    use crate::ui::registry::{ArgKind, Visibility, find};
    let spec = find("logs::ChooseLogRange").expect("registered");
    assert_eq!(spec.label, "Set Log Range…");
    assert_eq!(spec.visibility, Visibility::Palette);
    assert!(spec.args[0].required);
    assert_eq!(spec.args[0].kind, ArgKind::Choice(&RANGE_CHOICES));
    let exact = find("logs::SetLogRange").expect("registered");
    assert_eq!(exact.visibility, Visibility::Hidden);
}

/// A log tab on the fake API server's context reading `subject`, its session streaming from
/// it, with pod `talker`'s container `app` logging.
fn on_fake_api(
    cx: &mut TestAppContext,
    subject: LogSubject,
) -> (
    flint_e2e::fake_api::FakeApiServer,
    tempfile::TempDir,
    AnyWindowHandle,
    Entity<LogView>,
) {
    on_fake_api_with(cx, subject, |_| {})
}

/// [`on_fake_api`], with `setup` run on the server before the session opens.
fn on_fake_api_with(
    cx: &mut TestAppContext,
    subject: LogSubject,
    setup: impl FnOnce(&flint_e2e::fake_api::FakeApiServer),
) -> (
    flint_e2e::fake_api::FakeApiServer,
    tempfile::TempDir,
    AnyWindowHandle,
    Entity<LogView>,
) {
    use flint_e2e::fake_api::{CONTEXT, ContainerLog, FakeApiServer, FakePod, Options};
    let server = FakeApiServer::start_blocking(Options::default()).unwrap();
    server.add_pod(FakePod::new("demo", "talker", &["app"]).label("app", "talker"));
    server.append_log(&ContainerLog::new("demo", "talker"), "hello\n");
    setup(&server);
    let dir = tempfile::tempdir().unwrap();
    let kubeconfig = dir.path().join("kubeconfig");
    server.write_kubeconfig(&kubeconfig, Some("demo")).unwrap();
    let core = CoreHandle::start(CoreConfig {
        config_dir: dir.path().join("config"),
        settings: Settings::default(),
        settings_error: None,
        kubeconfig_base: vec![kubeconfig],
        home: None,
        watch_files: false,
        watch_timing: Default::default(),
    })
    .unwrap();
    core.send(flint_core::Command::Activate(CONTEXT.to_owned()));
    let request = LogRequest {
        cluster: CONTEXT.into(),
        subject,
        previous: false,
    };
    let (window, view) = open_request(cx, core, request);
    (server, dir, window, view)
}

/// Waits until the fake API server has had a log request whose query passes `pred`.
async fn until_log_request(
    cx: &mut TestAppContext,
    server: &flint_e2e::fake_api::FakeApiServer,
    what: &str,
    pred: impl Fn(&flint_e2e::fake_api::Query) -> bool,
) {
    let deadline = std::time::Instant::now() + WAIT;
    while !server
        .log_requests()
        .iter()
        .any(|r| pred(&r.parsed_query()))
    {
        assert!(
            std::time::Instant::now() < deadline,
            "{what}: never asked for"
        );
        cx.background_executor
            .timer(Duration::from_millis(20))
            .await;
        cx.run_until_parked();
    }
}

// covers #265: the stream a range reopens asks the API server for that range, as `tailLines` or
// `sinceSeconds`: in a pod's tab, and in a workload's for each container.
#[gpui_kit::test]
async fn a_new_range_is_asked_of_the_api_server(cx: &mut TestAppContext) {
    let pod = LogSubject::Pod(LogTarget {
        namespace: "demo".into(),
        pod: "talker".into(),
        container: Some("app".into()),
    });
    let (server, _dir, window, view) = on_fake_api_with(cx, pod, |server| {
        use flint_e2e::fake_api::{Fault, Gvr, Verb};
        server.inject(
            Fault::forbidden()
                .on(&Gvr::core("pods"))
                .verb(Verb::Get)
                .named("talker")
                .times(1),
        );
    });
    view.update(cx, |v, cx| v._pump = LogView::pump(&v.session, cx));
    cx.wait_for(window, WAIT, |_, cx| {
        !view.read(cx).snapshot.lines.is_empty()
    })
    .await;
    run(
        cx,
        window,
        "logs::SetLogRange",
        serde_json::json!({"tail": 100}),
    );
    until_log_request(cx, &server, "the pod's newest 100 lines", |q| {
        q.tail_lines == Some(100) && q.since_seconds.is_none()
    })
    .await;

    cx.wait_for(window, WAIT, |_, cx| {
        let v = view.read(cx);
        !v.retaining_range && v.snapshot.follow_notice.is_some()
    })
    .await;
    draw(cx, window);
    view.read_with(cx, |v, _| {
        assert!(
            v.snapshot
                .follow_notice
                .is_some_and(|text| text.contains("replacement pod cannot be detected"))
        );
    });

    let workload = LogSubject::Workload(WorkloadTarget {
        namespace: "demo".into(),
        pods: PodSet::Selector("app=talker".into()),
        container: None,
    });
    let (server, _dir, window, _view) = on_fake_api(cx, workload);
    run(
        cx,
        window,
        "logs::ChooseLogRange",
        serde_json::json!({"range": "last_5_min"}),
    );
    until_log_request(cx, &server, "the workload's last 5 minutes", |q| {
        q.since_seconds == Some(300) && q.container.as_deref() == Some("app")
    })
    .await;
}

#[gpui_kit::test]
async fn changing_range_after_pod_replacement_keeps_the_original_lines(cx: &mut TestAppContext) {
    use flint_e2e::fake_api::{ContainerLog, FakePod};

    let pod = LogSubject::Pod(LogTarget {
        namespace: "demo".into(),
        pod: "talker".into(),
        container: Some("app".into()),
    });
    let (server, _dir, window, view) = on_fake_api(cx, pod);
    view.update(cx, |v, cx| v._pump = LogView::pump(&v.session, cx));
    cx.wait_for(window, WAIT, |_, cx| {
        !view.read(cx).snapshot.lines.is_empty()
    })
    .await;
    server.replace_pod("demo", "talker", FakePod::new("demo", "talker", &["app"]));
    server.append_log(&ContainerLog::new("demo", "talker"), "replacement\n");

    for tail in [100, 50] {
        view.update(cx, |v, cx| {
            v.set_range(flint_core::LogRange::Tail(tail), cx)
        });
        cx.wait_for(window, WAIT, |_, cx| {
            matches!(view.read(cx).snapshot.state, LogState::PodReplaced { .. })
        })
        .await;
        view.read_with(cx, |v, _| {
            assert_eq!(v.snapshot.lines.len(), 1);
            assert_eq!(&*v.snapshot.lines.get(0).unwrap().text, "hello");
        });
        draw(cx, window);
        assert!(drawn_texts(cx, window).contains(&crate::ui::log_model::replaced_text("talker")));
    }
}

/// A quick measure of what one frame of a log tab costs while lines stream in fast: each frame
/// appends 200 lines to a full 10,000-line buffer and feeds the new snapshot (the tab follows
/// the tail), then forces a refresh; a sample is the
/// snapshot update plus its draws. Ignored: run it with an optimized build, `--ignored --nocapture`.
#[gpui_kit::test]
#[ignore = "measurement: run with --release --ignored --nocapture"]
async fn measure_frame_cost_with_a_fast_log_stream(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, view) = open(cx, core);
    let mut lines = Feed::new(10_000);
    feed(cx, &view, lines.push(0, 10_000).streaming());
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find(line_id(9_999)).is_some()
    })
    .await;
    let frames = 300usize;
    let mut times = Vec::with_capacity(frames);
    for n in 0..frames as u64 {
        let started = std::time::Instant::now();
        let snapshot = lines.push(10_000 + n * 200, 10_200 + n * 200).streaming();
        feed(cx, &view, snapshot);
        cx.update_window(window, |_, window, _| window.refresh())
            .unwrap();
        cx.run_until_parked();
        times.push(started.elapsed());
    }
    times.sort();
    let (p50, p95) = (times[frames / 2], times[frames * 95 / 100]);
    eprintln!(
        "fast log stream: p50 {p50:?}, p95 {p95:?} per sample, update + draws (headless, {frames} frames)"
    );
}

// covers #268: Retry reads the failed pod's stream again and no other: the API server gets one
// more log request for that pod, none for the one still reading, and a stream that is not failed
// ignores it.
#[gpui_kit::test]
async fn retry_reads_only_the_failed_pods_stream_again(cx: &mut TestAppContext) {
    use flint_e2e::fake_api::{ContainerLog, FakePod, Fault, Gvr};
    let workload = LogSubject::Workload(WorkloadTarget {
        namespace: "demo".into(),
        pods: PodSet::Selector("app=talker".into()),
        container: None,
    });
    let (server, _dir, _window, view) = on_fake_api_with(cx, workload, |server| {
        server.add_pod(FakePod::new("demo", "refused", &["app"]).label("app", "talker"));
        server.append_log(&ContainerLog::new("demo", "refused"), "late\n");
        server.inject(
            Fault::forbidden()
                .on(&Gvr::new("", "v1", "pods"))
                .named("refused")
                .subresource("log")
                .times(1),
        );
    });
    let asked = |pod: &str| {
        server
            .log_requests()
            .iter()
            .filter(|r| r.path.contains(&format!("/pods/{pod}/log")))
            .count()
    };
    until_pods(cx, &view, |p| p.failed() == 1 && p.live() == 1).await;
    let streams = view.read_with(cx, |v, _| v.session.peek().pods.clone().unwrap());
    let uid = |pod: &str| {
        streams
            .streams
            .iter()
            .find(|s| s.source.pod() == pod)
            .unwrap()
            .uid
            .clone()
    };
    let (talker_before, refused_before) = (asked("talker"), asked("refused"));
    assert!(talker_before >= 1 && refused_before >= 1);

    // The pod still reading, and a recreated one under the failed pod's name: nothing opens.
    view.read_with(cx, |v, _| {
        v.retry_stream("talker", &uid("talker"), "app");
        v.retry_stream("refused", "another-uid", "app");
    });
    std::thread::sleep(Duration::from_millis(300));
    cx.run_until_parked();
    assert_eq!(
        (asked("talker"), asked("refused")),
        (talker_before, refused_before)
    );

    view.read_with(cx, |v, _| v.retry_stream("refused", &uid("refused"), "app"));
    until_pods(cx, &view, |p| p.failed() == 0 && p.live() == 2).await;
    assert_eq!(asked("refused"), refused_before + 1);
    assert_eq!(asked("talker"), talker_before, "the other stream stayed");
}

// covers #268: a retry must confirm the pod is still the one listed, since the pod watch may be
// behind. Where getting the pod is not allowed, the retry is refused, saying why, and the log is
// never opened by name.
#[gpui_kit::test]
async fn a_retry_that_cannot_confirm_the_pod_is_refused(cx: &mut TestAppContext) {
    use flint_e2e::fake_api::{ContainerLog, FakePod, Fault, Gvr, Verb};
    let workload = LogSubject::Workload(WorkloadTarget {
        namespace: "demo".into(),
        pods: PodSet::Selector("app=talker".into()),
        container: None,
    });
    let (server, _dir, _window, view) = on_fake_api_with(cx, workload, |server| {
        server.add_pod(FakePod::new("demo", "refused", &["app"]).label("app", "talker"));
        server.append_log(&ContainerLog::new("demo", "refused"), "late\n");
        // Neither the pod nor its log may be read: the first open skips the pod check it may
        // not make, and fails on the log.
        server.inject(
            Fault::forbidden()
                .on(&Gvr::new("", "v1", "pods"))
                .named("refused")
                .verb(Verb::Get),
        );
    });
    let asked = || {
        server
            .log_requests()
            .iter()
            .filter(|r| r.path.contains("/pods/refused/log"))
            .count()
    };
    until_pods(cx, &view, |p| p.failed() == 1 && p.live() == 1).await;
    let before = asked();
    assert!(before >= 1);
    let uid = view.read_with(cx, |v, _| {
        let pods = v.session.peek().pods.clone().unwrap();
        let refused = pods.streams.iter().find(|s| s.source.pod() == "refused");
        refused.unwrap().uid.clone()
    });

    view.read_with(cx, |v, _| v.retry_stream("refused", &uid, "app"));
    until_pods(cx, &view, |p| {
        p.streams.iter().any(|s| {
            s.source.pod() == "refused"
                && matches!(&s.state, LogState::Ended { error: Some(e), .. }
                    if e.starts_with("Retry refused") && e.contains("Reopen the logs"))
        })
    })
    .await;
    assert_eq!(asked(), before, "the log was not opened by name");
}

/// A workspace whose only context is the fake API server's, shown, with a workload tab reading
/// `app=talker`: `talker` streams, `refused`'s log is refused once, and `other`'s always.
async fn workspace_on_fake_api(
    cx: &mut TestAppContext,
    dir: &std::path::Path,
) -> (
    flint_e2e::fake_api::FakeApiServer,
    crate::ui::support_tests::TestWorkspace,
    Entity<LogView>,
) {
    use flint_e2e::fake_api::{CONTEXT, ContainerLog, FakeApiServer, FakePod, Fault, Gvr, Options};
    let server = FakeApiServer::start_blocking(Options::default()).unwrap();
    for pod in ["talker", "refused", "other"] {
        server.add_pod(FakePod::new("demo", pod, &["app"]).label("app", "talker"));
        server.append_log(&ContainerLog::new("demo", pod), "hello\n");
    }
    let log = |pod: &str| {
        Fault::forbidden()
            .on(&Gvr::new("", "v1", "pods"))
            .named(pod)
            .subresource("log")
    };
    server.inject(log("refused").times(1));
    server.inject(log("other"));
    let t = crate::ui::support_tests::open_workspace_with(cx, dir, |dir, _| {
        let path = dir.join("fake-kubeconfig");
        server.write_kubeconfig(&path, Some("demo")).unwrap();
        vec![path]
    })
    .await;
    t.activate(cx, CONTEXT).await;
    t.dispatch(
        cx,
        "logs::OpenSelectorLogs",
        serde_json::json!({"namespace": "demo", "selector": "app=talker"}),
    )
    .unwrap();
    let view = t
        .workspace
        .read_with(cx, |ws, cx| ws.dock_view().read(cx).active_log().cloned())
        .expect("the workload's tab");
    (server, t, view)
}

// covers #268: Retry from the palette or the streams list goes through the workspace to the tab's
// own session: the core reads exactly that pod's stream again, and no other. Once the tab's
// session has ended (its cluster was disconnected, then connected again), Retry is no longer
// offered and is refused, saying to reopen the logs.
#[gpui_kit::test]
async fn a_retry_through_the_workspace_reads_that_pod_until_the_session_ends(
    cx: &mut TestAppContext,
) {
    use flint_e2e::fake_api::CONTEXT;
    let dir = tempfile::tempdir().unwrap();
    let (server, t, view) = workspace_on_fake_api(cx, dir.path()).await;
    let asked = |pod: &str| {
        server
            .log_requests()
            .iter()
            .filter(|r| r.path.contains(&format!("/pods/{pod}/log")))
            .count()
    };
    until_pods(cx, &view, |p| p.failed() == 2 && p.live() == 1).await;
    let uid = |pod: &str| {
        view.read_with(cx, |v, _| {
            let pods = v.session.peek().pods.clone().unwrap();
            let stream = pods.streams.iter().find(|s| s.source.pod() == pod);
            stream.unwrap().uid.clone()
        })
    };
    let (refused_uid, other_uid) = (uid("refused"), uid("other"));
    let before = ["talker", "refused", "other"].map(asked);
    // The tab has drawn the streams the retry names (it checks them against what it shows).
    let deadline = std::time::Instant::now() + WAIT;
    while !view.read_with(cx, |v, _| {
        v.reads_pod("refused", &refused_uid) && v.reads_pod("other", &other_uid)
    }) {
        assert!(std::time::Instant::now() < deadline, "never drawn");
        std::thread::sleep(Duration::from_millis(50));
        cx.run_until_parked();
    }

    t.dispatch(
        cx,
        "logs::RetryPodStream",
        serde_json::json!({"pod": "refused", "container": "app", "uid": refused_uid}),
    )
    .unwrap();
    until_pods(cx, &view, |p| p.failed() == 1 && p.live() == 2).await;
    assert_eq!(
        ["talker", "refused", "other"].map(asked),
        [before[0], before[1] + 1, before[2]],
        "only refused was read again"
    );
    let error = |t: &crate::ui::support_tests::TestWorkspace, cx: &mut TestAppContext| {
        t.workspace
            .read_with(cx, |ws, _| ws.action_error().map(str::to_owned))
            .unwrap_or_default()
    };
    assert_eq!(error(&t, cx), "");

    // Disconnected, then connected again: the tab keeps its ended session.
    t.dispatch(
        cx,
        "workspace::DisconnectCluster",
        serde_json::json!({"cluster": CONTEXT}),
    )
    .unwrap();
    let deadline = std::time::Instant::now() + WAIT;
    while view.read_with(cx, |v, _| v.can_retry()) {
        assert!(
            std::time::Instant::now() < deadline,
            "the session never ended"
        );
        std::thread::sleep(Duration::from_millis(50));
        cx.run_until_parked();
    }
    t.activate(cx, CONTEXT).await;
    cx.run_until_parked();
    cx.update_window(t.window, |_, window, cx| window.render_frame(cx))
        .unwrap();
    cx.update_window(t.window, |_, window, cx| window.click("log-streams", cx))
        .unwrap();
    let entries = menu_entries(cx, t.window);
    assert!(
        !entries.iter().any(|e| e.starts_with("Retry ")),
        "{entries:?}"
    );
    assert!(
        entries
            .iter()
            .any(|e| e == crate::ui::log_model::RETRY_ENDED_NOTE),
        "{entries:?}"
    );
    press(cx, t.window, "escape");

    let _ = t.dispatch(
        cx,
        "logs::RetryPodStream",
        serde_json::json!({"pod": "other", "container": "app", "uid": other_uid}),
    );
    let why = error(&t, cx);
    assert!(why.contains("reopen the logs"), "{why}");
    assert_eq!(asked("other"), before[2], "nothing read");
}

/// Waits, in real time, until the tab's session has published a pod set that passes `pred`: a
/// session on the fake API server answers on the core's threads, not on the test clock.
async fn until_pods(
    cx: &mut TestAppContext,
    view: &Entity<LogView>,
    pred: impl Fn(&flint_core::PodSetStatus) -> bool,
) {
    let deadline = std::time::Instant::now() + WAIT;
    loop {
        let pods = view.read_with(cx, |v, _| v.session.peek().pods.clone());
        if pods.as_deref().is_some_and(&pred) {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the pods never matched: {pods:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

// covers #268: the palette's Read Logs Since a Time… takes a time and reopens the stream from it;
// something that is not a time is refused.
#[gpui_kit::test]
async fn reading_logs_since_a_time_reopens_the_stream_from_it(cx: &mut TestAppContext) {
    use crate::ui::registry::SetLogSince;
    let spec = registry::find("logs::SetLogSince").expect("registered");
    assert_eq!(spec.visibility, registry::Visibility::Palette);
    assert!(spec.args[0].required);
    let since = |since: &str| {
        LogView::check_since(&SetLogSince {
            since: since.into(),
        })
    };
    // The refusal says what is taken; a time to come has nothing to read yet.
    let not_a_time = format!("{:?}", since("yesterday").unwrap_err());
    assert!(not_a_time.contains("RFC 3339"), "{not_a_time}");
    let future = format!("{:?}", since("2999-01-01T00:00:00Z").unwrap_err());
    assert!(future.contains("in the future"), "{future}");
    assert!(
        since("2024-05-01T14:00:00+02:00").is_ok(),
        "an offset is taken"
    );
    let pod = LogSubject::Pod(LogTarget {
        namespace: "demo".into(),
        pod: "talker".into(),
        container: Some("app".into()),
    });
    let (server, _dir, window, view) = on_fake_api(cx, pod);
    run(
        cx,
        window,
        "logs::SetLogSince",
        serde_json::json!({"since": "2024-05-01T12:00:00Z"}),
    );
    view.read_with(cx, |v, _| {
        assert_eq!(v.range_text(), "Since 2024-05-01 12:00 UTC");
    });
    let deadline = std::time::Instant::now() + WAIT;
    while !server
        .log_requests()
        .iter()
        .any(|r| r.query.contains("sinceTime=2024-05-01T12"))
    {
        assert!(
            std::time::Instant::now() < deadline,
            "the stream from the time: never asked for"
        );
        cx.background_executor
            .timer(Duration::from_millis(20))
            .await;
        cx.run_until_parked();
    }
}

/// The texts a window drew, for the headline checks below.
fn drawn_texts(cx: &mut TestAppContext, window: AnyWindowHandle) -> Vec<String> {
    cx.update_window(window, |_, window, _| {
        gpui_kit::base::test_support::texts(window)
            .into_iter()
            .map(|t| t.text().to_owned())
            .collect()
    })
    .unwrap()
}

// covers UP-41, UP-40: every way a log session fails is said in plain words, in the empty tab
// and over the lines a tab already read. Expanding the details shows the full redacted text once.
#[gpui_kit::test]
async fn every_log_failure_is_said_in_plain_words_with_copy_error(cx: &mut TestAppContext) {
    use flint_core::logs::FailedHop;
    let previous = format!(
        "{}: unable to retrieve container logs for containerd://c54f",
        flint_core::logs::PREVIOUS_NOT_AVAILABLE
    );
    let cases: [(&str, FailedHop, &str); 7] = [
        (
            "Forbidden: pods \"web-1\" is forbidden: User \"viewer\" cannot get resource \
             \"pods/log\"",
            FailedHop::Unknown,
            "You don't have permission to read this pod's logs.",
        ),
        (
            "Unauthorized: the server has asked for the client to provide credentials",
            FailedHop::Unknown,
            "The API server rejected your credentials.",
        ),
        (
            "error trying to connect: dial tcp 10.0.0.1:443: connection refused",
            FailedHop::Unknown,
            "Can't reach the API server.",
        ),
        (
            "Get \"https://10.0.0.7:10250/containerLogs/demo/web-1/app\": dial tcp: i/o timeout",
            FailedHop::Node,
            "Can't reach the node running this pod.",
        ),
        (
            "NotFound: pods \"web-1\" not found",
            FailedHop::Unknown,
            "The pod or container was not found.",
        ),
        (
            "unexpected log response with Authorization: Bearer abcdefghijklmnop0123",
            FailedHop::Unknown,
            "Couldn't read the logs.",
        ),
        (
            &previous,
            FailedHop::Unknown,
            crate::ui::log_model::PREVIOUS_NOT_AVAILABLE,
        ),
    ];
    let (core, _dir) = core();
    for (error, hop, headline) in cases {
        for with_lines in [false, true] {
            let (window, view) = open_sized(cx, core.clone(), request(), 900.);
            let mut lines = Feed::new(100);
            let ended = LogState::Ended {
                hop,
                error: Some(error.to_owned()),
                pod_deleted: false,
            };
            let snapshot = if with_lines {
                lines.push(0, 5).snapshot(ended, false, 0)
            } else {
                lines.snapshot(ended, false, 0)
            };
            feed(cx, &view, snapshot);
            cx.wait_for(window, WAIT, |window, _| {
                window.try_find("log-copy-error").is_some()
            })
            .await;
            let texts = drawn_texts(cx, window);
            let detail = flint_core::redact::hide_server_credentials(error);
            assert!(
                texts.iter().any(|t| t.contains(headline)),
                "{error:?} (lines: {with_lines}) should say {headline:?}: {texts:?}"
            );
            assert!(!texts.iter().any(|t| t.contains(&detail)), "{texts:?}");
            assert_eq!(
                view.read_with(cx, |v, _| v.error_text()).as_deref(),
                Some(detail.as_str())
            );
            cx.update_window(window, |_, window, cx| {
                assert_eq!(
                    window.find("log-toggle-details").label(),
                    Some("Show details")
                );
                view.update(cx, |v, cx| v.toggle_error_details(cx));
            })
            .unwrap();
            draw(cx, window);
            let texts = drawn_texts(cx, window);
            assert_eq!(
                texts
                    .iter()
                    .filter(|t| t.contains(&detail))
                    .collect::<Vec<_>>(),
                [&detail]
            );
            assert!(
                !texts.iter().any(|t| t.contains("abcdefghijklmnop0123")),
                "{texts:?}"
            );
            cx.update_window(window, |_, window, cx| {
                assert_eq!(
                    window.find("log-toggle-details").label(),
                    Some("Hide details")
                );
                view.update(cx, |v, cx| v.toggle_error_details(cx));
            })
            .unwrap();
            draw(cx, window);
            assert!(!drawn_texts(cx, window).iter().any(|t| t.contains(&detail)));
        }
    }
}

// covers #349: grouping a filtered workload tab switches the lines and the rows to the new
// order together, so a row is found by its line before and after the new rows land.
#[gpui_kit::test]
async fn grouping_a_filtered_tab_switches_the_rows_and_the_order_together(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, view) = open_request(cx, core, workload_request());
    let mut lines = Feed::new(100);
    for n in 0..20u64 {
        let pod = if n % 2 == 0 { "web-1" } else { "web-2" };
        let error = if n % 5 == 4 { "ERROR " } else { "" };
        let mut line = LogLine::parse(&format!("2024-05-01T12:00:{n:02}Z {error}line {n}"), false);
        line.source = Some(Arc::new(LineSource::new(pod, "app")));
        lines.buffer.push(line);
    }
    feed(cx, &view, lines.streaming());
    draw(cx, window);
    run(cx, window, "logs::CycleLogLevels", serde_json::Value::Null);
    until_rows(cx, window, &view, 4).await;
    assert_eq!(rows(cx, &view), [4, 9, 14, 19]);

    run(cx, window, "logs::ToggleGrouped", serde_json::Value::Null);
    // The new rows are on their way: the lines are still in the order the rows are in.
    let consistent = |cx: &mut TestAppContext| {
        view.read_with(cx, |v, _| {
            let order = v.snapshot.lines.order();
            let found: Vec<_> = (0..v.row_count())
                .map(|ix| v.row_id(ix).and_then(|id| v.row_index(id)))
                .collect();
            (order, found)
        })
    };
    let (order, found) = consistent(cx);
    assert_eq!(order, flint_core::LogOrder::Merged);
    assert_eq!(found, [Some(0), Some(1), Some(2), Some(3)]);

    until_rows(cx, window, &view, 4).await;
    let (order, found) = consistent(cx);
    assert_eq!(order, flint_core::LogOrder::Grouped);
    assert_eq!(found, [Some(0), Some(1), Some(2), Some(3)]);
    // One block per pod: web-1's errors, then web-2's.
    assert_eq!(rows(cx, &view), [4, 14, 9, 19]);
}

// covers #349: when so many lines arrive in the middle of a merged list that it starts over,
// a reader who is not following the tail stays on the line at the top.
#[gpui_kit::test]
async fn a_merged_list_that_starts_over_keeps_the_readers_place(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, view) = open_request(cx, core, workload_request());
    let mut lines = Feed::new(5000);
    let push = |lines: &mut Feed, from: u64, to: u64, odd: u64| {
        for n in from..to {
            let secs = 2 * (n - from) + odd;
            let mut line = LogLine::parse(
                &format!(
                    "2024-05-01T{:02}:{:02}:{:02}Z line {n}",
                    secs / 3600,
                    secs / 60 % 60,
                    secs % 60
                ),
                false,
            );
            line.source = Some(Arc::new(LineSource::new("web-1", "app")));
            lines.buffer.push(line);
        }
    };
    push(&mut lines, 0, 1100, 0);
    feed(cx, &view, lines.streaming());
    draw(cx, window);
    view.update(cx, |v, _| {
        v.list.scroll_to(gpui_kit::ListOffset {
            item_ix: 500,
            offset_in_item: px(0.),
        })
    });
    draw(cx, window);
    let top = |cx: &mut TestAppContext| {
        view.read_with(cx, |v, _| v.row_id(v.list.logical_scroll_top().item_ix))
    };
    assert_eq!(top(cx), Some(500));
    // Every new line lands between two old ones: far more steps than the list takes at once.
    push(&mut lines, 1100, 2200, 1);
    feed(cx, &view, lines.streaming());
    draw(cx, window);
    assert_eq!(top(cx), Some(500));
    assert!(!view.read_with(cx, |v, _| v.list.is_following_tail()));
}

// #1001: a trim that drops one of two interleaved pods from a filtered merged tab is far more
// steps than the list takes at once: it starts over, and the reader stays where they were, on
// the next row when the trim took the one at the top.
#[gpui_kit::test]
async fn a_filtered_merged_tab_trimmed_between_its_rows_keeps_the_readers_place(
    cx: &mut TestAppContext,
) {
    let (core, _dir) = core();
    let (window, view) = open_request(cx, core, workload_request());
    let mut lines = Feed::new(5000);
    // web-1's lines (ids 0..1100) at even seconds, web-2's (ids 1100..2200) at odd ones.
    for (pod, from, odd) in [("web-1", 0u64, 0u64), ("web-2", 1100, 1)] {
        for n in from..from + 1100 {
            let secs = 2 * (n - from) + odd;
            let mut line = LogLine::parse(
                &format!(
                    "2024-05-01T{:02}:{:02}:{:02}Z ERROR line {n}",
                    secs / 3600,
                    secs / 60 % 60,
                    secs % 60
                ),
                false,
            );
            line.source = Some(Arc::new(LineSource::new(pod, "app")));
            lines.buffer.push(line);
        }
    }
    feed(cx, &view, lines.streaming());
    draw(cx, window);
    run(cx, window, "logs::CycleLogLevels", serde_json::Value::Null);
    until_rows(cx, window, &view, 2200).await;
    // Row 500 is web-1's line 250, which the trim drops; web-2's line 250 comes after it.
    view.update(cx, |v, _| {
        v.list.scroll_to(gpui_kit::ListOffset {
            item_ix: 500,
            offset_in_item: px(0.),
        })
    });
    draw(cx, window);
    let top = |cx: &mut TestAppContext| {
        view.read_with(cx, |v, _| v.row_id(v.list.logical_scroll_top().item_ix))
    };
    assert_eq!(top(cx), Some(250));
    // The shared budget trims web-1's lines: every other row goes, the top one with them.
    view.update(cx, |v, cx| {
        v.list_steps = 0;
        v.set_trim_cutoff(1100);
        let snapshot = v.snapshot.clone();
        v.set_snapshot(snapshot, cx);
        assert!(v.list_steps <= 512, "{} steps in one frame", v.list_steps);
        assert_eq!(v.row_count(), 1100);
        assert_eq!(v.list.item_count(), 1100);
    });
    draw(cx, window);
    assert_eq!(top(cx), Some(1350));
    assert!(!view.read_with(cx, |v, _| v.list.is_following_tail()));
}

// #1001: when a trim takes the reader's top row and every row after it, the reader goes to the
// last row that stays, not back to the first.
#[gpui_kit::test]
async fn a_trim_of_every_row_from_the_top_on_keeps_the_reader_near_the_end(
    cx: &mut TestAppContext,
) {
    let (core, _dir) = core();
    let (window, view) = open_request(cx, core, workload_request());
    let mut lines = Feed::new(5000);
    // web-1 (ids 0..1100) at even seconds 0..2200; web-2 (ids 1100..1700) at odd seconds
    // 1..1200: interleaved for the first 1200 rows, then web-1 alone.
    for (pod, from, count, odd) in [("web-1", 0u64, 1100u64, 0u64), ("web-2", 1100, 600, 1)] {
        for n in from..from + count {
            let secs = 2 * (n - from) + odd;
            let mut line = LogLine::parse(
                &format!(
                    "2024-05-01T{:02}:{:02}:{:02}Z ERROR line {n}",
                    secs / 3600,
                    secs / 60 % 60,
                    secs % 60
                ),
                false,
            );
            line.source = Some(Arc::new(LineSource::new(pod, "app")));
            lines.buffer.push(line);
        }
    }
    feed(cx, &view, lines.streaming());
    draw(cx, window);
    run(cx, window, "logs::CycleLogLevels", serde_json::Value::Null);
    until_rows(cx, window, &view, 1700).await;
    view.update(cx, |v, _| {
        v.list.scroll_to(gpui_kit::ListOffset {
            item_ix: 1500,
            offset_in_item: px(0.),
        })
    });
    draw(cx, window);
    let top = |cx: &mut TestAppContext| {
        view.read_with(cx, |v, _| {
            let ix = v.list.logical_scroll_top().item_ix;
            (ix, v.row_id(ix))
        })
    };
    assert_eq!(top(cx).1, Some(900));
    // The trim drops web-1: every row from the top on, and every other row before it.
    view.update(cx, |v, cx| {
        v.list_steps = 0;
        v.set_trim_cutoff(1100);
        let snapshot = v.snapshot.clone();
        v.set_snapshot(snapshot, cx);
        assert!(v.list_steps <= 512, "{} steps in one frame", v.list_steps);
        assert_eq!(v.row_count(), 600);
    });
    draw(cx, window);
    let (ix, id) = top(cx);
    assert!(ix > 400, "the reader went back to row {ix}");
    assert!(id.is_some_and(|id| id >= 1100));
}

// switching a workload tab from merged to grouped drops the selection: the lines between its
// ends are other lines in the new order, and would be copied without having been selected.
#[gpui_kit::test]
async fn grouping_a_tab_drops_the_selection(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, view) = open_request(cx, core, workload_request());
    let mut lines = Feed::new(100);
    // Merged: a1, b1, a2, b2. Grouped: a1, a2, b1, b2.
    for (n, pod) in ["web-1", "web-2", "web-1", "web-2"].into_iter().enumerate() {
        let mut line = LogLine::parse(&format!("2024-05-01T12:00:{n:02}Z line {n}"), false);
        line.source = Some(Arc::new(LineSource::new(pod, "app")));
        lines.buffer.push(line);
    }
    feed(cx, &view, lines.streaming());
    draw(cx, window);
    // From the first line to the second: in the grouped order that range also holds line 2.
    view.update(cx, |v, _| v.selection = Some(LineSelection::new(0, 1)));
    run(cx, window, "logs::ToggleGrouped", serde_json::Value::Null);
    view.read_with(cx, |v, _| {
        assert_eq!(v.snapshot.lines.order(), flint_core::LogOrder::Grouped);
        assert_eq!(v.selection, None);
        assert!(!v.selection_paused);
    });
}

// a filtered merged tab that catches up on a batch of matches between the ones it shows keeps
// the reader's place, and shows every row.
#[gpui_kit::test]
async fn a_filtered_merged_tab_catching_up_on_many_edits_keeps_the_readers_place(
    cx: &mut TestAppContext,
) {
    let (core, _dir) = core();
    let (window, view) = open_request(cx, core, workload_request());
    let mut lines = Feed::new(5000);
    let push = |lines: &mut Feed, from: u64, to: u64, odd: u64| {
        for n in from..to {
            let secs = 2 * (n - from) + odd;
            let mut line = LogLine::parse(
                &format!(
                    "2024-05-01T{:02}:{:02}:{:02}Z ERROR line {n}",
                    secs / 3600,
                    secs / 60 % 60,
                    secs % 60
                ),
                false,
            );
            line.source = Some(Arc::new(LineSource::new("web-1", "app")));
            lines.buffer.push(line);
        }
    };
    push(&mut lines, 0, 1100, 0);
    feed(cx, &view, lines.streaming());
    draw(cx, window);
    run(cx, window, "logs::CycleLogLevels", serde_json::Value::Null);
    until_rows(cx, window, &view, 1100).await;
    view.update(cx, |v, _| {
        v.list.scroll_to(gpui_kit::ListOffset {
            item_ix: 500,
            offset_in_item: px(0.),
        })
    });
    draw(cx, window);
    let top = |cx: &mut TestAppContext| {
        view.read_with(cx, |v, _| v.row_id(v.list.logical_scroll_top().item_ix))
    };
    assert_eq!(top(cx), Some(500));
    // Every new match lands between two old ones: far more steps than the list takes at once.
    push(&mut lines, 1100, 2200, 1);
    feed(cx, &view, lines.streaming());
    draw(cx, window);
    assert_eq!(view.read_with(cx, |v, _| v.row_count()), 2200);
    assert_eq!(view.read_with(cx, |v, _| v.list.item_count()), 2200);
    assert_eq!(top(cx), Some(500));
    assert!(!view.read_with(cx, |v, _| v.list.is_following_tail()));
}

// a selection made on a filtered tab while its rows are still in the old order is dropped when
// the new order is installed: its range would cover other lines.
#[gpui_kit::test]
async fn a_selection_made_while_the_order_is_pending_is_dropped(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, view) = open_request(cx, core, workload_request());
    let mut lines = Feed::new(100);
    for n in 0..20u64 {
        let pod = if n % 2 == 0 { "web-1" } else { "web-2" };
        let error = if n % 5 == 4 { "ERROR " } else { "" };
        let mut line = LogLine::parse(&format!("2024-05-01T12:00:{n:02}Z {error}line {n}"), false);
        line.source = Some(Arc::new(LineSource::new(pod, "app")));
        lines.buffer.push(line);
    }
    feed(cx, &view, lines.streaming());
    draw(cx, window);
    run(cx, window, "logs::CycleLogLevels", serde_json::Value::Null);
    until_rows(cx, window, &view, 4).await;
    run(cx, window, "logs::ToggleGrouped", serde_json::Value::Null);
    assert!(view.read_with(cx, |v, _| v.order_pending));
    view.update(cx, |v, _| v.selection = Some(LineSelection::new(4, 9)));
    until_rows(cx, window, &view, 4).await;
    view.read_with(cx, |v, _| {
        assert_eq!(v.snapshot.lines.order(), flint_core::LogOrder::Grouped);
        assert_eq!(v.selection, None);
    });
}

// a line that arrives after a pause between the ends of a selection in a display order was never
// selected: the selection ends instead of taking it in.
#[gpui_kit::test]
async fn a_selection_ends_when_a_line_lands_inside_it_in_merged_order(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, view) = open_request(cx, core, workload_request());
    let mut lines = Feed::new(100);
    let push = |lines: &mut Feed, pod: &str, secs: u64| {
        let mut line = LogLine::parse(&format!("2024-05-01T12:00:{secs:02}Z line {secs}"), false);
        line.source = Some(Arc::new(LineSource::new(pod, "app")));
        lines.buffer.push(line);
    };
    push(&mut lines, "web-1", 0);
    push(&mut lines, "web-2", 10);
    feed(cx, &view, lines.streaming());
    draw(cx, window);
    view.update(cx, |v, _| v.selection = Some(LineSelection::new(0, 1)));
    // Nothing new: the selection stays.
    feed(cx, &view, lines.streaming());
    assert_eq!(
        view.read_with(cx, |v, _| v.selection),
        Some(LineSelection::new(0, 1))
    );
    push(&mut lines, "web-1", 5);
    feed(cx, &view, lines.streaming());
    assert_eq!(view.read_with(cx, |v, _| v.selection), None);
}

#[path = "log_continue_tests.rs"]
mod continue_tests;
#[path = "log_exclude_tests.rs"]
mod exclude;

#[path = "log_gaps_tests.rs"]
mod gaps;
