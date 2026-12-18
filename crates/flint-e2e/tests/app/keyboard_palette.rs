//! The keys of UP-33, UP-30 and UP-31 that `m2/keyboard.rs` leaves to the view tests, pressed in
//! the running app: the panes in reverse, sections, Go Back and Back to List; the palette's
//! selection and argument steps; and the switcher's arrows and swap.

use anyhow::{Result, bail};
use flint_e2e::app::{App, AppOptions};
use flint_e2e::backend::TestCluster;
use flint_e2e::fake_api::Options;
use serde_json::{Value, json};

use crate::support::*;

/// The pods in the fake server's fixtures.
const FIXTURE_PODS: usize = 17;

/// A window wide enough to show the list and the detail side by side, whatever the display's
/// default gave: below the split, a row's detail shows alone and takes focus.
const SPLIT_WIDTH: f64 = 1280.0;

fn launch(cluster: &TestCluster) -> Result<App> {
    let app = App::launch(AppOptions::new(&cluster.kubeconfig))?;
    connect(&app, &cluster.context)?;
    Ok(app)
}

fn widen(app: &App) -> Result<()> {
    let applied = app.request(
        "resize_window",
        json!({"width": SPLIT_WIDTH, "height": 800}),
    )?;
    if applied["width"].as_f64() != Some(SPLIT_WIDTH) {
        bail!("the window did not become {SPLIT_WIDTH} wide: {applied}");
    }
    Ok(())
}

/// Presses `key` and waits until the state at `pointer` is `wanted`.
fn press(app: &App, key: &str, pointer: &str, wanted: impl Into<Value>) -> Result<()> {
    app.press_key(key)?;
    app.wait_for(pointer, Equals(wanted.into()))?;
    Ok(())
}

/// Opens a palette mode with its shortcut and waits for its field to take focus.
fn open_palette(app: &App, key: &str, mode: &str) -> Result<()> {
    press(app, key, "/palette/mode", mode)?;
    app.wait_for("/focus", Equals("palette".into()))?;
    Ok(())
}

/// Moves the palette's selection from the first row to the second, and returns the second's label.
fn press_down_to_second(app: &App) -> Result<String> {
    press(app, "down", "/palette/selected", 1)?;
    let state = app.state()?;
    let label = state["palette"]["rows"][1]["label"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("no second row: {}", state["palette"]))?;
    Ok(label.to_string())
}

/// The navigation section holding `kind`.
fn section_of<'a>(state: &'a Value, kind: &str) -> Option<&'a Value> {
    state["nav"]["sections"].as_array()?.iter().find(|s| {
        s["entries"]
            .as_array()
            .is_some_and(|e| e.iter().any(|e| e["kind"] == kind))
    })
}

/// Moves the navigation's cursor to `kind` with the arrows, opening sections on the way.
fn arrow_to_kind(app: &App, kind: &str) -> Result<()> {
    for _ in 0..80 {
        let state = app.state()?;
        let on_kind = section_of(&state, kind).is_some_and(|s| {
            s["entries"]
                .as_array()
                .is_some_and(|e| e.iter().any(|e| e["kind"] == kind && e["cursor"] == true))
        });
        if on_kind {
            return Ok(());
        }
        let on_closed = state["nav"]["sections"].as_array().is_some_and(|all| {
            all.iter()
                .any(|s| s["cursor"] == true && s["collapsed"] == true)
        });
        app.press_key(if on_closed { "right" } else { "down" })?;
    }
    bail!("the arrows never reached {kind}")
}

