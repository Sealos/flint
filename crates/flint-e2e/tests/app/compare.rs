//! Comparing an object across clusters, opened from its row's menu (#449).

use anyhow::{Context as _, Result};
use flint_e2e::app::{App, AppOptions};
use flint_e2e::fake_api::{FakeApiServer, Gvr, Options, write_kubeconfigs};
use http::Method;
use serde_json::{Value, json};

use crate::support::*;

const NAME: &str = "compare-me";
const PATH: &str = "/api/v1/namespaces/demo/configmaps/compare-me";

fn seed(fake: &FakeApiServer, mode: &str) {
    fake.set_object(
        &Gvr::core("configmaps"),
        json!({
            "apiVersion": "v1",
            "kind": "ConfigMap",
            "metadata": {"name": NAME, "namespace": "demo", "uid": format!("uid-{mode}"),
                         "resourceVersion": "1"},
            "data": {"mode": mode, "same": "1"},
        }),
    );
}

/// How many times `fake` was asked for the compared object.
fn reads(fake: &FakeApiServer) -> usize {
    fake.requests()
        .iter()
        .filter(|r| r.method == Method::GET && r.path == PATH)
        .count()
}

fn wait_compare(app: &App, compare: Value) -> Result<Value> {
    Ok(app.wait_for(
        "/dock/tabs",
        Any(json!({"kind": "compare", "compare": compare})),
    )?)
}

// covers #449
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn compare_an_object_from_its_row_menu() -> Result<()> {
    let two = TwoClusters::start()?;
    seed(&two.a, "blue");
    seed(&two.b, "green");
    let app = App::launch(AppOptions::new(two.kubeconfig()))?;
    connect(&app, TwoClusters::B)?;
    connect(&app, TwoClusters::A)?;
    let state = open_live(&app, "configmaps", 1)?;
    let row = state["list"]["rows"]
        .as_array()
        .and_then(|rows| rows.iter().find(|r| r["name"] == NAME))
        .and_then(|r| r["id"].as_str())
        .context("the object's row")?
        .to_owned();

    app.right_click(&row)?;
    app.wait_for(
        "/menu/entries",
        Any(json!({"label": "Compare Across Clusters", "enabled": true})),
    )?;
    app.press_key("down")?;
    app.press_key("enter")?;

    let state = wait_compare(&app, json!({"verdict": "1 configuration field differs."}))?;
    let compare = state["dock"]["tabs"]
        .as_array()
        .and_then(|tabs| tabs.iter().find(|t| t["kind"] == "compare"))
        .map(|t| &t["compare"])
        .context("the compare tab")?;
    assert_eq!(compare["sides"][0]["name"], TwoClusters::A);
    assert_eq!(compare["sides"][1]["name"], TwoClusters::B);
    assert_eq!(compare["rows"], json!(["data.mode: blue, green"]));

    assert_eq!(compare["read"], "Read just now");
    app.screenshot("compare_table")?;

    app.press_key("down")?;
    app.press_key("enter")?;
    let opened = wait_compare(
        &app,
        json!({"expanded": [
            "data.mode",
            format!("{}: blue", TwoClusters::A),
            format!("{}: green", TwoClusters::B),
        ]}),
    )?;
    let tab = &opened["dock"]["tabs"][0];
    assert_eq!(tab["status_text"], "read");
    app.screenshot("compare_field_open")?;
    app.press_key("escape")?;
    wait_compare(&app, json!({"expanded": null}))?;

    app.dispatch("compare::ToggleCompareSame", Value::Null)?;
    wait_compare(&app, json!({"show_same": true}))?;
    app.dispatch("compare::ToggleCompareVolatile", Value::Null)?;
    wait_compare(&app, json!({"include_volatile": true}))?;
    app.dispatch("compare::ToggleCompareStatus", Value::Null)?;
    wait_compare(&app, json!({"include_status": true}))?;

    let before = reads(&two.b);
    seed(&two.b, "red");
    app.dispatch("compare::RefreshCompare", Value::Null)?;
    app.wait_for(
        "/dock/tabs/0/compare/rows",
        Contains(json!("data.mode: blue, red")),
    )?;
    assert!(reads(&two.b) > before, "Refresh read the cluster again");

    for toggle in ["ToggleCompareSame", "ToggleCompareVolatile"] {
        app.dispatch(&format!("compare::{toggle}"), Value::Null)?;
    }
    seed(&two.b, "blue");
    app.dispatch("compare::RefreshCompare", Value::Null)?;
    wait_compare(
        &app,
        json!({"verdict": "No configuration or status differences.", "rows": []}),
    )?;
    app.screenshot("compare_match")?;

    assert!(two.a.writes().is_empty(), "{:?}", two.a.writes());
    assert!(two.b.writes().is_empty(), "{:?}", two.b.writes());
    app.quit()?;
    Ok(())
}

fn set_row_id(state: &Value, cluster: &str, name: &str) -> Option<String> {
    state["sets"]["open"]["list"]["rows"]
        .as_array()?
        .iter()
        .find(|r| r["cells_by_column"]["Cluster"] == cluster && r["name"] == name)
        .and_then(|r| r["id"].as_str())
        .map(str::to_owned)
}

