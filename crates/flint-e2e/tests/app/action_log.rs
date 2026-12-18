//! The Action Log (UP-166) in the app, against the fake API server: a change made in the app is
//! listed on its screen, and one made right before quitting is still in the file.

use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use flint_e2e::app::{App, AppOptions};
use flint_e2e::backend::TestCluster;
use flint_e2e::fake_api::Options;
use serde_json::Value;

use crate::support::*;

const NODE: &str = "log-node";
/// How long the app may take to exit after the quit shortcut's second press.
const EXIT: Duration = Duration::from_secs(5);

/// Runs the node `action` and confirms it.
fn change(app: &App, action: &str) -> Result<()> {
    open_dialog(app, action)?;
    app.dispatch("ui::Confirm", Value::Null)?;
    app.wait_for("/dialog", Equals(Value::Null))?;
    Ok(())
}

/// Presses the quit shortcut twice, which quits, and waits for the process to end.
fn quit_by_key(app: &App) -> Result<()> {
    app.press_key("secondary-q")?;
    // It may end the app before it answers.
    let second = app.press_key("secondary-q");
    let deadline = Instant::now() + EXIT;
    while exit_code(app.pid())?.is_none() {
        if Instant::now() > deadline {
            app.mark_failing();
            bail!(
                "the app was still running after the second press ({second:?}). App log:\n{}",
                app.log()
            );
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

// covers UP-166: a change shows on the Action Log screen, and one made right before the quit
// shortcut's second press is in the log after a relaunch.
#[test]
#[ignore = "app e2e: needs a GUI session (see docs/TESTING.md)"]
fn up_166_a_change_is_listed_and_survives_quitting_right_after_it() -> Result<()> {
    let cluster = TestCluster::fake(Options::default())?;
    let fake = cluster.fake_server().expect("a fake server");
    add_node(fake, NODE, false)?;
    let app = App::launch(AppOptions::new(&cluster.kubeconfig))?;
    connect(&app, &cluster.context)?;

    app.dispatch("action_log::ShowActionLog", Value::Null)?;
    app.wait_for("/main/entries", Equals(0.into()))?;

    open_live(&app, "nodes", 2)?;
    select(&app, None, NODE)?;
    change(&app, "workspace::CordonNode")?;
    answered(fake, 1)?;
    app.dispatch("action_log::ShowActionLog", Value::Null)?;
    app.wait_for("/main/entries", Equals(1.into()))?;
    app.dispatch("action_log::SelectNextActionLogEntry", Value::Null)?;
    let state = app.wait_for("/main/selected", Exists(true))?;
    let label = state["main"]["selected"].as_str().unwrap_or_default();
    assert!(
        label.starts_with("Done:") && label.contains(NODE) && label.contains(&cluster.context),
        "{label}"
    );
    app.screenshot("up166-action-log")?;

    open_live(&app, "nodes", 2)?;
    select(&app, None, NODE)?;
    change(&app, "workspace::UncordonNode")?;
    answered(fake, 2)?;
    quit_by_key(&app)?;

    let scratch = app.quit()?;
    let app = App::launch(AppOptions::new(&cluster.kubeconfig).reuse(scratch))?;
    app.dispatch("action_log::ShowActionLog", Value::Null)?;
    app.wait_for("/main/entries", Equals(2.into()))?;
    app.quit()?;
    Ok(())
}
