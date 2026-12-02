//! UP-69: the Namespaces list's aggregate cells as shown in the app.

use anyhow::Result;
use flint_e2e::app::{App, AppOptions};
use flint_e2e::backend::TestCluster;
use flint_e2e::fake_api::Options;
use serde_json::json;

use crate::support::{Any, connect, open_live};

#[path = "../namespace_columns_support/mod.rs"]
mod namespace_columns_support;

use namespace_columns_support::{DEMO, OTHER, populate, set_metrics};

// covers UP-69: each namespace shows its Problems, Pods, and used / requested CPU and Memory.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_69_namespaces_show_problem_pod_cpu_and_memory_cells() -> Result<()> {
    let cluster = TestCluster::fake(Options::default())?;
    let fake = cluster.fake_server().expect("a fake server");
    populate(fake);
    set_metrics(fake);

    let app = App::launch(AppOptions::new(&cluster.kubeconfig))?;
    connect(&app, &cluster.context)?;
    // Leave room for all aggregate columns beside the server's columns.
    app.request("resize_window", json!({"width": 1500, "height": 800}))?;
    open_live(&app, "namespaces", 2)?;
    app.wait_for(
        "/list/rows",
        Any(json!({"name": DEMO, "cells_by_column": {
            "Problems": "2", "Pods": "2", "CPU": "60m / 500m", "Memory": "48Mi / 184Mi",
        }})),
    )?;
    app.wait_for(
        "/list/rows",
        Any(json!({"name": OTHER, "cells_by_column": {
            "Problems": "0", "Pods": "1", "CPU": "15m / 100m", "Memory": "8Mi / 32Mi",
        }})),
    )?;

    // The open list follows the cluster: deleting the crash-looping pod drops its namespace's
    // Problems and Pods without reopening the list.
    fake.force_delete_pod(DEMO, "crashing");
    app.wait_for(
        "/list/rows",
        Any(json!({"name": DEMO, "cells_by_column": {"Problems": "1", "Pods": "1"}})),
    )?;
    Ok(())
}
