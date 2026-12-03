//! UP-67: the fleet card and cluster overview follow the same per-cluster usage thresholds.

use std::time::Duration;

use anyhow::Result;
use flint_e2e::app::{App, AppOptions};
use flint_e2e::backend::TestCluster;
use flint_e2e::fake_api::{MetricsTarget, Options};

use crate::support::{Equals, connect};

// covers UP-67: raising CPU usage past this cluster's override warns on both screens.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_67_fleet_card_and_overview_follow_the_cluster_cpu_threshold() -> Result<()> {
    let cluster = TestCluster::fake(Options::default())?;
    let fake = cluster.fake_server().expect("a fake server");
    let node = MetricsTarget::node("flint-dev-control-plane");
    let context = &cluster.context;
    let server = fake.url();
    let settings = format!(
        "[[watched_clusters]]\ncontext = \"{context}\"\nserver = \"{server}\"\n\n\
         [[thresholds.clusters]]\ncontext = \"{context}\"\nserver = \"{server}\"\ncpu_percent = 50\n"
    );
    // The fixture node offers two cores. Both samples are below the global 90% threshold.
    fake.set_metrics(&node, "500m", "128Mi");
    let app = App::launch(
        AppOptions::new(&cluster.kubeconfig)
            .settings(&settings)
            .kept_watching(context),
    )?;
    let card_cpu = "/main/watched/0/cpu_level";
    app.wait_for(card_cpu, Equals("healthy".into()))?;
    fake.set_metrics(&node, "1500m", "128Mi");
    let home = app.wait_for_within(card_cpu, Equals("warning".into()), Duration::from_secs(45))?;
    let card = &home["main"]["watched"][0];
    assert_eq!(card["cluster"].as_str(), Some(context.as_str()));
    assert_eq!(card["memory_level"], "healthy");

    connect(&app, context)?;
    let state = app.wait_for("/dashboard/cpu_level", Equals(card["cpu_level"].clone()))?;
    assert_eq!(state["dashboard"]["memory_level"], card["memory_level"]);
    assert!(fake.writes().is_empty());
    Ok(())
}
