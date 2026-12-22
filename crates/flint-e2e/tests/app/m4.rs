//! M4 user paths: curated views and metrics (docs/USER-PATHS.md).
//!
//! The pod and node lists' readings are in `dashboard_usage.rs`; here the app's pod list shows the
//! CPU and Memory columns against the fake metrics-server, and the hint without one.
//!
//! Not here: UP-60 (the detail pane's container states, rollout progress and endpoints) has no
//! automation state to read yet, and UP-62 to UP-64 need the diagram, which is not built. UP-66's
//! figures and sparklines and UP-65's counts are in `dashboard_usage.rs` and
//! `dashboard_counts.rs`; what a count opens is below.

use std::time::Duration;

use anyhow::Result;
use flint_e2e::app::{App, AppOptions};
use flint_e2e::backend::TestCluster;
use flint_e2e::fake_api::clock::FIXTURE_NOW_SECONDS;
use flint_e2e::fake_api::{FakePod, Gvr, MetricsTarget, Options, WatchStep};
use k8s_openapi::jiff::Timestamp;
use serde_json::{Value, json};

use crate::support::*;

const HINT_ID: &str = "list-usage-hint";

/// A window wide enough for the pod list's CPU and Memory beside every fixed column.
const USAGE_WIDTH: f64 = 1500.0;

fn fake_app(options: Options) -> Result<(TestCluster, App)> {
    let cluster = TestCluster::fake(options)?;
    let app = App::launch(AppOptions::new(&cluster.kubeconfig))?;
    connect(&app, &cluster.context)?;
    Ok((cluster, app))
}

/// Whether the list shows CPU or Memory. Fails if it lists no columns at all.
fn has_usage_columns(state: &Value) -> bool {
    let columns = state["list"]["columns"].as_array().expect("list columns");
    assert!(!columns.is_empty(), "the list has no columns");
    columns.contains(&json!("CPU")) || columns.contains(&json!("Memory"))
}

// covers UP-61: with metrics-server the pod and workload lists show the CPU and Memory columns.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_61_with_metrics_server_the_pod_and_workload_lists_show_cpu_and_memory() -> Result<()> {
    let (cluster, app) = fake_app(Options::default())?;
    // Include both usage bars in the screenshot without scrolling.
    let applied = app.request(
        "resize_window",
        json!({"width": USAGE_WIDTH, "height": 800}),
    )?;
    anyhow::ensure!(
        applied["width"].as_f64() == Some(USAGE_WIDTH),
        "the window did not become {USAGE_WIDTH} wide: {applied}"
    );
    let fake = cluster.fake_server().expect("a fake server");
    fake.set_metrics(&MetricsTarget::pod("demo", "crash-loop"), "30m", "20Mi");
    open_live(&app, "pods", 17)?;
    app.wait_for("/list/columns", Contains(json!("CPU")))?;
    app.wait_for("/list/columns", Contains(json!("Memory")))?;
    // The cells carry the metrics-server's readings, pod by pod.
    fake.set_metrics(&MetricsTarget::pod("demo", "fixture-db-0"), "250m", "64Mi");
    app.wait_for(
        "/list/rows",
        Any(json!({"name": "fixture-db-0", "cells_by_column": {"CPU": "250m", "Memory": "64Mi"}})),
    )?;
    app.wait_for(
        "/list/rows",
        Any(json!({"name": "crash-loop", "cells_by_column": {"CPU": "30m", "Memory": "20Mi"}})),
    )?;
    // A pod the metrics-server has no reading for shows a dash, never 0.
    app.wait_for(
        "/list/rows",
        Any(json!({"name": "broken-image", "cells_by_column": {"CPU": "—", "Memory": "—"}})),
    )?;
    app.screenshot_themes("up61-pod-usage-bars")?;
    // Every default column is in view in a smaller window too (#1422).
    app.request("resize_window", json!({"width": 1280.0, "height": 800}))?;
    memory_in_view(&app)?;
    app.screenshot("up61-pods-1280")?;

    // The workload lists carry the same columns, as totals over their pods.
    app.open_view("deployments")?;
    app.wait_for("/list/sync", Equals("live".into()))?;
    app.wait_for("/list/columns", Contains(json!("CPU")))?;
    app.wait_for("/list/columns", Contains(json!("Memory")))?;
    memory_in_view(&app)?;
    app.screenshot("up61-deployments-1280")?;
    Ok(())
}

