//! UP-66: the overview's usage tiles show the cluster's readings and grow their sparklines, and
//! say how to install metrics-server when it is missing.

use std::time::Duration;

use anyhow::Result;
use flint_e2e::app::Test::NotEquals;
use flint_e2e::app::{App, AppOptions};
use flint_e2e::backend::TestCluster;
use flint_e2e::fake_api::{MetricsTarget, Options};
use serde_json::Value;

use crate::support::{Contains, Equals, Exists, connect, until};

/// Whether `id` is drawn, in view or below the fold of the overview.
fn drawn(app: &App, id: &str) -> bool {
    match app.bounds(id) {
        Ok(_) => true,
        Err(error) => error.message.contains("drawn out of view"),
    }
}

/// Waits for `id` to be drawn, scrolls the overview to it as a person would on a short screen
/// (the usage tiles sit below the problems), and waits for it to stop moving.
fn scroll_to(app: &App, id: &str) -> Result<()> {
    until(
        &format!("{id} to be drawn"),
        || drawn(app, id),
        |seen| *seen,
    )?;
    app.scroll_into_view("dashboard", id)?;
    app.wait_for_stable_bounds(id)?;
    Ok(())
}

// covers UP-66: the CPU and memory tiles show the node's reading, follow it when it changes,
// and CPU alone warns once the reading crosses the threshold.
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
    app.wait_for("/dashboard/cpu_reading", Exists(true))?;
    let state = app.wait_for("/dashboard/memory_reading", Exists(true))?;
    let low = state["dashboard"].clone();
    // The capacity card shows the same reading as a share: not only the history tiles. The sample
    // is recorded just before the usage the card reads is published, so this is waited for.
    app.wait_for("/dashboard/capacity_cpu_used", Contains("%".into()))?;
    assert_eq!(low["cpu_level"], "healthy", "{low}");
    assert_eq!(low["memory_level"], "healthy", "{low}");
    // The tiles are drawn with their readings.
    scroll_to(&app, "dashboard-cpu")?;
    scroll_to(&app, "dashboard-memory")?;

    fake.set_metrics(&node, "1900m", "1Gi");
    let state = app.wait_for_within(
        "/dashboard/cpu_reading",
        NotEquals(low["cpu_reading"].clone()),
        Duration::from_secs(45),
    )?;
    let high = &state["dashboard"];
    assert_ne!(high["memory_reading"], low["memory_reading"], "{high}");
    assert_eq!(high["cpu_level"], "warning", "{high}");
    assert_eq!(high["memory_level"], "healthy", "{high}");
    assert!(fake.writes().is_empty());
    Ok(())
}

// covers UP-66: each poll updates both readings and the charts retain the full sequence.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_66_the_sparklines_grow_as_samples_arrive() -> Result<()> {
    let cluster = TestCluster::fake(Options::default())?;
    let fake = cluster.fake_server().expect("a fake server");
    let node = MetricsTarget::node("flint-dev-control-plane");
    fake.set_metrics(&node, "500m", "128Mi");
    let app = App::launch(AppOptions::new(&cluster.kubeconfig))?;
    connect(&app, &cluster.context)?;
    let reading = |cpu: &str, memory: &str| -> Result<Value> {
        let state = app.wait_for_within(
            "/dashboard/cpu_reading",
            Equals(cpu.into()),
            Duration::from_secs(45),
        )?;
        assert_eq!(state["dashboard"]["memory_reading"], memory);
        Ok(state)
    };
    reading("500m", "128 MiB")?;
    fake.set_metrics(&node, "900m", "256Mi");
    reading("900m", "256 MiB")?;
    fake.set_metrics(&node, "1300m", "512Mi");
    let state = reading("1.30 cores", "512 MiB")?;

    for (field, expected) in [
        ("cpu_samples", [500_000_000, 900_000_000, 1_300_000_000]),
        ("memory_samples", [128 << 20, 256 << 20, 512 << 20]),
    ] {
        let slots = state["dashboard"][field].as_array().expect("chart slots");
        // A slow run can poll the same fixture more than once.
        let mut samples: Vec<_> = slots.iter().filter_map(Value::as_u64).collect();
        samples.dedup();
        assert_eq!(samples, expected, "{field}");
    }
    assert!(fake.writes().is_empty());
    Ok(())
}

// covers UP-66: without metrics-server the tiles are replaced by how to install it.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_66_without_metrics_server_the_tiles_say_how_to_install_it() -> Result<()> {
    let cluster = TestCluster::fake(Options {
        no_metrics: true,
        ..Options::default()
    })?;
    let fake = cluster.fake_server().expect("a fake server");
    let app = App::launch(AppOptions::new(&cluster.kubeconfig))?;
    connect(&app, &cluster.context)?;
    // The hint is drawn, with either the command to run or the note about renaming first.
    scroll_to(&app, "dashboard-metrics-hint")?;
    assert!(
        app.bounds("dashboard-install-command").is_ok()
            || app.bounds("dashboard-install-rename").is_ok(),
        "the hint shows neither an install command nor the rename note"
    );
    // Not the usage tiles, and not still waiting for them, anywhere in the overview.
    assert!(!drawn(&app, "dashboard-cpu"));
    assert!(!drawn(&app, "dashboard-metrics-waiting"));
    let state = app.state()?;
    assert_eq!(state["dashboard"]["cpu_level"], Value::Null);
    assert_eq!(state["dashboard"]["cpu_reading"], Value::Null);
    assert_eq!(state["dashboard"]["memory_reading"], Value::Null);
    assert!(fake.writes().is_empty());
    Ok(())
}
