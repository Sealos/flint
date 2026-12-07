//! Real pointer events (UP-150): presses and releases through the window's hit testing, not
//! actions dispatched by name, against the fake API server. They catch what a dispatched action
//! cannot: a row that moves under the pointer, a window-drag row that swallows a press meant for a
//! control, a resize handle that covers content, and a Cmd-click that must start choosing.

use anyhow::{Context as _, Result, ensure};
use flint_e2e::app::{App, AppOptions};
use flint_e2e::fake_api::{FakePod, Gvr};
use serde_json::{Value, json};

use crate::support::*;

const A: &str = TwoClusters::A;
const B: &str = TwoClusters::B;
const NAMESPACE: &str = "demo";

/// Replaces the pods of the fake API server with `names`, all running in [`NAMESPACE`].
fn seed_pods(fake: &flint_e2e::fake_api::FakeApiServer, names: &[&str]) {
    let gvr = Gvr::core("pods");
    for row in fake.rows(&gvr) {
        fake.remove_row(&gvr, row.namespace(), row.name());
    }
    for name in names {
        fake.add_pod(FakePod::new(NAMESPACE, name, &["app"]));
    }
}

/// Starts the app and sizes its window, so a press never lands in a layout that is still moving
/// (the window opens at one size and settles at another).
fn launch(two: &TwoClusters) -> Result<App> {
    let app = App::launch(AppOptions::new(two.kubeconfig()))?;
    app.request("resize_window", json!({"width": 1200, "height": 900}))?;
    Ok(app)
}

/// Presses Open Together once its button and the window have stopped moving, and waits for the
/// set to open.
fn press_open_together(app: &App, shown: &str) -> Result<()> {
    app.wait_for_stable_bounds("open-picked-clusters")?;
    app.click_with("open-picked-clusters", &[])?;
    app.wait_for(shown, Exists(true))?;
    Ok(())
}

/// The element id of the row named `name` in the open list.
fn row_id(state: &Value, name: &str) -> Result<String> {
    state["list"]["rows"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|row| row["name"] == name)
        .and_then(|row| row["id"].as_str())
        .map(str::to_owned)
        .with_context(|| format!("no row {name} in {:?}", row_names(state)))
}

/// The name of the selected row, if any.
fn selected(state: &Value) -> Option<String> {
    state["list"]["rows"]
        .as_array()?
        .iter()
        .find(|row| row["selected"] == true)
        .and_then(|row| row["name"].as_str())
        .map(str::to_owned)
}

fn window_moves(app: &App) -> Result<u64> {
    app.state()?["window_move_requests"]
        .as_u64()
        .context("the state has no window_move_requests")
}

// covers UP-150: a press on a row selects that row even when a snapshot re-sorts the list before
// the button is released (#753).
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_150_a_row_pressed_while_the_list_re_sorts_is_the_one_selected() -> Result<()> {
    let two = TwoClusters::start()?;
    seed_pods(&two.a, &["bravo", "charlie", "delta"]);
    let app = launch(&two)?;
    connect(&app, A)?;
    let state = open_live(&app, "pods", 3)?;
    let before = row_names(&state);
    ensure!(
        before == ["bravo", "charlie", "delta"],
        "rows start in name order: {before:?}"
    );

    let at = app.mouse_down(&row_id(&state, "charlie")?, None, &[])?;
    assert_eq!(
        selected(&app.state()?).as_deref(),
        Some("charlie"),
        "the press selects the row"
    );
    // A pod that sorts first arrives between the press and the release: charlie moves down.
    two.a.add_pod(FakePod::new(NAMESPACE, "alpha", &["app"]));
    let state = app.wait_for("/list/rows", Test::at_least(4))?;
    ensure!(
        row_names(&state) == ["alpha", "bravo", "charlie", "delta"],
        "the new pod moved the rows: {:?}",
        row_names(&state)
    );
    app.mouse_up(at, &[])?;

    let state = app.state()?;
    assert_eq!(
        selected(&state).as_deref(),
        Some("charlie"),
        "the row under the pointer at the press is the one selected"
    );
    app.wait_for("/detail/name", Equals("charlie".into()))?;
    app.quit()?;
    Ok(())
}