/// Fails unless the Memory column, the last one, ends inside the list's pane.
fn memory_in_view(app: &App) -> Result<()> {
    let [x, _, width, _] = app.wait_for_stable_bounds("sort-Memory")?;
    let [left, _, pane, _] = app.wait_for_stable_bounds("list-hscroll")?;
    anyhow::ensure!(
        x + width <= left + pane,
        "Memory ends at {}, the list at {}",
        x + width,
        left + pane
    );
    Ok(())
}

// covers UP-61: without metrics-server the columns are hidden and a hint says why.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_61_without_metrics_server_the_columns_are_hidden_with_a_hint() -> Result<()> {
    let (_cluster, app) = fake_app(Options {
        no_metrics: true,
        ..Options::default()
    })?;
    open_live(&app, "pods", 17)?;
    let state = app.wait_for("/list/banners", Any(json!({"id": HINT_ID})))?;
    assert!(!has_usage_columns(&state), "{}", state["list"]["columns"]);
    let banners = state["list"]["banners"].to_string();
    assert!(banners.contains("metrics-server"), "{banners}");
    app.screenshot_themes("up61-no-metrics")?;
    Ok(())
}

/// The feed's row for the event `reason`, if there is one.
fn feed_row<'a>(state: &'a Value, reason: &str) -> Option<&'a Value> {
    state["dashboard"]["warnings"]
        .as_array()?
        .iter()
        .find(|row| row["reason"] == reason)
}

// covers UP-68: a Warning event shows in the dashboard's activity feed, and a click on its row
// opens the object it is about. A Normal event and one past the hour stay out.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_68_activity_feed() -> Result<()> {
    const REASON: &str = "BackOffForTheFeed";
    const POD: &str = "web-69c6f74b8b-qv4xv";
    let cluster = TestCluster::fake(Options::default())?;
    let fake = cluster.fake_server().expect("a fake server");
    let events = Gvr::core("events");
    let event = |name: &str, kind: &str, reason: &str, minutes: i64| {
        let seen = Timestamp::from_second(FIXTURE_NOW_SECONDS - minutes * 60).unwrap();
        json!({
            "apiVersion": "v1", "kind": "Event",
            "metadata": {"name": name, "namespace": "demo", "uid": format!("uid-{name}"),
                         "creationTimestamp": seen.to_string()},
            "type": kind, "reason": reason, "message": "Back-off restarting failed container",
            "involvedObject": {"kind": "Pod", "apiVersion": "v1", "namespace": "demo", "name": POD},
            "lastTimestamp": seen.to_string(), "count": 3,
        })
    };

    // The events are there before the app reads them: it polls events every half minute.
    fake.set_object(&events, event("feed-warning", "Warning", REASON, 5));
    fake.set_object(
        &events,
        event("feed-normal", "Normal", "NormalForTheFeed", 5),
    );
    fake.set_object(
        &events,
        event("feed-old", "Warning", "TooOldForTheFeed", 180),
    );
    let app = App::launch(AppOptions::new(&cluster.kubeconfig))?;
    connect(&app, &cluster.context)?;
    // The overview is the first thing shown.
    let state = app.wait_for("/dashboard/warnings", Any(json!({"reason": REASON})))?;
    let row = feed_row(&state, REASON).expect("the Warning's row");
    assert_eq!(row["kind"], "Pod.v1", "{row}");
    assert_eq!(row["namespace"], "demo", "{row}");
    assert_eq!(row["name"], POD, "{row}");
    assert_eq!(row["opens"], true, "{row}");
    assert_eq!(row["occurrences"], 3, "{row}");
    assert_eq!(feed_row(&state, "NormalForTheFeed"), None);
    assert_eq!(feed_row(&state, "TooOldForTheFeed"), None);
    app.screenshot_themes("up68-activity-feed")?;

    // A click on the row opens the pod it is about.
    let id = row["id"].as_str().expect("the row's id").to_owned();
    app.click(&id)?;
    let state = app.wait_for("/detail/name", Equals(POD.into()))?;
    assert_eq!(state["detail"]["namespace"], "demo", "{}", state["detail"]);
    assert_eq!(state["dashboard"], Value::Null);
    assert!(fake.writes().is_empty());
    Ok(())
}

