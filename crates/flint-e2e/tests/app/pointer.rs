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
    let app = App::launch(AppOptions::new(two.kubeconfig()))?;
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

// covers UP-150: pressing a disabled control in the set view's header, or a control in the
// header of a cluster view, does not start a window move (#755). Only presses on the bare top
// of the window do.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_150_a_press_on_a_header_control_does_not_move_the_window() -> Result<()> {
    let two = TwoClusters::start()?;
    seed_pods(&two.a, &["web"]);
    seed_pods(&two.b, &["web"]);
    let app = App::launch(AppOptions::new(two.kubeconfig()))?;
    connect(&app, A)?;
    let start = window_moves(&app)?;

    // A control in a cluster view's header.
    open_live(&app, "pods", 1)?;
    app.click_with("namespace-filter-button", &[])?;
    assert_eq!(window_moves(&app)?, start, "an enabled header button");
    app.press_key("escape")?;

    // The set view's header: its per-cluster controls are disabled.
    app.mark_selected(B);
    app.click_with(&format!("cluster-{B}"), &["secondary"])?;
    app.wait_for("/sets/picked", Equals(json!([A, B])))?;
    app.click_with("open-picked-clusters", &[])?;
    app.wait_for("/sets/open", Exists(true))?;
    for id in ["namespace-filter-button", "keep-watching", "watch-mode"] {
        app.click_with(id, &[])?;
        assert_eq!(window_moves(&app)?, start, "the disabled {id}");
    }
    // The count works: a press on the bare header does ask for a window move.
    let at = app.mouse_down_at((600., 10.), &[])?;
    app.mouse_up(at, &[])?;
    assert_eq!(window_moves(&app)?, start + 1, "the bare set header");
    app.quit()?;
    Ok(())
}

// covers UP-150: the bare strip over the main area moves the window while Home is shown. A press
// there reaches the strip's handler but arrives already handled (a focusable view over the strip
// takes it first), so the window never moves.
#[test]
#[ignore = "bug: no issue yet, Home's top strip does not move the window"]
fn up_150_the_bare_top_of_home_moves_the_window() -> Result<()> {
    let two = TwoClusters::start()?;
    let app = App::launch(AppOptions::new(two.kubeconfig()))?;
    app.wait_for("/kubeconfig/loaded", Equals(true.into()))?;
    let before = window_moves(&app)?;
    let at = app.mouse_down_at((600., 10.), &[])?;
    app.mouse_up(at, &[])?;
    assert_eq!(window_moves(&app)?, before + 1);
    app.quit()?;
    Ok(())
}

// covers UP-150: a press on the top 5px of a dock tab reaches the tab, not the dock's resize
// handle (#756).
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_150_the_top_edge_of_a_dock_tab_takes_the_press() -> Result<()> {
    let two = TwoClusters::start()?;
    seed_pods(&two.a, &["api", "web"]);
    let app = App::launch(AppOptions::new(two.kubeconfig()))?;
    connect(&app, A)?;
    open_live(&app, "pods", 2)?;
    for pod in ["api", "web"] {
        app.select_row(Some(NAMESPACE), pod)?;
        app.wait_for("/detail/name", Equals(pod.into()))?;
        app.wait_for("/detail/fetch", Equals("loaded".into()))?;
        app.dispatch("detail::OpenLogs", Value::Null)?;
        app.wait_for("/dock/tabs", Any(json!({"title": format!("{pod} · app")})))?;
    }
    let state = app.wait_for("/dock/tabs", Test::at_least(2))?;
    let first = state["dock"]["tabs"][0]["id"].as_u64().context("tab id")?;
    let second = state["dock"]["tabs"][1]["id"].as_u64().context("tab id")?;
    assert_eq!(state["dock"]["active"], second);

    let tab = format!("dock-tab#{first}");
    let height = state["dock"]["height"].as_f64().unwrap_or(0.);
    ensure!(height > 0., "the dock is open");
    for dy in [0.5, 2.0, 4.5] {
        // Show the other tab first, so each press has something to change.
        app.dispatch("dock::ActivateTab", json!({ "tab": second }))?;
        app.wait_for("/dock/active", Equals(second.into()))?;
        let at = app.mouse_down(&tab, Some((4., dy)), &[])?;
        app.mouse_up(at, &[])?;
        app.wait_for("/dock/active", Equals(first.into()))
            .with_context(|| format!("a press {dy}px below the tab's top edge"))?;
    }
    app.quit()?;
    Ok(())
}

// covers UP-150: the navigation's right edge, where its resize handle is, still takes a press
// on a kind. (The scrollbar shares that band; a press on its track changes nothing the state
// shows, so a kind row stands for it.)
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_150_the_navigation_edge_takes_a_press_on_a_kind() -> Result<()> {
    let two = TwoClusters::start()?;
    let app = App::launch(AppOptions::new(two.kubeconfig()))?;
    connect(&app, A)?;
    // 2px in from the right edge of the entry, inside the resize handle's band.
    let at = app.mouse_down("nav-pods", Some((-2., 4.)), &[])?;
    app.mouse_up(at, &[])?;
    app.wait_for("/list/kind", Equals("pods".into()))?;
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
    let app = App::launch(AppOptions::new(two.kubeconfig()))?;
    connect(&app, A)?;
    app.mark_selected(B);
    app.click_with(&format!("cluster-{B}"), &["secondary"])?;
    let state = app.wait_for("/sets/picked", Equals(json!([A, B])))?;
    assert_eq!(state["sets"]["picking"], true);
    assert_eq!(
        state["active_cluster"], A,
        "a Cmd-click chooses; it does not connect"
    );
    app.click_with("open-picked-clusters", &[])?;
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
