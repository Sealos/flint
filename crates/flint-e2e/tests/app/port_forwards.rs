//! UP-70: the port forwards of two clusters in one panel, and the notice of one that fails behind a
//! hidden dock while another cluster is selected.

use std::net::{Ipv4Addr, TcpStream};

use anyhow::Result;
use flint_e2e::app::{App, AppOptions};
use flint_e2e::fake_api::{FakeApiServer, FakePod};
use serde_json::{Value, json};

use crate::support::*;

fn add_web(fake: &FakeApiServer) {
    fake.add_pod(FakePod::from_json(json!({
        "apiVersion": "v1",
        "kind": "Pod",
        "metadata": {
            "name": "web", "namespace": "demo", "uid": "uid-web", "resourceVersion": "5001",
            "creationTimestamp": "2026-01-01T00:00:00Z", "labels": {},
        },
        "spec": {"containers": [{"name": "c", "image": "busybox:1.37.0",
                                 "ports": [{"name": "http", "containerPort": 8080}]}]},
        "status": {"phase": "Running"},
    })));
}

/// The panel's rows.
fn rows(app: &App) -> Vec<String> {
    let state = app.state().unwrap_or_default();
    let tabs = state["dock"]["tabs"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let panel = tabs.into_iter().find(|t| t["kind"] == "port_forwards");
    let rows = panel.and_then(|t| t["listing"]["rows"].as_array().cloned());
    let rows = rows.unwrap_or_default().into_iter();
    rows.filter_map(|r| r.as_str().map(str::to_owned)).collect()
}

fn forward_web(app: &App, cluster: &str) -> Result<()> {
    connect(app, cluster)?;
    open_live(app, "pods", 1)?;
    select(app, Some("demo"), "web")?;
    wait_offered(app, "detail::ForwardPort")?;
    app.dispatch("detail::ForwardPort", Value::Null)?;
    wait_offered(app, "port_forward::StartPortForward")?;
    app.dispatch("port_forward::StartPortForward", Value::Null)?;
    let on = format!("on {cluster}: Listening");
    until(
        "the forward",
        || rows(app),
        |rows| rows.iter().any(|r| r.contains(&on)),
    )?;
    Ok(())
}

#[test]
#[ignore = "opens a window: needs a macOS GUI session"]
fn up_70_forwards_of_two_clusters_and_a_failure() -> Result<()> {
    let two = TwoClusters::start()?;
    add_web(&two.a);
    add_web(&two.b);
    // Kept watching, so its forward survives the switch.
    let settings = format!(
        "[[watched_clusters]]\ncontext = \"{}\"\nserver = \"{}\"\n",
        TwoClusters::A,
        two.a.url()
    );
    let app = App::launch(
        AppOptions::new(two.kubeconfig())
            .settings(&settings)
            .kept_watching(TwoClusters::A),
    )?;
    forward_web(&app, TwoClusters::A)?;
    app.dispatch(
        "workspace::SetClusterTag",
        json!({"cluster": TwoClusters::A, "tag": "red"}),
    )?;
    forward_web(&app, TwoClusters::B)?;
    let listed = rows(&app);
    assert_eq!(listed.len(), 2, "one panel lists both: {listed:?}");
    app.screenshot_themes("up70-forwards-two-clusters")?;

    app.dispatch("dock::ToggleDock", Value::Null)?;
    two.a.force_delete_pod("demo", "web");
    // Its next connection finds the pod gone.
    let of_a = listed.iter().find(|r| r.contains(TwoClusters::A));
    let of_a = of_a.and_then(|r| r.split("127.0.0.1:").nth(1)?.split(' ').next());
    let port: u16 = of_a.expect("its local port").parse()?;
    let _client = TcpStream::connect((Ipv4Addr::LOCALHOST, port))?;
    wait_offered(&app, "port_forward::ShowForwardFailure")?;
    assert_eq!(
        app.state()?["dock"]["visible"],
        false,
        "the dock stays hidden"
    );
    app.screenshot_themes("up70-forward-failed-notice")?;

    app.dispatch("port_forward::ShowForwardFailure", Value::Null)?;
    app.wait_for("/dock/visible", flint_e2e::app::Test::Equals(true.into()))?;
    let listed = rows(&app);
    assert!(
        listed
            .iter()
            .any(|r| r.contains(&format!("on {}: Failed", TwoClusters::A))),
        "{listed:?}"
    );
    assert!(!offered(&app, "port_forward::ShowForwardFailure")?);
    app.screenshot_themes("up70-forward-failed-row")?;
    app.quit()?;
    Ok(())
}