// covers UP-66: both charts explain when the selected range exceeds the cluster's retention.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_66_a_day_of_history_shows_how_much_the_cluster_keeps() -> Result<()> {
    let (_cluster, app) = fake_app(Options::default())?;
    app.click("nav-overview")?;
    app.wait_for("/dashboard/cpu_level", Exists(true))?;
    app.dispatch("dashboard::SetHistoryRange", json!({"range": "24h"}))?;
    let note = "Only the last 6 h are kept for this cluster.";
    app.wait_for("/dashboard/history_notes", Equals(json!([note, note])))?;
    Ok(())
}

/// A fixture time `minutes` before the fixtures' "now", which the server moves to its start.
fn ago(minutes: i64) -> String {
    Timestamp::from_second(FIXTURE_NOW_SECONDS - minutes * 60)
        .unwrap()
        .to_string()
}

/// A Deployment of three replicas with the given status fields and conditions.
fn deployment(name: &str, status: Value, conditions: Vec<Value>) -> Value {
    let mut status = status;
    status["observedGeneration"] = json!(2);
    status["conditions"] = json!(conditions);
    json!({
        "apiVersion": "apps/v1", "kind": "Deployment",
        "metadata": {"name": name, "namespace": "demo", "uid": format!("uid-{name}"),
                     "generation": 2, "creationTimestamp": ago(600)},
        "spec": {"replicas": 3, "selector": {"matchLabels": {"app": name}}, "template": {}},
        "status": status,
    })
}

fn progressing(status: &str, reason: &str, minutes: i64) -> Value {
    json!({"type": "Progressing", "status": status, "reason": reason,
           "message": format!("the rollout is {reason}"),
           "lastUpdateTime": ago(minutes), "lastTransitionTime": ago(minutes)})
}

/// An `Available` condition that went false `minutes` ago.
fn unavailable(minutes: i64) -> Value {
    json!({"type": "Available", "status": "False", "reason": "MinimumReplicasUnavailable",
           "lastUpdateTime": ago(minutes), "lastTransitionTime": ago(minutes)})
}

/// The pod names the open list shows, sorted.
fn shown_pods(state: &Value) -> Vec<String> {
    let mut names = row_names(state);
    names.sort();
    names
}

/// The overview's tiles, by their numbered element ids (`name#number`, which the pointer
/// commands take): the number is the category's place in `ProblemCategory`, failing pods first
/// and short workloads sixth.
const FAILING_PODS_TILE: &str = "dashboard-tile#0";
const SHORT_WORKLOADS_TILE: &str = "dashboard-tile#5";

/// A fake cluster with failing pods and short Deployments beside healthy ones, and the app on
/// its overview.
fn app_with_problems() -> Result<(TestCluster, App)> {
    let cluster = TestCluster::fake(Options::default())?;
    let fake = cluster.fake_server().expect("a fake server");
    let crash_looping = |name: &str| {
        FakePod::new("demo", name, &["app"])
            .restarted("app")
            .restarted("app")
            .restarted("app")
            .restarted("app")
            .waiting("app", "CrashLoopBackOff")
    };
    fake.add_pod(crash_looping("failing-one"));
    fake.add_pod(crash_looping("failing-two"));
    fake.add_pod(FakePod::new("demo", "healthy", &["app"]));
    let deployments = Gvr::new("apps", "v1", "deployments");
    let settled = || progressing("True", "NewReplicaSetAvailable", 180);
    // Short for long enough to count: a Deployment that has just lost a replica is given time.
    let short_for_hours = vec![settled(), unavailable(180)];
    let short = json!({"replicas": 3, "updatedReplicas": 3, "availableReplicas": 1});
    let whole = json!({"replicas": 3, "updatedReplicas": 3, "availableReplicas": 3});
    fake.set_object(
        &deployments,
        deployment("short-deploy", short, short_for_hours),
    );
    fake.set_object(
        &deployments,
        deployment("whole-deploy", whole, vec![settled()]),
    );
    let app = App::launch(AppOptions::new(&cluster.kubeconfig))?;
    connect(&app, &cluster.context)?;
    Ok((cluster, app))
}