// covers UP-150: pressing a control in the header of a cluster view or a set view, enabled or
// disabled, does not start a window move (#755). Only presses on the bare top of the window do.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_150_a_press_on_a_header_control_does_not_move_the_window() -> Result<()> {
    let two = TwoClusters::start()?;
    seed_pods(&two.a, &["web"]);
    seed_pods(&two.b, &["web"]);
    let app = launch(&two)?;
    connect(&app, A)?;
    let start = window_moves(&app)?;

    // A control in a cluster view's header.
    open_live(&app, "pods", 1)?;
    app.click_with("namespace-filter-button", &[])?;
    app.bounds("ns-all")
        .context("the namespace picker did not open")?;
    assert_eq!(window_moves(&app)?, start, "an enabled header button");
    app.press_key("escape")?;

    // The set view's header: its per-cluster controls are disabled.
    app.mark_selected(B);
    app.click_with(&format!("cluster-{B}"), &["secondary"])?;
    app.wait_for("/sets/picked", Equals(json!([A, B])))?;
    press_open_together(&app, "/sets/open")?;
    // The set's own namespace filter, shown over its list of pods (#1116).
    app.click_with("namespace-filter-button", &[])?;
    app.bounds("ns-all")
        .context("the set's namespace picker did not open")?;
    assert_eq!(window_moves(&app)?, start, "the set's namespace filter");
    app.press_key("escape")?;
    until(
        "the namespace picker to close",
        || app.bounds("ns-all").is_err(),
        |closed| *closed,
    )?;
    // The watch controls are each one cluster's setting, so disabled in a set: a press does
    // nothing, and no picker opens.
    let view = |state: &Value| json!([state["header"], state["menu"], state["dialog"]]);
    let before = view(&app.state()?);
    for id in ["keep-watching", "watch-mode"] {
        app.click_with(id, &[])?;
        assert_eq!(window_moves(&app)?, start, "the disabled {id}");
        assert!(app.bounds("ns-all").is_err(), "{id} opened the picker");
    }
    assert_eq!(
        view(&app.state()?),
        before,
        "a press on a disabled control changed the view"
    );
    // The count works: a press on the bare header does ask for a window move.
    let at = app.mouse_down_at((600., 10.), &[])?;
    app.mouse_up(at, &[])?;
    assert_eq!(window_moves(&app)?, start + 1, "the bare set header");
    app.quit()?;
    Ok(())
}

// covers UP-150: the bare strip over the main area moves the window while Home is shown (#976).
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_150_the_bare_top_of_home_moves_the_window() -> Result<()> {
    let two = TwoClusters::start()?;
    let app = launch(&two)?;
    app.wait_for("/kubeconfig/loaded", Equals(true.into()))?;
    let before = window_moves(&app)?;
    let at = app.mouse_down_at((600., 10.), &[])?;
    app.mouse_up(at, &[])?;
    assert_eq!(window_moves(&app)?, before + 1);

    // Home shown over a running set draws no set header: the bare strip still moves the window.
    app.mark_selected(A);
    app.click_with(&format!("cluster-{A}"), &[])?;
    app.mark_selected(B);
    app.click_with(&format!("cluster-{B}"), &["secondary"])?;
    app.wait_for("/sets/picked", Equals(json!([A, B])))?;
    press_open_together(&app, "/sets/open")?;
    app.dispatch("workspace::OpenHome", Value::Null)?;
    app.wait_for("/main/view", Equals("home".into()))?;
    let before = window_moves(&app)?;
    let at = app.mouse_down_at((600., 10.), &[])?;
    app.mouse_up(at, &[])?;
    assert_eq!(window_moves(&app)?, before + 1, "Home over a set");
    app.quit()?;
    Ok(())
}

// covers UP-150: a press on the top 5px of a dock tab reaches the tab, not the dock's resize
// handle (#756).
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_150_the_top_edge_of_a_dock_tab_takes_the_press() -> Result<()> {
    let two = TwoClusters::start()?;
    seed_pods(&two.a, &["web"]);
    let app = launch(&two)?;
    connect(&app, A)?;
    open_live(&app, "pods", 1)?;
    app.select_row(Some(NAMESPACE), "web")?;
    app.wait_for("/detail/fetch", Equals("loaded".into()))?;
    app.dispatch("detail::OpenLogs", Value::Null)?;
    let state = app.wait_for("/dock/tabs", Test::at_least(1))?;
    let tab = format!("dock-tab#{}", state["dock"]["tabs"][0]["id"]);

    // A press on the tab focuses it, so a press elsewhere takes the focus away first.
    for dy in [10.0, 6.0, 4.5, 2.0, 0.5] {
        app.click_with("nav-pods", &[])?;
        app.wait_for("/dock/focused", Equals(false.into()))?;
        let at = app.mouse_down(&tab, Some((4., dy)), &[])?;
        app.mouse_up(at, &[])?;
        app.wait_for("/dock/focused", Equals(true.into()))
            .with_context(|| format!("a press {dy}px below the tab's top edge"))?;
    }
    app.quit()?;
    Ok(())
}

