//! UP-72 in the app: a computer with no `helm` on its `PATH`.

use anyhow::Result;
use flint_e2e::app::{App, AppOptions};
use flint_e2e::backend::TestCluster;
use flint_e2e::fake_api::Options;
use serde_json::{Value, json};

use crate::support::*;

/// The Helm releases tab, if one is open.
fn helm_tab(state: &Value) -> Option<&Value> {
    state["dock"]["tabs"]
        .as_array()?
        .iter()
        .find(|t| t["kind"] == "helm_releases")
}

/// The rows of the Helm releases tab, if one is open.
fn helm_rows(state: &Value) -> Option<Vec<String>> {
    let tab = helm_tab(state)?;
    Some(
        tab["activity"]["rows"]
            .as_array()?
            .iter()
            .filter_map(|row| row.as_str().map(str::to_owned))
            .collect(),
    )
}

// covers UP-72: with no `helm` on `PATH`, the Helm releases tab says how to install it. It is a
// message, not an error state: the tab stays open and the app keeps working.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_72_no_helm_installed() -> Result<()> {
    let cluster = TestCluster::fake(Options::default())?;
    // An empty directory is the whole `PATH`, in the environment and in the settings (which
    // replace the app's own `PATH` at startup), so no `helm` on this machine can be found.
    let empty = tempfile::tempdir()?;
    let path = empty.path().to_str().expect("a UTF-8 temp path");
    let app = App::launch(
        AppOptions::new(&cluster.kubeconfig)
            .settings(&format!("path = \"{path}\"\n"))
            .env("PATH", path),
    )?;
    connect(&app, &cluster.context)?;
    app.dispatch(
        "workspace::ShowHelmReleases",
        json!({"cluster": cluster.context}),
    )?;
    let rows = until(
        "the Helm tab's message",
        || app.state().ok().and_then(|s| helm_rows(&s)),
        |rows| {
            rows.as_ref()
                .is_some_and(|r| r.iter().all(|l| l != "Loading…"))
        },
    )?
    .expect("the Helm tab");
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert!(
        rows[0].contains("https://helm.sh/docs/intro/install/"),
        "no install hint: {rows:?}"
    );
    // The tab is neutral, not failed: it has ended with the hint as its reason.
    let state = app.state()?;
    let tab = helm_tab(&state).expect("the Helm tab");
    assert_eq!(tab["status"]["state"], "ended", "{tab}");
    assert!(
        tab["status"]["reason"]
            .as_str()
            .is_some_and(|r| r.contains("https://helm.sh/docs/intro/install/")),
        "{tab}"
    );
    // Nothing else broke: the cluster is still connected.
    app.wait_for(
        "/clusters",
        Any(json!({"name": cluster.context, "connection": "connected"})),
    )?;
    Ok(())
}
