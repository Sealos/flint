//! The detail pane's current evidence (UP-23, UP-60) against the fake API server: what is wrong
//! first, events that arrive while the pane is open, and links to the objects it names.

use std::time::Duration;

use anyhow::{Context as _, Result};
use flint_e2e::app::{App, AppOptions};
use flint_e2e::backend::TestCluster;
use flint_e2e::fake_api::clock::FIXTURE_NOW_SECONDS;
use flint_e2e::fake_api::{FakeApiServer, Fault, Gvr, Options, Verb};
use k8s_openapi::jiff::Timestamp;
use serde_json::{Value, json};

use crate::support::*;

const WEB: &str = "web-69c6f74b8b-qv4xv";

/// The object's own reads of its events come 15 s apart, and further apart while they fail.
const EVENTS_WAIT: Duration = Duration::from_secs(60);

fn events_shown(state: &Value) -> Option<u64> {
    state["detail"]["sections"]
        .as_array()?
        .iter()
        .find(|section| section["name"] == "Events")?["count"]
        .as_u64()
}

fn wait_for_events(app: &App, what: &str, wanted: Option<u64>) -> Result<()> {
    let deadline = std::time::Instant::now() + EVENTS_WAIT;
    loop {
        let shown = events_shown(&app.state()?);
        if shown == wanted {
            return Ok(());
        }
        anyhow::ensure!(
            std::time::Instant::now() < deadline,
            "{what}: {shown:?} events, not {wanted:?}"
        );
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// A Warning event about the pod `name`, which stays as it is.
fn warn(fake: &FakeApiServer, name: &str) -> Result<()> {
    let pod = fake
        .object(&fake.gvr("pods"), Some("demo"), name)
        .context("the pod")?;
    let seen = Timestamp::from_second(FIXTURE_NOW_SECONDS)?.to_string();
    fake.set_object(
        &Gvr::core("events"),
        json!({
            "apiVersion": "v1", "kind": "Event",
            "metadata": {"name": "new-warning", "namespace": "demo", "uid": "uid-new-warning",
                         "creationTimestamp": seen},
            "type": "Warning", "reason": "FailedScheduling",
            "message": "0/3 nodes are available: 3 Insufficient cpu.",
            "involvedObject": {"kind": "Pod", "apiVersion": "v1", "namespace": "demo",
                               "name": name, "uid": pod["metadata"]["uid"]},
            "lastTimestamp": seen, "count": 1,
        }),
    );
    Ok(())
}

// covers UP-23, UP-60: a crash-looping pod shows its evidence first; an event that changes no
// object still arrives, and one that can't be read again leaves the last ones, saying so.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_23_the_open_pane_keeps_its_evidence_current() -> Result<()> {
    let cluster = TestCluster::fake(Options::default())?;
    let fake = cluster.fake_server().expect("a fake server");
    let app = App::launch(AppOptions::new(&cluster.kubeconfig))?;
    connect(&app, &cluster.context)?;
    app.request("resize_window", json!({"width": 1500, "height": 800}))?;
    open_live(&app, "pods", 17)?;
    select(&app, Some("demo"), "crash-loop")?;
    let before = events_shown(&app.state()?).context("the events were read")?;
    app.screenshot_themes("up23-evidence-first")?;

    warn(fake, "crash-loop")?;
    wait_for_events(&app, "the new event", Some(before + 1))?;
    app.screenshot("up23-new-event")?;

    fake.inject(
        Fault::forbidden()
            .on(&Gvr::core("events"))
            .in_namespace("demo")
            .verb(Verb::List),
    );
    wait_for_events(&app, "events that can't be read", None)?;
    let state = app.state()?;
    assert_eq!(state["detail"]["fetch"], "loaded", "{}", state["detail"]);
    app.screenshot_themes("up23-events-not-read")?;
    assert!(fake.writes().is_empty());
    Ok(())
}

// covers UP-23: a pod's owner and node open on the same cluster, and Go Back returns. A narrow
// pane on a protected cluster keeps the end of the name, Refresh and Close.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_23_links_to_related_objects() -> Result<()> {
    let cluster = TestCluster::fake(Options::default())?;
    let app = launch_protected(&cluster)?;
    app.request("resize_window", json!({"width": 1500, "height": 800}))?;
    open_live(&app, "pods", 17)?;
    select(&app, Some("demo"), WEB)?;
    app.screenshot_themes("up23-links")?;
    app.dispatch(
        "workspace::SetPaneWidth",
        json!({"pane": "detail", "width": 300}),
    )?;
    app.screenshot("up23-narrow-protected")?;
    app.dispatch(
        "workspace::SetPaneWidth",
        json!({"pane": "detail", "width": 460}),
    )?;

    app.click("block-owner-0")?;
    let state = app.wait_for("/detail/name", Equals("web-69c6f74b8b".into()))?;
    assert_eq!(state["detail"]["kind"], "replicasets.apps");
    app.dispatch("workspace::GoBack", Value::Null)?;
    app.wait_for("/detail/name", Equals(WEB.into()))?;
    app.wait_for("/detail/fetch", Equals("loaded".into()))?;
    app.click("block-related-0")?;
    let state = app.wait_for("/detail/kind", Equals("nodes".into()))?;
    assert_eq!(state["detail"]["name"], "flint-dev-control-plane");
    Ok(())
}

// covers UP-23, UP-132: a finished pod is not shown as failing. A Secret links to its
// ExternalSecret and its Helm release; a link to a kind the cluster does not serve says so.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_23_a_finished_pod_and_a_synced_secret() -> Result<()> {
    let cluster = TestCluster::fake(Options::default())?;
    let fake = cluster.fake_server().expect("a fake server");
    fake.set_object(
        &fake.gvr("secrets"),
        json!({
            "apiVersion": "v1", "kind": "Secret", "type": "Opaque",
            "metadata": {
                "name": "db-creds", "namespace": "demo", "uid": "uid-db-creds",
                "annotations": {"meta.helm.sh/release-name": "web",
                                "meta.helm.sh/release-namespace": "demo"},
                "ownerReferences": [{"apiVersion": "external-secrets.io/v1",
                    "kind": "ExternalSecret", "name": "db", "uid": "uid-db",
                    "controller": true}]},
            "data": {"password": "aHVudGVyMg=="},
        }),
    );
    let app = App::launch(AppOptions::new(&cluster.kubeconfig))?;
    connect(&app, &cluster.context)?;
    app.request("resize_window", json!({"width": 1500, "height": 800}))?;
    open_live(&app, "pods", 17)?;
    select(&app, Some("demo"), "fixture-job-qd9jf")?;
    app.screenshot("up23-finished-pod")?;

    app.dispatch("workspace::OpenView", json!({"kind": "secrets"}))?;
    app.wait_for("/list/rows", Any(json!({"name": "db-creds"})))?;
    select(&app, Some("demo"), "db-creds")?;
    app.screenshot_themes("up23-synced-secret")?;
    app.click("detail-synced-by")?;
    app.screenshot("up23-link-refused")?;
    let state = app.state()?;
    assert_eq!(state["detail"]["name"], "db-creds", "{}", state["detail"]);
    app.click("detail-helm-release")?;
    app.wait_for("/dock/tabs", Any(json!({"kind": "helm_releases"})))?;
    app.screenshot("up23-helm-link")?;
    Ok(())
}