// covers UP-33
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_33_panes_sections_and_go_back_by_key() -> Result<()> {
    let cluster = TestCluster::fake(Options::default())?;
    let fake = cluster.fake_server().expect("a fake server");
    let app = launch(&cluster)?;
    let state = open_live(&app, "pods", FIXTURE_PODS)?;
    widen(&app)?;
    app.wait_for("/focus", Equals("list".into()))?;
    let first = row_names(&state).remove(0);
    press(&app, "down", "/detail/name", first.as_str())?;
    app.wait_for("/focus", Equals("list".into()))?;

    // Shift-Tab walks the panes backwards and Tab forwards; the cluster filter is a stop of its
    // own, right after the sidebar's rows, and the sidebar's buttons come after it. Esc in the
    // empty filter returns to the rows.
    press(&app, "shift-tab", "/focus", "navigation")?;
    past_sidebar_buttons(&app, "shift-tab", "cluster_filter")?;
    press(&app, "shift-tab", "/focus", "sidebar")?;
    press(&app, "tab", "/focus", "cluster_filter")?;
    press(&app, "escape", "/focus", "sidebar")?;
    press(&app, "tab", "/focus", "cluster_filter")?;
    past_sidebar_buttons(&app, "tab", "navigation")?;

    // Left closes the section of the kind under the cursor, and Right opens it again.
    arrow_to_kind(&app, "pods")?;
    let state = app.state()?;
    let title = section_of(&state, "pods").expect("a section")["title"].clone();
    let section = |state: &Value| {
        state["nav"]["sections"]
            .as_array()
            .and_then(|all| all.iter().find(|s| s["title"] == title).cloned())
    };
    app.press_key("left")?;
    let closed = until(
        "the section to close",
        || section(&app.state().unwrap_or_default()),
        |s| s.as_ref().is_some_and(|s| s["collapsed"] == true),
    )?;
    assert_eq!(closed.expect("a section")["cursor"], true);
    app.press_key("right")?;
    until(
        "the section to open",
        || section(&app.state().unwrap_or_default()),
        |s| s.as_ref().is_some_and(|s| s["collapsed"] == false),
    )?;

    // Enter opens another kind, and Cmd-[ returns to the kind and object shown before.
    arrow_to_kind(&app, "services")?;
    press(&app, "enter", "/list/kind", "services")?;
    app.wait_for("/focus", Equals("list".into()))?;
    app.wait_for("/list/sync", Equals("live".into()))?;
    press(&app, "secondary-[", "/list/kind", "pods")?;
    app.wait_for("/detail/name", Equals(first.as_str().into()))?;
    app.wait_for("/list/sync", Equals("live".into()))?;
    app.wait_for("/focus", Equals("list".into()))?;

    // Down leaves the text filter for the rows and keeps what it holds.
    press(&app, "secondary-f", "/focus", "list_filter")?;
    app.type_text("crash")?;
    app.wait_for("/list/filter", Equals("crash".into()))?;
    press(&app, "down", "/focus", "list")?;
    assert_eq!(app.state()?["list"]["filter"], "crash", "after down");
    // Esc in the filter clears its text first and keeps focus there.
    press(&app, "secondary-f", "/focus", "list_filter")?;
    press(&app, "escape", "/list/filter", "")?;
    assert_eq!(app.state()?["focus"], "list_filter", "after one escape");
    // Type it again to check that Backspace also clears the filter.
    app.type_text("crash")?;
    app.wait_for("/list/filter", Equals("crash".into()))?;
    for _ in 0.."crash".len() {
        app.press_key("backspace")?;
    }
    app.wait_for("/list/filter", Equals("".into()))?;
    // The rows are computed off the key's thread: wait for the whole list, with the selected row
    // back in it, before anything else is pressed.
    app.wait_for("/list/shown", Equals(FIXTURE_PODS.into()))?;
    app.wait_for(
        "/list/rows",
        Any(json!({"name": first.as_str(), "selected": true})),
    )?;
    // Esc on the empty filter returns to the rows.
    press(&app, "escape", "/focus", "list")?;
    app.wait_for("/detail/name", Equals(first.as_str().into()))?;

    // The automation state does not say which panes are drawn (the detail's name is reported even
    // while its pane is hidden), so the panes before and after Back to List are not asserted here.
    // In a narrow window Cmd-Shift-B returns to the list, and Enter brings the detail back.
    app.request("resize_window", json!({"width": 500, "height": 600}))?;
    press(&app, "secondary-shift-b", "/focus", "list")?;
    app.wait_for("/detail/name", Equals(first.as_str().into()))?;
    press(&app, "enter", "/focus", "detail")?;
    app.wait_for("/detail/name", Equals(first.as_str().into()))?;

    app.quit()?;
    assert!(fake.writes().is_empty(), "{:?}", fake.writes());
    Ok(())
}

