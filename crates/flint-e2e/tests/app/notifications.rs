//! Desktop notifications across clusters (#210): the decision, the OS's answer as reported, and
//! opening an alert on the exact cluster that raised it.

use anyhow::{Context as _, Result};
use flint_e2e::app::{App, AppOptions};
use flint_e2e::fake_api::{FakePod, Gvr, WatchStep, helm_release_secret, write_kubeconfigs};
use serde_json::{Value, json};

use crate::support::*;

fn failed_job() -> Value {
    json!({
        "apiVersion": "batch/v1",
        "kind": "Job",
        "metadata": {"name": "nightly", "namespace": "demo", "uid": "job-1",
                     "resourceVersion": "1"},
        "status": {"conditions": [{"type": "Failed", "status": "True", "reason": "BackoffLimitExceeded"}]},
    })
}

fn only_alert_tag(state: &Value) -> Result<String> {
    let recent = state["alerts"]["recent"]
        .as_array()
        .context("the recent alerts")?;
    anyhow::ensure!(recent.len() == 1, "expected one alert, got {recent:?}");
    Ok(recent[0]["tag"].as_str().context("its tag")?.to_owned())
}

fn crashing_pod(name: &str) -> FakePod {
    FakePod::new("demo", name, &["app"])
        .restarted("app")
        .restarted("app")
        .restarted("app")
        .restarted("app")
        .waiting("app", "CrashLoopBackOff")
}

// covers #210
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn an_alert_reports_delivery_and_opens_only_its_own_cluster() -> Result<()> {
    let two = TwoClusters::start()?;
    let app =
        App::launch(AppOptions::new(two.kubeconfig()).settings("desktop_notifications = true\n"))?;
    connect(&app, TwoClusters::B)?;
    connect(&app, TwoClusters::A)?;
    app.wait_for("/alerts/enabled", Equals(true.into()))?;
    app.wait_for("/alerts/checked", Contains(TwoClusters::A.into()))?;

    // Stored silently, then read by the list the feed makes after its watch expires.
    let jobs = Gvr::new("batch", "v1", "jobs");
    two.a.set_object(&jobs, failed_job());
    two.a.send_watch(&jobs, WatchStep::Expired);
    app.wait_for(
        "/alerts/recent",
        Any(json!({"cluster": TwoClusters::A, "delivery": "needs_app_bundle"})),
    )?;
    // This test binary is not an app bundle, so macOS cannot have been asked to show anything.
    let state = app.wait_for("/alerts/delivery", Equals("needs_app_bundle".into()))?;
    let tag = only_alert_tag(&state)?;

    // Opened from another cluster, it goes to the cluster that raised it.
    connect(&app, TwoClusters::B)?;
    app.dispatch("workspace::OpenAlert", json!({"tag": tag}))?;
    app.wait_for("/active_cluster", Equals(TwoClusters::A.into()))?;

    // Investigating opens the cluster that raised it and copies a prompt: nothing is written.
    connect(&app, TwoClusters::B)?;
    app.dispatch("workspace::InvestigateAlert", json!({"tag": tag}))?;
    app.wait_for("/active_cluster", Equals(TwoClusters::A.into()))?;
    anyhow::ensure!(two.a.writes().is_empty() && two.b.writes().is_empty());

    // Once that context is gone, it is refused and the active cluster stays.
    connect(&app, TwoClusters::A)?;
    connect(&app, TwoClusters::B)?;
    app.edit_kubeconfig([two.kubeconfig()], || {
        write_kubeconfigs(&two.kubeconfig(), &[(&two.b, TwoClusters::B, None)])
    })?;
    app.wait_for("/clusters", Test::at_most(1))?;
    app.dispatch("workspace::OpenAlert", json!({"tag": tag}))?;
    let state = app.wait_for("/banners", Test::at_least(1))?;
    let banners = state["banners"].to_string();
    anyhow::ensure!(banners.contains("no longer available"), "{banners}");
    anyhow::ensure!(state["alerts"]["recent"] == json!([]), "{state}");
    anyhow::ensure!(state["active_cluster"] == TwoClusters::B, "{state}");
    Ok(())
}

fn watching_settings(two: &TwoClusters, choice: &str) -> String {
    format!(
        "{choice}[[watched_clusters]]\ncontext = \"{}\"\nserver = \"{}\"\n",
        TwoClusters::A,
        two.a.url()
    )
}

// covers #210
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn alerts_are_on_once_a_cluster_is_kept_watching_and_never_chosen() -> Result<()> {
    let two = TwoClusters::start()?;
    // A fresh settings file: no `desktop_notifications` key, so alerts were never chosen.
    let app = App::launch(
        AppOptions::new(two.kubeconfig())
            .settings(&watching_settings(&two, ""))
            .kept_watching(TwoClusters::A),
    )?;
    app.wait_for("/alerts/enabled", Equals(true.into()))?;
    app.wait_for("/alerts/checked", Contains(TwoClusters::A.into()))?;
    Ok(())
}

