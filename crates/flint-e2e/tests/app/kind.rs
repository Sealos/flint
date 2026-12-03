//! UP-70 to UP-74 in the app on kind: the port-forward panel and the Helm tab against the dev
//! cluster's `demo` fixtures (Service and Deployment `web`, Helm release `podinfo`).
//!
//! These run only with `FLINT_E2E_BACKEND=kind` and `FLINT_TEST_KUBECONFIG` (docs/TESTING.md): the
//! fake API server has no real HTTP server behind a forward and no `helm` release. Without them
//! they print why and pass. macOS runners have no Docker, so this is a developer Mac's check.

use std::io::{Read as _, Write as _};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt as _;
use std::time::Duration;

use anyhow::Result;
use flint_e2e::app::{App, AppOptions};
use flint_e2e::backend::{Backend, TestCluster};
use serde_json::{Value, json};

use crate::support::*;

/// The kind cluster, or `None` (said out loud) when this run is not on kind.
fn kind_cluster() -> Result<Option<TestCluster>> {
    if Backend::from_env() != Backend::Kind {
        eprintln!("skipped: needs FLINT_E2E_BACKEND=kind and FLINT_TEST_KUBECONFIG");
        return Ok(None);
    }
    let Some(cluster) = Backend::Kind.start()? else {
        return Ok(None);
    };
    // Not just a local URL: a tunnel to a real cluster is one too.
    cluster.verify_local_kind()?;
    Ok(Some(cluster))
}

/// The first `helm` on this test's own `PATH`: the app's `PATH` is fixed by the harness, so it is
/// given this one by its settings. Flint refuses a `helm` that other accounts could replace, so
/// on a Mac where `helm` lives in a shared store, put a copy of your own first on `PATH`.
fn helm_setting() -> Result<String> {
    let found = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join("helm"))
        .find(|candidate| {
            candidate
                .metadata()
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
        .ok_or_else(|| anyhow::anyhow!("no executable helm in an absolute PATH folder"))?;
    Ok(format!("helm = \"{}\"\n", found.display()))
}

/// The panel's rows, if a port-forward panel is open.
fn forward_rows(state: &Value) -> Option<Vec<String>> {
    state["dock"]["tabs"]
        .as_array()?
        .iter()
        .find(|t| t["kind"] == "port_forwards")?["listing"]["rows"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .filter_map(|r| r.as_str().map(str::to_owned))
                .collect()
        })
}

/// The rows of the Helm releases tab, if one is open.
fn helm_rows(state: &Value) -> Option<Vec<String>> {
    state["dock"]["tabs"]
        .as_array()?
        .iter()
        .find(|t| t["kind"] == "helm_releases")?["listing"]["rows"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .filter_map(|r| r.as_str().map(str::to_owned))
                .collect()
        })
}

/// The lines of the selected Helm pane once a release is selected.
fn helm_pane_lines(state: &Value) -> Option<Vec<String>> {
    let helm = &state["dock"]["tabs"]
        .as_array()?
        .iter()
        .find(|t| t["kind"] == "helm_releases")?["helm"];
    if helm["release"] != "demo/podinfo" {
        return None;
    }
    Some(
        helm["lines"]
            .as_array()?
            .iter()
            .filter_map(|l| l.as_str().map(str::to_owned))
            .collect(),
    )
}

/// Waits for the panel's `index`th row to satisfy `done`; returns the row.
fn row_where(app: &App, index: usize, done: impl Fn(&str) -> bool) -> Result<String> {
    let row = until(
        "a forward's row",
        || {
            app.state()
                .ok()
                .and_then(|s| forward_rows(&s))
                .and_then(|rows| rows.get(index).cloned())
        },
        |row| row.as_deref().is_some_and(&done),
    )?;
    Ok(row.expect("a row"))
}

/// The local port a listening row names: `... 127.0.0.1:PORT to ...`.
fn port_of(row: &str) -> u16 {
    let rest = row.split("127.0.0.1:").nth(1).expect("a local address");
    rest.split(' ').next().unwrap().parse().expect("a port")
}

/// The status line of a plain HTTP GET at `port` on 127.0.0.1.
fn http_status(port: u16) -> Result<String> {
    let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.write_all(b"GET / HTTP/1.0\r\nHost: localhost\r\n\r\n")?;
    let mut text = String::new();
    stream.read_to_string(&mut text)?;
    Ok(text.lines().next().unwrap_or_default().to_owned())
}

/// Opens the panel on the selected row of `kind`, in `demo`.
fn forward_from(app: &App, kind: &str, name: &str) -> Result<()> {
    open_live(app, kind, 1)?;
    select(app, Some("demo"), name)?;
    wait_offered(app, "detail::ForwardPort")?;
    app.dispatch("detail::ForwardPort", Value::Null)?;
    Ok(())
}