// covers UP-30
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_30_palette_selection_and_steps_by_key() -> Result<()> {
    let cluster = TestCluster::fake(Options::default())?;
    let fake = cluster.fake_server().expect("a fake server");
    let app = launch(&cluster)?;
    open_live(&app, "pods", FIXTURE_PODS)?;
    app.wait_for("/focus", Equals("list".into()))?;

    // The arrows and Ctrl-N/P move the selection, and it wraps at the ends.
    open_palette(&app, "secondary-shift-p", "actions")?;
    app.type_text("open")?;
    app.wait_for("/palette/query", Equals("open".into()))?;
    let state = app.wait_for("/palette/selected", Equals(0.into()))?;
    let last = state["palette"]["total"].as_u64().expect("a total") - 1;
    assert!(last >= 2, "too few rows to move through: {last}");
    for (key, wanted) in [
        ("down", 1),
        ("ctrl-n", 2),
        ("ctrl-p", 1),
        ("up", 0),
        ("up", last),
        ("down", 0),
    ] {
        press(&app, key, "/palette/selected", wanted)?;
    }
    press(&app, "escape", "/palette", Value::Null)?;
    app.wait_for("/focus", Equals("list".into()))?;

    // An action that needs a kind asks for it; Backspace in the empty field and Esc go back.
    open_palette(&app, "secondary-shift-p", "actions")?;
    app.type_text("open kind")?;
    app.wait_for("/palette/rows/0/label", Equals("Open Kind…".into()))?;
    press(&app, "enter", "/palette/argument", "kind")?;
    app.wait_for("/palette/step", Equals("Open Kind…".into()))?;
    app.type_text("s")?;
    app.wait_for("/palette/query", Equals("s".into()))?;
    press(&app, "backspace", "/palette/query", "")?;
    assert_eq!(app.state()?["palette"]["argument"], "kind");
    press(&app, "backspace", "/palette/step", Value::Null)?;
    app.wait_for("/palette/query", Equals("open kind".into()))?;
    press(&app, "enter", "/palette/argument", "kind")?;
    press(&app, "escape", "/palette/step", Value::Null)?;

    // Forward again: the pick runs the action, and focus lands on the list it opened.
    press(&app, "enter", "/palette/argument", "kind")?;
    app.type_text("services")?;
    app.wait_for("/palette/rows/0/label", Equals("Services".into()))?;
    press(&app, "enter", "/palette", Value::Null)?;
    app.wait_for("/list/kind", Equals("services".into()))?;
    app.wait_for("/focus", Equals("list".into()))?;

    // A choice that is not the first row: the arrow moves to it and Enter opens that kind.
    open_palette(&app, "secondary-shift-p", "actions")?;
    app.type_text("open kind")?;
    app.wait_for("/palette/rows/0/label", Equals("Open Kind…".into()))?;
    press(&app, "enter", "/palette/argument", "kind")?;
    app.type_text("s")?;
    app.wait_for("/palette/query", Equals("s".into()))?;
    app.wait_for("/palette/rows/1/label", Exists(true))?;
    let second = press_down_to_second(&app)?;
    app.press_key("enter")?;
    app.wait_for("/palette", Equals(Value::Null))?;
    app.wait_for("/list/label", Equals(second.as_str().into()))?;
    app.wait_for("/focus", Equals("list".into()))?;

    // A scattered query listing only Quit selects nothing, so Enter leaves the app running.
    // Scattered letters match only at word starts: "qf" is Quit Flint's Q and F.
    open_palette(&app, "secondary-shift-p", "actions")?;
    app.type_text("qf")?;
    app.wait_for("/palette/rows/0/label", Equals("Quit Flint".into()))?;
    let state = app.wait_for("/palette/total", Equals(1.into()))?;
    assert_eq!(state["palette"]["selected"], Value::Null);
    app.press_key("enter")?;
    let state = app.state()?;
    assert_eq!(state["palette"]["query"], "qf", "Enter closed the palette");
    press(&app, "escape", "/palette", Value::Null)?;

    // `quit` fails unless this app was still running to be asked.
    app.quit()?;
    assert!(fake.writes().is_empty(), "{:?}", fake.writes());
    Ok(())
}