// covers #210
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn an_explicit_off_stays_off_while_a_cluster_is_kept_watching() -> Result<()> {
    let two = TwoClusters::start()?;
    let app = App::launch(
        AppOptions::new(two.kubeconfig())
            .settings(&watching_settings(&two, "desktop_notifications = false\n"))
            .kept_watching(TwoClusters::A),
    )?;
    app.wait_for("/background/watching", Equals(1.into()))?;
    app.wait_for("/alerts/muted", Contains(TwoClusters::A.into()))?;
    let state = app.state()?;
    anyhow::ensure!(state["alerts"]["enabled"] == false, "{state}");
    Ok(())
}

// covers #210: opening an alert shows the object it is about, not the cluster's overview.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn an_alert_for_a_crash_looping_pod_opens_that_pod() -> Result<()> {
    let two = TwoClusters::start()?;
    let app =
        App::launch(AppOptions::new(two.kubeconfig()).settings("desktop_notifications = true\n"))?;
    connect(&app, TwoClusters::A)?;
    app.wait_for("/alerts/enabled", Equals(true.into()))?;
    app.wait_for("/alerts/checked", Contains(TwoClusters::A.into()))?;

    two.a.add_pod(crashing_pod("late-crash"));
    app.wait_for(
        "/alerts/recent",
        Any(json!({"cluster": TwoClusters::A, "delivery": "needs_app_bundle"})),
    )?;
    let tag = only_alert_tag(&app.state()?)?;

    // From another cluster, the click goes to the pod: its list is open with its detail shown.
    connect(&app, TwoClusters::B)?;
    app.dispatch("workspace::OpenAlert", json!({"tag": tag}))?;
    app.wait_for("/active_cluster", Equals(TwoClusters::A.into()))?;
    app.wait_for("/detail/name", Equals("late-crash".into()))?;
    app.wait_for("/detail/fetch", Equals("loaded".into()))?;
    anyhow::ensure!(two.a.writes().is_empty() && two.b.writes().is_empty());
    Ok(())
}

// covers #1065
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn acknowledging_a_crashing_pod_leaves_the_next_pods_alert_unacknowledged() -> Result<()> {
    let two = TwoClusters::start()?;
    let app =
        App::launch(AppOptions::new(two.kubeconfig()).settings("desktop_notifications = true\n"))?;
    connect(&app, TwoClusters::A)?;
    app.wait_for("/alerts/checked", Contains(TwoClusters::A.into()))?;

    two.a.add_pod(crashing_pod("first-crash"));
    let state = app.wait_for("/alerts/unacknowledged", Equals(1.into()))?;
    let tag = only_alert_tag(&state)?;
    app.dispatch("workspace::AcknowledgeAlert", json!({"tag": tag}))?;
    app.wait_for("/alerts/unacknowledged", Equals(0.into()))?;
    app.wait_for(
        "/alerts/recent",
        Any(json!({"tag": tag, "acknowledged": true})),
    )?;

    two.a.add_pod(crashing_pod("second-crash"));
    app.wait_for("/alerts/unacknowledged", Equals(1.into()))?;
    let state = app.wait_for(
        "/alerts/recent",
        Any(json!({
            "cluster": TwoClusters::A, "acknowledged": false, "delivery": "needs_app_bundle"
        })),
    )?;
    let newest = &state["alerts"]["recent"][0];
    anyhow::ensure!(
        newest["tag"] != tag && newest["acknowledged"] == false,
        "{newest}"
    );
    anyhow::ensure!(
        newest["body"]
            .as_str()
            .context("alert body")?
            .contains("second-crash"),
        "{newest}"
    );
    Ok(())
}

/// Opens the Alerts menu and the actions of the newest alert of the last cluster it lists, by
/// keyboard: Up wraps to the menu's last entry, and Enter opens a submenu with its first entry
/// selected. `heading` is the inbox's, which shows once the menu is drawn.
fn open_alert_actions(app: &App, heading: &str) -> Result<()> {
    app.click("alerts-menu")?;
    app.wait_for("/menu/entries", Any(json!({"label": heading})))?;
    app.wait_for("/focus", Equals("menu".into()))?;
    // The cluster's entry, then its newest alert, whose first action is Open.
    app.press_key("up")?;
    app.press_key("enter")?;
    app.press_key("enter")?;
    Ok(())
}

