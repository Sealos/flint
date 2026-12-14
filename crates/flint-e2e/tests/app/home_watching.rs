//! UP-91: a cluster kept watching is read in the background from the launch. With only the home
//! screen open, never its overview, its card gets a first metrics sample and its problem counts,
//! and the problems across clusters cover it.

use anyhow::Result;
use flint_e2e::app::{App, AppOptions};
use flint_e2e::backend::TestCluster;
use flint_e2e::fake_api::{MetricsTarget, Options};
use serde_json::Value;

use crate::support::Equals;

// covers UP-91: Home alone polls a watched cluster that was never opened.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_91_home_alone_reads_a_watched_cluster() -> Result<()> {
    let cluster = TestCluster::fake(Options::default())?;
    let fake = cluster.fake_server().expect("a fake server");
    fake.set_metrics(
        &MetricsTarget::node("flint-dev-control-plane"),
        "500m",
        "128Mi",
    );
    let context = &cluster.context;
    let settings = format!(
        "[[watched_clusters]]\ncontext = \"{context}\"\nserver = \"{}\"\n",
        fake.url()
    );
    let app = App::launch(
        AppOptions::new(&cluster.kubeconfig)
            .settings(&settings)
            .kept_watching(context),
    )?;
    app.wait_for("/main/view", Equals("home".into()))?;

    // The first metrics sample arrives.
    app.wait_for("/main/watched/0/cpu_level", Equals("healthy".into()))?;
    // Every kind was checked, and the problems across clusters cover it.
    let state = app.wait_for("/main/coverage", Equals("1 watched · 1 fully checked · 0 need sign-in · 0 unavailable".into()))?;
    let home = &state["main"];
    assert_eq!(home["watched"][0]["cluster"].as_str(), Some(context.as_str()), "{home}");
    assert!(
        home["watched"][0]["updated"].is_string(),
        "the card was read: {home}"
    );
    let card = home["watched"][0]["card"].as_str().unwrap_or_default();
    assert!(
        !card.contains("checking…") && !card.contains("cannot be checked"),
        "every count was read: {card}"
    );
    assert_eq!(home["problems"]["not_covered"], Value::Array(Vec::new()), "{home}");
    assert_ne!(
        home["problems"]["status"],
        "Problem data is unavailable.",
        "{home}"
    );

    // Nothing was opened: the card alone read the cluster.
    assert_eq!(state["active_cluster"], Value::Null, "{state}");
    assert!(fake.writes().is_empty());
    Ok(())
}