// covers UP-150: a kind in the navigation takes a press at its right edge. This does not reach
// the pane's resize handle band: the rows are inset wider than it. The scrollbar has a column
// beside the rows; its thumb is dragged in the next test.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_150_the_navigation_edge_takes_a_press_on_a_kind() -> Result<()> {
    let two = TwoClusters::start()?;
    let app = launch(&two)?;
    connect(&app, A)?;
    // A short window, so the navigation has its scrollbar beside the rows.
    app.request("resize_window", json!({"width": 1200, "height": 400}))?;
    app.wait_for_stable_bounds("nav-pods")?;
    // 2px in from the right edge of the entry.
    let at = app.mouse_down("nav-pods", Some((-2., 4.)), &[])?;
    app.mouse_up(at, &[])?;
    app.wait_for("/list/kind", Equals("pods".into()))?;
    app.quit()?;
    Ok(())
}

// covers UP-150: dragging the navigation's scrollbar thumb scrolls the list and leaves the pane
// as wide as it was: the scrollbar sits clear of the pane's resize handle.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_150_dragging_the_navigation_scrollbar_scrolls_without_resizing_the_pane() -> Result<()> {
    let two = TwoClusters::start()?;
    let app = launch(&two)?;
    connect(&app, A)?;
    // A short window, so the kinds overflow the navigation and it has a thumb to drag.
    app.request("resize_window", json!({"width": 1200, "height": 400}))?;
    let [x, y, width, height] = app.wait_for_stable_bounds("nav")?;
    let state = app.state()?;
    let pane_width = state["nav_width"].as_f64().context("no nav_width")?;
    ensure!(pane_width > 0., "the navigation is hidden");
    assert_eq!(state["nav"]["scroll_offset"].as_f64(), Some(0.));

    // The thumb starts at the top of the track and is at least 48 points long. The press goes as
    // far right as the thumb takes it, so that it would land in the pane's resize band if the
    // pane did not keep HANDLE_GUTTER free. The scrollbar column is 16 points wide and the thumb
    // takes presses up to 4 points short of its right edge: 12 points from the list's right edge.
    // Without the gutter the column would end 1 + 4 points inside the pane's right edge, so the
    // band (5 points) would start 11 points from the list's edge: a press 11.5 points out is in
    // the band then, and 10.5 points clear of it with the gutter.
    let thumb = (x + width + 11.5, y + 24.);
    let bottom = y + height - 2.;
    app.mouse_move_at(thumb, false, &[])?;
    app.mouse_down_at(thumb, &[])?;
    // The press alone scrolls nothing; the drag scrolls while the button is still down.
    let state = app.state()?;
    assert_eq!(state["nav"]["scroll_offset"].as_f64(), Some(0.));
    for step in 1..=6 {
        let to = (thumb.0, (thumb.1 + 10. * step as f32).min(bottom));
        app.mouse_move_at(to, true, &[])?;
    }
    let state = app.wait_for("/nav/scroll_offset", Test::at_least(1))?;
    assert_eq!(
        state["nav_width"].as_f64(),
        Some(pane_width),
        "the drag resized the pane"
    );
    app.mouse_up((thumb.0, (thumb.1 + 60.).min(bottom)), &[])?;
    assert_eq!(app.state()?["nav_width"].as_f64(), Some(pane_width));
    app.quit()?;
    Ok(())
}

// covers UP-82, UP-150: a Cmd-click on a cluster chooses it instead of connecting, the active
// cluster comes along, and the set opens from the Open Together button's real press.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_150_cmd_click_a_cluster_then_open_together() -> Result<()> {
    let two = TwoClusters::start()?;
    seed_pods(&two.a, &["api-a"]);
    seed_pods(&two.b, &["api-b"]);
    let app = launch(&two)?;
    connect(&app, A)?;
    app.mark_selected(B);
    app.click_with(&format!("cluster-{B}"), &["secondary"])?;
    let state = app.wait_for("/sets/picked", Equals(json!([A, B])))?;
    assert_eq!(state["sets"]["picking"], true);
    assert_eq!(
        state["active_cluster"], A,
        "a Cmd-click chooses; it does not connect"
    );
    press_open_together(&app, "/sets/open")?;
    let state = app.wait_for("/sets/open/list/rows", Test::at_least(2))?;
    let rows = state["sets"]["open"]["list"]["rows"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let names: Vec<_> = rows.iter().filter_map(|r| r["name"].as_str()).collect();
    assert!(
        names.contains(&"api-a") && names.contains(&"api-b"),
        "{names:?}"
    );
    assert!(two.a.writes().is_empty() && two.b.writes().is_empty());
    app.quit()?;
    Ok(())
}
