//! UP-60: understand a workload at a glance (docs/USER-PATHS.md), against the fake API server's
//! fixtures.
//!
//! What the app shows today, and what this reads: the lists' Ready, Status, Restarts, Node and
//! rollout columns, the Endpoints list, the node list, and the detail pane's Owners and
//! Conditions sections, and the node list's CPU and Memory readings. The detail pane has no
//! section of its own for container states, rollout progress, endpoints or node allocation, and
//! the automation state reports neither its usage rings nor what a node can allocate and its pods
//! request, so those are not asserted (docs/E2E-COVERAGE.md).

use std::collections::BTreeSet;
use std::time::Duration;

use anyhow::Result;
use flint_e2e::app::{App, AppOptions};
use flint_e2e::backend::TestCluster;
use flint_e2e::fake_api::{Gvr, MetricsTarget, Options, WatchStep};
use serde_json::{Value, json};

use crate::support::*;

const NODE: &str = "flint-dev-control-plane";

/// A window wide enough for the pod list's Node, IP and the other wide columns beside the usage columns.
const WIDE: f64 = 3000.0;

/// The row `name` of the open list, or null.
fn row<'a>(state: &'a Value, name: &str) -> &'a Value {
    state["list"]["rows"]
        .as_array()
        .and_then(|rows| rows.iter().find(|r| r["name"] == name))
        .unwrap_or(&Value::Null)
}

/// The cell `column` of the row `name`.
fn cell<'a>(state: &'a Value, name: &str, column: &str) -> &'a str {
    row(state, name)["cells_by_column"][column]
        .as_str()
        .unwrap_or_else(|| panic!("no {column} cell for {name}: {}", row(state, name)))
}

/// How many entries the detail pane's section `name` has.
fn section(state: &Value, name: &str) -> u64 {
    state["detail"]["sections"]
        .as_array()
        .and_then(|sections| sections.iter().find(|s| s["name"] == name))
        .and_then(|s| s["count"].as_u64())
        .unwrap_or_else(|| panic!("no {name} section: {}", state["detail"]))
}

/// Opens the pod list with the `-o wide` columns (Node, IP).
fn open_wide_pods(app: &App) -> Result<Value> {
    let state = open_live(app, "pods", 17)?;
    if state["list"]["wide"] == true {
        return Ok(state);
    }
    app.dispatch("resource_list::ToggleWide", Value::Null)?;
    app.wait_for("/list/wide", Equals(true.into()))?;
    app.wait_for("/list/columns", Contains(json!("Node")))?;
    Ok(app.wait_for("/list/rows", Any(json!({"name": "crash-loop"})))?)
}

/// The addresses of an Endpoints cell (`10.244.0.7:80,10.244.0.8:80`), without ports.
fn addresses(cell: &str) -> BTreeSet<String> {
    cell.split(',')
        .map(|endpoint| endpoint.split(':').next().unwrap_or("").to_owned())
        .collect()
}

