//! UP-159: closing the last window while a cluster is kept watching leaves Flint running with no
//! window. The kept watch and the alert engine go on, one notice says so, and launching Flint
//! again shows a window in the running app instead of starting a second one.

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use flint_e2e::app::{App, AppOptions};
use flint_e2e::binaries;
use flint_e2e::fake_api::FakePod;
use serde_json::{Value, json};

use crate::support::*;

/// How long the second launch has to hand over and end.
const HANDOVER: Duration = Duration::from_secs(30);

/// Launches Flint again on `app`'s config directory and waits for that launch to end. Returns
/// its exit code.
fn launch_again(app: &App, kubeconfig: &std::path::Path) -> Result<Option<i32>> {
    let mut command = Command::new(binaries::app()?);
    for (key, _) in std::env::vars_os() {
        let key = key.to_string_lossy();
        if key == "KUBECONFIG" || key.starts_with("FLINT_") {
            command.env_remove(&*key);
        }
    }
    let mut child = command
        .env("KUBECONFIG", kubeconfig)
        .env("FLINT_CONFIG_DIR", app.config_dir())
        .env("HOME", app.home())
        .env("XDG_STATE_HOME", app.home())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("launching Flint again")?;
    let deadline = Instant::now() + HANDOVER;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status.code());
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("the second launch still runs after {HANDOVER:?}: it did not hand over");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

// covers UP-159
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_159_watching_goes_on_with_no_window() -> Result<()> {
    let two = TwoClusters::start()?;
    let settings = format!(
        "desktop_notifications = true\n[[watched_clusters]]\ncontext = \"{}\"\nserver = \"{}\"\n",
        TwoClusters::A,
        two.a.url()
    );
    let app = App::launch(
        AppOptions::new(two.kubeconfig())
            .settings(&settings)
            .kept_watching(TwoClusters::A),
    )?;
    app.wait_for("/background/watching", Equals(1.into()))?;
    // A first pass has taken what is there as the baseline: only what comes next is new.
    app.wait_for("/alerts/checked", Contains(TwoClusters::A.into()))?;

    // B is selected, not kept watching: closing the window disconnects it.
    connect(&app, TwoClusters::B)?;

    // Closing the last window leaves the app running, and says so once.
    app.dispatch("flint::CloseWindow", Value::Null)?;
    app.wait_for("/background/windows", Equals(0.into()))?;
    let state = app.wait_for("/background/delivery", Test::NotEquals("none".into()))?;
    assert_eq!(
        state["background"]["notice"],
        "Flint is still watching 1 cluster in the background. Quit from the menu to stop.",
        "{state}"
    );
    assert_eq!(exit_code(app.pid())?, None, "the app runs on");

    // A new problem on the kept cluster still raises an alert.
    two.a.add_pod(
        FakePod::new("demo", "late-crash", &["app"])
            .restarted("app")
            .restarted("app")
            .restarted("app")
            .restarted("app")
            .waiting("app", "CrashLoopBackOff"),
    );
    let state = app.wait_for("/alerts/recent", Any(json!({"cluster": TwoClusters::A})))?;
    assert_eq!(state["background"]["windows"], 0, "{state}");

    // Launching Flint again shows a window in this app and ends.
    assert_eq!(launch_again(&app, &two.kubeconfig())?, Some(0));
    app.wait_for("/background/windows", Equals(1.into()))?;
    let state = app.wait_for("/clusters", Test::at_least(2))?;
    assert_eq!(state["background"]["watching"], 1, "{state}");
    assert_eq!(
        state["active_cluster"],
        Value::Null,
        "B was let go: {state}"
    );
    assert_eq!(exit_code(app.pid())?, None, "still one app");

    // Quit asks first, saying watching stops; Cancel keeps the app running.
    app.dispatch("flint::Quit", Value::Null)?;
    let state = app.wait_for("/dialog/title", Equals("Quit Flint?".into()))?;
    let text = state["dialog"]["text"].as_str().unwrap_or_default();
    assert!(
        text.contains("stops watching 1 cluster in the background"),
        "{text}"
    );
    app.dispatch("ui::Cancel", Value::Null)?;
    app.wait_for("/dialog", Equals(Value::Null))?;
    assert_eq!(exit_code(app.pid())?, None, "Cancel keeps the app");

    // The teardown quits, confirming the same question.
    app.quit()?;
    assert!(two.a.writes().is_empty() && two.b.writes().is_empty());
    Ok(())
}