/// Presses Tab until focus is `wanted`, at most once round the panes and the sidebar's buttons.
fn tab_to(app: &App, wanted: &str) -> Result<()> {
    for _ in 0..16 {
        let before = app.state()?["focus"].clone();
        app.press_key("tab")?;
        // Tab from one sidebar button to the next leaves focus on a sidebar button.
        let state = if before == SIDEBAR_BUTTON {
            app.state()?
        } else {
            app.wait_for("/focus", Test::NotEquals(before))?
        };
        if state["focus"] == wanted {
            return Ok(());
        }
    }
    bail!("Tab did not reach {wanted}: {}", app.state()?["focus"])
}

/// What the state calls focus on one of the sidebar's buttons (Home, Recordings, Settings, ...).
const SIDEBAR_BUTTON: &str = "sidebar_button";

/// Presses `key` (Tab or Shift-Tab) into the sidebar's buttons, and on through them until focus
/// is `wanted`, the stop on their other side.
fn past_sidebar_buttons(app: &App, key: &str, wanted: &str) -> Result<()> {
    press(app, key, "/focus", SIDEBAR_BUTTON)?;
    for _ in 0..12 {
        app.press_key(key)?;
        let focus = app.state()?["focus"].clone();
        if focus == wanted {
            return Ok(());
        }
        if focus != SIDEBAR_BUTTON {
            bail!("{key} left the sidebar's buttons for {focus}, not {wanted}");
        }
    }
    bail!("{key} never got past the sidebar's buttons to {wanted}")
}

// covers UP-33: Tab reaches the home screen and a cluster set's list and dashboard, and
// Shift-Tab goes back.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_33_tab_reaches_home_and_the_set_view() -> Result<()> {
    let two = TwoClusters::start()?;
    let app = App::launch(AppOptions::new(two.kubeconfig()))?;
    app.wait_for("/main/view", Equals("home".into()))?;
    tab_to(&app, "home")?;
    press(&app, "down", "/focus", "home")?;
    press(&app, "tab", "/focus", "sidebar")?;
    press(&app, "shift-tab", "/focus", "home")?;

    app.dispatch("cluster_sets::ToggleClusterPicking", Value::Null)?;
    for cluster in [TwoClusters::A, TwoClusters::B] {
        app.mark_selected(cluster);
        app.dispatch(
            "cluster_sets::TogglePickedCluster",
            json!({ "cluster": cluster }),
        )?;
    }
    app.dispatch("cluster_sets::OpenPickedClusters", Value::Null)?;
    app.wait_for("/sets/open", Exists(true))?;
    tab_to(&app, "list")?;
    app.dispatch("cluster_sets::OpenClusterSetDashboard", Value::Null)?;
    app.wait_for("/focus", Equals("overview".into()))?;
    app.press_key("tab")?;
    tab_to(&app, "overview")?;

    app.quit()?;
    for fake in [&two.a, &two.b] {
        assert!(fake.writes().is_empty(), "{:?}", fake.writes());
    }
    Ok(())
}

