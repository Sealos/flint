//! A pods list with running, pending and crashing pods, captured in both themes to review the
//! list's colours. Asserts nothing beyond the rows being shown.

use anyhow::Result;
use flint_e2e::app::{App, AppOptions};
use flint_e2e::backend::TestCluster;
use flint_e2e::fake_api::{FakePod, Options};

use crate::support::*;

#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn design_preview_pods_list() -> Result<()> {
    let cluster = TestCluster::fake(Options::default())?;
    let fake = cluster.fake_server().expect("a fake server");
    fake.add_pod(
        FakePod::new("demo", "worker-68b7d-9tdx4", &["worker"])
            .waiting("worker", "ContainerCreating"),
    );
    fake.add_pod(
        FakePod::new("demo", "migrate-28851200-jv7nc", &["migrate"])
            .restarted("migrate")
            .waiting("migrate", "CrashLoopBackOff"),
    );
    fake.add_pod(FakePod::new("demo", "redis-0", &["redis"]));
    let app = App::launch(AppOptions::new(&cluster.kubeconfig))?;
    connect(&app, &cluster.context)?;
    open_live(&app, "pods", 3)?;
    app.screenshot_themes("design-pods")?;
    app.select_row(Some("demo"), "redis-0")?;
    app.screenshot_themes("design-pods-selected")?;
    Ok(())
}