// covers #1159: the inbox groups alerts by cluster, and its labelled actions snooze and open one.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn the_inbox_groups_by_cluster_and_snoozes_and_opens_an_alert() -> Result<()> {
    let two = TwoClusters::start()?;
    let app =
        App::launch(AppOptions::new(two.kubeconfig()).settings("desktop_notifications = true\n"))?;
    connect(&app, TwoClusters::A)?;
    app.wait_for("/alerts/checked", Contains(TwoClusters::A.into()))?;
    two.a.add_pod(crashing_pod("inbox-crash"));
    let state = app.wait_for("/alerts/unacknowledged", Equals(1.into()))?;
    let tag = only_alert_tag(&state)?;

    // One entry for the cluster, saying what is new on it, instead of one per alert.
    app.click("alerts-menu")?;
    let state = app.wait_for("/menu/entries", Any(json!({"label": "Alerts: 1 new of 1"})))?;
    let entries = state["menu"]["entries"]
        .as_array()
        .context("menu entries")?;
    let cluster = entries
        .iter()
        .filter_map(|e| e["label"].as_str())
        .find(|label| label.ends_with(": 1 critical (1 alert)"))
        .context("the cluster's entry")?;
    anyhow::ensure!(cluster.contains("fake-a"), "{cluster}");
    anyhow::ensure!(
        !entries
            .iter()
            .any(|e| e["label"] == "Snooze 1 h" || e["label"] == "Open"),
        "an alert's actions stay in its own submenu: {entries:?}"
    );
    app.press_key("escape")?;
    app.wait_for("/menu", Equals(Value::Null))?;

    // Open, Acknowledge, then Snooze 1 h.
    open_alert_actions(&app, "Alerts: 1 new of 1")?;
    app.press_key("down")?;
    app.press_key("down")?;
    app.press_key("enter")?;
    app.wait_for("/alerts/unacknowledged", Equals(0.into()))?;
    app.wait_for(
        "/alerts/recent",
        Any(json!({"tag": tag, "acknowledged": false, "snoozed": true})),
    )?;

    // From another cluster, Open goes to the pod.
    connect(&app, TwoClusters::B)?;
    app.wait_for("/menu", Equals(Value::Null))?;
    open_alert_actions(&app, "Alerts: 0 new of 1")?;
    app.press_key("enter")?;
    app.wait_for("/active_cluster", Equals(TwoClusters::A.into()))?;
    app.wait_for("/detail/name", Equals("inbox-crash".into()))?;
    anyhow::ensure!(two.a.writes().is_empty() && two.b.writes().is_empty());
    Ok(())
}

// covers #1065
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn snoozing_an_alert_and_sending_a_test_leave_the_incident_in_the_inbox() -> Result<()> {
    let two = TwoClusters::start()?;
    let app =
        App::launch(AppOptions::new(two.kubeconfig()).settings("desktop_notifications = false\n"))?;
    connect(&app, TwoClusters::A)?;
    app.wait_for("/alerts/checked", Contains(TwoClusters::A.into()))?;
    two.a.add_pod(crashing_pod("snoozed-crash"));
    let state = app.wait_for("/alerts/unacknowledged", Equals(1.into()))?;
    let tag = only_alert_tag(&state)?;
    app.dispatch("workspace::SnoozeAlert", json!({"tag": tag}))?;
    app.wait_for("/alerts/unacknowledged", Equals(0.into()))?;
    app.wait_for(
        "/alerts/recent",
        Any(json!({"tag": tag, "acknowledged": false, "snoozed": true})),
    )?;
    app.dispatch("workspace::UnsnoozeAlert", json!({"tag": tag}))?;
    app.wait_for("/alerts/unacknowledged", Equals(1.into()))?;
    app.dispatch("workspace::SnoozeAlert", json!({"tag": tag, "hours": 4}))?;
    app.wait_for("/alerts/unacknowledged", Equals(0.into()))?;
    let snoozed = app.wait_for(
        "/alerts/recent",
        Any(json!({"tag": tag, "acknowledged": false, "snoozed": true})),
    )?;

    app.dispatch("workspace::SendTestNotification", Value::Null)?;
    let answered = app.wait_for(
        "/settings/alerts_test",
        Contains("Test notification: ".into()),
    )?;
    anyhow::ensure!(
        answered["alerts"]["recent"] == snoozed["alerts"]["recent"],
        "{answered}"
    );
    Ok(())
}

// covers #1065: turning notifications off leaves the incident in the inbox, unsent.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn an_incident_on_a_cluster_with_alerts_off_is_still_listed() -> Result<()> {
    let two = TwoClusters::start()?;
    let app =
        App::launch(AppOptions::new(two.kubeconfig()).settings("desktop_notifications = false\n"))?;
    connect(&app, TwoClusters::A)?;
    app.wait_for("/alerts/muted", Contains(TwoClusters::A.into()))?;
    app.wait_for("/alerts/checked", Contains(TwoClusters::A.into()))?;

    two.a.add_pod(crashing_pod("quiet-crash"));
    app.wait_for("/alerts/unacknowledged", Equals(1.into()))?;
    app.wait_for(
        "/alerts/recent",
        Any(json!({"cluster": TwoClusters::A, "delivery": "off", "acknowledged": false})),
    )?;
    Ok(())
}

