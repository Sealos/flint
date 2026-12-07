//! UP-68: follow recent activity (docs/USER-PATHS.md), for what happens while the overview is
//! open. What the feed shows on connecting, and its rollout rows, are in `m4.rs`.

use std::time::Duration;

use anyhow::Result;
use flint_e2e::app::{App, AppOptions};
use flint_e2e::backend::TestCluster;
use flint_e2e::fake_api::clock::FIXTURE_NOW_SECONDS;
use flint_e2e::fake_api::{Gvr, Options};
use k8s_openapi::jiff::Timestamp;
use serde_json::{Value, json};

use crate::support::*;

/// The app lists Warning events every half minute.
const NEXT_EVENT_LIST: Duration = Duration::from_secs(45);

/// A Warning event about the pod `pod`, last seen `seconds` before the fixtures' now.
fn warning(reason: &str, pod: &str, seconds: i64) -> Value {
    let seen = Timestamp::from_second(FIXTURE_NOW_SECONDS - seconds).expect("a timestamp");
    json!({
        "apiVersion": "v1", "kind": "Event",
        "metadata": {"name": reason.to_lowercase(), "namespace": "demo",
                     "uid": format!("uid-{reason}"), "creationTimestamp": seen.to_string()},
        "type": "Warning", "reason": reason, "message": "Back-off restarting failed container",
        "involvedObject": {"kind": "Pod", "apiVersion": "v1", "namespace": "demo", "name": pod},
        "lastTimestamp": seen.to_string(), "count": 1,
    })
}

/// Where the event `reason` is in the feed, counted from the top.
fn position(state: &Value, reason: &str) -> Option<usize> {
    state["dashboard"]["warnings"]
        .as_array()?
        .iter()
        .position(|row| row["reason"] == reason)
}

// covers UP-68: a Warning event that fires while the overview is open appears at the top of the
// activity feed without reopening it, and a click on its row opens the object it is about.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_68_a_warning_that_fires_while_the_overview_is_open_appears_and_opens() -> Result<()> {
    const EARLIER: &str = "EarlierForTheFeed";
    const FIRED: &str = "FiredWhileOpen";
    const POD: &str = "web-69c6f74b8b-x4gss";
    let cluster = TestCluster::fake(Options::default())?;
    let fake = cluster.fake_server().expect("a fake server");
    let events = Gvr::core("events");
    fake.set_object(&events, warning(EARLIER, "crash-loop", 600));
    let app = App::launch(AppOptions::new(&cluster.kubeconfig))?;
    connect(&app, &cluster.context)?;
    // The earlier row shows the first list is in, so the next event can only come from a later one.
    let state = app.wait_for("/dashboard/warnings", Any(json!({"reason": EARLIER})))?;
    assert_eq!(position(&state, FIRED), None);

    fake.set_object(&events, warning(FIRED, POD, 1));
    let state = app.wait_for_within(
        "/dashboard/warnings",
        Any(json!({"reason": FIRED})),
        NEXT_EVENT_LIST,
    )?;
    assert_eq!(
        position(&state, FIRED),
        Some(0),
        "{}",
        state["dashboard"]["warnings"]
    );
    assert!(position(&state, EARLIER) > Some(0), "the earlier row stays");
    app.screenshot_themes("up68-warning-fired-while-open")?;

    let row = &state["dashboard"]["warnings"][0];
    assert_eq!(row["name"], POD, "{row}");
    assert_eq!(row["opens"], true, "{row}");
    app.click(row["id"].as_str().expect("the row's id"))?;
    let state = app.wait_for("/detail/name", Equals(POD.into()))?;
    assert_eq!(state["detail"]["namespace"], "demo", "{}", state["detail"]);
    assert!(fake.writes().is_empty());
    Ok(())
}