// covers UP-70, UP-73, UP-74: the panel forwards a Service (its declared port, a free local port
// picked and shown) and a pod (a typed port, a chosen local port), each answering HTTP on
// 127.0.0.1; a port in use is refused; stopping releases the ports.
#[test]
#[ignore = "app e2e on kind: needs macOS with a GUI session and the dev cluster (see docs/TESTING.md)"]
fn up_70_74_port_forward_panel_on_kind() -> Result<()> {
    let Some(cluster) = kind_cluster()? else {
        return Ok(());
    };
    let app = App::launch(AppOptions::new(&cluster.kubeconfig))?;
    connect(&app, &cluster.context)?;
    app.dispatch("workspace::SetNamespaces", json!({"namespaces": ["demo"]}))?;

    // A Service: its declared port is filled in, and a free local port is picked.
    forward_from(&app, "services", "web")?;
    app.dispatch("port_forward::StartPortForward", Value::Null)?;
    let service = row_where(&app, 0, |r| r.contains("Listening"))?;
    assert!(service.contains("demo/service/web"), "{service}");
    let service_port = port_of(&service);
    assert_eq!(http_status(service_port)?, "HTTP/1.1 200 OK");
    app.screenshot_themes("up70-service-forward")?;

    // A pod declares no port: type the one to reach and a local port to take.
    let chosen = closed_port();
    forward_from(&app, "pods", &first_web_pod(&app)?)?;
    app.type_text("80")?;
    app.press_key("tab")?;
    app.type_text(&chosen.to_string())?;
    app.dispatch("port_forward::StartPortForward", Value::Null)?;
    let pod = row_where(&app, 1, |r| r.contains("Listening"))?;
    assert!(pod.contains(&format!("127.0.0.1:{chosen} to 80")), "{pod}");
    assert_eq!(http_status(chosen)?, "HTTP/1.1 200 OK");

    // A port in use is refused: nothing is forwarded to it.
    let taken = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let taken_port = taken.local_addr()?.port();
    forward_from(&app, "services", "web")?;
    // The Service's declared port stays filled in; only the local port is typed.
    app.press_key("tab")?;
    app.type_text(&taken_port.to_string())?;
    app.dispatch("port_forward::StartPortForward", Value::Null)?;
    let refused = row_where(&app, 2, |r| r.contains("Failed"))?;
    assert!(
        refused.contains(&format!("port {taken_port} is already in use")),
        "{refused}"
    );
    drop(taken);

    // Stopping releases every forward's port.
    // Stopping all asks first, naming both forwards.
    app.dispatch("port_forward::StopAllPortForwards", Value::Null)?;
    app.wait_for("/dialog/title", Exists(true))?;
    app.dispatch("ui::Confirm", Value::Null)?;
    row_where(&app, 0, |r| r.contains("Stopped"))?;
    row_where(&app, 1, |r| r.contains("Stopped"))?;
    for port in [service_port, chosen] {
        until(
            "a stopped forward's port released",
            || TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_err(),
            |released| *released,
        )?;
    }
    Ok(())
}

/// A `web` pod's name, from the live pod list.
fn first_web_pod(app: &App) -> Result<String> {
    let state = open_live(app, "pods", 1)?;
    Ok(row_names(&state)
        .into_iter()
        .find(|n| n.starts_with("web-"))
        .expect("a web pod in demo"))
}

// covers UP-71, UP-72: the Helm tab lists the fixtures' `podinfo` release as deployed with its
// chart, and selects it.
#[test]
#[ignore = "app e2e on kind: needs macOS with a GUI session, the dev cluster and helm (see docs/TESTING.md)"]
fn up_71_72_helm_tab_on_kind() -> Result<()> {
    let Some(cluster) = kind_cluster()? else {
        return Ok(());
    };
    let app = App::launch(AppOptions::new(&cluster.kubeconfig).settings(&helm_setting()?))?;
    connect(&app, &cluster.context)?;
    app.dispatch(
        "workspace::ShowHelmReleases",
        json!({"cluster": cluster.context}),
    )?;
    let listed = |rows: &Option<Vec<String>>| {
        rows.as_ref()
            .is_some_and(|r| r.iter().any(|l| l.starts_with("podinfo in demo, revision")))
    };
    let rows = until(
        "the podinfo release",
        || app.state().ok().and_then(|s| helm_rows(&s)),
        listed,
    )?
    .expect("rows");
    let podinfo = rows.iter().find(|l| l.starts_with("podinfo")).unwrap();
    assert!(podinfo.contains("deployed"), "{rows:?}");
    assert!(podinfo.contains("podinfo-"), "{rows:?}");
    app.dispatch(
        "workspace::SelectHelmRelease",
        json!({"namespace": "demo", "name": "podinfo"}),
    )?;
    // The details pane's lines are in the automation state; wait out the loading message.
    let lines = until(
        "the details pane of podinfo",
        || app.state().ok().and_then(|s| helm_pane_lines(&s)),
        |lines| {
            lines
                .as_ref()
                .is_some_and(|l| l.iter().any(|line| line.contains("podinfo")))
        },
    )?
    .expect("lines");
    assert!(lines.iter().any(|l| l.contains("deployed")), "{lines:?}");
    app.screenshot_themes("up71-helm-on-kind")?;
    Ok(())
}