/// Presses and releases the overview's tile `tile` until the list of `kind` is open, and returns the state
/// once it shows `rows` rows. The overview reads its counts and lists as the feed fills: a click
/// on a tile before then does nothing or only refreshes them, so the click is repeated.
fn open_count(app: &App, tile: &str, kind: &str, rows: usize) -> Result<Value> {
    let mut last = String::new();
    for _ in 0..30 {
        match app
            .mouse_down(tile, None, &[])
            .and_then(|at| app.mouse_up(at, &[]))
        {
            Ok(_) => {
                let opened =
                    app.wait_for_within("/list/kind", Equals(kind.into()), Duration::from_secs(2));
                if opened.is_ok() {
                    return Ok(app.wait_for("/list/shown", Equals(rows.into()))?);
                }
            }
            Err(error) => {
                last = error.to_string();
                std::thread::sleep(Duration::from_millis(500));
            }
        }
    }
    let state = app.state()?;
    anyhow::bail!(
        "clicking {tile} did not open {kind}: {last}; the list is {}",
        state["list"]
    )
}

// covers UP-65: a click on the failing-pods tile opens the list of exactly the pods it counts,
// without their healthy neighbours.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_65_the_failing_pods_count_opens_the_failing_pods() -> Result<()> {
    let (cluster, app) = app_with_problems()?;
    // The fixtures' own crash-looping pod and stuck image pull count beside the two added.
    let state = open_count(&app, FAILING_PODS_TILE, "pods", 4)?;
    let names = shown_pods(&state);
    for failing in ["failing-one", "failing-two", "crash-loop", "broken-image"] {
        assert!(names.iter().any(|n| n == failing), "{failing}: {names:?}");
    }
    for healthy in ["healthy", "fixture-db-0", "podinfo-c6497595d-b8chj"] {
        assert!(!names.iter().any(|n| n == healthy), "{healthy}: {names:?}");
    }
    // UP-122: each row says why it is counted, and the selected one again under the list, where a
    // line cut by the pane is whole.
    let rows = state["list"]["rows"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let failing = rows.iter().find(|row| row["name"] == "failing-one");
    let failing = failing.and_then(|row| row["id"].as_str()).unwrap_or("none");
    let reason = failing.replacen("row-", "reason-", 1);
    until(
        "the reason under a row",
        || app.bounds(&reason).is_ok(),
        |drawn| *drawn,
    )?;
    app.screenshot_themes("up122-why-each-row")?;
    app.select_row(Some("demo"), "failing-one")?;
    // Drawn with the first frame after the selection, which this may come before.
    until(
        "the selected row's reason",
        || app.bounds("list-selected-reason").is_ok(),
        |drawn| *drawn,
    )?;
    app.screenshot("up122-why-the-selected-row")?;
    assert!(
        cluster
            .fake_server()
            .expect("a fake server")
            .writes()
            .is_empty()
    );
    Ok(())
}

// covers UP-65: a click on the short-workloads tile opens the Deployments that are short of
// their replicas, not the ones that are whole. With only one kind counted the tile opens its list
// at once; the choice between kinds (`dashboard::OpenShortWorkloads`) appears only once a short
// StatefulSet has outlasted its two-minute hold-down, which this test does not wait for.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_65_the_short_workloads_count_opens_the_short_deployments() -> Result<()> {
    let (cluster, app) = app_with_problems()?;
    let state = open_count(&app, SHORT_WORKLOADS_TILE, "deployments.apps", 1)?;
    assert_eq!(row_names(&state), ["short-deploy"], "{}", state["list"]);
    assert!(
        cluster
            .fake_server()
            .expect("a fake server")
            .writes()
            .is_empty()
    );
    Ok(())
}

