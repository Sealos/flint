//! View tests for a log tab's Exclude field ([`super::super::exclude`]).

use super::*;
use crate::ui::view_state::Focus;

/// Types `text` in the focused field.
fn type_text(cx: &mut TestAppContext, window: AnyWindowHandle, text: &str) {
    cx.update_window(window, |_, window, cx| window.input(text, cx))
        .unwrap();
    cx.run_until_parked();
    cx.executor().advance_clock(super::super::SEARCH_DELAY);
}

fn shown(cx: &mut TestAppContext, window: AnyWindowHandle, id: &'static str) -> bool {
    draw(cx, window);
    cx.update_window(window, |_, window, _| window.try_find(id).is_some())
        .unwrap()
}

// covers UP-48: X opens the field, its text hides lines as they arrive, together with Matching
// and the levels, and closing it shows them again.
#[gpui_kit::test]
async fn excluded_lines_stay_hidden_as_lines_arrive(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, view) = open(cx, core);
    let mut lines = Feed::new(1000);
    feed(cx, &view, lines.push(0, 20).streaming());
    assert!(!shown(cx, window, "log-exclude-strip"));

    press(cx, window, "x");
    assert!(shown(cx, window, "log-exclude-strip"));
    assert_eq!(focus_in(cx, window, &view), Some(Focus::LogExclude));
    assert_eq!(rows(cx, &view).len(), 20, "nothing is excluded yet");
    type_text(cx, window, "line 1");
    until_rows(cx, window, &view, 9).await;
    assert_eq!(rows(cx, &view), [0, 2, 3, 4, 5, 6, 7, 8, 9]);
    let filter = view.read_with(cx, |v, _| v.view_state().filter);
    assert_eq!(filter.exclude.as_deref(), Some("line 1"));

    feed(cx, &view, lines.push(20, 22).push(100, 102).streaming());
    draw(cx, window);
    assert_eq!(rows(cx, &view), [0, 2, 3, 4, 5, 6, 7, 8, 9, 20, 21]);

    // With the levels, then with a search too.
    run(cx, window, "logs::CycleLogLevels", serde_json::Value::Null);
    until_rows(cx, window, &view, 2).await;
    assert_eq!(rows(cx, &view), [4, 9]);
    view.update(cx, |v, cx| v.set_query("line 9".into(), cx));
    run(
        cx,
        window,
        "logs::ToggleMatchingOnly",
        serde_json::Value::Null,
    );
    until_rows(cx, window, &view, 1).await;
    assert_eq!(rows(cx, &view), [9]);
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
        serde_json::json!({"levels": "All Levels"}),
    );
    until_rows(cx, window, &view, 11).await;

    // Esc clears the text, then closes the field and goes back to the lines.
    press(cx, window, "escape");
    until_rows(cx, window, &view, 24).await;
    assert!(shown(cx, window, "log-exclude-strip"));
    press(cx, window, "escape");
    assert!(!shown(cx, window, "log-exclude-strip"));
    assert_eq!(focus_in(cx, window, &view), Some(Focus::Log));
    assert!(!view.read_with(cx, |v, _| v.is_filtered()));
}

// covers UP-48: closing the field shows every line at once and keeps its text for next time, so
// no line is ever hidden without the field saying so.
#[gpui_kit::test]
async fn a_closed_exclude_field_hides_nothing_and_keeps_its_text(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, view) = open(cx, core);
    let mut lines = Feed::new(100);
    feed(cx, &view, lines.push(0, 10).streaming());
    press(cx, window, "x");
    type_text(cx, window, "error");
    until_rows(cx, window, &view, 8).await;

    run(cx, window, "logs::ToggleExclude", serde_json::Value::Null);
    assert!(!shown(cx, window, "log-exclude-strip"));
    assert_eq!(rows(cx, &view).len(), 10);
    assert_eq!(
        view.read_with(cx, |v, _| v.view_state().filter.exclude),
        None
    );

    run(cx, window, "logs::ToggleExclude", serde_json::Value::Null);
    until_rows(cx, window, &view, 8).await;
}

