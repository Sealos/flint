//! UP-155: the optional terminal-style keymap in the running app. The view tests cover each key
//! (`keymap_tests.rs`); this proves the keys reach the running app: they move over the rows, open
//! logs, and Ctrl-D opens the delete confirmation without sending a delete.

use anyhow::Result;
use flint_e2e::app::{App, AppOptions};
use flint_e2e::backend::TestCluster;
use flint_e2e::fake_api::Options;
use serde_json::json;

use crate::support::*;

// covers UP-155
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_155_the_terminal_keymap_moves_opens_logs_and_asks_before_deleting() -> Result<()> {
    let cluster = TestCluster::fake(Options::default())?;
    let fake = cluster.fake_server().expect("a fake server");
    let app =
        App::launch(AppOptions::new(&cluster.kubeconfig).settings("keymap = \"terminal\"\n"))?;
    connect(&app, &cluster.context)?;
    assert_eq!(app.state()?["keymap"], "terminal");

    // j and k, g and Shift-G move over the rows.
    let state = open_live(&app, "pods", 3)?;
    let names = row_names(&state);
    app.press_key("g")?;
    app.wait_for(
        "/list/rows",
        Any(json!({"name": names[0], "selected": true})),
    )?;
    app.press_key("j")?;
    app.wait_for(
        "/list/rows",
        Any(json!({"name": names[1], "selected": true})),
    )?;
    app.press_key("shift-g")?;
    let last = names.last().unwrap();
    app.wait_for("/list/rows", Any(json!({"name": last, "selected": true})))?;
    app.press_key("k")?;
    let before_last = &names[names.len() - 2];
    app.wait_for(
        "/list/rows",
        Any(json!({"name": before_last, "selected": true})),
    )?;

    // l opens the selected pod's logs.
    select(&app, Some("demo"), "web-69c6f74b8b-qv4xv")?;
    app.press_key("l")?;
    app.wait_for("/dock/tabs", Any(json!({"kind": "pod_logs"})))?;

    // Ctrl-D opens the delete confirmation and sends nothing until it is confirmed.
    open_live(&app, "deployments", 5)?;
    select(&app, Some("demo"), "web")?;
    app.press_key("ctrl-d")?;
    let state = app.wait_for("/dialog/title", Exists(true))?;
    let text = state["dialog"]["text"].as_str().unwrap_or_default();
    assert!(text.contains("cannot be undone"), "{text}");
    assert!(
        fake.writes().iter().all(|w| w.is_dry_run()),
        "{:?}",
        fake.writes()
    );
    app.screenshot("up155-delete-asks")?;
    dismiss(&app, "escape")?;
    assert!(fake.writes().iter().all(|w| w.is_dry_run()));
    assert!(
        fake.object(&fake.gvr("deployments"), Some("demo"), "web")
            .is_some()
    );
    Ok(())
}
