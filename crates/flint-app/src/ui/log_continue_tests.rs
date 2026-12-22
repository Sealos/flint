//! View tests for a log tab that goes on from an ended one ([`super::super::continued`]).

use super::*;

/// The tab in a window of its own that goes on from `ended`.
fn go_on(
    cx: &mut TestAppContext,
    core: CoreHandle,
    ended: &Entity<LogView>,
) -> (AnyWindowHandle, Entity<LogView>) {
    let (request, from) = ended.read_with(cx, |v, _| (v.request().clone(), v.continuation()));
    let read_on = flint_core::handle::ReadOn {
        server: "https://10.0.0.1:6443".into(),
        definition: 1,
        fingerprint: 1,
    };
    let (window, view) = cx.update(|cx| {
        gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
            cx.new(|cx| LogView::continued(core, request, read_on, from, window, cx))
        })
        .unwrap()
    });
    view.update(cx, |view, _| view.stop_streaming());
    draw(cx, window);
    (window, view)
}

/// The line above the first one, as drawn.
fn line(cx: &mut TestAppContext, window: AnyWindowHandle) -> Option<String> {
    draw(cx, window);
    cx.update_window(window, |_, window, _| {
        window
            .try_find("log-continued")
            .and_then(|line| line.label().map(str::to_owned))
    })
    .unwrap()
}

// covers UP-40, UP-48: Reconnect keeps the search, the filters and exclusions, the range and the
// view, hides from the first line on what they hide, and leaves the selection and pause behind.
#[gpui_kit::test]
async fn a_reconnected_tab_is_set_up_as_the_ended_one(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, ended) = open(cx, core.clone());
    let mut lines = Feed::new(1000);
    feed(cx, &ended, lines.push(0, 20).streaming());
    draw(cx, window);
    for action in [
        "logs::ToggleTimestamps",
        "logs::ToggleWrap",
        "logs::ToggleLogRegex",
        "logs::ToggleMatchingOnly",
        "logs::ToggleExclude",
    ] {
        run(cx, window, action, serde_json::Value::Null);
    }
    cx.update_window(window, |_, window, cx| window.input("line 1.", cx))
        .unwrap();
    ended.update(cx, |v, cx| {
        v.set_query("line .*".into(), cx);
        v.set_range(flint_core::LogRange::Tail(500), cx);
        v.stop_streaming();
    });
    cx.run_until_parked();
    let mut lines = Feed::new(1000);
    feed(cx, &ended, lines.push(0, 20).streaming());
    until_rows(cx, window, &ended, 10).await;

    let (window, view) = go_on(cx, core, &ended);
    let set_up = |cx: &mut TestAppContext, view: &Entity<LogView>| {
        view.read_with(cx, |v, _| {
            let mut filter = serde_json::to_value(v.view_state().filter).unwrap();
            // What it found, not how it is set up.
            filter.as_object_mut().unwrap().remove("rows");
            (filter, v.format(), v.wrap, v.range, v.query.clone())
        })
    };
    assert_eq!(set_up(cx, &view), set_up(cx, &ended));
    let asked = view.read_with(cx, |v, _| v.session.options().tail_lines);
    assert_eq!(asked, Some(500), "the session reads that range");
    assert!(!view.read_with(cx, |v, _| v.is_paused()));

    let mut lines = Feed::new(1000);
    feed(cx, &view, lines.push(0, 20).streaming());
    let shown = rows(cx, &view);
    assert!(
        shown.iter().all(|id| *id < 10),
        "never one it hides: {shown:?}"
    );
    until_rows(cx, window, &view, 10).await;
    assert_eq!(rows(cx, &view), (0..10).collect::<Vec<_>>());
}

// covers UP-40: the text of a reconnected tab begins with a line that says so, before and after
// lines come, above whatever row is first; an ordinary tab has none.
#[gpui_kit::test]
async fn a_reconnected_tab_says_where_its_session_starts(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, ended) = open(cx, core.clone());
    let mut lines = Feed::new(100);
    feed(cx, &ended, lines.push(0, 5).streaming());
    assert_eq!(line(cx, window), None);

    let (window, view) = go_on(cx, core, &ended);
    let missing = "lines logged after it may be missing here.";
    let said = line(cx, window).expect("before any line");
    assert!(said.starts_with("Reconnected at "), "{said}");
    assert!(said.ends_with(missing), "{said}");

    let mut lines = Feed::new(3);
    feed(cx, &view, lines.push(0, 3).streaming());
    draw(cx, window);
    let said = line(cx, window).expect("above the first line");
    assert!(said.ends_with("this session starts before it."), "{said}");
    let above = |cx: &mut TestAppContext, first: u64| {
        draw(cx, window);
        cx.update_window(window, |_, window, _| {
            let line = window.find("log-continued").bounds();
            let row = window.find(line_id(first)).bounds();
            (line.bottom() - row.top()).abs() < px(1.)
        })
        .unwrap()
    };
    assert!(above(cx, 0));
    // The first line leaves the buffer: the line stays on top.
    feed(cx, &view, lines.push(3, 5).streaming());
    draw(cx, window);
    assert!(above(cx, 2));
    assert!(line(cx, window).unwrap().ends_with(missing));
}