// covers UP-31
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_31_switcher_keys_and_a_filtered_object() -> Result<()> {
    let cluster = TestCluster::fake(Options::default())?;
    let fake = cluster.fake_server().expect("a fake server");
    let app = launch(&cluster)?;
    open_live(&app, "pods", FIXTURE_PODS)?;
    app.wait_for("/focus", Equals("list".into()))?;

    // The arrows move the selection.
    open_palette(&app, "secondary-p", "resources")?;
    app.wait_for("/palette/rows/1/label", Exists(true))?;
    app.wait_for("/palette/selected", Equals(0.into()))?;
    press(&app, "down", "/palette/selected", 1)?;
    press(&app, "up", "/palette/selected", 0)?;

    // A choice that is not the first row: Enter on the second opens that kind.
    let second = press_down_to_second(&app)?;
    app.press_key("enter")?;
    app.wait_for("/palette", Equals(Value::Null))?;
    app.wait_for("/list/label", Equals(second.as_str().into()))?;
    app.wait_for("/focus", Equals("list".into()))?;
    open_palette(&app, "secondary-p", "resources")?;

    // Cmd-Shift-P swaps it for the palette, Cmd-P swaps back, and Esc returns focus.
    press(&app, "secondary-shift-p", "/palette/mode", "actions")?;
    press(&app, "secondary-p", "/palette/mode", "resources")?;
    press(&app, "escape", "/palette", Value::Null)?;
    app.wait_for("/focus", Equals("list".into()))?;

    // An object the namespace filter hides: the filter stays and the list says so.
    app.dispatch(
        "workspace::SetNamespaces",
        json!({"namespaces": ["kube-system"]}),
    )?;
    app.wait_for("/header/namespaces", Equals(json!(["kube-system"])))?;
    open_palette(&app, "secondary-p", "resources")?;
    app.type_text("crash-loop")?;
    app.wait_for("/palette/rows/0/label", Equals("demo/crash-loop".into()))?;
    press(&app, "enter", "/palette", Value::Null)?;
    // The object is selected and its detail open, though the namespace filter hides its row.
    app.wait_for("/detail/name", Equals("crash-loop".into()))?;
    let state = app.wait_for("/list/banners", Any(json!({"id": "list-filtered-out"})))?;
    let banners = state["list"]["banners"].as_array().expect("banners");
    let banner = banners
        .iter()
        .find(|b| b["id"] == "list-filtered-out")
        .expect("the banner");
    let text = banner["text"].as_str().unwrap_or_default();
    assert!(text.contains("crash-loop"), "{text}");
    assert_eq!(state["header"]["namespaces"], json!(["kube-system"]));
    assert_eq!(state["detail"]["name"], "crash-loop");
    assert_eq!(state["detail"]["namespace"], "demo");
    assert!(
        !row_names(&state).iter().any(|n| n == "crash-loop"),
        "the filtered rows show the pod"
    );

    app.quit()?;
    assert!(fake.writes().is_empty(), "{:?}", fake.writes());
    Ok(())
}

// covers UP-30, UP-31, #1069
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn cluster_picker_and_resource_short_names_by_key() -> Result<()> {
    let clusters = TwoClusters::start()?;
    let app = App::launch(AppOptions::new(clusters.kubeconfig()))?;
    connect(&app, TwoClusters::A)?;

    open_palette(&app, "secondary-k", "clusters")?;
    app.type_text("fake-b")?;
    app.wait_for("/palette/rows/0/label", Equals(TwoClusters::B.into()))?;
    // The picker's Enter selects the cluster, as the sidebar's does.
    app.mark_selected(TwoClusters::B);
    press(&app, "enter", "/active_cluster", TwoClusters::B)?;
    app.wait_for("/palette", Equals(Value::Null))?;
    app.wait_for("/nav/status", Equals("ready".into()))?;

    open_palette(&app, "secondary-p", "resources")?;
    app.type_text("svc")?;
    let state = app.wait_for("/palette/rows/0/label", Equals("Services".into()))?;
    assert_eq!(state["palette"]["rows"][0]["kind"], "services");
    press(&app, "enter", "/list/kind", "services")?;
    app.quit()?;
    assert!(clusters.a.writes().is_empty());
    assert!(clusters.b.writes().is_empty());
    Ok(())
}
