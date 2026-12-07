//! UP-66: the overview's usage tiles show the cluster's readings and grow their sparklines, and
//! say how to install metrics-server when it is missing.

use std::time::Duration;

use anyhow::Result;
use flint_e2e::app::Test::NotEquals;
use flint_e2e::app::{App, AppOptions};
use flint_e2e::backend::TestCluster;
use flint_e2e::fake_api::{MetricsTarget, Options};
use serde_json::Value;

use crate::support::{Exists, connect, until};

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

/// The seconds of history both the CPU and the memory chart say they have collected, of the
/// default one-hour range; `None` until both say the same.
fn collected_seconds(state: &Value) -> Option<u64> {
    let [cpu, memory] = state["dashboard"]["history_notes"].as_array()?.as_slice() else {
        return None;
    };
    let span = cpu.as_str()?.strip_suffix(" of 1 h collected so far")?;
    let (count, unit) = span.split_once(' ')?;
    let unit = match unit {
        "s" => 1,
        "min" => 60,
        _ => return None,
    };
    (cpu == memory).then_some(count.parse::<u64>().ok()? * unit)
}

// covers UP-66: the history behind both sparklines grows as the metrics server is polled, and the
// tiles show each new reading. The app times its polls itself, so this waits for them. The plotted
// samples are not read here; `metrics_trend.rs` covers what the trend keeps.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_66_the_sparklines_grow_as_samples_arrive() -> Result<()> {
    let cluster = TestCluster::fake(Options::default())?;
    let fake = cluster.fake_server().expect("a fake server");
    let node = MetricsTarget::node("flint-dev-control-plane");
    fake.set_metrics(&node, "500m", "128Mi");
    let app = App::launch(AppOptions::new(&cluster.kubeconfig))?;
    connect(&app, &cluster.context)?;
    let mut state = until(
        "both charts to say what they collected",
        || app.state().unwrap_or_default(),
        |state| collected_seconds(state).is_some(),
    )?;

    for (cpu, memory) in [("900m", "256Mi"), ("1300m", "512Mi")] {
        let before = collected_seconds(&state).expect("collected");
        let shown = state["dashboard"].clone();
        fake.set_metrics(&node, cpu, memory);
        app.wait_for_within(
            "/dashboard/cpu_reading",
            NotEquals(shown["cpu_reading"].clone()),
            Duration::from_secs(45),
        )?;
        state = until(
            &format!("the charts to grow past {before} s"),
            || app.state().unwrap_or_default(),
            |state| collected_seconds(state).is_some_and(|seconds| seconds > before),
        )?;
        assert_ne!(
            state["dashboard"]["memory_reading"], shown["memory_reading"],
            "{}",
            state["dashboard"]
        );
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
