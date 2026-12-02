//! UP-58: the Ready column of workload lists (docs/USER-PATHS.md), against the fake API server
//! with full Deployment objects.

use anyhow::Result;
use flint_e2e::app::{App, AppOptions};
use flint_e2e::backend::TestCluster;
use flint_e2e::fake_api::{Options, WatchStep};
use serde_json::{Value, json};

use crate::support::*;

/// The row named `name` in the list's state.
fn row<'a>(state: &'a Value, name: &str) -> &'a Value {
    state["list"]["rows"]
        .as_array()
        .and_then(|rows| rows.iter().find(|r| r["name"] == name))
        .unwrap_or_else(|| panic!("no row {name} in {}", state["list"]["rows"]))
}

fn ready(state: &Value, name: &str) -> (String, String) {
    let ready = &row(state, name)["ready"];
    (
        ready["health"].as_str().unwrap_or_default().to_owned(),
        ready["rollout"].as_str().unwrap_or_default().to_owned(),
    )
}

// covers UP-58: a Deployment list shows one Ready column with a health dot; a rollout shows live
// as amber with a rollout marker, a stuck rollout is red with the controller's words, and sorting
// by Ready puts the worst first.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_58_deployments_show_health_and_rollout_in_one_ready_column() -> Result<()> {
    let cluster = TestCluster::fake(Options::default())?;
    let fake = cluster.fake_server().expect("a fake server");
    let gvr = fake.gvr("deployments");
    fake.finish_rollout(&gvr, Some("demo"), "web");
    fake.fail_rollout(
        &gvr,
        Some("demo"),
        "podinfo",
        "ReplicaSet podinfo-2 has timed out",
    );
    let app = App::launch(AppOptions::new(&cluster.kubeconfig))?;
    connect(&app, &cluster.context)?;
    open_live(&app, "deployments", 5)?;

    let state = app.wait_for("/list/rows", Test::at_least(5))?;
    let columns = state["list"]["columns"].as_array().expect("columns");
    // Flint's Ready is shown once, in place of the server's counts, which only Wide shows.
    assert_eq!(
        columns.iter().filter(|c| *c == "Ready").count(),
        1,
        "{columns:?}"
    );
    assert!(!columns.contains(&json!("Up-to-date")), "{columns:?}");
    assert_eq!(ready(&state, "web"), ("green".into(), "none".into()));
    assert_eq!(ready(&state, "podinfo"), ("red".into(), "stuck".into()));
    assert_eq!(row(&state, "web")["cells_by_column"]["Ready"], "2/2");

    // A scale starts a rollout, as a controller would report it.
    let mut object = fake.object(&gvr, Some("demo"), "web").expect("web");
    object["spec"]["replicas"] = 3.into();
    object["metadata"]["generation"] = 5.into();
    object["status"] = json!({
        "observedGeneration": 4, "replicas": 3, "updatedReplicas": 1,
        "readyReplicas": 2, "availableReplicas": 2,
    });
    fake.set_object(&gvr, object);
    let web = fake.row(&gvr, Some("demo"), "web").expect("web row");
    fake.send_watch(&gvr, WatchStep::Modified(web));
    let state = until(
        "web rolling out",
        || app.state().expect("state"),
        |s| s["list"]["rows"].as_array().is_some() && ready(s, "web").1 == "rolling out",
    )?;
    assert_eq!(ready(&state, "web").0, "amber");
    assert_eq!(
        row(&state, "web")["cells_by_column"]["Ready"],
        "2/3 \u{21bb} rolling out"
    );
    app.screenshot_themes("up58-ready")?;

    // Worst first: red, then amber, then green (by share, then name).
    app.dispatch("resource_list::SortBy", json!({"column": "Ready"}))?;
    app.wait_for(
        "/list/sort",
        Equals(json!({"column": "Ready", "descending": false})),
    )?;
    // Rows are recomputed in the background, so wait for the order, not just the direction.
    let state = until(
        "worst first",
        || app.state().expect("state"),
        |s| row_names(s).starts_with(&["podinfo".to_owned(), "web".to_owned()]),
    )?;
    let names = row_names(&state);
    assert_eq!(&names[..2], ["podinfo", "web"], "{names:?}");
    app.dispatch("resource_list::SortBy", json!({"column": "Ready"}))?;
    app.wait_for("/list/sort/descending", Equals(true.into()))?;
    let state = until(
        "worst last",
        || app.state().expect("state"),
        |s| row_names(s).ends_with(&["web".to_owned(), "podinfo".to_owned()]),
    )?;
    let names = row_names(&state);
    assert_eq!(&names[names.len() - 2..], ["web", "podinfo"], "{names:?}");
    Ok(())
}