#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn compare_from_a_cluster_set_shows_only_its_members() -> Result<()> {
    const C: &str = "kind-fake-c";
    let two = TwoClusters::start()?;
    let c = FakeApiServer::start_blocking(Options::default())?;
    seed(&two.a, "blue");
    seed(&two.b, "green");
    seed(&c, "red");
    let kubeconfig = two.kubeconfig();
    write_kubeconfigs(
        &kubeconfig,
        &[
            (&two.a, TwoClusters::A, None),
            (&two.b, TwoClusters::B, None),
            (&c, C, None),
        ],
    )?;

    let app = App::launch(AppOptions::new(&kubeconfig))?;
    connect(&app, C)?;
    connect(&app, TwoClusters::B)?;
    connect(&app, TwoClusters::A)?;

    app.dispatch("cluster_sets::ToggleClusterPicking", Value::Null)?;
    app.wait_for("/sets/picking", Equals(true.into()))?;
    for cluster in [TwoClusters::A, TwoClusters::B] {
        app.mark_selected(cluster);
        app.dispatch(
            "cluster_sets::TogglePickedCluster",
            json!({ "cluster": cluster }),
        )?;
    }
    app.wait_for(
        "/sets/picked",
        Equals(json!([TwoClusters::A, TwoClusters::B])),
    )?;
    app.dispatch("cluster_sets::OpenPickedClusters", Value::Null)?;
    app.wait_for("/sets/open", Exists(true))?;

    app.open_view("configmaps")?;
    app.wait_for("/sets/open/list/kind", Equals("configmaps".into()))?;
    let row = until(
        "a's configmap row in the set",
        || {
            app.state()
                .ok()
                .and_then(|state| set_row_id(&state, TwoClusters::A, NAME))
        },
        Option::is_some,
    )?
    .context("a's configmap row")?;
    assert_eq!(sidebar(&app.state()?, C)["connection"], "connected");

    let c_reads = reads(&c);
    app.right_click(&row)?;
    app.wait_for(
        "/menu/entries",
        Any(json!({"label": "Compare Across Clusters", "enabled": true})),
    )?;
    app.press_key("down")?;
    app.press_key("enter")?;

    let state = wait_compare(&app, json!({"verdict": "1 configuration field differs."}))?;
    let compare = state["dock"]["tabs"]
        .as_array()
        .and_then(|tabs| tabs.iter().find(|t| t["kind"] == "compare"))
        .map(|t| &t["compare"])
        .context("the compare tab")?;
    let sides = compare["sides"].as_array().context("the compare sides")?;
    assert_eq!(sides.len(), 2, "{sides:?}");
    assert_eq!(sides[0]["name"], TwoClusters::A);
    assert_eq!(sides[1]["name"], TwoClusters::B);
    assert_eq!(compare["rows"], json!(["data.mode: blue, green"]));

    app.quit()?;
    assert_eq!(
        reads(&c),
        c_reads,
        "the cluster outside the set was not read"
    );
    assert!(two.a.writes().is_empty(), "{:?}", two.a.writes());
    assert!(two.b.writes().is_empty(), "{:?}", two.b.writes());
    assert!(c.writes().is_empty(), "{:?}", c.writes());
    Ok(())
}

// covers #1460: the odd one of three clusters, then one whose context moved to another server.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn compare_marks_the_odd_cluster_and_reopens_a_moved_one() -> Result<()> {
    const C: &str = "kind-fake-c";
    let two = TwoClusters::start()?;
    let c = FakeApiServer::start_blocking(Options::default())?;
    let moved = FakeApiServer::start_blocking(Options::default())?;
    seed(&two.a, "blue");
    seed(&two.b, "blue");
    seed(&c, "green");
    seed(&moved, "red");
    let kubeconfig = two.kubeconfig();
    let write = |third: &FakeApiServer| {
        write_kubeconfigs(
            &kubeconfig,
            &[
                (&two.a, TwoClusters::A, None),
                (&two.b, TwoClusters::B, None),
                (third, C, None),
            ],
        )
    };
    write(&c)?;
    let app = App::launch(AppOptions::new(&kubeconfig))?;
    // Too narrow for the third cluster's column, on any screen.
    app.request("resize_window", json!({"width": 900, "height": 700}))?;
    for cluster in [C, TwoClusters::B, TwoClusters::A] {
        connect(&app, cluster)?;
    }
    app.dispatch(
        "compare::CompareObject",
        json!({"cluster": TwoClusters::A, "kind": "configmaps", "namespace": "demo", "name": NAME}),
    )?;
    app.wait_for(
        "/dock/tabs/0/compare/rows",
        Equals(json!(["data.mode: blue, blue, green"])),
    )?;
    app.screenshot_themes("compare_odd")?;

    let before = reads(&moved);
    app.edit_kubeconfig([&kubeconfig], || write(&moved))?;
    app.wait_for("/dock/tabs/0/compare/sides/2/server", Exists(true))?;
    app.dispatch("compare::RefreshCompare", Value::Null)?;
    app.wait_for("/dock/tabs/0/status_text", Equals("read in part".into()))?;
    assert_eq!(
        reads(&moved),
        before,
        "Refresh does not read the new server"
    );

    connect(&app, C)?;
    app.wait_for(
        "/dock/tabs/0/compare/sides/2/can_reopen",
        Equals(true.into()),
    )?;
    app.screenshot_themes("compare_moved")?;
    // The columns scroll sideways together; the end of them shows the third.
    app.scroll_across("compare-side#0", 2_000.)?;
    app.screenshot_themes("compare_moved_scrolled")?;
    app.click("compare-reopen-2")?;
    let state = app.wait_for(
        "/dock/tabs/0/compare/rows",
        Equals(json!(["data.mode: blue, blue, red"])),
    )?;
    let sides = state["dock"]["tabs"][0]["compare"]["sides"].clone();
    assert_eq!(sides.as_array().map(Vec::len), Some(3));
    assert!(
        sides[2]["server"]
            .as_str()
            .is_some_and(|s| s.starts_with("On ")),
        "{sides}"
    );
    app.screenshot_themes("compare_reopened")?;
    app.quit()?;
    for fake in [&two.a, &two.b, &c, &moved] {
        assert!(fake.writes().is_empty(), "{:?}", fake.writes());
    }
    Ok(())
}