// covers UP-48: with Regex the text is a pattern, which can name several texts; one that cannot be
// used says so and hides nothing.
#[gpui_kit::test]
async fn an_exclude_pattern_follows_regex_and_says_when_it_is_broken(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, view) = open_sized(cx, core, request(), 400.);
    let mut lines = Feed::new(100);
    feed(cx, &view, lines.push(0, 10).streaming());
    press(cx, window, "x");
    type_text(cx, window, "line [12]$|error");
    cx.wait_for(window, WAIT, |_, cx| !view.read(cx).filter_pending())
        .await;
    assert_eq!(rows(cx, &view).len(), 10, "plain text matches no line");

    run(cx, window, "logs::ToggleLogRegex", serde_json::Value::Null);
    until_rows(cx, window, &view, 6).await;
    assert_eq!(rows(cx, &view), [0, 3, 5, 6, 7, 8]);
    assert!(!shown(cx, window, "log-exclude-error"));

    type_text(cx, window, "(");
    until_rows(cx, window, &view, 10).await;
    assert!(shown(cx, window, "log-exclude-error"));
}

// covers UP-46, UP-48: Save writes only the rows shown.
#[gpui_kit::test]
async fn a_save_leaves_the_excluded_lines_out(cx: &mut TestAppContext) {
    let (core, dir) = core();
    let (window, view) = open(cx, core);
    let mut lines = Feed::new(100);
    feed(cx, &view, lines.push(0, 5).streaming());
    press(cx, window, "x");
    type_text(cx, window, "line 1");
    until_rows(cx, window, &view, 4).await;

    save_up_to_the_picker(cx, window).await;
    let path = dir.path().join("kept.log");
    let chosen = path.clone();
    cx.simulate_new_path_selection(move |_| Some(chosen));
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("log-note").is_some()
    })
    .await;
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "line 0\nline 2\nline 3\nERROR line 4\n"
    );
}

// covers UP-48: a tab whose every line is excluded says so.
#[gpui_kit::test]
async fn a_tab_with_every_line_excluded_says_why(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, view) = open(cx, core);
    let mut lines = Feed::new(100);
    feed(cx, &view, lines.push(0, 5).streaming());
    press(cx, window, "x");
    type_text(cx, window, "line");
    until_rows(cx, window, &view, 0).await;
    assert!(shown(cx, window, "log-filter-empty"));
    let mut spec = view.read_with(cx, |v, _| v.filter_spec());
    let text = |spec: &flint_core::FilterSpec| crate::ui::log_model::filter_empty_text(spec, 0);
    assert_eq!(text(&spec), "Every line is excluded");
    spec.levels = flint_core::LevelChoice::Errors;
    assert_eq!(text(&spec), "No errors · excluded lines are hidden");
}

// covers UP-48: an open field that is empty, or whose pattern cannot be used, is no filter: it
// starts no new scan and is not named as one beside the search.
#[gpui_kit::test]
async fn a_field_that_excludes_nothing_is_no_filter(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, view) = open_sized(cx, core, request(), 860.);
    let mut lines = Feed::new(100);
    feed(cx, &view, lines.push(0, 10).streaming());
    run(cx, window, "logs::CycleLogLevels", serde_json::Value::Null);
    until_rows(cx, window, &view, 2).await;
    let scans = |cx: &mut TestAppContext| view.read_with(cx, |v, _| v.filter_generation);
    let before = scans(cx);
    let excluded = |cx: &mut TestAppContext| view.read_with(cx, |v, _| v.menu_facts().excluded);

    let toggle = |cx: &mut TestAppContext| {
        run(cx, window, "logs::ToggleExclude", serde_json::Value::Null);
        cx.run_until_parked();
    };
    toggle(cx);
    assert!(!excluded(cx));
    toggle(cx);
    assert_eq!(scans(cx), before, "opened and closed empty");

    toggle(cx);
    type_text(cx, window, "zzz");
    assert!(excluded(cx));
    assert_eq!(scans(cx), before + 1);
    press(cx, window, "escape");
    run(cx, window, "logs::ToggleLogRegex", serde_json::Value::Null);
    let before = scans(cx);
    type_text(cx, window, "(");
    assert!(shown(cx, window, "log-exclude-error"));
    assert!(!excluded(cx));
    toggle(cx);
    assert_eq!(scans(cx), before, "a pattern that cannot be used");
}