/// The activity feed's row for the Deployment `name`'s rollout, if there is one.
fn rollout_row<'a>(state: &'a Value, name: &str) -> Option<&'a Value> {
    state["dashboard"]["warnings"]
        .as_array()?
        .iter()
        .find(|row| row["name"] == name && !row["rollout"].is_null())
}

// covers UP-68: Deployments that are rolling out, stalled or just finished are rows of the
// activity feed beside the Warning events, each opening its Deployment; one that finished more
// than an hour ago is not.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_68_rollouts_are_rows_in_the_activity_feed() -> Result<()> {
    let cluster = TestCluster::fake(Options::default())?;
    let fake = cluster.fake_server().expect("a fake server");
    let deployments = Gvr::new("apps", "v1", "deployments");
    let complete = json!({"replicas": 3, "updatedReplicas": 3, "availableReplicas": 3});
    let moving = json!({"replicas": 4, "updatedReplicas": 1, "availableReplicas": 3});
    let stuck = json!({"replicas": 4, "updatedReplicas": 1, "availableReplicas": 2});
    for (name, status, condition) in [
        (
            "rolling",
            moving,
            progressing("True", "ReplicaSetUpdated", 2),
        ),
        (
            "stalled",
            stuck,
            progressing("False", "ProgressDeadlineExceeded", 20),
        ),
        (
            "just-done",
            complete.clone(),
            progressing("True", "NewReplicaSetAvailable", 10),
        ),
        (
            "long-done",
            complete.clone(),
            progressing("True", "NewReplicaSetAvailable", 180),
        ),
    ] {
        fake.set_object(&deployments, deployment(name, status, vec![condition]));
    }
    let app = App::launch(AppOptions::new(&cluster.kubeconfig))?;
    connect(&app, &cluster.context)?;

    // The Deployments are watched, so the rows are in once the overview has read them.
    let state = app.wait_for(
        "/dashboard/warnings",
        Any(json!({"name": "stalled", "rollout": "Rollout stalled"})),
    )?;
    for (name, label) in [
        ("rolling", "Rollout progressing"),
        ("stalled", "Rollout stalled"),
        ("just-done", "Rollout complete"),
    ] {
        let row = rollout_row(&state, name).unwrap_or_else(|| panic!("no row for {name}"));
        assert_eq!(row["rollout"], label, "{row}");
        assert_eq!(row["reason"], label, "{row}");
        assert_eq!(row["kind"], "Deployment.apps", "{row}");
        assert_eq!(row["namespace"], "demo", "{row}");
        assert_eq!(row["opens"], true, "{row}");
    }
    assert_eq!(rollout_row(&state, "long-done"), None);
    app.screenshot_themes("up68-rollout-rows")?;

    // The rollout that was progressing finishes while the overview is open: the Deployment
    // watch tells the app, and the same row moves to its new state instead of a second one
    // appearing.
    let rolling = rollout_row(&state, "rolling").expect("the rolling row")["id"].clone();
    let finished = deployment(
        "rolling",
        complete,
        vec![progressing("True", "NewReplicaSetAvailable", 1)],
    );
    fake.set_object(&deployments, finished);
    let row = fake
        .row(&deployments, Some("demo"), "rolling")
        .expect("the Deployment's row");
    assert!(fake.send_watch(&deployments, WatchStep::Modified(row)) >= 1);
    let state = app.wait_for(
        "/dashboard/warnings",
        Any(json!({"name": "rolling", "rollout": "Rollout complete"})),
    )?;
    let rows: Vec<_> = state["dashboard"]["warnings"]
        .as_array()
        .expect("feed rows")
        .iter()
        .filter(|row| row["name"] == "rolling")
        .collect();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["id"], rolling, "the row keeps its identity");

    // A click on a rollout's row opens its Deployment.
    let id = rollout_row(&state, "stalled").expect("the stalled row")["id"]
        .as_str()
        .expect("the row's id")
        .to_owned();
    app.click(&id)?;
    let state = app.wait_for("/detail/name", Equals("stalled".into()))?;
    assert_eq!(state["detail"]["namespace"], "demo", "{}", state["detail"]);
    assert!(fake.writes().is_empty());
    Ok(())
}