// covers #1088: a Helm release whose latest revision failed alerts on a cluster kept watching,
// with no view of it open, and nothing is written.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn a_failed_helm_release_alerts_on_a_kept_watching_cluster() -> Result<()> {
    let two = TwoClusters::start()?;
    let app = App::launch(
        AppOptions::new(two.kubeconfig())
            .settings(&watching_settings(&two, "desktop_notifications = true\n"))
            .kept_watching(TwoClusters::A),
    )?;
    app.wait_for("/background/watching", Equals(1.into()))?;
    app.wait_for("/alerts/checked", Contains(TwoClusters::A.into()))?;

    // Stored silently, then read by the list the feed makes after its watch expires.
    let secrets = Gvr::core("secrets");
    let record = json!({"name": "web", "info": {"status": "failed"}});
    two.a.set_object(
        &secrets,
        helm_release_secret("demo", "web", 1, "deployed", &record),
    );
    two.a.set_object(
        &secrets,
        helm_release_secret("demo", "web", 2, "failed", &record),
    );
    two.a.send_watch(&secrets, WatchStep::Expired);
    let state = app.wait_for(
        "/alerts/recent",
        Any(json!({"cluster": TwoClusters::A, "delivery": "needs_app_bundle"})),
    )?;
    let recent = state["alerts"]["recent"]
        .as_array()
        .context("the recent alerts")?;
    anyhow::ensure!(
        recent.iter().any(|alert| alert["body"]
            .as_str()
            .is_some_and(|body| body.contains("Helm release") && body.contains("web"))),
        "{recent:?}"
    );
    anyhow::ensure!(two.a.writes().is_empty() && two.b.writes().is_empty());
    Ok(())
}

// covers #1065: incidents, muted ones included, are still in the inbox after a restart.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn incidents_and_their_acknowledgement_survive_a_restart() -> Result<()> {
    let two = TwoClusters::start()?;
    let app =
        App::launch(AppOptions::new(two.kubeconfig()).settings("desktop_notifications = false\n"))?;
    connect(&app, TwoClusters::A)?;
    app.wait_for("/alerts/checked", Contains(TwoClusters::A.into()))?;
    two.a.add_pod(crashing_pod("seen-crash"));
    let state = app.wait_for("/alerts/unacknowledged", Equals(1.into()))?;
    let seen = only_alert_tag(&state)?;
    app.dispatch("workspace::AcknowledgeAlert", json!({"tag": seen}))?;
    app.wait_for("/alerts/unacknowledged", Equals(0.into()))?;
    two.a.add_pod(crashing_pod("unseen-crash"));
    app.wait_for("/alerts/unacknowledged", Equals(1.into()))?;

    // Listed again with no cluster connected, under tags of the new run.
    let app = App::launch(AppOptions::new(two.kubeconfig()).reuse(app.quit()?))?;
    let state = app.wait_for("/alerts/unacknowledged", Equals(1.into()))?;
    let recent = state["alerts"]["recent"]
        .as_array()
        .context("the recent alerts")?;
    anyhow::ensure!(recent.len() == 2, "{recent:?}");
    for (row, pod, acknowledged) in [
        (&recent[0], "unseen-crash", false),
        (&recent[1], "seen-crash", true),
    ] {
        anyhow::ensure!(
            row["body"].as_str().context("alert body")?.contains(pod)
                && row["cluster"] == TwoClusters::A
                && row["acknowledged"] == acknowledged
                && row["delivery"] == "off"
                && row["earlier_run"] == true
                && row["tag"] != seen,
            "{row}"
        );
    }

    // Opening one goes to its object on the cluster that raised it, from another cluster.
    connect(&app, TwoClusters::A)?;
    connect(&app, TwoClusters::B)?;
    app.dispatch("workspace::OpenAlert", json!({"tag": recent[0]["tag"]}))?;
    app.wait_for("/active_cluster", Equals(TwoClusters::A.into()))?;
    app.wait_for("/detail/name", Equals("unseen-crash".into()))?;
    anyhow::ensure!(two.a.writes().is_empty() && two.b.writes().is_empty());

    // A history that cannot be read does not stop the start.
    let scratch = app.quit()?;
    std::fs::write(
        scratch.config_dir().join("incidents.toml"),
        b"not = [toml \xff",
    )?;
    let app = App::launch(AppOptions::new(two.kubeconfig()).reuse(scratch))?;
    connect(&app, TwoClusters::A)?;
    app.wait_for("/alerts/checked", Contains(TwoClusters::A.into()))?;
    let state = app.state()?;
    anyhow::ensure!(state["alerts"]["recent"] == json!([]), "{state}");
    app.quit()?;
    Ok(())
}
