//! UP-66: cluster overview CPU and memory usage tiles reflect live metrics against thresholds.

use std::time::Duration;

use anyhow::Result;
use flint_e2e::app::{App, AppOptions};
use flint_e2e::backend::TestCluster;
use flint_e2e::fake_api::{MetricsTarget, Options};
use serde_json::Value;

use crate::support::{Equals, connect};

// covers UP-66: usage tiles report healthy below threshold and warning once CPU crosses it.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_66_usage_tiles_show_a_reading_per_threshold() -> Result<()> {
    let cluster = TestCluster::fake(Options::default())?;
    let fake = cluster.fake_server().expect("a fake server");
    let node = MetricsTarget::node("flint-dev-control-plane");
    // The fixture node has two cores.
    fake.set_metrics(&node, "500m", "128Mi");
    let app = App::launch(AppOptions::new(&cluster.kubeconfig))?;
    connect(&app, &cluster.context)?;
    app.wait_for("/dashboard/cpu_level", Equals("healthy".into()))?;
    app.wait_for("/dashboard/memory_level", Equals("healthy".into()))?;

    fake.set_metrics(&node, "1900m", "128Mi");
    let state = app.wait_for_within(
        "/dashboard/cpu_level",
        Equals("warning".into()),
        Duration::from_secs(45),
    )?;
    assert_eq!(state["dashboard"]["memory_level"], "healthy");
    assert!(fake.writes().is_empty());
    Ok(())
}

// covers UP-66: without a metrics server, usage tiles have no threshold level.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_66_without_metrics_server_the_tiles_have_no_level() -> Result<()> {
    let cluster = TestCluster::fake(Options {
        no_metrics: true,
        ..Options::default()
    })?;
    let fake = cluster.fake_server().expect("a fake server");
    let app = App::launch(AppOptions::new(&cluster.kubeconfig))?;
    connect(&app, &cluster.context)?;
    let state = app.wait_for("/dashboard/warnings_available", Equals(true.into()))?;
    assert_eq!(state["dashboard"]["cpu_level"], Value::Null);
    assert_eq!(state["dashboard"]["memory_level"], Value::Null);
    assert!(fake.writes().is_empty());
    Ok(())
}