// covers UP-60: opening pods, a Deployment, its Endpoints and the node shows, against the
// fixtures, the containers' state and restarts, the rollout's progress, the pods behind the
// service, and the node they run on with its CPU and memory use.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_60_workload_at_a_glance() -> Result<()> {
    let cluster = TestCluster::fake(Options::default())?;
    let fake = cluster.fake_server().expect("a fake server");
    let app = App::launch(AppOptions::new(&cluster.kubeconfig))?;
    connect(&app, &cluster.context)?;
    // A window wide enough to keep the wide columns (Node, IP) beside the fixed ones.
    let applied = app.request("resize_window", json!({"width": WIDE, "height": 800}))?;
    anyhow::ensure!(
        applied["width"].as_f64() == Some(WIDE),
        "the window did not become {WIDE} wide: {applied}"
    );

    // Container states and restarts, in the pod list.
    let state = open_wide_pods(&app)?;
    for (pod, ready, status) in [
        ("web-69c6f74b8b-qv4xv", "1/1", "Running"),
        ("crash-loop", "0/1", "CrashLoopBackOff"),
        ("broken-image", "0/1", "ImagePullBackOff"),
        ("fixture-job-qd9jf", "0/1", "Completed"),
    ] {
        assert_eq!(cell(&state, pod, "Ready"), ready, "{pod}");
        assert_eq!(cell(&state, pod, "Status"), status, "{pod}");
        assert_eq!(cell(&state, pod, "Node"), NODE, "{pod}");
    }
    assert_eq!(cell(&state, "web-69c6f74b8b-qv4xv", "Restarts"), "0");
    assert!(
        cell(&state, "crash-loop", "Restarts").starts_with("5 ("),
        "{}",
        cell(&state, "crash-loop", "Restarts")
    );
    app.screenshot_themes("up60-pods")?;

    // A pod's detail: its conditions, and who owns it.
    select(&app, Some("demo"), "web-69c6f74b8b-qv4xv")?;
    let state = app.state()?;
    assert_eq!(section(&state, "Conditions"), 5, "{}", state["detail"]);
    assert_eq!(section(&state, "Owners"), 1, "the ReplicaSet owns it");
    select(&app, Some("demo"), "crash-loop")?;
    let state = app.state()?;
    assert_eq!(section(&state, "Conditions"), 5, "{}", state["detail"]);
    assert_eq!(section(&state, "Owners"), 0, "a bare pod");
    app.screenshot_themes("up60-pod-detail")?;

    // The pods behind a service are the Endpoints list's addresses.
    let pods = open_wide_pods(&app)?;
    let web_ips: BTreeSet<String> = ["web-69c6f74b8b-qv4xv", "web-69c6f74b8b-x4gss"]
        .iter()
        .map(|pod| cell(&pods, pod, "IP").to_owned())
        .collect();
    let endpoints = open_live(&app, "endpoints", 6)?;
    assert_eq!(addresses(cell(&endpoints, "web", "Endpoints")), web_ips);
    assert_eq!(
        addresses(cell(&endpoints, "fixture-db", "Endpoints")),
        BTreeSet::from([cell(&pods, "fixture-db-0", "IP").to_owned()])
    );

    // Rollout progress, in the Deployment list, follows the cluster.
    let state = open_live(&app, "deployments", 5)?;
    // The server's Up-to-date and Available columns are wide-view only.
    if state["list"]["wide"] != true {
        app.dispatch("resource_list::ToggleWide", Value::Null)?;
        app.wait_for("/list/wide", Equals(true.into()))?;
    }
    app.wait_for("/list/columns", Contains(json!("Up-to-date")))?;
    let state = app.wait_for("/list/rows", Any(json!({"name": "web"})))?;
    assert_eq!(cell(&state, "web", "Ready"), "2/2");
    assert_eq!(cell(&state, "web", "Up-to-date"), "2");
    assert_eq!(cell(&state, "web", "Available"), "2");
    assert_eq!(cell(&state, "podinfo", "Ready"), "1/1");
    let deployments = Gvr::new("apps", "v1", "deployments");
    until(
        "a deployments watch",
        || fake.open_watches(&deployments),
        |n| *n >= 1,
    )?;
    let web = fake
        .row(&deployments, Some("demo"), "web")
        .expect("the web Deployment's row");
    let column = |name| fake.column(&deployments, name).expect("a column");
    let rolling = web
        .clone()
        .with_cell(column("Ready"), "2/3")
        .with_cell(column("Up-to-date"), json!(1))
        .with_cell(column("Available"), json!(2));
    fake.send_watch(&deployments, WatchStep::Modified(rolling));
    // Flint's Ready follows the objects; the scripted Table cells show in Up-to-date and Available.
    let quick = Duration::from_secs(5);
    let state = app.wait_for_within(
        "/list/rows",
        Any(json!({"name": "web", "cells_by_column": {"Up-to-date": "1", "Available": "2"}})),
        quick,
    )?;
    assert_eq!(cell(&state, "podinfo", "Ready"), "1/1", "only web moved");
    app.screenshot_themes("up60-rollout")?;
    fake.send_watch(&deployments, WatchStep::Modified(web));
    app.wait_for_within(
        "/list/rows",
        Any(json!({"name": "web", "ready": {"health": "green", "rollout": "none"}, "cells_by_column": {"Ready": "2/2", "Up-to-date": "2", "Available": "2"}})),
        quick,
    )?;
    select(&app, Some("demo"), "web")?;
    let state = app.state()?;
    assert_eq!(
        section(&state, "Conditions"),
        2,
        "Available and Progressing: {}",
        state["detail"]
    );

    // The node the pods run on, its status, and how much of it is in use.
    fake.set_metrics(&MetricsTarget::node(NODE), "500m", "128Mi");
    let state = open_live(&app, "nodes", 1)?;
    assert_eq!(cell(&state, NODE, "Status"), "Ready");
    app.wait_for(
        "/list/rows",
        Any(json!({"name": NODE, "cells_by_column": {"CPU": "500m", "Memory": "128Mi"}})),
    )?;
    app.screenshot_themes("up60-node")?;
    select(&app, None, NODE)?;
    let state = app.state()?;
    assert!(section(&state, "Conditions") > 0, "{}", state["detail"]);

    assert!(fake.writes().is_empty());
    Ok(())
}
