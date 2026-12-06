//! UP-72 in the app: a computer with no `helm` on its `PATH` still lists a cluster's Helm
//! releases, read from Helm's own records, and shows their values masked.

use anyhow::Result;
use flint_e2e::app::{App, AppOptions};
use flint_e2e::backend::TestCluster;
use flint_e2e::fake_api::{Gvr, Options, helm_release_secret};
use serde_json::{Value, json};

use crate::support::*;

const PASSWORD: &str = "q9-app-hunter";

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
        tab["listing"]["rows"]
            .as_array()?
            .iter()
            .filter_map(|row| row.as_str().map(str::to_owned))
            .collect(),
    )
}

/// The selected release's pane lines once `release` (`namespace/name`) is selected on `pane`.
fn pane_lines(state: &Value, release: &str, pane: &str) -> Option<Vec<String>> {
    let helm = &helm_tab(state)?["helm"];
    if helm["release"] != release || helm["pane"] != pane {
        return None;
    }
    let lines: Vec<String> = helm["lines"]
        .as_array()?
        .iter()
        .filter_map(|l| l.as_str().map(str::to_owned))
        .collect();
    (lines.first().map(String::as_str) != Some("Loading…")).then_some(lines)
}

// covers UP-72: with no `helm` on `PATH`, the Helm releases tab lists the cluster's releases and
// shows a release's values with its secret masked.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_72_releases_without_helm_installed() -> Result<()> {
    let cluster = TestCluster::fake(Options::default())?;
    let fake = cluster.fake_server().expect("a fake server");
    let record = json!({
        "name": "shop", "namespace": "demo", "version": 3,
        "info": {"status": "failed", "description": "timed out waiting for the condition",
                 "last_deployed": "2026-11-23T10:00:00Z"},
        "chart": {"metadata": {"name": "shop", "version": "2.0.1", "appVersion": "5"}},
        "config": {"db": {"password": PASSWORD}, "replicas": 2},
        "manifest": "",
    });
    fake.set_object(
        &Gvr::core("secrets"),
        helm_release_secret("demo", "shop", 3, "failed", &record),
    );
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
        "the Helm tab's rows",
        || app.state().ok().and_then(|s| helm_rows(&s)),
        |rows| {
            rows.as_ref()
                .is_some_and(|r| r.iter().any(|l| l.starts_with("shop in demo")))
        },
    )?
    .expect("the Helm tab");
    assert!(
        rows.iter()
            .any(|r| r == "shop in demo, revision 3, failed, shop-2.0.1"),
        "{rows:?}"
    );
    let state = app.state()?;
    let tab = helm_tab(&state).expect("the Helm tab");
    assert_ne!(tab["status"]["state"], "failed", "{tab}");

    app.dispatch(
        "workspace::SelectHelmRelease",
        json!({"namespace": "demo", "name": "shop"}),
    )?;
    app.dispatch("workspace::ShowHelmValues", json!({}))?;
    let values = until(
        "the release's values",
        || {
            app.state()
                .ok()
                .and_then(|s| pane_lines(&s, "demo/shop", "values"))
        },
        Option::is_some,
    )?
    .expect("the values");
    let text = values.join("\n");
    assert!(!text.contains(PASSWORD), "{text}");
    assert!(text.contains("replicas: 2"), "{text}");
    Ok(())
}
